//! Head-owned, evidence-driven stage runs. Agents cannot write this ledger.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    routing::get,
};
use c6_api::lines::*;
use c6_api::project_contract::{CapabilityResult, CapabilityStatus, ContractContent, ProjectContract};
use c6_core::now_ms;
use c6_proto::{SessionEvent, content_block, session_event::Kind};
use prost::Message;
use serde_json::{Value, json};

use crate::api::ApiResult;
use crate::realms::Caller;
use crate::{HeadState, bad_request, forbidden, not_found};

pub(crate) fn validate(content: &ContractContent) -> anyhow::Result<()> {
    let mut names = HashSet::new();
    for item in &content.lines {
        let line = &item.value;
        if line.name.trim().is_empty() || !names.insert(&line.name) || line.stages.is_empty() || line.stages.len() > 64 {
            return Err(bad_request("lines need distinct names and between 1 and 64 stages"));
        }
        let mut stages = HashSet::new();
        for stage in &line.stages {
            if stage.name.trim().is_empty()
                || !stages.insert(&stage.name)
                || stage.role.template.trim().is_empty()
                || stage.role.concurrency_limit == 0
                || (stage.role.serial && stage.role.concurrency_limit != 1)
                || stage.exit_gate.is_empty()
            {
                return Err(bad_request("stages need distinct names, a template, a positive concurrency limit and an exit gate"));
            }
            for gate in &stage.exit_gate {
                if let Gate::CommandPassed { name } = gate {
                    let count = content.build_policy.validation.iter().filter(|v| v.value.name == *name).count()
                        + content.capabilities.iter().filter(|c| c.value.name == *name).count();
                    if name.trim().is_empty() || count != 1 {
                        return Err(bad_request("command gates need one unambiguous named command or capability"));
                    }
                }
                match gate {
                    Gate::CommandPassed { name }
                        if !content.build_policy.validation.iter().any(|v| &v.value.name == name)
                            && !content.capabilities.iter().any(|c| &c.value.name == name) =>
                    {
                        return Err(bad_request("command gate names an unknown validation command or capability"));
                    }
                    Gate::CiGreen { capability } if !content.capabilities.iter().any(|c| &c.value.name == capability) => {
                        return Err(bad_request("ci gate names an unknown capability"));
                    }
                    _ => {}
                }
            }
        }
        if line.failure_rules.iter().any(|r| r.exit_code.is_none() && r.pattern.trim().is_empty()) {
            return Err(bad_request("failure rules need an exit code or a literal pattern"));
        }
    }
    Ok(())
}

/// First matching contract rule wins; success is not a failure. A generic
/// nonzero exit is deliberately *not* assumed to mean a source defect.
pub fn classify(code: Option<i32>, output: &str, rules: &[FailureRule]) -> Option<FailureClass> {
    if code == Some(0) {
        return None;
    }
    let lower = output.to_lowercase();
    Some(
        rules
            .iter()
            .find(|r| {
                r.exit_code.is_none_or(|expected| code == Some(expected))
                    && (r.pattern.is_empty() || lower.contains(&r.pattern.to_lowercase()))
            })
            .map_or(FailureClass::Unknown, |r| r.class),
    )
}

