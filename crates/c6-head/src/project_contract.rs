//! Accepted project policy and proposals. A user, a delegated project editor,
//! or acceptance of a decision card can write a contract revision.
use c6_api::project_contract::*;
use c6_core::now_ms;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::realms::Caller;
use crate::{HeadState, bad_request, forbidden, not_found};

pub async fn history(st: &HeadState, id: &str, caller: &Caller) -> anyhow::Result<Vec<ProjectContract>> {
    let p = crate::projects::load(st, id).await?.filter(|p| caller.sees(&p.realm)).ok_or_else(|| not_found("no project"))?;
    Ok(p.fields.contract_history)
}

/// Keep the contract readable by workers which reject unknown fields. The
/// head uses the default topology; the selected snapshot travels separately.
pub(crate) fn worker_json(contract: &ProjectContract) -> anyhow::Result<String> {
    let mut worker_contract = contract.clone();
    worker_contract.content.default_topology = None;
    worker_contract.content.principles.clear(); // Legacy workers deny unknown fields.
    for item in &mut worker_contract.content.capabilities {
        item.value.inputs = effective_inputs(&item.value.inputs);
    }
    Ok(serde_json::to_string(&worker_contract)?)
}

fn stamp<T: PartialEq>(items: &mut [ContractItem<T>], old: &[ContractItem<T>], provenance: &Provenance) {
    for item in items {
        item.provenance = old.iter().find(|o| o.value == item.value).map(|o| &o.provenance).unwrap_or(provenance).clone();
    }
}

fn revision(change: &ContractSet, previous: Option<&ProjectContract>, suggestion: Option<&str>) -> anyhow::Result<ProjectContract> {
    if previous.map_or(0, |c| c.version) != change.expected_version {
        return Err(bad_request("project contract changed; reload before saving"));
    }
    crate::lines::validate(&change.contract)?;
    let mut names = std::collections::HashSet::new();
    for cap in &change.contract.capabilities {
        if cap.value.name.trim().is_empty() || !names.insert(&cap.value.name) {
            return Err(bad_request("capabilities need distinct, nonempty names"));
        }
        match &cap.value.location {
            CapabilityLocation::Template { name } if name.trim().is_empty() => {
                return Err(bad_request("a capability needs a template name"));
            }
            CapabilityLocation::Worker { worker, folder } if worker.trim().is_empty() || worker == "*" || folder.trim().is_empty() => {
                return Err(bad_request("a worker capability needs a worker and folder"));
            }
            _ => {}
        }
        if !cap.value.inputs.is_object() || !cap.value.result_schema.is_object() {
            return Err(bad_request("a capability needs a template and object input/result schemas"));
        }
        check_capability_schema(&cap.value.inputs)?;
        check_capability_schema(&cap.value.result_schema)?;
    }
    let provenance = Provenance { by: crate::agent_ops::by("you"), at: now_ms(), suggested_by: suggestion.map(str::to_owned) };
    let empty = ContractContent::default();
    let old = previous.map(|c| &c.content).unwrap_or(&empty);
    let mut content = change.contract.clone();
    if !content.principles.is_empty() && content.principles != old.principles {
        return Err(bad_request("change principle references via a principle proposal"));
    }
    content.principles.clone_from(&old.principles);
    stamp(&mut content.build_policy.validation, &old.build_policy.validation, &provenance);
    stamp(&mut content.build_policy.environment, &old.build_policy.environment, &provenance);
    stamp(&mut content.build_policy.namespaces, &old.build_policy.namespaces, &provenance);
    stamp(&mut content.capabilities, &old.capabilities, &provenance);
    stamp(&mut content.integration, &old.integration, &provenance);
    stamp(&mut content.architecture_rules, &old.architecture_rules, &provenance);
    stamp(&mut content.decisions, &old.decisions, &provenance);
    stamp(&mut content.lines, &old.lines, &provenance);
    Ok(ProjectContract { version: change.expected_version + 1, provenance, content })
}

fn check_capability_schema(schema: &Value) -> anyhow::Result<()> {
    fn walk(schema: &Value, depth: usize) -> anyhow::Result<()> {
        if depth > 64 {
            return Err(bad_request("capability schema nests too deeply"));
        }
        if schema.is_boolean() {
            return Ok(());
        }
        let object = schema.as_object().ok_or_else(|| bad_request("a schema must be an object or boolean"))?;
        for (key, value) in object {
            let valid = match key.as_str() {
                "$ref" | "$schema" | "$id" | "title" | "description" | "pattern" => value.is_string(),
                "type" => {
                    let allowed = |v: &Value| {
                        v.as_str().is_some_and(|t| matches!(t, "object" | "array" | "string" | "number" | "integer" | "boolean" | "null"))
                    };
                    allowed(value) || value.as_array().is_some_and(|v| !v.is_empty() && v.iter().all(allowed))
                }
                "properties" | "$defs" | "definitions" => {
                    if let Some(properties) = value.as_object() {
                        for child in properties.values() {
                            walk(child, depth + 1)?;
                        }
                        true
                    } else {
                        false
                    }
                }
                "items" | "additionalProperties" => {
                    walk(value, depth + 1)?;
                    true
                }
                "anyOf" | "oneOf" | "allOf" => {
                    if let Some(choices) = value.as_array().filter(|v| !v.is_empty()) {
                        for child in choices {
                            walk(child, depth + 1)?;
                        }
                        true
                    } else {
                        false
                    }
                }
                "required" => value.as_array().is_some_and(|v| v.iter().all(Value::is_string)),
                "enum" => value.as_array().is_some_and(|v| !v.is_empty()),
                "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => value.is_number(),
                "minLength" | "maxLength" | "minItems" | "maxItems" => value.as_u64().is_some(),
                "const" | "default" | "examples" => true,
                _ => return Err(bad_request(format!("unsupported capability schema keyword {key:?}"))),
            };
            if !valid {
                return Err(bad_request(format!("invalid capability schema keyword {key:?}")));
            }
        }
        Ok(())
    }
    walk(schema, 0)?;
    crate::schema::check_schema(schema).map_err(bad_request)
}

