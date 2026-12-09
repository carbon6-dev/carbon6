//! The topology's prompt owns the workflow. This board records its handoffs,
//! evidence and findings, guarding recorded handoffs without running work.
use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
use c6_api::topology::{
    Batch, BatchAction, BatchChange, BatchCycle, BatchDetail, BatchFinding, BatchState, CycleBuild, CycleBuildPlan, Role, Topology,
    TopologyBatchStats, TopologyQuery, allowed_batch_transition,
};
use c6_core::{WorkerId, now_ms};
use c6_proto::{SessionCommand, UserInput, session_command, session_event};
use prost::Message as _;
use serde_json::Value;
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::store::{NewCommand, SessionRow, Store, insert_command};
use crate::{HeadState, api::ApiResult, bad_request, forbidden, not_found, realms::Caller};

pub fn routes() -> Router<Arc<HeadState>> {
    Router::new()
        .route("/api/v1/sessions/{id}/batches", get(get_batches))
        .route("/api/v1/sessions/{id}/batches/{batch}", get(get_batch))
        .route("/api/v1/topologies/{id}/revisions/{revision}/stats", get(get_stats))
}

async fn get_batches(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Batch>>> {
    let mut tx = st.store.pool.begin().await.map_err(anyhow::Error::from)?;
    let session = session_row(&mut tx, &id).await?.filter(|row| caller.sees(&row.realm)).ok_or_else(|| not_found("no such session"))?;
    let lead = board(&mut tx, &session).await?;
    let batches = list(&mut tx, &lead.id).await?;
    tx.commit().await.map_err(anyhow::Error::from)?;
    Ok(Json(batches))
}

async fn get_batch(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path((id, batch)): Path<(String, String)>,
) -> ApiResult<Json<BatchDetail>> {
    let mut tx = st.store.pool.begin().await.map_err(anyhow::Error::from)?;
    let session = session_row(&mut tx, &id).await?.filter(|row| caller.sees(&row.realm)).ok_or_else(|| not_found("no such session"))?;
    let lead = board(&mut tx, &session).await?;
    let detail = batch_detail(load(&mut tx, &lead.id, &batch).await?, now_ms());
    tx.commit().await.map_err(anyhow::Error::from)?;
    Ok(Json(detail))
}

async fn get_stats(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Path((id, revision)): Path<(String, u64)>,
    Query(query): Query<TopologyQuery>,
) -> ApiResult<Json<TopologyBatchStats>> {
    let realm = caller.realm_for_new(Some(&query.realm))?;
    if !crate::realms::exists(&st, &realm).await? {
        return Err(not_found("no such realm").into());
    }
    if revision == 0 || revision > i64::MAX as u64 {
        return Err(bad_request("topology revision must be a positive record version").into());
    }
    // Only read boards with a matching batch, but include their other revisions
    // to account for integration already in progress on the same board.
    let rows: Vec<String> = sqlx::query_scalar(
        "WITH relevant AS (
             SELECT DISTINCT b.lead FROM topology_batches b JOIN sessions s ON s.id = b.lead
             WHERE s.realm = ? AND json_extract(b.data, '$.topology_id') = ? AND json_extract(b.data, '$.topology_revision') = ?
         )
         SELECT b.data FROM topology_batches b JOIN relevant r ON r.lead = b.lead",
    )
    .bind(&realm)
    .bind(&id)
    .bind(revision as i64)
    .fetch_all(&st.store.pool)
    .await
    .map_err(anyhow::Error::from)?;
    let batches = rows.iter().map(|row| serde_json::from_str(row)).collect::<Result<Vec<Batch>, _>>().map_err(anyhow::Error::from)?;
    let rows: Vec<String> = sqlx::query_scalar("SELECT c.data FROM topology_cycles c JOIN sessions s ON s.id=c.lead WHERE s.realm=?")
        .bind(&realm)
        .fetch_all(&st.store.pool)
        .await
        .map_err(anyhow::Error::from)?;
    let cycles = rows.iter().map(|row| serde_json::from_str(row)).collect::<Result<Vec<BatchCycle>, _>>().map_err(anyhow::Error::from)?;
    let now = now_ms();
    let mut stats = batch_stats(&id, revision, &realm, &batches, now);
    add_cycle_stats(&mut stats, &batches, &cycles, now);
    Ok(Json(stats))
}

// HTTP callers can read; only the session-scoped worker RPC writes here.
pub(crate) async fn for_session(st: &HeadState, worker: WorkerId, from: &SessionRow, params: &Value) -> anyhow::Result<Value> {
    if from.incognito {
        return Err(crate::forbidden("the durable batch board is unavailable in incognito sessions"));
    }
    let action: BatchAction = serde_json::from_value(params["input"].clone()).map_err(|e| bad_request(e.to_string()))?;
    let hops = params["hops"].as_u64().unwrap_or(1).clamp(1, u32::MAX as u64) as u32;
    if matches!(action, BatchAction::Finding { .. })
        && hops > crate::sessions::subagent_limits(st, Some(&from.realm)).await?.max_message_hops
    {
        return Err(bad_request("the finding would exceed the session message hop limit"));
    }
    let active_topology = params["topology_id"].as_str().zip(params["topology_revision"].as_u64().filter(|&v| v != 0));
    let (result, delivery) = apply(&st.store, worker, &from.id, action, hops, active_topology).await?;
    if let Some((session, worker)) = delivery {
        crate::sessions::publish_queue(st, &session).await;
        st.registry.deliver(worker);
    }
    Ok(result)
}

/// Match only session topology membership written by the runtime, never a
/// prompt, label or an agent-supplied lead id.
pub(crate) async fn board(conn: &mut SqliteConnection, session: &SessionRow) -> anyhow::Result<SessionRow> {
    if session.observed {
        return Err(forbidden("observed sessions do not have a batch board"));
    }
    if is_lead(conn, &session.id).await? {
        return Ok(session.clone());
    }
    if session.parent_call_id.is_none() || !has_role(conn, &session.id).await? {
        return Err(forbidden("only the topology lead and its roles have a batch board"));
    }
    // The nearest session with its own topology owns the board. `root_id`
    // could skip this lead and isn't proof of ancestry or realm membership.
    let mut seen = std::collections::HashSet::from([session.id.clone()]);
    let mut parent = session.parent_id.clone();
    while let Some(id) = parent {
        if !seen.insert(id.clone()) {
            return Err(forbidden("invalid topology ancestry"));
        }
        let ancestor = session_row(conn, &id)
            .await?
            .filter(|row| row.realm == session.realm && !row.observed)
            .ok_or_else(|| forbidden("the topology ancestry is not in this realm"))?;
        if is_lead(conn, &ancestor.id).await? {
            return Ok(ancestor);
        }
        parent = ancestor.parent_id;
    }
    Err(forbidden("this session has no topology batch board"))
}

async fn original_lead_spec(conn: &mut SqliteConnection, id: &str) -> anyhow::Result<Option<c6_proto::CreateSession>> {
    let data: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT data FROM commands WHERE session_id = ? ORDER BY seq LIMIT 1").bind(id).fetch_optional(conn).await?;
    let Some(session_command::Kind::Create(spec)) =
        data.as_deref().map(c6_proto::decode_stored_command).transpose()?.and_then(|cmd| cmd.kind)
    else {
        return Ok(None);
    };
    // Roles may inherit a complete topology snapshot, including the lead's
    // defaults. Only an independent Create owns a board.
    Ok((spec.topology_json.is_some()
        && spec.delegation.is_none()
        && spec.topology_role_json.as_deref().is_none_or(|role| serde_json::from_str::<Role>(role).is_ok_and(|role| role.name == "lead")))
    .then_some(spec))
}