/// Reconstruct only actual tool calls and durable results. In particular,
/// stdout, assistant prose and `is_error == false` cannot manufacture exit 0.
pub fn commands(events: &[SessionEvent], after: u64, owner: &str, rules: &[FailureRule]) -> Vec<CommandEvidence> {
    let mut calls = HashMap::<String, (String, i64)>::new();
    let mut out = Vec::new();
    for event in events.iter().filter(|e| e.seq > after) {
        match &event.kind {
            Some(Kind::Assistant(message)) => {
                for block in &message.blocks {
                    if let Some(content_block::Block::ToolUse(tool)) = &block.block
                        && matches!(tool.name.as_str(), "bash" | "shell" | "Bash")
                        && let Ok(input) = serde_json::from_str::<Value>(&tool.input_json)
                        && let Some(command) = input["command"].as_str()
                        && input["run_in_background"] != true
                    {
                        calls.insert(tool.id.clone(), (command.to_owned(), event.ts_ms));
                    }
                }
            }
            Some(Kind::ToolResult(result)) => {
                if let Some((command, start)) = calls.remove(&result.call_id) {
                    out.push(CommandEvidence {
                        call_id: result.call_id.clone(),
                        command,
                        start: Some(start),
                        end: Some(event.ts_ms),
                        exit_code: result.exit_code,
                        log: result.log_path.clone().unwrap_or_else(|| format!("session:{owner}:event:{}", event.seq)),
                        failure: classify(result.exit_code, &result.output, rules),
                    });
                }
            }
            Some(Kind::BackgroundTask(task)) if task.kind == "shell" && task.native_type.is_empty() => {
                if task.state == "started" {
                    calls.insert(format!("task:{}", task.task_id), (task.description.clone(), event.ts_ms));
                } else if let Some((command, start)) = calls.remove(&format!("task:{}", task.task_id)) {
                    let code = if matches!(task.state.as_str(), "finished" | "failed") { task.process_exit_code } else { None };
                    out.push(CommandEvidence {
                        call_id: task.task_id.clone(),
                        command,
                        start: Some(start),
                        end: Some(event.ts_ms),
                        exit_code: code,
                        log: format!("session:{owner}:task:{}", task.task_id),
                        failure: classify(code, "", rules),
                    });
                }
            }
            _ => {}
        }
    }
    for (call_id, (command, start)) in calls {
        out.push(CommandEvidence { call_id, command, start: Some(start), ..Default::default() });
    }
    out.sort_by(|a, b| a.start.cmp(&b.start).then(a.call_id.cmp(&b.call_id)));
    out
}

fn elapsed(start: Option<i64>, end: Option<i64>) -> Option<i64> {
    start.zip(end).and_then(|(a, b)| (b >= a).then_some(b - a))
}

fn fingerprint(run: &StageRun) -> String {
    c6_core::sha256_hex(&serde_json::to_vec(&json!([run.tree, run.commands, run.evidence, run.capabilities])).unwrap_or_default())
}

/// Union intervals, not their sum: concurrent commands do not double-count.
fn command_time(commands: &[CommandEvidence]) -> Option<i64> {
    let mut intervals: Vec<_> = commands.iter().filter_map(|c| c.start.zip(c.end)).filter(|(s, e)| e >= s).collect();
    intervals.sort_unstable();
    let mut range: Option<(i64, i64)> = None;
    let mut total = 0;
    for (start, end) in intervals {
        match range {
            Some((s, e)) if start <= e => range = Some((s, e.max(end))),
            Some((s, e)) => {
                total += e - s;
                range = Some((start, end));
            }
            None => range = Some((start, end)),
        }
    }
    range.map(|(s, e)| total + e - s)
}

async fn save(tx: &mut sqlx::SqliteConnection, run: &StageRun) -> anyhow::Result<()> {
    sqlx::query("UPDATE line_runs SET outcome = ?, data = ? WHERE id = ?")
        .bind(&run.outcome)
        .bind(serde_json::to_string(run)?)
        .bind(&run.id)
        .execute(tx)
        .await?;
    Ok(())
}