async fn accept(st: &HeadState, id: &str, change: &ContractSet, suggestion: Option<&str>) -> anyhow::Result<ProjectContract> {
    let project = crate::projects::load(st, id).await?.ok_or_else(|| not_found("no project"))?;
    if let Some(id) = &change.contract.default_topology {
        crate::topologies::get(st, &project.realm, id).await?;
    }
    let mut accepted = None;
    crate::projects::modify(st, id, &crate::agent_ops::by("you"), None, |fields| {
        let next = revision(change, fields.contract_history.last(), suggestion)?;
        fields.contract_history.push(next.clone());
        accepted = Some(next);
        Ok(true)
    })
    .await?;
    // The durable edit succeeds even when a worker is disconnected.
    if let Err(error) = crate::sessions::refresh_specs(st, None).await {
        tracing::warn!("refreshing project contract: {error:#}");
    }
    Ok(accepted.expect("the project modification accepted a revision"))
}

pub async fn set(st: &HeadState, id: &str, change: &ContractSet, caller: &Caller) -> anyhow::Result<ProjectContract> {
    history(st, id, caller).await?;
    if !caller.human_origin(st.auth.required) && !crate::authority::acting("projects") {
        return Err(forbidden("only the user may edit the project contract; agents propose a change"));
    }
    accept(st, id, change, None).await
}

/// Resolve work and quick-session membership, then inherit from ancestors.
/// Realm checks prevent a moved session from inheriting another realm's policy.
pub async fn for_session(st: &HeadState, session: &str) -> anyhow::Result<Option<(String, ProjectContract)>> {
    let Some(origin) = st.store.session(session).await? else { return Ok(None) };
    for_row(st, &origin).await
}

pub async fn for_row(st: &HeadState, origin: &crate::store::SessionRow) -> anyhow::Result<Option<(String, ProjectContract)>> {
    let mut current = Some(origin.clone());
    let mut seen = std::collections::HashSet::new();
    while let Some(row) = current {
        let id = row.id.clone();
        if !seen.insert(id.clone()) {
            break;
        }
        if row.realm != origin.realm {
            break;
        }
        let mut project = crate::projects::of_session(st, &id).await;
        if project.is_none() {
            for work in crate::work::holding(st, &format!("session:{id}")).await? {
                if let Some(pid) = crate::work::project_of(st, &work).await {
                    project = Some(pid);
                    break;
                }
            }
        }
        if let Some(pid) = project
            && let Some(p) = crate::projects::load(st, &pid).await?
            && p.realm == origin.realm
        {
            return Ok(p.fields.contract_history.last().cloned().map(|c| (pid, c)));
        }
        current = match row.parent_id {
            Some(parent) => st.store.session(&parent).await?,
            None => None,
        };
    }
    Ok(None)
}

pub async fn for_work(st: &HeadState, work: &str, realm: &str) -> anyhow::Result<Option<ProjectContract>> {
    let pid = match work.strip_prefix("project:") {
        Some(id) => Some(id.to_owned()),
        None => crate::work::project_of(st, work).await,
    };
    let Some(pid) = pid else { return Ok(None) };
    Ok(crate::projects::load(st, &pid).await?.filter(|p| p.realm == realm).and_then(|p| p.fields.contract_history.last().cloned()))
}