async fn is_lead(conn: &mut SqliteConnection, id: &str) -> anyhow::Result<bool> {
    Ok(original_lead_spec(conn, id).await?.is_some())
}

async fn session_row(conn: &mut SqliteConnection, id: &str) -> anyhow::Result<Option<SessionRow>> {
    Ok(sqlx::query_as("SELECT * FROM sessions WHERE id = ?").bind(id).fetch_optional(conn).await?)
}

async fn has_role(conn: &mut SqliteConnection, session: &str) -> anyhow::Result<bool> {
    Ok(role_name(conn, session).await?.is_some())
}

async fn role_name(conn: &mut SqliteConnection, session: &str) -> anyhow::Result<Option<String>> {
    let data: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT data FROM events WHERE session_id = ? AND seq = 1").bind(session).fetch_optional(conn).await?;
    let Some(data) = data else { return Ok(None) };
    Ok(match c6_proto::SessionEvent::decode(data.as_slice())?.kind {
        Some(session_event::Kind::Started(started)) if !started.topology_role.is_empty() => Some(started.topology_role),
        _ => None,
    })
}

async fn role_owner(conn: &mut SqliteConnection, lead: &SessionRow, owner: &str) -> anyhow::Result<SessionRow> {
    let owner = session_row(conn, owner)
        .await?
        .filter(|row| row.id != lead.id && row.realm == lead.realm && !row.observed)
        .ok_or_else(|| forbidden("the batch owner must be a role on this board"))?;
    if board(conn, &owner).await?.id != lead.id {
        return Err(forbidden("the batch owner must be a role on this board"));
    }
    if owner.archived != 0 || owner.status == "failed" {
        return Err(bad_request("the batch owner cannot receive findings"));
    }
    Ok(owner)
}

async fn list(conn: &mut SqliteConnection, lead: &str) -> anyhow::Result<Vec<Batch>> {
    let data: Vec<String> =
        sqlx::query_scalar("SELECT data FROM topology_batches WHERE lead = ? ORDER BY id").bind(lead).fetch_all(conn).await?;
    Ok(data.iter().map(|data| serde_json::from_str(data)).collect::<Result<_, _>>()?)
}

pub(crate) async fn cycles(conn: &mut SqliteConnection, lead: &str) -> anyhow::Result<Vec<BatchCycle>> {
    let data: Vec<String> =
        sqlx::query_scalar("SELECT data FROM topology_cycles WHERE lead=? ORDER BY id").bind(lead).fetch_all(conn).await?;
    Ok(data.iter().map(|data| serde_json::from_str(data)).collect::<Result<_, _>>()?)
}

async fn load_cycle(conn: &mut SqliteConnection, lead: &str, id: &str) -> anyhow::Result<BatchCycle> {
    let data: String = sqlx::query_scalar("SELECT data FROM topology_cycles WHERE lead=? AND id=?")
        .bind(lead)
        .bind(id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| not_found("no such cycle on this board"))?;
    Ok(serde_json::from_str(&data)?)
}

async fn save_batch(conn: &mut SqliteConnection, batch: &Batch) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO topology_batches (lead, id, data) VALUES (?, ?, ?) ON CONFLICT(lead, id) DO UPDATE SET data = excluded.data")
        .bind(&batch.lead)
        .bind(&batch.id)
        .bind(serde_json::to_string(batch)?)
        .execute(conn)
        .await?;
    Ok(())
}

async fn save_cycle(conn: &mut SqliteConnection, cycle: &BatchCycle) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO topology_cycles (lead,id,data) VALUES (?,?,?) ON CONFLICT(lead,id) DO UPDATE SET data=excluded.data")
        .bind(&cycle.lead)
        .bind(&cycle.id)
        .bind(serde_json::to_string(cycle)?)
        .execute(conn)
        .await?;
    Ok(())
}

fn plan_builds(cycle: &mut BatchCycle, plans: Vec<CycleBuildPlan>) -> anyhow::Result<()> {
    if plans.is_empty() || cycle.builds.len().saturating_add(plans.len()) > 64 {
        return Err(bad_request("plan between 1 and 64 builds per cycle"));
    }
    for mut plan in plans {
        plan.name = checked_text(&plan.name, "build name", 128)?;
        plan.command = checked_text(&plan.command, "build command", 8_000)?;
        check_refs(&plan.batches)?;
        check_refs(&plan.dropped_batches)?;
        if plan.tests.len() > 128 || plan.tests.iter().any(|test| test.trim().is_empty() || test.len() > 512) {
            return Err(bad_request("provide at most 128 nonempty test names of at most 512 bytes"));
        }
        let applied: std::collections::BTreeSet<_> = plan.batches.iter().collect();
        let dropped: std::collections::BTreeSet<_> = plan.dropped_batches.iter().collect();
        if applied.is_empty()
            || applied.len() != plan.batches.len()
            || dropped.len() != plan.dropped_batches.len()
            || !applied.is_disjoint(&dropped)
            || applied.iter().chain(dropped.iter()).any(|id| !cycle.batches.contains(id))
            || cycle.builds.iter().any(|build| build.name == plan.name)
        {
            return Err(bad_request("build names must be unique; applied and dropped batches must be distinct members of the cycle"));
        }
        if !dropped.is_empty()
            && !cycle.builds.iter().any(|build| {
                build.kind == plan.kind
                    && build.exit.is_some_and(|exit| exit != 0)
                    && dropped.iter().all(|id| build.batches.contains(id))
                    && build.batches.iter().filter(|id| !dropped.contains(id)).collect::<std::collections::BTreeSet<_>>() == applied
            })
        {
            return Err(bad_request("a drop rebuild must follow a failed build of the same kind, excluding exactly the named batches"));
        }
        cycle.builds.push(CycleBuild::from(plan));
    }
    Ok(())
}

fn record_build(cycle: &mut BatchCycle, name: &str, result: Option<(i32, Vec<String>)>, now: i64) -> anyhow::Result<()> {
    let build = cycle.builds.iter_mut().find(|build| build.name == name).ok_or_else(|| not_found("no such planned build"))?;
    let now = now.max(cycle.updated_at);
    if build.ended_at.is_some() {
        return Err(bad_request("a finished build is immutable; append a new planned build for a rebuild"));
    }
    if let Some((exit, evidence)) = result {
        if build.started_at.is_none() {
            return Err(bad_request("record build start before its result"));
        }
        check_refs(&evidence)?;
        if evidence.is_empty() {
            return Err(bad_request("a build result needs evidence"));
        }
        build.ended_at = Some(now);
        build.exit = Some(exit);
        build.evidence = evidence;
    } else {
        if build.started_at.is_some() {
            return Err(bad_request("this build has already started"));
        }
        build.started_at = Some(now);
    }
    cycle.updated_at = now;
    Ok(())
}