async fn insert(tx: &mut sqlx::SqliteConnection, run: &StageRun, snapshot: &ProjectContract) -> anyhow::Result<()> {
    let mut run = run.clone();
    run.stage_name = snapshot
        .content
        .lines
        .iter()
        .find(|l| l.value.name == run.line)
        .and_then(|l| l.value.stages.get(run.stage))
        .ok_or_else(|| bad_request("missing stage snapshot"))?
        .name
        .clone();
    sqlx::query("INSERT INTO line_runs (id, project_id, work_id, line_name, stage, stage_name, priority, arrived_at, owner_session, outcome, snapshot, data) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(&run.id).bind(&run.project).bind(&run.work).bind(&run.line).bind(run.stage as i64).bind(&run.stage_name).bind(run.priority)
        .bind(run.arrived_at).bind(&run.owner_session).bind(&run.outcome).bind(serde_json::to_string(snapshot)?)
        .bind(serde_json::to_string(&run)?).execute(tx).await?;
    Ok(())
}

fn fresh(project: &str, input: &Enroll, contract_version: u64, stage: usize, at: i64) -> StageRun {
    StageRun {
        id: uuid::Uuid::now_v7().to_string(),
        project: project.into(),
        work: input.work.clone(),
        line: input.line.clone(),
        contract_version,
        stage,
        owner_session: input.owner_session.clone(),
        priority: input.priority,
        arrived_at: at,
        outcome: "queued".into(),
        ..Default::default()
    }
}

/// Admission is serialized by the database writer, including concurrent
/// enrollments. A returned item retains its slot until its gate passes.
async fn admit(tx: &mut sqlx::SqliteConnection, project: &str, at: i64) -> anyhow::Result<()> {
    let queued: Vec<(String, String)> = sqlx::query_as("SELECT data, snapshot FROM line_runs WHERE project_id = ? AND current = 1 AND outcome = 'queued' ORDER BY priority DESC, arrived_at, id")
        .bind(project).fetch_all(&mut *tx).await?;
    for (data, snapshot) in queued {
        let mut run: StageRun = serde_json::from_str(&data)?;
        let contract: ProjectContract = serde_json::from_str(&snapshot)?;
        let stage = &contract
            .content
            .lines
            .iter()
            .find(|l| l.value.name == run.line)
            .ok_or_else(|| bad_request("missing line snapshot"))?
            .value
            .stages[run.stage];
        // Stage names, not positions, identify queues across contract versions.
        // Keep the strictest occupied policy until those accepted runs finish.
        let active: Vec<String> = sqlx::query_scalar("SELECT snapshot FROM line_runs WHERE project_id = ? AND line_name = ? AND stage_name = ? AND current = 1 AND outcome IN ('running', 'returned')")
            .bind(project).bind(&run.line).bind(&run.stage_name).fetch_all(&mut *tx).await?;
        let mut limit = stage.role.concurrency_limit;
        for snapshot in &active {
            let accepted: ProjectContract = serde_json::from_str(snapshot)?;
            if let Some(occupied) = accepted
                .content
                .lines
                .iter()
                .find(|l| l.value.name == run.line)
                .and_then(|l| l.value.stages.iter().find(|s| s.name == run.stage_name))
            {
                limit = limit.min(occupied.role.concurrency_limit);
            }
        }
        if active.len() >= limit as usize {
            continue;
        }
        let occupied: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM line_runs WHERE owner_session = ? AND current = 1 AND outcome IN ('running', 'returned'))",
        )
        .bind(&run.owner_session)
        .fetch_one(&mut *tx)
        .await?;
        if occupied {
            continue;
        }
        run.outcome = "running".into();
        run.started_at = Some(at);
        run.timings.queue_ms = elapsed(Some(run.arrived_at), Some(at));
        let seq: i64 =
            sqlx::query_scalar("SELECT last_seq FROM sessions WHERE id = ?").bind(&run.owner_session).fetch_one(&mut *tx).await?;
        run.after_seq = seq.max(0) as u64;
        save(tx, &run).await?;
    }
    Ok(())
}

async fn project(st: &HeadState, id: &str, caller: &Caller) -> anyhow::Result<crate::projects::Stored> {
    crate::projects::load(st, id).await?.filter(|p| caller.sees(&p.realm)).ok_or_else(|| not_found("no project"))
}

pub async fn enroll(st: &HeadState, id: &str, input: &Enroll, caller: &Caller) -> anyhow::Result<LineView> {
    let p = project(st, id, caller).await?;
    if !caller.human_origin(st.auth.required) && !crate::authority::acting("projects") {
        return Err(forbidden("only the user may put work on a line"));
    }
    let work = crate::work::get(st, &input.work, caller).await?;
    if work.fields.project != id || work.realm != p.realm {
        return Err(bad_request("the work must belong to this project"));
    }
    let owner = st
        .store
        .session(&input.owner_session)
        .await?
        .filter(|s| s.realm == p.realm && s.archived == 0)
        .ok_or_else(|| bad_request("owner session must be active in the project's realm"))?;
    if !crate::work::holds(st, &input.work, &format!("session:{}", owner.id)).await {
        return Err(bad_request("the owner session must be attached to this work"));
    }
    let contract = p.fields.contract_history.last().ok_or_else(|| bad_request("adopt a line in the project contract first"))?;
    if !contract.content.lines.iter().any(|l| l.value.name == input.line) {
        return Err(bad_request("no adopted line by that name"));
    }
    let at = now_ms();
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM line_runs WHERE work_id = ? AND current = 1)")
        .bind(&input.work)
        .fetch_one(&mut *tx)
        .await?;
    if exists {
        return Err(bad_request("that work already has a current line run"));
    }
    insert(&mut tx, &fresh(id, input, contract.version, 0, at), contract).await?;
    admit(&mut tx, id, at).await?;
    tx.commit().await?;
    sync(st, &owner.id, at).await?;
    view(st, id, caller).await
}