/// Failure evidence only suggests a clearer instruction; accepting the card
/// remains the only path from an observation to project policy.
pub async fn failure(st: &HeadState, session: &crate::store::SessionRow, p: &Value) -> anyhow::Result<Value> {
    if session.incognito {
        return Ok(json!({"proposed":false}));
    }
    let Some((pid, contract)) = for_row(st, session).await? else { return Ok(json!({"proposed":false})) };
    let requested = p["capabilities"].as_array().cloned().unwrap_or_default();
    let names: Vec<&str> = contract
        .content
        .capabilities
        .iter()
        .filter_map(|c| requested.iter().any(|v| v.as_str() == Some(c.value.name.as_str())).then_some(c.value.name.as_str()))
        .collect();
    if names.is_empty() {
        return Ok(json!({"proposed":false}));
    }
    let template = crate::prompts::get(st, "project.contract_failure", &session.realm).await;
    let note = c6_api::prompts::fill(&template, &[("capabilities", &names.join(", "))]);
    if contract.content.decisions.iter().any(|i| i.value == note) {
        return Ok(json!({"proposed":false}));
    }
    let mut content = contract.content;
    content.decisions.push(ContractItem { value: note, ..Default::default() });
    let change = ContractSet { expected_version: contract.version, contract: content };
    let caller = Caller::in_realm(&session.realm);
    let card = propose(st, &pid, &change, &caller, &format!("session:{}", session.id)).await?;
    Ok(json!({"proposed":true,"decision":card.id}))
}

pub async fn propose(st: &HeadState, id: &str, change: &ContractSet, caller: &Caller, source: &str) -> anyhow::Result<c6_api::Decision> {
    propose_with_evidence(st, id, change, caller, source, None).await
}

/// Throughput uses the ordinary contract proposal/acceptance path, but its
/// trial metadata must be durable before the card can be answered or announced.
pub(crate) async fn propose_with_evidence(
    st: &HeadState,
    id: &str,
    change: &ContractSet,
    caller: &Caller,
    source: &str,
    evidence: Option<(Value, String)>,
) -> anyhow::Result<c6_api::Decision> {
    let previous = history(st, id, caller).await?;
    revision(change, previous.last(), Some(source))?;
    let p = crate::projects::load(st, id).await?.ok_or_else(|| not_found("no project"))?;
    let mut d = c6_api::DecisionIn {
        kind: "confirm".into(),
        title: "Update project contract?".into(),
        document: serde_json::to_string_pretty(&change.contract)?,
        context: json!({"project":id,"contract_change":change,"suggested_by":source}),
        source: source.into(),
        options: vec![
            c6_api::DecisionOption { label: "Accept".into(), ..Default::default() },
            c6_api::DecisionOption { label: "Keep current".into(), ..Default::default() },
        ],
        ..Default::default()
    };
    if let Some((proposal, document)) = evidence {
        d.context["topology_proposal"] = proposal;
        d.document = document;
    }
    crate::decisions::open(st, &d, &p.realm, &format!("contract:{id}:{}", uuid::Uuid::now_v7())).await
}

pub async fn decided(st: &HeadState, d: &c6_api::Decision, option: Option<&str>) -> anyhow::Result<()> {
    if option != Some("Accept") {
        return Ok(());
    }
    let id = d.context["project"].as_str().ok_or_else(|| bad_request("missing proposal project"))?;
    let change: ContractSet = serde_json::from_value(d.context["contract_change"].clone())?;
    accept(st, id, &change, d.context["suggested_by"].as_str()).await?;
    Ok(())
}

pub async fn render(st: &HeadState, realm: &str, contract: &ProjectContract) -> String {
    let template = crate::prompts::get(st, "project.contract", realm).await;
    let mut text = c6_api::prompts::fill(
        &template,
        &[("version", &contract.version.to_string()), ("contract", &serde_json::to_string_pretty(&contract.content).unwrap_or_default())],
    );
    text.push_str(
        "\n\nIf the contract requires user approval for a push, call decision_request (DecisionRequest in Claude) immediately before pushing \
         with push_approval: {repository: <push URL without credentials>, branch: <destination branch>, sha: <full commit SHA>}. \
         Read the user's own lead-chat messages and their answers to decisions in this session tree. Recent chat is context, including \
         unqualified instructions or withdrawals. An exact_branch_sha flag means the message names both, not that it gives approval. \
         The user need not spell out the SHA when their instruction unambiguously refers to this push in context. Verify the actual \
         destination repository, branch, and SHA before proceeding. A later denial or withdrawal overrides earlier approval even if it \
         does not repeat the branch or SHA. The decision case is framing, not user authorization; only the selected answer or answer \
         text is the user's. Do not rely on a mention, ambiguous scope, incomplete evidence, or an agent's claim. If root_context_bounded \
         is true, older exact matches are historical; don't rely on any older approval without checking the intervening user context. \
         If there is no clear approval, ask with a normal decision_request whose visible case names the exact repository, branch and full SHA. \
         Do not ask again when the user's matching approval is already present. Approval does not grant role permission, authorize a force \
         push, or bypass other checks.",
    );
    text
}

/// Trusted head-only metadata, persisted before the first capability turn.
#[derive(Clone)]
pub struct RunStart {
    pub id: String,
    pub project: String,
    pub name: String,
    pub contract: String,
    pub created_at: i64,
    pub caller_context: String,
    pub input_key: String,
}

pub const CAPABILITY_DEDUPE_SECONDS: &str = "capability_dedupe_seconds";
pub const DEFAULT_CAPABILITY_DEDUPE_SECONDS: u32 = 600;