async fn may_integrate(
    conn: &mut SqliteConnection,
    from: &SessionRow,
    lead: &SessionRow,
    active: Option<(&str, u64)>,
) -> anyhow::Result<Topology> {
    let role = if from.id == lead.id { Some("lead".to_owned()) } else { role_name(conn, &from.id).await? };
    let topology = verified_topology(conn, &from.id, &lead.id, active).await?;
    if !role.as_deref().and_then(|name| topology.role(name)).is_some_and(|role| role.capabilities.may_build) {
        return Err(forbidden("only a role with may_build may record integration or its result"));
    }
    Ok(topology)
}

async fn load(conn: &mut SqliteConnection, lead: &str, batch: &str) -> anyhow::Result<Batch> {
    let data: String = sqlx::query_scalar("SELECT data FROM topology_batches WHERE lead = ? AND id = ?")
        .bind(lead)
        .bind(batch)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| not_found("no such batch on this board"))?;
    Ok(serde_json::from_str(&data)?)
}

/// Read the calling session's last durably applied topology. Roles do not
/// necessarily refresh at the same boundary as the lead (or each other).
async fn applied_topology(conn: &mut SqliteConnection, session: &str, lead: &str) -> anyhow::Result<Topology> {
    // Inspect in bounded pages. Events contain protobuf, so the SQL layer
    // cannot filter by event kind.
    let mut before = i64::MAX;
    loop {
        let events: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT seq, data FROM events WHERE session_id = ? AND seq < ? ORDER BY seq DESC LIMIT 256")
                .bind(session)
                .bind(before)
                .fetch_all(&mut *conn)
                .await?;
        if events.is_empty() {
            break;
        }
        for (seq, data) in events {
            before = seq;
            let topology = match c6_proto::SessionEvent::decode(data.as_slice())?.kind {
                Some(session_event::Kind::SpecRefreshed(refresh)) => refresh.spec.and_then(|spec| spec.topology_json),
                Some(session_event::Kind::Started(started)) => started.topology_assignment.map(|assignment| assignment.topology_json),
                _ => None,
            };
            if let Some(topology) = topology {
                return Ok(serde_json::from_str(&topology)?);
            }
        }
    }
    // Compatibility for sessions started before Started carried the snapshot.
    // The caller's active revision must also match this fallback.
    let initial = original_lead_spec(conn, lead)
        .await?
        .and_then(|spec| spec.topology_json)
        .ok_or_else(|| bad_request("this board has no topology snapshot"))?;
    Ok(serde_json::from_str(&initial)?)
}

async fn verified_topology(
    conn: &mut SqliteConnection,
    session: &str,
    lead: &str,
    active_topology: Option<(&str, u64)>,
) -> anyhow::Result<Topology> {
    let Some(active_topology) = active_topology else {
        return Err(bad_request("this session has no versioned topology snapshot; refresh its configuration and retry"));
    };
    let topology = applied_topology(conn, session, lead).await?;
    if topology.revision == 0 || active_topology != (topology.id.as_str(), topology.revision) {
        return Err(bad_request(
            "the active topology revision does not match the head's applied snapshot; retry once the session journal has synced",
        ));
    }
    Ok(topology)
}

async fn apply(
    store: &Store,
    worker: WorkerId,
    from: &str,
    action: BatchAction,
    hops: u32,
    active_topology: Option<(&str, u64)>,
) -> anyhow::Result<(Value, Option<(String, WorkerId)>)> {
    // Serialize writes so concurrent handoffs cannot overwrite each other's
    // history. The finding and its durable notice commit together.
    let mut tx = store
        .pool
        .begin_with(if matches!(action, BatchAction::List | BatchAction::Get { .. }) { "BEGIN" } else { "BEGIN IMMEDIATE" })
        .await?;
    let from = session_row(&mut tx, from)
        .await?
        .filter(|row| row.worker_id == worker.to_string() && row.archived == 0)
        .ok_or_else(|| forbidden("that session cannot use this worker's board"))?;
    let lead = board(&mut tx, &from).await?;
    let mut delivery = None;
    let batch = match action {
        BatchAction::CycleCreate { batches, builds } => {
            let topology = may_integrate(&mut tx, &from, &lead, active_topology).await?;
            check_refs(&batches)?;
            if batches.is_empty() || batches.iter().collect::<std::collections::BTreeSet<_>>().len() != batches.len() {
                return Err(bad_request("a cycle takes distinct accepted batches"));
            }
            let now = now_ms();
            let mut cycle = BatchCycle {
                id: Uuid::now_v7().to_string(),
                lead: lead.id.clone(),
                topology_id: topology.id,
                topology_revision: topology.revision,
                integrator: from.id.clone(),
                batches,
                builds: Vec::new(),
                created_at: now,
                updated_at: now,
            };
            plan_builds(&mut cycle, builds)?;
            for id in &cycle.batches {
                let mut batch = load(&mut tx, &lead.id, id).await?;
                if batch.state != BatchState::Accepted || batch.cycle.is_some() {
                    return Err(bad_request("a cycle can take only accepted batches not already in a cycle"));
                }
                batch.cycle = Some(cycle.id.clone());
                save_batch(&mut tx, &batch).await?;
            }
            save_cycle(&mut tx, &cycle).await?;
            tx.commit().await?;
            return Ok((serde_json::to_value(cycle)?, None));
        }
        action @ (BatchAction::BuildPlan { .. } | BatchAction::BuildStart { .. } | BatchAction::BuildFinish { .. }) => {
            may_integrate(&mut tx, &from, &lead, active_topology).await?;
            let id = match &action {
                BatchAction::BuildPlan { cycle, .. } | BatchAction::BuildStart { cycle, .. } | BatchAction::BuildFinish { cycle, .. } => {
                    cycle
                }
                _ => unreachable!(),
            };
            let mut cycle = load_cycle(&mut tx, &lead.id, id).await?;
            if cycle.integrator != from.id {
                return Err(forbidden("only the cycle's integrator may record its builds"));
            }
            match action {
                BatchAction::BuildPlan { builds, .. } => {
                    plan_builds(&mut cycle, builds)?;
                    cycle.updated_at = now_ms().max(cycle.updated_at);
                }
                BatchAction::BuildStart { build, .. } => record_build(&mut cycle, &build, None, now_ms())?,
                BatchAction::BuildFinish { build, exit, evidence, .. } => {
                    record_build(&mut cycle, &build, Some((exit, evidence)), now_ms())?
                }
                _ => unreachable!(),
            }
            save_cycle(&mut tx, &cycle).await?;
            tx.commit().await?;
            return Ok((serde_json::to_value(cycle)?, None));
        }
        BatchAction::List => {
            let batches = list(&mut tx, &lead.id).await?;
            let cycles = cycles(&mut tx, &lead.id).await?;
            tx.commit().await?;
            return Ok((serde_json::json!({"batches": batches, "cycles": cycles}), None));
        }
        BatchAction::Get { batch } => {
            let detail = batch_detail(load(&mut tx, &lead.id, &batch).await?, now_ms());
            tx.commit().await?;
            return Ok((serde_json::to_value(detail)?, None));
        }
        BatchAction::Create { title, owner, branch, commits } => {
            let title = checked_text(&title, "batch title", 256)?;
            let owner = role_owner(&mut tx, &lead, &owner).await?;
            if from.id != lead.id && from.id != owner.id {
                return Err(forbidden("only the lead or the owner can create a batch for that owner"));
            }
            let branch = branch.as_deref().map(|s| checked_text(s, "branch", 1024)).transpose()?;
            check_refs(&commits)?;
            let topology = verified_topology(&mut tx, &from.id, &lead.id, active_topology).await?;
            let now = now_ms();
            Batch {
                id: Uuid::now_v7().to_string(),
                lead: lead.id,
                topology_id: Some(topology.id),
                topology_revision: Some(topology.revision),
                cycle: None,
                owner: owner.id,
                title,
                branch,
                commits,
                state: BatchState::Writing,
                note: String::new(),
                evidence: Vec::new(),
                created_at: now,
                updated_at: now,
                history: vec![BatchChange { state: BatchState::Writing, note: String::new(), evidence: Vec::new(), at: now }],
                findings: Vec::new(),
            }
        }
        BatchAction::Set { batch, state, note, evidence } => {
            let mut batch = load(&mut tx, &lead.id, &batch).await?;
            if !allowed_batch_transition(batch.state, state) {
                return Err(bad_request(if matches!(batch.state, BatchState::Green | BatchState::Red) {
                    format!("{:?} is terminal; create a new batch for follow-up work", batch.state)
                } else if state == BatchState::Integrating {
                    format!(
                        "cannot integrate a batch in {:?}; review and accept it first (only accepted batches can enter integrating)",
                        batch.state
                    )
                } else {
                    format!("invalid batch transition: {:?} -> {state:?}", batch.state)
                }));
            }
            match state {
                BatchState::Writing | BatchState::Submitted if from.id != batch.owner => {
                    return Err(forbidden("only the batch owner may record writing or submission"));
                }
                BatchState::Accepted | BatchState::ChangesRequested if from.id != lead.id => {
                    return Err(forbidden("only the board lead may accept a batch or request changes"));
                }
                BatchState::Integrating | BatchState::Green | BatchState::Red => {
                    may_integrate(&mut tx, &from, &lead, active_topology).await?;
                    if let Some(id) = &batch.cycle {
                        let cycle = load_cycle(&mut tx, &lead.id, id).await?;
                        if cycle.integrator != from.id {
                            return Err(forbidden("only the cycle's integrator may record its batches' integration results"));
                        }
                    }
                }
                _ => {}
            }
            let note = checked_text(&note, "note", 8_000)?;
            check_refs(&evidence)?;
            batch.updated_at = now_ms().max(batch.updated_at);
            batch.state = state;
            batch.note = note.clone();
            batch.evidence = evidence.clone();
            batch.history.push(BatchChange { state, note, evidence, at: batch.updated_at });
            batch
        }
        BatchAction::Finding { batch, note, evidence } => {
            let mut batch = load(&mut tx, &lead.id, &batch).await?;
            let owner = role_owner(&mut tx, &lead, &batch.owner).await?;
            let note = checked_text(&note, "finding", 8_000)?;
            check_refs(&evidence)?;
            batch.updated_at = now_ms().max(batch.updated_at);
            let finding = BatchFinding { note, evidence, at: batch.updated_at };
            delivery = Some((owner.id.clone(), queue_finding(&mut tx, &from, &owner, &batch, &finding, hops).await?));
            batch.findings.push(finding);
            batch
        }
    };
    save_batch(&mut tx, &batch).await?;
    tx.commit().await?;
    Ok((serde_json::to_value(batch)?, delivery))
}