/// A new owner gets a fresh stage run, not somebody else's passing evidence.
pub async fn assign(st: &HeadState, id: &str, input: &AssignOwner, caller: &Caller) -> anyhow::Result<LineView> {
    let p = project(st, id, caller).await?;
    if !caller.human_origin(st.auth.required) && !crate::authority::acting("projects") {
        return Err(forbidden("only the user may assign a stage owner"));
    }
    let owner = st
        .store
        .session(&input.owner_session)
        .await?
        .filter(|s| s.realm == p.realm && s.archived == 0)
        .ok_or_else(|| bad_request("owner session must be active in the project's realm"))?;
    if !crate::work::holds(st, &input.work, &format!("session:{}", owner.id)).await {
        return Err(bad_request("the owner session must be attached to this work"));
    }
    let at = now_ms();
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT data, snapshot FROM line_runs WHERE project_id = ? AND work_id = ? AND current = 1")
            .bind(id)
            .bind(&input.work)
            .fetch_optional(&mut *tx)
            .await?;
    let (data, snapshot) = row.ok_or_else(|| not_found("no current stage"))?;
    let mut previous: StageRun = serde_json::from_str(&data)?;
    let contract: ProjectContract = serde_json::from_str(&snapshot)?;
    previous.outcome = "reassigned".into();
    previous.ended_at = Some(at);
    save(&mut tx, &previous).await?;
    sqlx::query("UPDATE line_runs SET current = 0 WHERE id = ?").bind(&previous.id).execute(&mut *tx).await?;
    let enrollment =
        Enroll { work: input.work.clone(), line: previous.line, owner_session: input.owner_session.clone(), priority: previous.priority };
    insert(&mut tx, &fresh(id, &enrollment, previous.contract_version, previous.stage, at), &contract).await?;
    admit(&mut tx, id, at).await?;
    tx.commit().await?;
    sync(st, &owner.id, at).await?;
    view(st, id, caller).await
}

#[derive(Clone)]
struct CapabilityEvidence {
    id: String,
    name: String,
    result: CapabilityResult,
}

/// Missing evidence waits; an observed failure is returned with its exact
/// references. Only the latest execution of a named command is considered.
fn gates(run: &StageRun, stage: &Stage, contract: &ProjectContract, caps: &[CapabilityEvidence]) -> (bool, Vec<String>) {
    let mut ready = true;
    let mut failures = Vec::new();
    for gate in &stage.exit_gate {
        match gate {
            Gate::ApprovedByUser => ready &= run.approved,
            Gate::CommandPassed { name } => {
                if let Some(validation) = contract.content.build_policy.validation.iter().find(|v| v.value.name == *name) {
                    if !stage.role.may_build
                        || (!validation.value.roles.is_empty() && !validation.value.roles.contains(&stage.role.template))
                    {
                        failures.push(format!("{name}: this stage role is not allowed to run build validation"));
                        continue;
                    }
                    match run.commands.iter().rev().find(|c| c.command == validation.value.command) {
                        Some(command) if command.exit_code == Some(0) => {}
                        Some(command) if command.exit_code.is_some() => {
                            failures.push(format!("{name}: exit {:?}; {}", command.exit_code, command.log))
                        }
                        _ => ready = false,
                    }
                } else {
                    match caps.iter().rev().find(|c| c.name == *name) {
                        Some(cap) if cap.result.status == CapabilityStatus::Succeeded => {}
                        Some(cap) => failures.push(format!("{name}: {:?}; capability:{}", cap.result.status, cap.id)),
                        None => ready = false,
                    }
                }
            }
            Gate::CiGreen { capability } => match caps.iter().rev().find(|c| c.name == *capability) {
                Some(cap) if cap.result.status == CapabilityStatus::Succeeded && cap.result.details["ci_green"] == true => {}
                Some(cap) => failures.push(format!("{capability}: no structured green result; capability:{}", cap.id)),
                None => ready = false,
            },
            Gate::ReviewClean => match caps.iter().rev().find(|c| c.result.details.get("review_clean").is_some()) {
                Some(cap) if cap.result.status == CapabilityStatus::Succeeded && cap.result.details["review_clean"] == true => {}
                Some(cap) => failures.push(format!("review not clean; capability:{}", cap.id)),
                None => ready = false,
            },
        }
    }
    (ready && failures.is_empty(), failures)
}