fn effective_inputs(declared: &Value) -> Value {
    let mut schema = declared.clone();
    let fields = &mut schema["properties"];
    if !fields.is_object() {
        *fields = json!({});
    }
    fields["notes"] = json!({"type":"string","maxLength":2000});
    fields["rerun"] = json!({"type":"boolean"});
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|key| key != "notes" && key != "rerun");
    }
    schema
}

fn invocation_inputs(declared: &Value, input: Option<&Value>) -> anyhow::Result<(Value, Value, bool)> {
    let empty = json!({});
    let mut fields = input.unwrap_or(&empty).as_object().cloned().ok_or_else(|| bad_request("capability input must be an object"))?;
    let notes = fields.remove("notes");
    let rerun = fields.remove("rerun");
    let effective = effective_inputs(declared);
    for (name, value) in [("notes", &notes), ("rerun", &rerun)] {
        if let Some(value) = value {
            crate::schema::validate(&effective["properties"][name], value).map_err(|e| bad_request(format!("{name}: {}", e.join("; "))))?;
        }
    }
    // Validate the procedure's inputs separately: whole-object rules and
    // alternatives must not reject the optional invocation metadata.
    let mut declared = declared.clone();
    if let Some(required) = declared.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|key| key != "notes" && key != "rerun");
    }
    let input = Value::Object(fields);
    crate::schema::validate(&declared, &input).map_err(|e| {
        let mut accepted: Vec<_> = effective["properties"].as_object().into_iter().flat_map(|m| m.keys().map(String::as_str)).collect();
        accepted.sort_unstable();
        bad_request(format!("{}; accepted fields: {}", e.join("; "), accepted.join(", ")))
    })?;
    Ok((input, notes.unwrap_or(Value::Null), rerun == Some(Value::Bool(true))))
}

pub(crate) fn caller_context(session: &crate::store::SessionRow, project: &str, project_name: &str, worker: &Value) -> Value {
    let field = |name| worker[name].as_str().filter(|s| !s.is_empty());
    let origin = field("origin");
    let repo_label = Some(session.repo.as_str()).filter(|s| !s.is_empty());
    // The worker normalizes origin even when the session has no repo label.
    let repository = origin.or(repo_label);
    json!({
        "session_id":session.id,"session_title":session.title,
        "worker_id":session.worker_id,"worker":if session.worker_name.is_empty() { &session.worker_id } else { &session.worker_name },
        "cwd":field("cwd").unwrap_or(&session.cwd),
        "repository":repository,"repo_label":repo_label,"origin":origin,
        "branch":field("branch"),"sha":field("sha"),
        "project_id":project,"project_name":project_name,
    })
}

pub(crate) fn input_key(input: &Value, notes: &Value, context: &Value) -> String {
    let mut key = json!([input, notes, context["repository"], context["branch"], context["sha"]]);
    key.sort_all_objects();
    hex::encode(Sha256::digest(key.to_string().as_bytes()))
}

async fn reusable_run(
    st: &HeadState,
    session: &crate::store::SessionRow,
    project: &str,
    name: &str,
    key: &str,
    now: i64,
    seconds: u32,
) -> anyhow::Result<Option<(String, i64)>> {
    if seconds == 0 {
        return Ok(None);
    }
    let window = i64::from(seconds) * 1000;
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT id, created_at FROM project_capability_runs WHERE parent_id = ? AND project_id = ? AND capability = ? \
         AND input_key = ? AND created_at BETWEEN ? AND ? ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(&session.id)
    .bind(project)
    .bind(name)
    .bind(key)
    .bind(now.saturating_sub(window))
    .bind(now)
    .fetch_optional(&st.store.pool)
    .await?;
    Ok(row.map(|(id, created)| (id, now - created)))
}