fn intervals(batch: &Batch, as_of: i64) -> impl Iterator<Item = (BatchState, i64, i64)> + '_ {
    batch.history.iter().enumerate().filter_map(move |(index, change)| {
        if matches!(change.state, BatchState::Green | BatchState::Red) {
            return None;
        }
        let end = batch.history.get(index + 1).map_or(as_of, |next| next.at);
        let start = change.at.min(as_of);
        Some((change.state, start, end.min(as_of).max(start)))
    })
}

pub(crate) fn batch_detail(batch: Batch, as_of: i64) -> BatchDetail {
    let mut duration_ms_by_state = BTreeMap::<_, u64>::new();
    for (state, start, end) in intervals(&batch, as_of) {
        let duration = duration_ms_by_state.entry(state).or_default();
        *duration = duration.saturating_add(end.abs_diff(start));
    }
    let entries = |state| batch.history.iter().filter(|change| change.state == state).count() as u64;
    BatchDetail {
        as_of,
        duration_ms_by_state,
        review_rounds: entries(BatchState::Submitted),
        changes_requested_rounds: entries(BatchState::ChangesRequested),
        green: batch.state == BatchState::Green,
        red: batch.state == BatchState::Red,
        findings_count: batch.findings.len(),
        batch,
    }
}

pub(crate) fn batch_stats(id: &str, revision: u64, realm: &str, batches: &[Batch], as_of: i64) -> TopologyBatchStats {
    let mut stats = TopologyBatchStats {
        topology_id: id.into(),
        topology_revision: revision,
        realm: realm.into(),
        as_of,
        batches: 0,
        finished_batches: 0,
        green_batches: 0,
        red_batches: 0,
        first_pass_green_batches: 0,
        first_pass_green_rate: None,
        review_rounds_per_batch: None,
        changes_requested_rounds_per_batch: None,
        median_duration_ms_by_state: BTreeMap::new(),
        accepted_wait_board_ms: 0,
        accepted_wait_without_integration_board_ms: 0,
        cycles: 0,
        builds_per_cycle: None,
        batches_per_cycle: None,
        accepted_wait_for_cycle_ms: None,
    };
    let mut samples = BTreeMap::<BatchState, Vec<u64>>::new();
    let mut rounds = 0;
    let mut requests = 0;
    // Per-board sweep of half-open intervals. Overlapping waits count once;
    // integration across all revisions on the same board masks idle time.
    let mut points = BTreeMap::<&str, BTreeMap<i64, (i64, i64)>>::new();
    for batch in batches {
        let selected = batch.topology_id.as_deref() == Some(id) && batch.topology_revision == Some(revision);
        for (state, start, end) in intervals(batch, as_of) {
            if start == end {
                continue;
            }
            let board = points.entry(&batch.lead).or_default();
            match state {
                BatchState::Accepted if selected => {
                    board.entry(start).or_default().0 += 1;
                    board.entry(end).or_default().0 -= 1;
                }
                BatchState::Integrating => {
                    board.entry(start).or_default().1 += 1;
                    board.entry(end).or_default().1 -= 1;
                }
                _ => {}
            }
        }
        if !selected {
            continue;
        }
        let detail = batch_detail(batch.clone(), as_of);
        stats.batches += 1;
        rounds += detail.review_rounds;
        requests += detail.changes_requested_rounds;
        if detail.green || detail.red {
            stats.finished_batches += 1;
            stats.green_batches += detail.green as usize;
            stats.red_batches += detail.red as usize;
            stats.first_pass_green_batches += (detail.green && detail.review_rounds == 1 && detail.changes_requested_rounds == 0) as usize;
            for (state, duration) in detail.duration_ms_by_state {
                samples.entry(state).or_default().push(duration);
            }
        }
    }
    for points in points.into_values() {
        let (mut accepted, mut integrating, mut previous) = (0, 0, None::<i64>);
        for (at, (accept_delta, integrate_delta)) in points {
            if let Some(from) = previous.filter(|_| accepted > 0) {
                let elapsed = at.abs_diff(from);
                stats.accepted_wait_board_ms = stats.accepted_wait_board_ms.saturating_add(elapsed);
                if integrating == 0 {
                    stats.accepted_wait_without_integration_board_ms =
                        stats.accepted_wait_without_integration_board_ms.saturating_add(elapsed);
                }
            }
            accepted += accept_delta;
            integrating += integrate_delta;
            previous = Some(at);
        }
    }
    let ratio = |numerator: f64, denominator| (denominator != 0).then(|| numerator / denominator as f64);
    stats.first_pass_green_rate = ratio(stats.first_pass_green_batches as f64, stats.finished_batches);
    stats.review_rounds_per_batch = ratio(rounds as f64, stats.batches);
    stats.changes_requested_rounds_per_batch = ratio(requests as f64, stats.batches);
    stats.median_duration_ms_by_state = samples
        .into_iter()
        .map(|(state, mut values)| {
            values.sort_unstable();
            let n = values.len();
            let median = (values[(n - 1) / 2] as f64 + values[n / 2] as f64) / 2.0;
            (state, median)
        })
        .collect();
    stats
}