/// Event-driven reconciliation. All evidence and advancement are committed in
/// one writer transaction; replay is harmless. No endpoint accepts evidence.
pub async fn sync(st: &HeadState, session: &str, at: i64) -> anyhow::Result<()> {
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT data, snapshot FROM line_runs WHERE owner_session = ? AND current = 1 AND outcome IN ('running', 'returned')",
    )
    .bind(session)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let raw: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT data FROM events WHERE session_id = ? ORDER BY seq").bind(session).fetch_all(&mut *tx).await?;
    let all: Vec<SessionEvent> = raw.iter().map(|b| SessionEvent::decode(b.as_slice())).collect::<Result<_, _>>()?;
    let events = c6_agent::effective_events(&all);
    let mut approvals = Vec::new();
    let mut notices = Vec::new();
    for (data, snapshot) in rows {
        let mut run: StageRun = serde_json::from_str(&data)?;
        let same_realm: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions s JOIN records p ON p.id = ? AND p.collection = 'projects' WHERE s.id = ? AND s.realm = p.realm)")
            .bind(&run.project).bind(session).fetch_one(&mut *tx).await?;
        if !same_realm {
            continue;
        }
        let prior_evidence = fingerprint(&run);
        run.observed_seq = all.last().map_or(0, |e| e.seq);
        let contract: ProjectContract = serde_json::from_str(&snapshot)?;
        let line =
            &contract.content.lines.iter().find(|l| l.value.name == run.line).ok_or_else(|| bad_request("missing line snapshot"))?.value;
        let stage = &line.stages[run.stage];
        let relevant: Vec<_> = events.iter().filter(|e| e.seq > run.after_seq).cloned().collect();
        // Snapshot changes invalidate earlier command and approval evidence.
        let checkpoint = relevant.iter().rev().find_map(|e| match &e.kind {
            Some(Kind::Checkpoint(c)) if c.error.is_empty() => Some((e.seq, c)),
            _ => None,
        });
        let mut boundary = run.after_seq;
        if let Some((_, checkpoint)) = checkpoint {
            if run.tree.as_deref() != Some(&checkpoint.tree_id) && run.tree.is_some() {
                run.approved = false;
                run.approval = None;
            }
            if !checkpoint.tree_id.is_empty() {
                run.tree = Some(checkpoint.tree_id.clone());
            }
            if !checkpoint.commit.is_empty() {
                run.commit = Some(checkpoint.commit.clone());
            }
            // Checkpoint commits are private snapshot identities, not branch tips.
            // Keep evidence across repeated checkpoints of the same tree,
            // but never reuse commands from a different tree.
            let mut previous_tree: Option<&str> = None;
            for event in &relevant {
                if let Some(Kind::Checkpoint(c)) = &event.kind
                    && c.error.is_empty()
                    && !c.tree_id.is_empty()
                {
                    if previous_tree != Some(c.tree_id.as_str()) {
                        boundary = event.seq;
                    }
                    previous_tree = Some(&c.tree_id);
                }
            }
        }
        run.commands = commands(&events, boundary, session, &line.failure_rules);
        run.timings.run_ms = command_time(&run.commands);
        let cap_rows: Vec<(String, String, String)> = sqlx::query_as("SELECT id, capability, result FROM project_capability_runs WHERE parent_id = ? AND project_id = ? AND created_at >= ? AND result IS NOT NULL ORDER BY created_at, id")
            .bind(session).bind(&run.project).bind(events.iter().find(|e| e.seq == boundary).map_or(run.started_at.unwrap_or(run.arrived_at), |e| e.ts_ms))
            .fetch_all(&mut *tx).await?;
        let caps: Vec<_> = cap_rows
            .into_iter()
            .filter_map(|(id, name, result)| serde_json::from_str(&result).ok().map(|result| CapabilityEvidence { id, name, result }))
            .collect();
        run.evidence = caps.iter().map(|c| format!("capability:{}", c.id)).collect();
        run.capabilities =
            caps.iter().map(|c| CapabilityReceipt { run_id: c.id.clone(), name: c.name.clone(), result: c.result.clone() }).collect();
        for cap in &caps {
            if let Some(id) = cap.result.details["ci_run_id"].as_str() {
                run.evidence.push(format!("ci:{id}"));
            }
            if let Some(ids) = cap.result.details["ci_run_ids"].as_array() {
                run.evidence.extend(ids.iter().filter_map(Value::as_str).map(|id| format!("ci:{id}")));
            }
        }
        if prior_evidence != fingerprint(&run) {
            run.approved = false;
            run.approval = None;
        }
        let (passed, failures) = gates(&run, stage, &contract, &caps);
        run.failures = failures;
        run.failure_class = if run.failures.is_empty() {
            None
        } else {
            Some(
                run.commands
                    .iter()
                    .rev()
                    .find_map(|c| c.failure)
                    .or_else(|| {
                        caps.iter().rev().find_map(|c| match c.result.status {
                            CapabilityStatus::ProductFailed => Some(FailureClass::Source),
                            CapabilityStatus::InfrastructureFailed => Some(FailureClass::Environment),
                            _ => None,
                        })
                    })
                    .unwrap_or(FailureClass::Unknown),
            )
        };
        if !run.failures.is_empty() {
            run.outcome = "returned".into();
            if run.last_return_notice.as_deref() != Some(return_signature(&run).as_str()) {
                notices.push(run.clone());
            }
        } else {
            run.outcome = "running".into();
        }
        // A gate must not consume partial turn output. The owner can retry a
        // failed command in a later turn without an agent-write ledger API.
        let last_turn = relevant.iter().rev().find(|e| matches!(&e.kind, Some(Kind::TurnStarted(_) | Kind::TurnEnded(_))));
        let settled = (last_turn.is_some_and(|e| matches!(&e.kind, Some(Kind::TurnEnded(_))))
            || (last_turn.is_none() && relevant.iter().any(|e| matches!(&e.kind, Some(Kind::BackgroundTask(t)) if t.state != "started")))
            || run.approved)
            && run.commands.iter().all(|c| c.end.is_some());
        if passed && settled {
            run.ended_at = Some(at);
            run.outcome = if run.stage + 1 == line.stages.len() { "complete" } else { "passed" }.into();
            save(&mut tx, &run).await?;
            sqlx::query("UPDATE line_runs SET current = 0 WHERE id = ?").bind(&run.id).execute(&mut *tx).await?;
            if run.stage + 1 < line.stages.len() {
                let input = Enroll {
                    work: run.work.clone(),
                    line: run.line.clone(),
                    owner_session: run.owner_session.clone(),
                    priority: run.priority,
                };
                insert(&mut tx, &fresh(&run.project, &input, run.contract_version, run.stage + 1, at), &contract).await?;
            }
        } else {
            save(&mut tx, &run).await?;
            if run.approval.is_none() && stage.exit_gate.contains(&Gate::ApprovedByUser) && run.failures.is_empty() {
                let mut approved = run.clone();
                approved.approved = true;
                if gates(&approved, stage, &contract, &caps).0 {
                    approvals.push(run.clone());
                }
            }
        }
        admit(&mut tx, &run.project, at).await?;
    }
    tx.commit().await?;
    for run in approvals {
        open_approval(st, &run, at).await?;
    }
    for run in notices {
        return_notice(st, &run).await?;
    }
    st.registry.bump();
    Ok(())
}