/// Resolve all enclosing runs, including a newly constructed child whose row
/// has not yet been inserted. Never derive authority from user-editable labels.
pub(crate) async fn running_capabilities(st: &HeadState, origin: &crate::store::SessionRow) -> anyhow::Result<Vec<String>> {
    let mut current = Some(origin.clone());
    let mut seen = std::collections::HashSet::new();
    let mut names = Vec::new();
    while let Some(row) = current {
        if row.realm != origin.realm || !seen.insert(row.id.clone()) {
            break;
        }
        let runs: Vec<String> = sqlx::query_scalar("SELECT capability FROM project_capability_runs WHERE child_id = ?")
            .bind(&row.id)
            .fetch_all(&st.store.pool)
            .await?;
        for name in runs {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        current = match row.parent_id {
            Some(parent) => st.store.session(&parent).await?,
            None => None,
        };
    }
    Ok(names)
}

const RUNNER_RECURSION_ERROR: &str = "you are this capability's runner; perform the procedure here";

pub(crate) async fn guard_runner_template(
    st: &HeadState,
    session: &crate::store::SessionRow,
    realm: &str,
    template: &str,
) -> anyhow::Result<()> {
    // Use the persisted delegation and run snapshot, not editable labels or
    // the current contract. Worker/folder runs have a synthetic remote_template.
    if !template.is_empty()
        && session.realm == realm
        && session.remote_template == template
        && let Some(parent_id) = &session.parent_id
    {
        let run: Option<(String, String)> =
            sqlx::query_as("SELECT capability, contract FROM project_capability_runs WHERE parent_id = ? AND child_id = ?")
                .bind(parent_id)
                .bind(&session.id)
                .fetch_optional(&st.store.pool)
                .await?;
        if let Some((name, snapshot)) = run {
            let contract: ProjectContract = serde_json::from_str(&snapshot)?;
            if contract.content.capabilities.iter().any(|item| {
                item.value.name == name && matches!(&item.value.location, CapabilityLocation::Template { name } if name == template)
            }) {
                return Err(bad_request(RUNNER_RECURSION_ERROR));
            }
        }
    }
    Ok(())
}

pub(crate) async fn filter_spec(st: &HeadState, realm: &str, spec: &mut c6_proto::CreateSession, snapshot: &str) -> anyhow::Result<()> {
    let mut contract: ProjectContract = serde_json::from_str(snapshot)?;
    contract.content.capabilities.retain(|c| !spec.running_capabilities.contains(&c.value.name));
    spec.project_contract_json = Some(worker_json(&contract)?);
    spec.project_contract_prompt = Some(render(st, realm, &contract).await);
    Ok(())
}

/// Starts only the declared procedure. Missing targets and transport failures
/// are infrastructure outcomes, never evidence that the product failed.
pub async fn capability(st: &HeadState, session: &crate::store::SessionRow, p: &Value) -> anyhow::Result<Value> {
    capability_at(st, session, p, now_ms).await
}

pub(crate) async fn capability_at(
    st: &HeadState,
    session: &crate::store::SessionRow,
    p: &Value,
    clock: impl FnOnce() -> i64,
) -> anyhow::Result<Value> {
    if session.incognito {
        return Err(crate::forbidden("project capability runs are unavailable in incognito sessions"));
    }
    if let Some(run) = p["run_id"].as_str() {
        return capability_result(st, session, run).await;
    }
    let Some((pid, contract)) = for_session(st, &session.id).await? else {
        return Err(bad_request("this session has no project contract"));
    };
    let running = running_capabilities(st, session).await?;
    if p["action"] == "list" || p["name"].as_str().is_none() {
        let capabilities: Vec<_> = contract
            .content
            .capabilities
            .into_iter()
            .filter(|c| !running.contains(&c.value.name))
            .map(|mut c| {
                c.value.inputs = effective_inputs(&c.value.inputs);
                c
            })
            .collect();
        return Ok(json!({"version":contract.version,"capabilities":capabilities}));
    }
    let name = p["name"].as_str().unwrap_or_default();
    if running.iter().any(|running| running == name) {
        return Err(bad_request(RUNNER_RECURSION_ERROR));
    }
    let cap = contract.content.capabilities.iter().find(|c| c.value.name == name).ok_or_else(|| not_found("no such project capability"))?;
    let (input, notes, rerun) = invocation_inputs(&cap.value.inputs, p.get("input"))?;
    let project_name = crate::projects::load(st, &pid).await?.map(|p| p.fields.title).unwrap_or_default();
    let context = caller_context(session, &pid, &project_name, &p["caller_context"]);
    let key = input_key(&input, &notes, &context);
    let seconds = st
        .store
        .setting_for(CAPABILITY_DEDUPE_SECONDS, &session.realm)
        .await?
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(DEFAULT_CAPABILITY_DEDUPE_SECONDS);
    // Serialize lookup and child insertion for overlapping RPCs in this head.
    let shard = session.id.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(usize::from(b)));
    let _start = st.capability_starts[shard % st.capability_starts.len()].lock().await;
    let now = clock();
    if !rerun && let Some((id, age_ms)) = reusable_run(st, session, &pid, name, &key, now, seconds).await? {
        return reuse_result(st, session, &id, age_ms).await;
    }
    let direct = match &cap.value.location {
        CapabilityLocation::Worker { worker, folder } => Some(c6_api::Template {
            name: "project-capability".into(),
            workers: vec![worker.clone()],
            cwd: folder.clone(),
            connection: session.connection_id.clone(),
            model: session.model.clone(),
            enabled: true,
            agents: true,
            ..Default::default()
        }),
        _ => None,
    };
    let template = match &cap.value.location {
        CapabilityLocation::Template { name } => name.as_str(),
        _ => "project-capability",
    };
    let invocation = runner_invocation(&cap.value, contract.version, &input);
    let run_id = uuid::Uuid::now_v7().to_string();
    let template_prompt = crate::prompts::get(st, "project.capability", &session.realm).await;
    let context_prompt = crate::prompts::get(st, "project.capability_caller_context", &session.realm).await;
    let runner_prompt = crate::prompts::get(st, "project.capability_runner", &session.realm).await;
    let prompt = format!(
        "{}\n\n{}\n\n{}",
        c6_api::prompts::fill(&template_prompt, &[("invocation", &invocation)]),
        c6_api::prompts::fill(&context_prompt, &[("context", &context.to_string()), ("notes", &notes.to_string())]),
        c6_api::prompts::fill(&runner_prompt, &[("capability", name)]),
    );
    let on = match &cap.value.location {
        CapabilityLocation::Worker { worker, .. } => worker.as_str(),
        _ => "",
    };
    let mut depth = 0;
    let mut ancestor = session.parent_id.clone();
    while let Some(id) = ancestor {
        depth += 1;
        if depth > 64 {
            return Err(bad_request("session ancestry exceeds the delegation limit"));
        }
        ancestor = st.store.session(&id).await?.and_then(|s| s.parent_id);
    }
    let request = crate::templates::SubagentStart {
        template,
        on,
        prompt: &prompt,
        description: name,
        call_id: &run_id,
        depth,
        capability: Some(RunStart {
            id: run_id.clone(),
            project: pid,
            name: name.to_owned(),
            contract: serde_json::to_string(&contract)?,
            created_at: now,
            caller_context: context.to_string(),
            input_key: key,
        }),
    };
    let started = match direct {
        Some(ref template) => crate::templates::start_subagent_with(st, session, &request, template, "").await,
        None => crate::templates::start_subagent(st, session, &request).await,
    };
    match started {
        Ok((child, _)) => Ok(json!({"status":CapabilityStatus::Queued,"run_id":run_id,"caller_context":context,
            "details":{"run_id":run_id,"sessions":[child.id],"errors":[]}})),
        Err(error) => Ok(json!({"status":CapabilityStatus::InfrastructureFailed,"caller_context":context,
            "details":{"error":error.to_string()}})),
    }
}