pub(crate) fn add_cycle_stats(stats: &mut TopologyBatchStats, batches: &[Batch], cycles: &[BatchCycle], now: i64) {
    let selected: Vec<_> = cycles
        .iter()
        .filter(|cycle| cycle.topology_id == stats.topology_id && cycle.topology_revision == stats.topology_revision)
        .collect();
    stats.cycles = selected.len() as u64;
    let mean = |sum: u64, count: usize| (count > 0).then(|| sum as f64 / count as f64);
    stats.builds_per_cycle = mean(
        selected.iter().map(|cycle| cycle.builds.iter().filter(|build| build.started_at.is_some()).count() as u64).sum(),
        selected.len(),
    );
    stats.batches_per_cycle = mean(selected.iter().map(|cycle| cycle.batches.len() as u64).sum(), selected.len());
    let waits: Vec<_> = batches
        .iter()
        .filter(|batch| {
            batch.topology_id.as_deref() == Some(stats.topology_id.as_str()) && batch.topology_revision == Some(stats.topology_revision)
        })
        .filter_map(|batch| {
            let accepted = batch.history.iter().find(|change| change.state == BatchState::Accepted)?.at;
            let end = match &batch.cycle {
                Some(id) => cycles.iter().find(|cycle| cycle.id == *id && cycle.lead == batch.lead)?.created_at.min(now),
                None if batch.state == BatchState::Accepted => now,
                // Legacy integration without cycle records is not an open queue.
                None => return None,
            };
            Some(end.saturating_sub(accepted).max(0) as u64)
        })
        .collect();
    stats.accepted_wait_for_cycle_ms = mean(waits.iter().copied().fold(0u64, u64::saturating_add), waits.len());
}

fn checked_text(text: &str, field: &str, max: usize) -> anyhow::Result<String> {
    let text = text.trim();
    if text.is_empty() || text.len() > max {
        return Err(bad_request(format!("{field} must contain 1–{max} bytes")));
    }
    Ok(text.to_owned())
}

fn check_refs(refs: &[String]) -> anyhow::Result<()> {
    if refs.len() > 32 || refs.iter().any(|r| r.trim().is_empty() || r.len() > 256) {
        return Err(bad_request("provide at most 32 nonempty references of at most 256 bytes each"));
    }
    Ok(())
}