async fn open_approval(st: &HeadState, run: &StageRun, at: i64) -> anyhow::Result<()> {
    let Some(owner) = st.store.session(&run.owner_session).await? else { return Ok(()) };
    let card = c6_api::DecisionIn {
        kind: "approve".into(),
        title: format!("Approve {} stage {}", run.line, run.stage + 1),
        document: format!("Work {}. Ledger run {}. Snapshot {:?}. Evidence: {:?}", run.work, run.id, run.tree, run.evidence),
        context: json!({"run": run.id, "tree": run.tree, "fingerprint": fingerprint(run), "opened_at": at}),
        source: "line".into(),
        options: vec![
            c6_api::DecisionOption { label: "Approve".into(), does: "Accept this stage's recorded evidence".into() },
            c6_api::DecisionOption { label: "Return".into(), does: "Return this stage to its owner".into() },
        ],
        ..Default::default()
    };
    let decision = crate::decisions::open(st, &card, &owner.realm, &format!("line:{}:{}", run.id, fingerprint(run))).await?;
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let data: Option<String> =
        sqlx::query_scalar("SELECT data FROM line_runs WHERE id = ? AND current = 1").bind(&run.id).fetch_optional(&mut *tx).await?;
    if let Some(data) = data {
        let mut latest: StageRun = serde_json::from_str(&data)?;
        if fingerprint(&latest) == fingerprint(run) {
            latest.approval = Some(decision.id);
            save(&mut tx, &latest).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub async fn decided(st: &HeadState, decision: &c6_api::Decision, option: Option<&str>) -> anyhow::Result<()> {
    let id = decision.context["run"].as_str().ok_or_else(|| bad_request("missing line run"))?;
    let owner: String = sqlx::query_scalar("SELECT owner_session FROM line_runs WHERE id = ? AND current = 1")
        .bind(id)
        .fetch_optional(&st.store.pool)
        .await?
        .ok_or_else(|| bad_request("that stage is no longer current"))?;
    sync(st, &owner, now_ms()).await?;
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let data: Option<String> =
        sqlx::query_scalar("SELECT data FROM line_runs WHERE id = ? AND current = 1").bind(id).fetch_optional(&mut *tx).await?;
    let mut run: StageRun = serde_json::from_str(&data.ok_or_else(|| bad_request("that stage is no longer current"))?)?;
    let latest_seq: Option<i64> =
        sqlx::query_scalar("SELECT MAX(seq) FROM events WHERE session_id = ?").bind(&owner).fetch_one(&mut *tx).await?;
    if latest_seq.unwrap_or(0).max(0) as u64 != run.observed_seq {
        return Err(bad_request("stage events changed; retry the current card"));
    }
    if run.approval != Some(decision.id) || decision.context["fingerprint"].as_str() != Some(fingerprint(&run).as_str()) {
        return Err(bad_request("the stage evidence changed; answer its current card"));
    }
    run.approved = option == Some("Approve");
    run.timings.review_interaction_ms = elapsed(decision.context["opened_at"].as_i64(), Some(now_ms()));
    if !run.approved {
        run.outcome = "returned".into();
        run.failures = vec![format!("user returned decision:{}", decision.id)];
        run.failure_class = Some(FailureClass::Unknown);
    }
    save(&mut tx, &run).await?;
    tx.commit().await?;
    if run.approved {
        sync(st, &run.owner_session, now_ms()).await?;
        // A newly admitted approval-only stage can offer its card immediately.
        sync(st, &run.owner_session, now_ms()).await?;
    } else {
        return_notice(st, &run).await?;
    }
    Ok(())
}

async fn return_notice(st: &HeadState, run: &StageRun) -> anyhow::Result<()> {
    let text = format!("Line {} stage {} returned to its owner. Ledger {}: {}", run.line, run.stage + 1, run.id, run.failures.join("; "));
    let signature = return_signature(run);
    crate::remote::line_notice(st, &run.owner_session, &format!("{}:{signature}", run.id), &text).await?;
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let data: String = sqlx::query_scalar("SELECT data FROM line_runs WHERE id = ?").bind(&run.id).fetch_one(&mut *tx).await?;
    let mut latest: StageRun = serde_json::from_str(&data)?;
    if return_signature(&latest) == signature {
        latest.last_return_notice = Some(signature);
        save(&mut tx, &latest).await?;
    }
    tx.commit().await?;
    Ok(())
}

fn return_signature(run: &StageRun) -> String {
    c6_core::sha256_hex(run.failures.join("\n").as_bytes())
}

/// Repair post-commit delivery after a restart without accepting new evidence
/// from any agent-writable surface.
pub async fn recover(st: &HeadState) -> anyhow::Result<()> {
    let projects: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT project_id FROM line_runs WHERE current = 1").fetch_all(&st.store.pool).await?;
    for project in projects {
        let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
        admit(&mut tx, &project, now_ms()).await?;
        tx.commit().await?;
    }
    let owners: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT owner_session FROM line_runs WHERE current = 1 AND outcome IN ('running', 'returned')")
            .fetch_all(&st.store.pool)
            .await?;
    for owner in owners {
        sync(st, &owner, now_ms()).await?;
    }
    Ok(())
}

pub fn shape(lines: &[Line], ledger: Vec<StageRun>, titles: &HashMap<String, String>, at: i64) -> LineView {
    let mut latest = HashMap::new();
    for run in &ledger {
        latest.insert(run.work.as_str(), run.id.as_str());
    }
    let columns = lines
        .iter()
        .flat_map(|line| {
            line.stages.iter().enumerate().map(|(index, stage)| LineColumn {
                line: line.name.clone(),
                stage: stage.name.clone(),
                cards: ledger
                    .iter()
                    .filter(|r| {
                        r.line == line.name
                            && if r.stage_name.is_empty() { r.stage == index } else { r.stage_name == stage.name }
                            && latest.get(r.work.as_str()) == Some(&r.id.as_str())
                    })
                    .map(|r| LineCard {
                        work: r.work.clone(),
                        title: titles.get(&r.work).cloned().unwrap_or_default(),
                        run: r.id.clone(),
                        owner_session: r.owner_session.clone(),
                        stage_ms: (r.ended_at.unwrap_or(at) - r.arrived_at).max(0),
                        last_outcome: r.outcome.clone(),
                    })
                    .collect(),
            })
        })
        .collect();
    LineView { columns, ledger }
}

pub async fn view(st: &HeadState, id: &str, caller: &Caller) -> anyhow::Result<LineView> {
    let p = project(st, id, caller).await?;
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT data, snapshot FROM line_runs WHERE project_id = ? ORDER BY arrived_at, id")
        .bind(id)
        .fetch_all(&st.store.pool)
        .await?;
    let mut lines: Vec<Line> =
        p.fields.contract_history.last().map(|c| c.content.lines.iter().map(|l| l.value.clone()).collect()).unwrap_or_default();
    let mut ledger = Vec::new();
    for (data, snapshot) in rows {
        let contract: ProjectContract = serde_json::from_str(&snapshot)?;
        for line in contract.content.lines {
            if let Some(existing) = lines.iter_mut().find(|l| l.name == line.value.name) {
                for stage in line.value.stages {
                    if !existing.stages.iter().any(|s| s.name == stage.name) {
                        existing.stages.push(stage);
                    }
                }
            } else {
                lines.push(line.value);
            }
        }
        ledger.push(serde_json::from_str(&data)?);
    }
    let work = crate::work::items_in_project(st, id).await?;
    let titles = work.into_iter().map(|w| (w.id, w.fields.title)).collect();
    Ok(shape(&lines, ledger, &titles, now_ms()))
}

pub(crate) async fn work_states(st: &HeadState, ids: &[&str]) -> anyhow::Result<HashMap<String, WorkLineState>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, bool, String)> = sqlx::query_as(
        "SELECT work_id, current, data FROM line_runs WHERE work_id IN (SELECT value FROM json_each(?)) ORDER BY arrived_at, id",
    )
    .bind(serde_json::to_string(ids)?)
    .fetch_all(&st.store.pool)
    .await?;
    let mut states = HashMap::<String, WorkLineState>::new();
    for (work, current, data) in rows {
        let run: StageRun = serde_json::from_str(&data)?;
        let state = states.entry(work).or_default();
        if current {
            state.current = Some(run.clone());
        }
        state.history.push(run);
    }
    Ok(states)
}

pub fn routes() -> Router<Arc<HeadState>> {
    Router::new()
        .route("/api/v1/lines/starter", get(|| async { Json(starter()) }))
        .route("/api/v1/projects/{id}/lines", get(get_view).post(put_item))
        .route("/api/v1/projects/{id}/lines/owner", axum::routing::post(assign_owner))
}

async fn get_view(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<LineView>> {
    Ok(Json(view(&st, &id, &caller).await?))
}

async fn put_item(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Json(input): Json<Enroll>,
) -> ApiResult<Json<LineView>> {
    Ok(Json(enroll(&st, &id, &input, &caller).await?))
}

async fn assign_owner(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Json(input): Json<AssignOwner>,
) -> ApiResult<Json<LineView>> {
    Ok(Json(assign(&st, &id, &input, &caller).await?))
}

#[cfg(test)]
mod tests;