fn runner_invocation(cap: &Capability, version: u64, input: &Value) -> String {
    let payload = json!({"capability":cap.name,"location":cap.location,"contract_version":version,"input":input,
        "result_schema":cap.result_schema,
        "result_statuses":["queued","running","infrastructure-failed","product-failed","skipped","unknown","succeeded"]});
    // Keep the procedure verbatim (including newlines, quotes and code), not as an escaped JSON string.
    format!("{payload}\n\n{}", cap.description)
}

async fn reuse_result(st: &HeadState, session: &crate::store::SessionRow, run: &str, age_ms: i64) -> anyhow::Result<Value> {
    let mut result = capability_result(st, session, run).await?;
    result["reused"] = Value::Bool(true);
    result["age_ms"] = json!(age_ms);
    Ok(result)
}

async fn capability_result(st: &HeadState, parent: &crate::store::SessionRow, run: &str) -> anyhow::Result<Value> {
    type RunRow = (String, String, String, Option<String>, Option<i64>, Option<String>);
    let record: Option<RunRow> = sqlx::query_as(
        "SELECT child_id, capability, contract, result, end_seq, caller_context FROM project_capability_runs WHERE id = ? AND parent_id = ?",
    )
    .bind(run)
    .bind(&parent.id)
    .fetch_optional(&st.store.pool)
    .await?;
    let (child_id, name, snapshot, saved, end_seq, context) = record.ok_or_else(|| not_found("no capability run owned by this session"))?;
    let evidence = |mut value: Value| -> anyhow::Result<Value> {
        value["run_id"] = json!(run);
        if let Some(context) = &context {
            value["caller_context"] = serde_json::from_str(context)?;
        }
        Ok(value)
    };
    let child = st.store.session(&child_id).await?.filter(|s| s.realm == parent.realm).ok_or_else(|| not_found("no capability session"))?;
    if let Some(saved) = saved {
        return evidence(serde_json::from_str(&saved)?);
    }
    let contract: ProjectContract = serde_json::from_str(&snapshot)?;
    let cap =
        contract.content.capabilities.iter().find(|c| c.value.name == name).ok_or_else(|| bad_request("missing capability snapshot"))?;
    let events = st.store.effective_events(&child_id).await?;
    let boundary = events.iter().find_map(|event| match &event.kind {
        Some(c6_proto::session_event::Kind::TurnEnded(ended)) if end_seq.is_none_or(|seq| event.seq == seq as u64) => {
            Some((event.seq, ended.reason))
        }
        _ => None,
    });
    if let Some((seq, _)) = boundary {
        sqlx::query("UPDATE project_capability_runs SET end_seq = ? WHERE id = ? AND end_seq IS NULL")
            .bind(seq as i64)
            .bind(run)
            .execute(&st.store.pool)
            .await?;
    }
    let background: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM running_tasks WHERE session_id = ? AND counted = 1)")
        .bind(&child_id)
        .fetch_one(&st.store.pool)
        .await?;
    let result = if (child.status == "running" && boundary.is_none()) || background {
        CapabilityResult { status: CapabilityStatus::Running, details: json!({"run_id":run,"session":child_id}) }
    } else if boundary.is_none() && child.end_reason.is_empty() {
        CapabilityResult { status: CapabilityStatus::Queued, details: json!({"run_id":run,"session":child_id}) }
    } else if boundary.is_some_and(|(_, reason)| reason != c6_proto::TurnEndReason::Completed as i32)
        || (boundary.is_none() && child.end_reason != "completed")
    {
        CapabilityResult {
            status: CapabilityStatus::InfrastructureFailed,
            details: json!({"run_id":run,"reason":child.end_reason,"error":child.error}),
        }
    } else {
        let text = events
            .iter()
            .filter(|event| boundary.is_none_or(|(seq, _)| event.seq <= seq))
            .rev()
            .find_map(|event| match &event.kind {
                Some(c6_proto::session_event::Kind::Assistant(message)) => Some(
                    message
                        .blocks
                        .iter()
                        .filter_map(|block| match &block.block {
                            Some(c6_proto::content_block::Block::Text(text)) => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(""),
                ),
                _ => None,
            })
            .unwrap_or_default();
        parse_result(&text, &cap.value.result_schema)
    };
    let value = serde_json::to_value(&result)?;
    if !matches!(result.status, CapabilityStatus::Running | CapabilityStatus::Queued) {
        sqlx::query("UPDATE project_capability_runs SET result = ? WHERE id = ? AND result IS NULL")
            .bind(value.to_string())
            .bind(run)
            .execute(&st.store.pool)
            .await?;
        // Concurrent readers must observe the same first terminal result.
        let saved: String =
            sqlx::query_scalar("SELECT result FROM project_capability_runs WHERE id = ?").bind(run).fetch_one(&st.store.pool).await?;
        return evidence(serde_json::from_str(&saved)?);
    }
    evidence(value)
}

/// Capture results at the durable end hook, before later messages can change
/// the child's latest reply. Status reads recover an interrupted hook too.
pub async fn observe(st: &HeadState, child: &str) -> anyhow::Result<()> {
    let runs: Vec<(String, String)> = sqlx::query_as("SELECT id, parent_id FROM project_capability_runs WHERE child_id = ?")
        .bind(child)
        .fetch_all(&st.store.pool)
        .await?;
    for (run, parent) in runs {
        if let Some(parent) = st.store.session(&parent).await? {
            let result = capability_result(st, &parent, &run).await?;
            crate::lines::sync(st, &parent.id, now_ms()).await?;
            publish_observation(st, &parent, &run, &result).await?;
        }
    }
    Ok(())
}

/// Feed the session's generic phase adapter from durable run transitions.
/// Delivery is advisory: a recovered worker explicitly reports an unavailable
/// observer rather than recreating a wait by polling the head.
async fn publish_observation(st: &HeadState, parent: &crate::store::SessionRow, run: &str, result: &Value) -> anyhow::Result<()> {
    let worker = parent.worker_id.parse()?;
    let observation = c6_proto::CapabilityObservation {
        run_id: run.into(),
        description: "Project capability".into(),
        status: result["status"].as_str().unwrap_or("unknown").into(),
        summary: result["details"].to_string(),
    };
    st.registry
        .send_capability_observation(
            worker,
            c6_proto::SessionCommand {
                command_id: format!("capability-observation:{run}:{}", observation.status),
                session_id: parent.id.clone(),
                ownership_epoch: parent.ownership_epoch as u64,
                kind: Some(c6_proto::session_command::Kind::CapabilityObservation(observation)),
            },
        )
        .await;
    Ok(())
}

fn parse_result(text: &str, schema: &Value) -> CapabilityResult {
    let normalized = (|| {
        let mut fields = serde_json::from_str::<serde_json::Map<String, Value>>(text).ok()?;
        let status = serde_json::from_value(fields.remove("status")?).ok()?;
        if matches!(status, CapabilityStatus::Queued | CapabilityStatus::Running) {
            return None;
        }
        if let Some(details) = fields.remove("details") {
            let Value::Object(details) = details else { return None };
            // The canonical nested form wins if the runner supplies both.
            fields.extend(details);
        }
        let details = Value::Object(fields);
        crate::schema::validate(schema, &details).ok()?;
        Some(CapabilityResult { status, details })
    })();
    normalized.unwrap_or_else(|| CapabilityResult {
        status: CapabilityStatus::Unknown,
        details: json!({"error":"the capability ended without a valid terminal structured result","reply":text}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_opening_message_keeps_procedure_verbatim_with_invocation_metadata() {
        let procedure = "Read CI for example-org/product.\nInspect \"widget\" and preserve `{{date}} {{time}} {{target}} {{input}}`.";
        let cap = Capability {
            name: "check CI".into(),
            description: procedure.into(),
            location: CapabilityLocation::Template { name: "infra-tools".into() },
            inputs: json!({"type":"object"}),
            result_schema: json!({"type":"object"}),
            trigger_phrases: vec![],
            command_patterns: vec![],
        };
        let invocation = runner_invocation(&cap, 4, &json!({"branch":"main"}));
        let message = crate::templates::subagent_prompt("Setup.\n\n{{input}}", &invocation, "example");
        assert!(message.contains(procedure));
        let payload: Value = serde_json::from_str(message.lines().nth(2).unwrap()).unwrap();
        assert_eq!(
            payload,
            json!({
                "capability":"check CI","location":{"kind":"template","name":"infra-tools"},"contract_version":4,
                "input":{"branch":"main"},"result_schema":{"type":"object"},
                "result_statuses":["queued","running","infrastructure-failed","product-failed","skipped","unknown","succeeded"]
            })
        );
    }

    #[test]
    fn worker_projection_omits_topology_default_but_preserves_contract() {
        let mut contract = ProjectContract { version: 3, ..Default::default() };
        contract.provenance.by = "you".into();
        contract.content.capabilities.push(ContractItem {
            value: Capability {
                name: "check-widget".into(),
                description: "Check the widget labels".into(),
                location: CapabilityLocation::Template { name: "widget-check".into() },
                inputs: json!({"type": "object"}),
                result_schema: json!({"type": "object"}),
                trigger_phrases: vec!["check the labels".into()],
                command_patterns: Vec::new(),
            },
            provenance: contract.provenance.clone(),
        });
        let mut expected = serde_json::to_value(&contract).unwrap();
        assert!(expected["content"].get("default_topology").is_none());
        expected["content"]["capabilities"][0]["value"]["inputs"]["properties"] = json!({
            "notes": {"type":"string", "maxLength":2000},
            "rerun": {"type":"boolean"},
        });

        contract.content.default_topology = Some("widget-review".into());
        let worker: Value = serde_json::from_str(&worker_json(&contract).unwrap()).unwrap();
        assert_eq!(worker, expected);
        assert_eq!(contract.content.capabilities[0].value.inputs, json!({"type":"object"}));
        assert!(serde_json::to_value(&contract).unwrap()["content"].get("default_topology").is_some());
    }

    #[test]
    fn terminal_results_normalize_nested_flat_and_mixed_details() {
        let schema = json!({
            "type":"object", "required":["sha","pr","ci_green"], "additionalProperties":true,
            "properties":{"sha":{"type":"string"},"pr":{"type":"integer"},"ci_green":{"type":"boolean"}}
        });
        let expected = json!({"sha":"abc","pr":42,"ci_green":false,"reason":"A check failed","check":"unit"});
        for reply in [
            json!({"status":"product-failed","details":expected}),
            json!({"status":"product-failed","sha":"abc","pr":42,"ci_green":false,"reason":"A check failed","check":"unit"}),
            json!({"status":"product-failed","sha":"abc","pr":"stale","reason":"A check failed",
                   "details":{"pr":42,"ci_green":false,"check":"unit"}}),
        ] {
            let result = parse_result(&reply.to_string(), &schema);
            assert_eq!(result.status, CapabilityStatus::ProductFailed);
            assert_eq!(result.details, expected);
        }
    }

    #[test]
    fn structured_results_do_not_infer_success_from_completion() {
        let schema = json!({"type":"object","properties":{"observation":{"type":"string"}},"required":["observation"]});
        let good = json!({"status":"succeeded","details":{"observation":"widget ready"}});
        assert_eq!(parse_result(&good.to_string(), &schema).status, CapabilityStatus::Succeeded);
        for text in [
            "finished",
            "{}",
            r#"{"status":"succeeded","details":{}}"#,
            r#"{"status":"succeeded","observation":"widget ready","details":{"observation":false}}"#,
            r#"{"status":"succeeded","observation":"widget ready","details":null}"#,
            r#"{"status":"succeeded","observation":"widget ready","extra":true}"#,
            r#"{"status":"running","details":{"observation":"pending"}}"#,
            r#"{"status":"queued","details":{"observation":"pending"}}"#,
        ] {
            let result = parse_result(text, &schema);
            assert_eq!(result.status, CapabilityStatus::Unknown);
            assert_eq!(result.details["reply"], text);
        }
    }

    #[test]
    fn capability_schemas_reject_silent_validation_gaps() {
        assert!(check_capability_schema(&json!({"type":"object","properties":{}})).is_ok());
        for schema in [
            json!({"type":"object","properties":{},"required":"widget"}),
            json!({"type":"object","properties":{},"not":{"type":"object"}}),
            json!({"type":"object","properties":{"widget":{"$ref":"#/$defs/missing"}}}),
        ] {
            assert!(check_capability_schema(&schema).is_err());
        }
    }

    #[test]
    fn revisions_stamp_provenance_retain_unchanged_items_and_reject_stale_edits() {
        let mut change = ContractSet::default();
        change.contract.architecture_rules.push(ContractItem { value: "Keep interfaces small".into(), ..Default::default() });
        let first = revision(&change, None, Some("session:widget")).unwrap();
        assert_eq!(first.version, 1);
        assert_eq!(first.content.architecture_rules[0].provenance.suggested_by.as_deref(), Some("session:widget"));
        assert!(revision(&change, Some(&first), None).is_err());
        change.expected_version = 1;
        change.contract.decisions.push(ContractItem { value: "Keep the existing interface".into(), ..Default::default() });
        let second = revision(&change, Some(&first), None).unwrap();
        assert_eq!(second.version, 2);
        assert_eq!(second.content.architecture_rules, first.content.architecture_rules);
        assert_eq!(second.content.decisions[0].provenance.by, "you");
        assert!(second.content.decisions[0].provenance.suggested_by.is_none());
    }
}