async fn queue_finding(
    conn: &mut SqliteConnection,
    from: &SessionRow,
    owner: &SessionRow,
    batch: &Batch,
    finding: &BatchFinding,
    hops: u32,
) -> anyhow::Result<WorkerId> {
    let worker_id = owner.worker_id.parse()?;
    let id = format!("batch-finding:{}", Uuid::now_v7());
    let mut text = format!("Finding for batch {} ({}):\n\n{}", batch.id, batch.title, finding.note);
    if !finding.evidence.is_empty() {
        text.push_str(&format!("\n\nEvidence:\n- {}", finding.evidence.join("\n- ")));
    }
    let shown = format!("from \"{}\": {text}", from.title);
    let command = SessionCommand {
        command_id: id.clone(),
        session_id: owner.id.clone(),
        ownership_epoch: 0,
        kind: Some(session_command::Kind::Input(UserInput {
            text,
            labels: owner.head_labels(),
            from_session_id: from.id.clone(),
            from_title: from.title.clone(),
            hops,
            ..Default::default()
        })),
    };
    insert_command(
        conn,
        &NewCommand { id: &id, session_id: &owner.id, worker_id, data: command.encode_to_vec(), text: Some(&shown) },
        false,
    )
    .await?;
    Ok(worker_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_proto::{CreateSession, SessionEvent, SessionStarted};

    const WORKER: &str = "00000000-0000-0000-0000-000000000001";

    async fn session(store: &Store, id: &str, realm: &str, parent: Option<&str>, role: &str, topology: bool) {
        sqlx::query(
            "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, realm, parent_id, \
             parent_call_id, root_id) VALUES (?, ?, ?, '/widget', '', '', 'idle', 0, 0, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(WORKER)
        .bind(id)
        .bind(realm)
        .bind(parent)
        .bind(parent.map(|_| "call"))
        .bind(parent)
        .execute(&store.pool)
        .await
        .unwrap();
        if topology {
            let topology_role_json = (!role.is_empty()).then(|| {
                serde_json::to_string(&Role {
                    name: role.into(),
                    count: 1,
                    prompt: "Check the widget.".into(),
                    capabilities: Default::default(),
                })
                .unwrap()
            });
            let command = SessionCommand {
                command_id: format!("create-{id}"),
                session_id: id.into(),
                kind: Some(session_command::Kind::Create(CreateSession {
                    topology_json: Some(
                        serde_json::json!({
                            "id": "widget", "revision": 2, "name": "Widget", "kind": "development",
                            "playbook": "Review the widget.", "roles": [
                                {"name": "validator", "count": 1, "prompt": "Check the widget.", "capabilities": {"may_build": true}},
                                {"name": "implementer", "count": 1, "prompt": "Write the widget.", "capabilities": {}}
                            ]
                        })
                        .to_string(),
                    ),
                    topology_role_json,
                    ..Default::default()
                })),
                ..Default::default()
            };
            store
                .enqueue_command(&NewCommand {
                    id: &command.command_id,
                    session_id: id,
                    worker_id: WORKER.parse().unwrap(),
                    data: command.encode_to_vec(),
                    text: None,
                })
                .await
                .unwrap();
        }
        if parent.is_some() {
            let event = SessionEvent {
                seq: 1,
                ts_ms: 1,
                kind: Some(session_event::Kind::Started(SessionStarted { topology_role: role.into(), ..Default::default() })),
            };
            sqlx::query("INSERT INTO events (session_id, seq, ts, data) VALUES (?, 1, 1, ?)")
                .bind(id)
                .bind(event.encode_to_vec())
                .execute(&store.pool)
                .await
                .unwrap();
        }
    }

    fn create(owner: &str) -> BatchAction {
        BatchAction::Create {
            title: "Widget label".into(),
            owner: owner.into(),
            branch: Some("widget/label".into()),
            commits: vec!["d34db33f".into()],
        }
    }

    #[tokio::test]
    async fn state_and_finding_survive_reopen_and_the_owner_gets_a_notice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let store = Store::open(&path).await.unwrap();
        let worker = WORKER.parse().unwrap();
        session(&store, "lead", "home", None, "", true).await;
        session(&store, "producer", "home", Some("lead"), "implementer", false).await;
        session(&store, "checker", "home", Some("lead"), "validator", false).await;
        let (value, _) = apply(&store, worker, "lead", create("producer"), 1, Some(("widget", 2))).await.unwrap();
        let created: Batch = serde_json::from_value(value).unwrap();
        assert_eq!(created.state, BatchState::Writing);
        assert_eq!(created.topology_id.as_deref(), Some("widget"));
        assert_eq!(created.topology_revision, Some(2));
        assert!(created.created_at > 0);
        assert_eq!(created.history[0].at, created.created_at);

        let err = apply(
            &store,
            worker,
            "checker",
            BatchAction::Set { batch: created.id.clone(), state: BatchState::Integrating, note: "Unreviewed".into(), evidence: vec![] },
            1,
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("review and accept it first"));

        let (value, delivery) = apply(
            &store,
            worker,
            "producer",
            BatchAction::Set {
                batch: created.id.clone(),
                state: BatchState::Submitted,
                note: "Label updated".into(),
                evidence: vec!["d34db33f".into()],
            },
            1,
            None,
        )
        .await
        .unwrap();
        let submitted: Batch = serde_json::from_value(value).unwrap();
        assert!(delivery.is_none());
        assert_eq!(submitted.history[1].state, BatchState::Submitted);
        assert_eq!(submitted.updated_at, submitted.history[1].at);
        assert!(submitted.updated_at >= created.created_at);

        let (value, delivery) = apply(
            &store,
            worker,
            "checker",
            BatchAction::Finding {
                batch: created.id.clone(),
                note: "A wide label wraps".into(),
                evidence: vec!["log:widget-label".into()],
            },
            2,
            None,
        )
        .await
        .unwrap();
        let checked: Batch = serde_json::from_value(value).unwrap();
        assert_eq!(checked.history, submitted.history);
        assert_eq!(checked.findings[0].at, checked.updated_at);
        assert!(checked.updated_at >= submitted.updated_at);
        assert_eq!(delivery, Some(("producer".into(), worker)));

        let (value, _) = apply(&store, worker, "checker", BatchAction::Get { batch: created.id }, 1, None).await.unwrap();
        let detail: BatchDetail = serde_json::from_value(value).unwrap();
        assert_eq!(detail.batch, checked);
        assert_eq!(detail.review_rounds, 1);
        assert_eq!(detail.findings_count, 1);

        store.pool.close().await;
        let reopened = Store::open(&path).await.unwrap();
        let (value, _) = apply(&reopened, worker, "producer", BatchAction::List, 1, None).await.unwrap();
        assert_eq!(serde_json::from_value::<Vec<Batch>>(value["batches"].clone()).unwrap(), [checked]);
        assert_eq!(value["cycles"], serde_json::json!([]));

        let (to, data, state): (String, Vec<u8>, String) =
            sqlx::query_as("SELECT session_id, data, state FROM commands WHERE id LIKE 'batch-finding:%'")
                .fetch_one(&reopened.pool)
                .await
                .unwrap();
        assert_eq!(to, "producer");
        assert_eq!(state, "pending");
        let Some(session_command::Kind::Input(input)) = c6_proto::decode_stored_command(&data).unwrap().kind else {
            panic!("a finding must be a session-message notice");
        };
        assert!(!input.human_origin);
        assert_eq!(input.from_session_id, "checker");
        assert_eq!(input.hops, 2);
        assert!(input.text.contains("A wide label wraps"));
        assert!(input.text.contains("log:widget-label"));
    }

    fn history(lead: &str, revision: u64, visits: &[(BatchState, i64)]) -> Batch {
        Batch {
            id: format!("{lead}-{}", visits[0].1),
            lead: lead.into(),
            topology_id: Some("widget".into()),
            topology_revision: Some(revision),
            cycle: None,
            title: "Widget".into(),
            owner: "producer".into(),
            branch: None,
            commits: vec![],
            state: visits.last().unwrap().0,
            note: String::new(),
            evidence: vec![],
            created_at: visits[0].1,
            updated_at: visits.last().unwrap().1,
            history: visits.iter().map(|&(state, at)| BatchChange { state, at, note: String::new(), evidence: vec![] }).collect(),
            findings: vec![],
        }
    }

    fn build_plan(name: &str, kind: c6_api::topology::BuildKind, batches: &[&str]) -> CycleBuildPlan {
        CycleBuildPlan {
            name: name.into(),
            kind,
            batches: batches.iter().map(|id| (*id).into()).collect(),
            tests: vec!["widget_label".into(), "widget_width".into()],
            command: "test-runner widget_label widget_width".into(),
            dropped_batches: vec![],
        }
    }

    #[tokio::test]
    async fn cycle_plan_and_results_are_durable_authorized_and_link_all_batches() {
        use c6_api::topology::BuildKind::{Green, Red};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WORKER.parse().unwrap();
        session(&store, "lead", "home", None, "", true).await;
        session(&store, "producer", "home", Some("lead"), "implementer", false).await;
        session(&store, "checker", "home", Some("lead"), "validator", false).await;
        session(&store, "other-checker", "home", Some("lead"), "validator", false).await;
        let mut ids = Vec::new();
        for _ in 0..2 {
            let (batch, _) = apply(&store, worker, "producer", create("producer"), 1, Some(("widget", 2))).await.unwrap();
            let id = batch["id"].as_str().unwrap().to_owned();
            for (caller, state) in [("producer", BatchState::Submitted), ("lead", BatchState::Accepted)] {
                apply(
                    &store,
                    worker,
                    caller,
                    BatchAction::Set { batch: id.clone(), state, note: "Widget handoff".into(), evidence: vec![] },
                    1,
                    Some(("widget", 2)),
                )
                .await
                .unwrap();
            }
            ids.push(id);
        }
        let refs: Vec<_> = ids.iter().map(String::as_str).collect();
        let plans = vec![build_plan("combined-red", Red, &refs), build_plan("combined-green", Green, &refs)];
        for caller in ["lead", "producer"] {
            assert!(
                apply(
                    &store,
                    worker,
                    caller,
                    BatchAction::CycleCreate { batches: ids.clone(), builds: plans.clone() },
                    1,
                    Some(("widget", 2))
                )
                .await
                .is_err()
            );
        }
        let invalid_ids = vec![ids[0].clone(), "missing-batch".into()];
        assert!(
            apply(
                &store,
                worker,
                "checker",
                BatchAction::CycleCreate {
                    batches: invalid_ids.clone(),
                    builds: vec![build_plan("red", Red, &invalid_ids.iter().map(String::as_str).collect::<Vec<_>>())],
                },
                1,
                Some(("widget", 2))
            )
            .await
            .is_err()
        );
        // A failed multi-batch claim must not leave its first batch linked.
        let (value, _) = apply(
            &store,
            worker,
            "checker",
            BatchAction::CycleCreate { batches: ids.clone(), builds: plans.clone() },
            1,
            Some(("widget", 2)),
        )
        .await
        .unwrap();
        let cycle: BatchCycle = serde_json::from_value(value).unwrap();
        assert_eq!(cycle.topology_revision, 2);
        assert_eq!(cycle.integrator, "checker");
        assert_eq!(cycle.batches, ids);
        assert_eq!(cycle.builds.len(), 2);
        assert!(cycle.builds.iter().all(|build| build.started_at.is_none()));
        assert!(
            apply(&store, worker, "checker", BatchAction::CycleCreate { batches: ids.clone(), builds: plans }, 1, Some(("widget", 2)))
                .await
                .is_err()
        );
        for id in &ids {
            let (batch, _) = apply(&store, worker, "lead", BatchAction::Get { batch: id.clone() }, 1, None).await.unwrap();
            assert_eq!(batch["batch"]["cycle"], cycle.id);
        }
        assert!(
            apply(
                &store,
                worker,
                "other-checker",
                BatchAction::BuildStart { cycle: cycle.id.clone(), build: "combined-red".into() },
                1,
                Some(("widget", 2))
            )
            .await
            .is_err()
        );
        assert!(
            apply(
                &store,
                worker,
                "other-checker",
                BatchAction::Set {
                    batch: ids[0].clone(),
                    state: BatchState::Integrating,
                    note: "Wrong integrator".into(),
                    evidence: vec![],
                },
                1,
                Some(("widget", 2))
            )
            .await
            .is_err()
        );
        for name in ["combined-red", "combined-green"] {
            apply(
                &store,
                worker,
                "checker",
                BatchAction::BuildStart { cycle: cycle.id.clone(), build: name.into() },
                1,
                Some(("widget", 2)),
            )
            .await
            .unwrap();
            apply(
                &store,
                worker,
                "checker",
                BatchAction::BuildFinish {
                    cycle: cycle.id.clone(),
                    build: name.into(),
                    exit: if name.ends_with("red") { 1 } else { 0 },
                    evidence: vec![format!("log:{name}:widget_label,widget_width")],
                },
                1,
                Some(("widget", 2)),
            )
            .await
            .unwrap();
        }
        let (board, _) = apply(&store, worker, "lead", BatchAction::List, 1, None).await.unwrap();
        let recorded: Vec<BatchCycle> = serde_json::from_value(board["cycles"].clone()).unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].builds[0].exit, Some(1));
        assert_eq!(recorded[0].builds[1].exit, Some(0));
        assert!(recorded[0].builds.iter().all(|build| build.ended_at >= build.started_at && !build.evidence.is_empty()));
        let batches: Vec<Batch> = serde_json::from_value(board["batches"].clone()).unwrap();
        let mut stats = batch_stats("widget", 2, "home", &batches, cycle.created_at + 100);
        add_cycle_stats(&mut stats, &batches, &recorded, cycle.created_at + 100);
        assert_eq!(stats.cycles, 1);
        assert_eq!(stats.builds_per_cycle, Some(2.0));
        assert_eq!(stats.batches_per_cycle, Some(2.0));
        assert!(stats.accepted_wait_for_cycle_ms.is_some());
    }

    #[test]
    fn build_clock_and_drop_rebuilds_preserve_the_original_plan_and_evidence() {
        use c6_api::topology::BuildKind::Red;
        let mut cycle = BatchCycle {
            id: "cycle-a".into(),
            lead: "lead".into(),
            topology_id: "widget".into(),
            topology_revision: 2,
            integrator: "checker".into(),
            batches: vec!["a".into(), "b".into()],
            builds: vec![],
            created_at: 10,
            updated_at: 10,
        };
        plan_builds(&mut cycle, vec![build_plan("red", Red, &["a", "b"])]).unwrap();
        assert!(record_build(&mut cycle, "missing", None, 15).is_err());
        assert!(record_build(&mut cycle, "red", Some((1, vec!["log:red".into()])), 15).is_err());
        let mut rebuild = build_plan("red-without-b", Red, &["a"]);
        rebuild.dropped_batches = vec!["b".into()];
        assert!(plan_builds(&mut cycle.clone(), vec![rebuild.clone()]).is_err());
        record_build(&mut cycle, "red", None, 20).unwrap();
        assert!(record_build(&mut cycle, "red", None, 21).is_err());
        assert!(record_build(&mut cycle, "red", Some((1, vec![])), 25).is_err());
        record_build(&mut cycle, "red", Some((1, vec!["log:compile-error".into()])), 30).unwrap();
        assert!(record_build(&mut cycle, "red", Some((0, vec!["log:replacement".into()])), 40).is_err());
        plan_builds(&mut cycle, vec![rebuild]).unwrap();
        record_build(&mut cycle, "red-without-b", None, 40).unwrap();
        record_build(&mut cycle, "red-without-b", Some((1, vec!["log:assertions".into()])), 50).unwrap();
        assert_eq!((cycle.builds[0].started_at, cycle.builds[0].ended_at, cycle.builds[0].exit), (Some(20), Some(30), Some(1)));
        assert_eq!(cycle.builds[0].batches, ["a", "b"]);
        assert_eq!(cycle.builds[1].dropped_batches, ["b"]);
        assert_eq!(cycle.updated_at, 50);
        assert_eq!(serde_json::from_value::<BatchCycle>(serde_json::to_value(&cycle).unwrap()).unwrap(), cycle);
    }

    #[test]
    fn cycle_wait_stats_include_open_waits_and_keep_revision_cohorts_separate() {
        use BatchState::*;
        let mut first = history("lead", 2, &[(Writing, 0), (Submitted, 5), (Accepted, 10)]);
        first.cycle = Some("cycle-a".into());
        let second = history("lead", 2, &[(Writing, 1), (Submitted, 10), (Accepted, 20)]);
        let old = history("lead", 1, &[(Writing, 2), (Accepted, 3)]);
        let legacy = history("lead", 2, &[(Writing, 3), (Accepted, 4), (Integrating, 5), (Green, 6)]);
        let cycles = vec![BatchCycle {
            id: "cycle-a".into(),
            lead: "lead".into(),
            topology_id: "widget".into(),
            topology_revision: 2,
            integrator: "checker".into(),
            batches: vec![first.id.clone()],
            builds: vec![],
            created_at: 30,
            updated_at: 30,
        }];
        let batches = vec![first, second, old, legacy];
        let mut stats = batch_stats("widget", 2, "home", &batches, 60);
        add_cycle_stats(&mut stats, &batches, &cycles, 60);
        assert_eq!(stats.accepted_wait_for_cycle_ms, Some(30.0)); // (20 + 40) / 2
        assert_eq!(stats.batches_per_cycle, Some(1.0));
        assert_eq!(stats.builds_per_cycle, Some(0.0)); // a plan is not a build
        let mut old_stats = batch_stats("widget", 1, "home", &batches, 60);
        add_cycle_stats(&mut old_stats, &batches, &cycles, 60);
        assert_eq!(old_stats.cycles, 0);
        assert_eq!(old_stats.batches_per_cycle, None);
        assert_eq!(old_stats.accepted_wait_for_cycle_ms, Some(57.0));
    }

    #[tokio::test]
    async fn create_uses_the_callers_acknowledged_revision_not_the_leads() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WORKER.parse().unwrap();
        session(&store, "lead", "home", None, "", true).await;
        session(&store, "producer", "home", Some("lead"), "implementer", false).await;
        let err = apply(&store, worker, "producer", create("producer"), 1, Some(("widget", 3))).await.unwrap_err();
        assert!(err.to_string().contains("journal has synced"));

        let refresh = SessionEvent {
            kind: Some(session_event::Kind::SpecRefreshed(c6_proto::SpecRefreshed {
                spec: Some(CreateSession {
                    topology_json: Some(
                        serde_json::json!({
                            "id": "widget", "revision": 3, "name": "Widget", "kind": "development",
                            "playbook": "Review before integration.", "roles": []
                        })
                        .to_string(),
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            })),
            ..Default::default()
        };
        sqlx::query("INSERT INTO events (session_id, seq, ts, data) VALUES ('producer', 2, 2, ?)")
            .bind(refresh.encode_to_vec())
            .execute(&store.pool)
            .await
            .unwrap();
        assert!(apply(&store, worker, "producer", create("producer"), 1, Some(("widget", 2))).await.is_err());
        let (updated, _) = apply(&store, worker, "producer", create("producer"), 1, Some(("widget", 3))).await.unwrap();
        let (original, _) = apply(&store, worker, "lead", create("producer"), 1, Some(("widget", 2))).await.unwrap();
        assert_eq!(updated["topology_revision"], 3);
        assert_eq!(original["topology_revision"], 2);
    }

    #[tokio::test]
    async fn review_and_integration_cannot_be_self_certified_by_the_producer() {
        use BatchState::*;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WORKER.parse().unwrap();
        session(&store, "lead", "home", None, "", true).await;
        session(&store, "producer", "home", Some("lead"), "implementer", false).await;
        session(&store, "other", "home", Some("lead"), "implementer", false).await;
        session(&store, "checker", "home", Some("lead"), "validator", false).await;
        let (batch, _) = apply(&store, worker, "lead", create("producer"), 1, Some(("widget", 2))).await.unwrap();
        let set = |state| BatchAction::Set {
            batch: batch["id"].as_str().unwrap().into(),
            state,
            note: "Widget handoff".into(),
            evidence: vec![],
        };
        let table = [
            ("other", Submitted, false),
            ("lead", Submitted, false),
            ("producer", Submitted, true),
            ("producer", Accepted, false),
            ("checker", ChangesRequested, false),
            ("lead", ChangesRequested, true),
            ("other", Writing, false),
            ("producer", Writing, true),
            ("producer", Submitted, true),
            ("lead", Accepted, true),
            ("producer", Integrating, false),
            ("lead", Integrating, false),
            ("checker", Integrating, true),
            ("producer", Green, false),
            ("checker", Red, true),
            ("producer", Writing, false),
        ];
        for (caller, state, allowed) in table {
            assert_eq!(apply(&store, worker, caller, set(state), 1, Some(("widget", 2))).await.is_ok(), allowed, "{caller} -> {state:?}");
        }
    }

    #[test]
    fn metrics_count_review_cycles_and_subtract_board_integration_from_wait() {
        use BatchState::*;
        let green = history("lead", 3, &[(Writing, 0), (Submitted, 5), (Accepted, 10), (Integrating, 20), (Green, 30)]);
        let red = history(
            "lead",
            3,
            &[
                (Writing, 5),
                (Submitted, 10),
                (ChangesRequested, 12),
                (Writing, 14),
                (Submitted, 15),
                (Accepted, 18),
                (Integrating, 35),
                (Red, 39),
            ],
        );
        let ongoing = history("other-lead", 3, &[(Writing, 14), (Submitted, 17), (Accepted, 25)]);
        let prior_revision = history("lead", 2, &[(Writing, 1), (Submitted, 3), (Accepted, 8), (Integrating, 12), (Green, 16)]);
        let external_board = history("third-lead", 2, &[(Writing, 1), (Submitted, 3), (Accepted, 8), (Integrating, 9)]);
        let detail = batch_detail(red.clone(), 40);
        assert_eq!((detail.review_rounds, detail.changes_requested_rounds, detail.red), (2, 1, true));
        assert_eq!(detail.duration_ms_by_state[&Writing], 6);
        assert_eq!(detail.duration_ms_by_state[&Submitted], 5);
        assert!(!detail.duration_ms_by_state.contains_key(&Red));
        assert_eq!(batch_detail(ongoing.clone(), 40).duration_ms_by_state[&Accepted], 15);

        let batches = [green, red, ongoing, prior_revision, external_board];
        let stats = batch_stats("widget", 3, "home", &batches, 40);
        assert_eq!((stats.batches, stats.finished_batches, stats.first_pass_green_batches), (3, 2, 1));
        assert_eq!(stats.first_pass_green_rate, Some(0.5));
        assert_eq!(stats.review_rounds_per_batch, Some(4.0 / 3.0));
        assert_eq!(stats.changes_requested_rounds_per_batch, Some(1.0 / 3.0));
        assert_eq!(stats.median_duration_ms_by_state[&Writing], 5.5);
        assert_eq!(stats.median_duration_ms_by_state[&Accepted], 13.5);
        assert_eq!(stats.accepted_wait_board_ms, 40); // lead: [10,35), other: [25,40)
        assert_eq!(stats.accepted_wait_without_integration_board_ms, 26); // subtract [12,16) and [20,30)

        let empty = batch_stats("widget", 4, "home", &batches, 40);
        assert_eq!((empty.batches, empty.first_pass_green_rate, empty.review_rounds_per_batch), (0, None, None));
        assert_eq!(empty.accepted_wait_board_ms, 0);
    }

    #[tokio::test]
    async fn workers_realms_and_board_ancestry_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WORKER.parse().unwrap();
        session(&store, "lead", "home", None, "", true).await;
        session(&store, "valid", "home", Some("lead"), "implementer", true).await;
        session(&store, "unassigned", "home", Some("lead"), "", false).await;
        session(&store, "sibling-lead", "home", None, "", true).await;
        session(&store, "sibling-role", "home", Some("sibling-lead"), "implementer", false).await;
        session(&store, "foreign", "commons", Some("lead"), "implementer", false).await;
        session(&store, "nested-lead", "home", Some("lead"), "", true).await;
        session(&store, "nested-role", "home", Some("nested-lead"), "implementer", false).await;
        session(&store, "plain", "home", None, "", false).await;
        for id in ["unassigned", "foreign", "plain"] {
            assert!(apply(&store, worker, id, BatchAction::List, 1, None).await.is_err(), "unexpected board access for {id}");
        }
        assert!(apply(&store, WorkerId::new(), "lead", BatchAction::List, 1, None).await.is_err());
        for id in ["unassigned", "foreign", "lead", "sibling-role", "nested-role"] {
            assert!(apply(&store, worker, "lead", create(id), 1, Some(("widget", 2))).await.is_err(), "invalid owner accepted: {id}");
        }
        let (value, _) = apply(&store, worker, "lead", create("valid"), 1, Some(("widget", 2))).await.unwrap();
        let (nested, _) = apply(&store, worker, "nested-lead", create("nested-role"), 1, Some(("widget", 2))).await.unwrap();
        let (nested_board, _) = apply(&store, worker, "nested-role", BatchAction::List, 1, None).await.unwrap();
        assert_eq!(nested_board, serde_json::json!({"batches": [nested], "cycles": []}));
        let (their_board, _) = apply(&store, worker, "sibling-role", BatchAction::List, 1, None).await.unwrap();
        assert_eq!(their_board, serde_json::json!({"batches": [], "cycles": []}));
        assert!(
            apply(
                &store,
                worker,
                "sibling-role",
                BatchAction::Set {
                    batch: value["id"].as_str().unwrap().into(),
                    state: BatchState::Accepted,
                    note: "Wrong board".into(),
                    evidence: vec![],
                },
                1,
                None,
            )
            .await
            .is_err()
        );
    }
}
