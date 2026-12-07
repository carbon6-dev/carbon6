//! Keep project-specific workflow edits out of reusable topologies.
use std::collections::HashMap;

use c6_api::project_contract::{CapabilityLocation, ContractContent, ContractItem, ContractSet, ProjectContract};
use c6_api::topology::TopologyBatchStats;
use c6_proto::{SessionEvent, session_command, session_event};
use prost::Message as _;

use super::{Caller, Evidence, HeadState, SessionRow, Topology, Value, bad_request, json};

const SCOPE_NOTE: &str = "Project scope only: the reusable topology and its role permissions remain unchanged.";

/// Attribute a sample to the contract the worker had actually applied, not
/// the head's desired spec or the session's present project membership.
pub(super) async fn observed_contract(st: &HeadState, session: &str, source: &str, version: u64, at: i64) -> anyhow::Result<bool> {
    if source.is_empty() {
        return Ok(false);
    }
    let journal = sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM events WHERE session_id=? AND ts<=? ORDER BY seq DESC LIMIT 256")
        .bind(session)
        .bind(at)
        .fetch_all(&st.store.pool)
        .await?;
    let matches = |spec: &c6_proto::CreateSession| {
        spec.project_contract_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<ProjectContract>(raw).ok())
            .is_some_and(|contract| contract.version == version && contract.provenance.suggested_by.as_deref() == Some(source))
    };
    for data in journal {
        let Ok(event) = SessionEvent::decode(data.as_slice()) else { return Ok(false) };
        match event.kind {
            // A refresh with no contract clears it. Never look past a newer
            // spec (even one we cannot decode) to find a matching old one.
            Some(session_event::Kind::SpecRefreshed(refresh)) => return Ok(refresh.spec.as_ref().is_some_and(matches)),
            Some(session_event::Kind::Started(started)) => {
                if started.command_id.is_empty() {
                    return Ok(false);
                }
                let data = sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM commands WHERE id=? AND session_id=?")
                    .bind(&started.command_id)
                    .bind(session)
                    .fetch_optional(&st.store.pool)
                    .await?;
                return Ok(matches!(
                    data.and_then(|data| c6_proto::decode_stored_command(&data).ok()).and_then(|command| command.kind),
                    Some(session_command::Kind::Create(spec)) if matches(&spec)
                ));
            }
            Some(_) => {}
            None => return Ok(false),
        }
    }
    // The start/refresh may be outside the bounded journal window.
    Ok(false)
}

/// Keep identifier punctuation so `check`, `check-all`, `team/check`, and
/// paths sharing only a prefix cannot accidentally match one another.
fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.' | '/' | '~' | ':' | '@' | '+' | '\\'))
        .map(|s| s.trim_end_matches(['.', ':']))
        .filter(|s| !s.is_empty())
}

fn distinct(name: &str) -> bool {
    name.chars().filter(|c| c.is_alphanumeric()).count() >= 3
        && !matches!(
            name.to_ascii_lowercase().as_str(),
            "build"
                | "test"
                | "tests"
                | "check"
                | "checks"
                | "validate"
                | "validation"
                | "lint"
                | "format"
                | "run"
                | "make"
                | "cargo"
                | "git"
                | "ci"
                | "release"
                | "review"
                | "integrate"
                | "main"
                | "master"
                | "trunk"
                | "default"
                | "head"
                | "dev"
                | "develop"
                | "development"
                | "staging"
                | "production"
                | "deploy"
                | "all"
                | "feature"
                | "fix"
                | "verify"
                | "unit"
                | "smoke"
                | "scripts"
                | "src"
                | "target"
                | "tmp"
        )
}

#[derive(Default)]
struct Markers {
    literals: Vec<Vec<String>>,
    paths: Vec<String>,
}

impl Markers {
    fn contract_paths(&mut self, value: &Value) {
        match value {
            Value::String(text) => {
                for token in tokens(text) {
                    self.path(token);
                    if token.contains(".com/") || token.contains(".org/") || token.contains("://") || token.starts_with("git@") {
                        self.repo(token);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.contract_paths(item);
                }
            }
            Value::Object(items) => {
                for item in items.values() {
                    self.contract_paths(item);
                }
            }
            _ => (),
        }
    }

    fn literal(&mut self, value: &str) {
        let parts: Vec<_> = tokens(value).collect();
        if parts.len() > 1 || parts.first().is_some_and(|s| distinct(s)) {
            self.literals.push(parts.into_iter().map(str::to_owned).collect());
        }
    }

    fn path(&mut self, value: &str) {
        let path = value.trim().trim_end_matches('/');
        let normalized = path.strip_prefix("./").unwrap_or(path);
        if normalized.contains('/')
            && !normalized.contains("://")
            && !matches!(normalized, "/tmp" | "/var" | "/home" | "/Users" | "/work" | "/workspace" | "/repo" | "/src" | "/target")
            && normalized.split('/').any(distinct)
        {
            self.paths.push(normalized.to_owned());
        }
    }

    fn command(&mut self, command: &str) {
        self.literal(command);
        for token in tokens(command) {
            self.path(token);
        }
    }

    fn branch(&mut self, branch: &str) {
        let branch = branch.trim();
        if branch.is_empty() || branch.split_whitespace().count() != 1 {
            return;
        }
        let branch = branch.strip_prefix("refs/heads/").or_else(|| branch.strip_prefix("origin/")).unwrap_or(branch);
        self.literal(branch);
        if !branch.is_empty() {
            self.literal(&format!("refs/heads/{branch}"));
            self.literal(&format!("origin/{branch}"));
            // Conventional branch names are ambiguous alone ("the main
            // queue"), but not when used as an explicit Git destination.
            if !distinct(branch) {
                for prefix in ["push to", "merge into", "rebase onto", "checkout"] {
                    self.literal(&format!("{prefix} {branch}"));
                }
            }
        }
    }

    fn repo(&mut self, repo: &str) {
        let repo = repo.trim().trim_end_matches('/');
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        // Session repo labels use host/owner/repo. Don't match an unqualified
        // basename; normal aliases still include at least the owner.
        if let Some((host, slug)) = repo.split_once('/')
            && host.contains('.')
            && slug.contains('/')
        {
            for spelling in [repo.to_owned(), slug.to_owned(), format!("https://{repo}"), format!("git@{host}:{slug}")] {
                self.literal(&spelling);
                self.literal(&format!("{spelling}.git"));
            }
            self.literal(&format!("repo:{repo}"));
        } else if repo.contains('/') {
            self.literal(repo);
            self.literal(&format!("{repo}.git"));
        }
    }

    fn matches(&self, text: &str) -> bool {
        let words: Vec<_> = tokens(text).collect();
        self.literals
            .iter()
            .any(|literal| words.windows(literal.len()).any(|span| span.iter().copied().eq(literal.iter().map(String::as_str))))
            || words.iter().any(|word| {
                let word = word.strip_prefix("folder:").unwrap_or(word);
                let word = word.strip_prefix("./").unwrap_or(word);
                self.paths.iter().any(|path| word == path || word.strip_prefix(path.as_str()).is_some_and(|rest| rest.starts_with('/')))
            })
    }
}

/// Unchanged guidance does not make a new edit project-specific. Treat a
/// removal of project-specific guidance as a project-specific edit as well.
fn changed_mentions(markers: &Markers, before: &str, after: &str) -> bool {
    if before == after {
        return false;
    }
    let mut counts = HashMap::new();
    for line in before.lines() {
        *counts.entry(line).or_insert(0i32) += 1;
    }
    for line in after.lines() {
        *counts.entry(line).or_insert(0) -= 1;
    }
    counts.into_iter().any(|(line, count)| count != 0 && markers.matches(line))
}

pub(super) fn is_project_edit<'a>(
    before: &Topology,
    after: &Topology,
    contract: Option<&ContractContent>,
    repo: &str,
    cwd: &str,
    folder: &str,
    branches: impl IntoIterator<Item = &'a str>,
) -> bool {
    let mut markers = Markers::default();
    markers.repo(repo);
    markers.path(cwd);
    markers.path(folder);
    for branch in branches {
        markers.branch(branch);
    }
    if let Some(contract) = contract {
        if let Ok(value) = serde_json::to_value(contract) {
            markers.contract_paths(&value);
        }
        for item in &contract.build_policy.validation {
            markers.literal(&item.value.name);
            markers.command(&item.value.command);
        }
        for item in &contract.build_policy.namespaces {
            markers.path(&item.value.target);
            markers.path(&item.value.cache);
        }
        for item in &contract.capabilities {
            markers.literal(&item.value.name);
            for command in &item.value.command_patterns {
                markers.command(command);
            }
            if let CapabilityLocation::Worker { folder, .. } = &item.value.location {
                markers.path(folder);
            }
        }
        for item in &contract.integration {
            markers.branch(&item.value.branch);
        }
    }

    changed_mentions(&markers, &before.playbook, &after.playbook)
        || after.roles.iter().any(|role| match before.role(&role.name) {
            Some(old) => changed_mentions(&markers, &old.prompt, &role.prompt),
            None => markers.matches(&role.name) || markers.matches(&role.prompt),
        })
        || before
            .roles
            .iter()
            .any(|role| after.role(&role.name).is_none() && (markers.matches(&role.name) || markers.matches(&role.prompt)))
}

fn workflow_instruction(before: &Topology, after: &Topology) -> anyhow::Result<String> {
    let mut note = format!("{SCOPE_NOTE}\n\nProject workflow instruction:");
    if before.playbook != after.playbook {
        note.push_str(&format!("\n\nLead playbook: {}", after.playbook));
    }
    for role in &after.roles {
        let previous = before.role(&role.name);
        if previous.is_none_or(|old| old.prompt != role.prompt) {
            note.push_str(&format!("\n\n{} guidance: {}", role.name, role.prompt));
        }
        if previous.is_none_or(|old| old.count != role.count) {
            note.push_str(&format!("\n\nPlan for {} {} instance(s) on this project.", role.count, role.name));
        }
    }
    for role in &before.roles {
        if after.role(&role.name).is_none() {
            note.push_str(&format!("\n\nDo not schedule the {} role on this project.", role.name));
        }
    }
    if note.ends_with("Project workflow instruction:") {
        return Err(bad_request("a project-scoped permissions change needs an explicit contract edit"));
    }
    Ok(note)
}

fn content_value(content: &ContractContent) -> anyhow::Result<Value> {
    let mut value = serde_json::to_value(content)?;
    // The contract writer owns provenance. Ignore it only on ContractItems,
    // not in nested project-authored schemas or other values.
    for path in [
        "/lines",
        "/build_policy/validation",
        "/build_policy/environment",
        "/build_policy/namespaces",
        "/capabilities",
        "/integration",
        "/architecture_rules",
        "/decisions",
    ] {
        if let Some(items) = value.pointer_mut(path).and_then(Value::as_array_mut) {
            for item in items {
                *item = item["value"].take();
            }
        }
    }
    Ok(value)
}

fn contract_diff(before: &ContractContent, after: &ContractContent) -> anyhow::Result<Option<String>> {
    // Diff only affected top-level fields. JSON escaping keeps user text
    // (including embedded Markdown fences) on its own diff line.
    let mut before = content_value(before)?;
    let mut after = content_value(after)?;
    if before == after {
        return Ok(None);
    }
    let old = before.as_object_mut().expect("contract is an object");
    let new = after.as_object_mut().expect("contract is an object");
    let unchanged: Vec<_> = old.iter().filter(|(k, v)| new.get(*k) == Some(*v)).map(|(k, _)| k.clone()).collect();
    for key in unchanged {
        old.remove(&key);
        new.remove(&key);
    }
    let old = serde_json::to_string_pretty(old)?;
    let new = serde_json::to_string_pretty(new)?;
    let lines = old.lines().map(|line| format!("-{line}")).chain(new.lines().map(|line| format!("+{line}"))).collect::<Vec<_>>();
    Ok(Some(format!("--- Current project contract\n+++ Proposed project contract\n{}", lines.join("\n"))))
}

async fn baseline(st: &HeadState, realm: &str, project: &str, evidence: &Evidence, now: i64) -> anyhow::Result<TopologyBatchStats> {
    let mut membership = HashMap::new();
    for lead in evidence.details.iter().map(|d| &d.batch.lead).chain(evidence.cycles.iter().map(|c| &c.lead)) {
        if let std::collections::hash_map::Entry::Vacant(entry) = membership.entry(lead.as_str()) {
            let resolved = crate::project_contract::for_session(st, lead).await?;
            entry.insert(resolved.is_some_and(|(id, _)| id == project));
        }
    }
    let included = |id: &str| membership.get(id).copied().unwrap_or(false);
    let batches = evidence.details.iter().filter(|d| included(&d.batch.lead)).map(|d| d.batch.clone()).collect::<Vec<_>>();
    let cycles = evidence.cycles.iter().filter(|c| included(&c.lead)).cloned().collect::<Vec<_>>();
    let mut stats = crate::batches::batch_stats(&evidence.topology.id, evidence.topology.revision, realm, &batches, now);
    crate::batches::add_cycle_stats(&mut stats, &batches, &cycles, now);
    Ok(stats)
}

/// `None` leaves the generic topology path to the caller. A project edit,
/// including a suppressed one, is never sent through that path.
pub(super) async fn propose(
    st: &HeadState,
    lead: &SessionRow,
    evidence: &Evidence,
    answer: &Value,
    now: i64,
) -> anyhow::Result<Option<c6_api::Decision>> {
    let explicit = answer["scope"].as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case("project"));
    let supplied = answer.get("contract").filter(|value| !value.is_null());
    let after: Option<Topology> = if explicit && supplied.is_some() {
        None
    } else {
        answer.get("topology").filter(|value| !value.is_null()).map(|value| serde_json::from_value(value.clone())).transpose()?
    };
    if !explicit && after.is_none() {
        return Ok(None);
    }
    let project = crate::project_contract::for_session(st, &lead.id).await?;
    if !explicit
        && !after.as_ref().is_some_and(|after| {
            is_project_edit(
                &evidence.topology,
                after,
                project.as_ref().map(|(_, contract)| &contract.content),
                &lead.repo,
                &lead.cwd,
                &lead.folder,
                evidence.details.iter().filter_map(|detail| detail.batch.branch.as_deref()),
            )
        })
    {
        return Ok(None);
    }
    let (project, before) = project.ok_or_else(|| bad_request("a project-scoped throughput proposal needs the lead's project contract"))?;
    let effect = answer["effect"]
        .as_str()
        .filter(|effect| !effect.trim().is_empty())
        .ok_or_else(|| bad_request("a proposal needs its expected effect"))?;
    let content = if let Some(supplied) = supplied {
        serde_json::from_value(supplied.clone())?
    } else {
        let after = after.ok_or_else(|| bad_request("a project-scoped proposal needs a contract or a topology edit to reclassify"))?;
        super::validate_edit(&evidence.topology, &after)?;
        let mut content = before.content.clone();
        let note = workflow_instruction(&evidence.topology, &after)?;
        if !content.decisions.iter().any(|item| item.value == note) {
            content.decisions.push(ContractItem { value: note, ..Default::default() });
        }
        content
    };
    let change = ContractSet { expected_version: before.version, contract: content };
    let edit_diff = contract_diff(&before.content, &change.contract)?
        .ok_or_else(|| bad_request("the proposal does not change the project contract"))?;
    let evidence_key = super::evidence_key(evidence);
    let cards = super::proposals(st, &lead.realm, &evidence.topology.id).await?;
    if let Some(card) = cards.iter().find(|d| {
        matches!(d.state.as_str(), "open" | "snoozed")
            && d.context["topology_proposal"]["project"].as_str() == Some(project.as_str())
            && d.context["topology_proposal"]["edit_diff"].as_str() == Some(edit_diff.as_str())
    }) {
        return Ok(Some(card.clone()));
    }
    if let Some(card) =
        cards.into_iter().find(|card| super::repeated(std::slice::from_ref(card), &edit_diff, &evidence_key, Some(&project), now))
    {
        return Ok(Some(card));
    }
    let baseline = baseline(st, &lead.realm, &project, evidence, now).await?;
    open(st, &lead.realm, &project, evidence, &before, &change, &baseline, &edit_diff, effect, None).await.map(Some)
}

/// Propose restoration only while the accepted project revision is still
/// current. `evidence.current` is the project regression sample from the caller.
pub(super) async fn revert(st: &HeadState, d: &c6_api::Decision, evidence: &Evidence, _now: i64) -> anyhow::Result<()> {
    let proposal = &d.context["topology_proposal"];
    let project = proposal["project"].as_str().ok_or_else(|| bad_request("missing throughput proposal project"))?;
    let applied = proposal["applied_contract_version"].as_u64().ok_or_else(|| bad_request("missing applied contract version"))?;
    let history = crate::project_contract::history(st, project, &Caller::in_realm(&d.realm)).await?;
    let Some(current) = history.last().filter(|c| c.version == applied) else { return Ok(()) };
    let original: ProjectContract = serde_json::from_value(proposal["contract_before"].clone())?;
    let Some(edit_diff) = contract_diff(&current.content, &original.content)? else { return Ok(()) };
    let cards = super::proposals(st, &d.realm, &evidence.topology.id).await?;
    if cards.iter().any(|card| card.context["topology_proposal"]["reverting"].as_i64() == Some(d.id)) {
        return Ok(());
    }
    let change = ContractSet { expected_version: current.version, contract: original.content };
    open(
        st,
        &d.realm,
        project,
        evidence,
        current,
        &change,
        &evidence.current,
        &edit_diff,
        "Restore the prior project contract after the project throughput regression.",
        Some(d.id),
    )
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn open(
    st: &HeadState,
    realm: &str,
    project: &str,
    evidence: &Evidence,
    before: &ProjectContract,
    change: &ContractSet,
    baseline: &TopologyBatchStats,
    edit_diff: &str,
    effect: &str,
    reverting: Option<i64>,
) -> anyhow::Result<c6_api::Decision> {
    let revert_note = reverting.map(|id| format!("\n\nReverts project throughput decision #{id}.")).unwrap_or_default();
    let document = format!(
        "{SCOPE_NOTE}{revert_note}\n\nExpected effect: {effect}\n\n{}\n\n```diff\n{edit_diff}\n```\n\nProject throughput baseline:\n```json\n{}\n```",
        evidence.checks.join("\n"),
        serde_json::to_string_pretty(baseline)?,
    );
    let proposal = json!({
        "before": evidence.topology, "after": evidence.topology, "scope": "project", "project": project,
        "contract_before": before, "contract_after": change, "baseline": baseline, "checks": evidence.checks,
        "edit_diff": edit_diff, "evidence_key": super::evidence_key(evidence), "contrast": evidence.contrast, "reverting": reverting,
    });
    let source = format!("topology-throughput:{}", uuid::Uuid::now_v7());
    crate::project_contract::propose_with_evidence(st, project, change, &Caller::in_realm(realm), &source, Some((proposal, document))).await
}

#[cfg(test)]
mod tests {
    use c6_api::project_contract::{IntegrationRules, ValidationCommand};
    use c6_api::projects::ProjectNew;
    use c6_api::topology::{Batch, BatchChange, BatchState, Role};

    use super::*;
    use crate::realms::HOME;

    fn topology() -> Topology {
        Topology {
            id: "shared-review".into(),
            revision: 1,
            name: "Shared review".into(),
            kind: "development".into(),
            autonomous: true,
            playbook: "Review each batch.".into(),
            roles: vec![Role { name: "lead".into(), count: 1, prompt: "Review.".into(), capabilities: Default::default() }],
        }
    }

    fn contract() -> ContractContent {
        let mut content = ContractContent::default();
        content.build_policy.validation.push(ContractItem {
            value: ValidationCommand { name: "widget-check".into(), command: "make test".into(), ..Default::default() },
            ..Default::default()
        });
        content
            .integration
            .push(ContractItem { value: IntegrationRules { branch: "main".into(), ..Default::default() }, ..Default::default() });
        content
    }

    async fn journal(st: &HeadState, session: &str, seq: u64, ts_ms: i64, kind: session_event::Kind) {
        let event = SessionEvent { seq, ts_ms, kind: Some(kind) };
        sqlx::query("INSERT INTO events (session_id,seq,ts,data) VALUES (?,?,?,?)")
            .bind(session)
            .bind(seq as i64)
            .bind(ts_ms)
            .bind(event.encode_to_vec())
            .execute(&st.store.pool)
            .await
            .unwrap();
    }

    fn trial_spec(contract: Option<&ProjectContract>) -> c6_proto::CreateSession {
        c6_proto::CreateSession {
            project_contract_json: contract.map(|contract| crate::project_contract::worker_json(contract).unwrap()),
            ..Default::default()
        }
    }

    async fn journal_refresh(st: &HeadState, session: &str, seq: u64, at: i64, contract: Option<&ProjectContract>) {
        let refresh = c6_proto::SpecRefreshed { spec: Some(trial_spec(contract)), ..Default::default() };
        journal(st, session, seq, at, session_event::Kind::SpecRefreshed(refresh)).await;
    }

    #[tokio::test]
    async fn observed_contract_tracks_create_and_refresh_even_after_the_lead_moves_projects() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let human = Caller { browser: true, authenticated_browser: true, ..Caller::in_realm(HOME) };
        let session = "session";
        let mut contract = ProjectContract { version: 2, ..Default::default() };
        contract.provenance.suggested_by = Some("source-before".into());
        let mut moved_contract = contract.clone();
        moved_contract.provenance.suggested_by = Some("source-other-project".into());
        for (title, content) in [("Before move", &contract.content), ("After move", &moved_contract.content)] {
            let project = crate::projects::create(
                st,
                &human,
                &ProjectNew { title: title.into(), purpose: "Track project work".into(), plan: false, ..Default::default() },
                "you",
            )
            .await
            .unwrap();
            crate::project_contract::set(st, &project.id, &ContractSet { expected_version: 0, contract: content.clone() }, &human)
                .await
                .unwrap();
            crate::projects::add_session(st, &project.id, session, "you").await.unwrap();
            assert_eq!(crate::projects::of_session(st, session).await.as_deref(), Some(project.id.as_str()));
        }
        let create = c6_proto::SessionCommand {
            command_id: "start-trial".into(),
            session_id: session.into(),
            kind: Some(session_command::Kind::Create(trial_spec(Some(&contract)))),
            ..Default::default()
        };
        sqlx::query("INSERT INTO commands (id,session_id,worker_id,data,created_at,state) VALUES (?,?, '',?,9,'done')")
            .bind(&create.command_id)
            .bind(session)
            .bind(create.encode_to_vec())
            .execute(&st.store.pool)
            .await
            .unwrap();
        let started = c6_proto::SessionStarted { command_id: create.command_id, ..Default::default() };
        journal(st, session, 1, 10, session_event::Kind::Started(started)).await;
        journal_refresh(st, session, 2, 20, Some(&moved_contract)).await;
        journal_refresh(st, session, 3, 30, None).await;

        assert!(!observed_contract(st, session, "source-before", 2, 9).await.unwrap());
        assert!(observed_contract(st, session, "source-before", 2, 10).await.unwrap());
        assert!(!observed_contract(st, session, "source-before", 3, 19).await.unwrap());
        assert!(!observed_contract(st, session, "source-other-project", 2, 19).await.unwrap());
        assert!(!observed_contract(st, session, "source-before", 2, 20).await.unwrap());
        assert!(observed_contract(st, session, "source-other-project", 2, 20).await.unwrap());
        assert!(!observed_contract(st, session, "source-other-project", 2, 30).await.unwrap());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn observed_contract_fails_closed_when_the_refresh_is_outside_the_window() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let session = "session";
        let mut contract = ProjectContract { version: 1, ..Default::default() };
        contract.provenance.suggested_by = Some("source".into());
        journal_refresh(st, session, 1, 1, Some(&contract)).await;
        for seq in 2..=257 {
            journal(st, session, seq, seq as i64, session_event::Kind::TurnEnded(Default::default())).await;
        }
        assert!(observed_contract(st, session, "source", 1, 256).await.unwrap());
        assert!(!observed_contract(st, session, "source", 1, 257).await.unwrap());
        head.shutdown().await.unwrap();
    }

    #[test]
    fn scope_matches_exact_project_markers_on_edited_lines_only() {
        let contract = contract();
        let mut before = topology();
        before.playbook.push_str("\nRun widget-check if needed.");
        for (text, expected) in [
            ("Run `widget-check` before merging.", true),
            ("Run `make test` before merging.", true),
            ("Inspect `origin/main`.", true),
            ("Do not merge into `main` before validation.", true),
            ("Inspect `review/widget-42`.", true),
            ("Look at `/tmp/widget-checkout/src/widget.rs`.", true),
            ("Use folder:~/src/widget.", true),
            ("Use https://github.com/team/widget.git.", true),
            ("Try widget-check-extra, make tests, and review/widget-420.", false),
            ("Check the main review queue before starting work.", false),
            ("Look at `/tmp/widget-checkout-copy` or `github.com/team/widget-old`.", false),
        ] {
            let mut after = before.clone();
            after.playbook.push('\n');
            after.playbook.push_str(text);
            assert_eq!(
                is_project_edit(
                    &before,
                    &after,
                    Some(&contract),
                    "github.com/team/widget",
                    "/tmp/widget-checkout",
                    "~/src/widget",
                    ["review/widget-42"]
                ),
                expected,
                "{text}"
            );
        }
        let mut after = before.clone();
        after.roles[0].prompt.push_str(" Run widget-check before handing off.");
        assert!(is_project_edit(&before, &after, Some(&contract), "", "", "", []));
    }

    #[test]
    fn contract_diff_ignores_provenance() {
        let before = contract();
        let mut after = before.clone();
        after.integration[0].provenance.at = 42;
        assert_eq!(contract_diff(&before, &after).unwrap(), None);
        after.integration[0].value.branch = "review/widget".into();
        let diff = contract_diff(&before, &after).unwrap().unwrap();
        assert!(diff.contains("review/widget"));
        assert!(!diff.contains("provenance"));
        assert!(!diff.contains("build_policy"));
    }

    fn finished(id: &str, lead: &str, topology: &Topology, created_at: i64, state: BatchState) -> Batch {
        let history = [BatchState::Writing, BatchState::Submitted, BatchState::Accepted, BatchState::Integrating, state]
            .into_iter()
            .enumerate()
            .map(|(i, state)| BatchChange { state, at: created_at + i as i64, note: String::new(), evidence: vec![] })
            .collect();
        Batch {
            id: id.into(),
            lead: lead.into(),
            topology_id: Some(topology.id.clone()),
            topology_revision: Some(topology.revision),
            cycle: None,
            title: id.into(),
            owner: lead.into(),
            branch: None,
            commits: vec![],
            state,
            note: String::new(),
            evidence: vec![],
            created_at,
            updated_at: created_at + 4,
            history,
            findings: vec![],
        }
    }

    #[tokio::test]
    async fn project_proposal_is_human_only_and_measured_without_a_topology_edit() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let human = Caller { browser: true, authenticated_browser: true, ..Caller::in_realm(HOME) };
        let lead = st.store.session("session").await.unwrap().unwrap();
        let topology = crate::topologies::save(st, HOME, None, &topology(), &human).await.unwrap();
        let before_batch = finished("project-before", &lead.id, &topology, 10, BatchState::Green);
        let other_batch = finished("other-before", "no-project-session", &topology, 20, BatchState::Red);
        let batches = [before_batch.clone(), other_batch];
        let evidence = Evidence {
            topology: topology.clone(),
            current: crate::batches::batch_stats(&topology.id, topology.revision, HOME, &batches, 30),
            previous: None,
            details: batches.into_iter().map(|b| crate::batches::batch_detail(b, 30)).collect(),
            cycles: vec![],
            roles: Default::default(),
            checks: vec!["Review queue".into()],
            lessons: vec![],
            idle_liveness: None,
            project: None,
            contrast: None,
        };
        let effect = "Reduce review delays.";
        let explicit = json!({"scope":"project","contract":contract(),"effect":effect});
        assert!(propose(st, &lead, &evidence, &explicit, 30).await.is_err(), "no unbound project fallback");
        let project = crate::projects::create(
            st,
            &human,
            &ProjectNew { title: "Widget".into(), purpose: "Review widget batches".into(), plan: false, ..Default::default() },
            "you",
        )
        .await
        .unwrap();
        crate::projects::add_session(st, &project.id, &lead.id, "you").await.unwrap();
        let original = crate::project_contract::set(st, &project.id, &ContractSet { expected_version: 0, contract: contract() }, &human)
            .await
            .unwrap();

        let mut suggested = topology.clone();
        suggested.playbook.push_str(" Run `widget-check` before handing off.");
        let input = json!({"topology":suggested,"effect":effect});
        let card = propose(st, &lead, &evidence, &input, 30).await.unwrap().unwrap();
        let p = &card.context["topology_proposal"];
        assert_eq!(p["before"], p["after"]);
        assert_eq!(p["contract_before"], json!(original));
        assert_eq!(p["baseline"]["finished_batches"], 1);
        assert_eq!(p["contract_after"]["expected_version"], original.version);
        assert!(card.document.contains("```diff"));
        assert!(card.document.contains(SCOPE_NOTE));
        assert_eq!(card.context["suggested_by"].as_str(), Some(card.source.as_str()));
        assert_eq!(super::super::proposals(st, HOME, &topology.id).await.unwrap()[0].id, card.id);

        let answer = c6_api::DecisionAnswer { option: Some("Accept".into()), ..Default::default() };
        let token = Caller { api_token_name: Some("agent".into()), ..human.clone() };
        assert!(crate::decisions::answer_as(st, card.id, &answer, "token", Some(&token)).await.is_err());
        assert_eq!(crate::project_contract::history(st, &project.id, &human).await.unwrap().len(), 1);
        let accepted = crate::decisions::answer_as(st, card.id, &answer, "browser", Some(&human)).await.unwrap();
        assert_eq!(accepted.context["topology_proposal"]["applied_contract_version"], 2);
        let applied = crate::project_contract::history(st, &project.id, &human).await.unwrap().pop().unwrap();
        assert_eq!(applied.provenance.suggested_by.as_deref(), Some(card.source.as_str()));
        assert_eq!(crate::topologies::get(st, HOME, &topology.id).await.unwrap(), topology);

        let trial_at = accepted.context["topology_proposal"]["applied_at"].as_i64().unwrap();
        journal_refresh(st, &lead.id, 1, trial_at, Some(&applied)).await;
        let mut stale_owner = finished("stale-owner", &lead.id, &topology, trial_at, BatchState::Green);
        stale_owner.owner = "unrefreshed-owner".into();
        let trial = [
            before_batch,
            finished("other-after", "no-project-session", &topology, trial_at, BatchState::Green),
            finished("project-after", &lead.id, &topology, trial_at, BatchState::Red),
            stale_owner,
        ];
        let cycle = |id: &str, integrator: &str, batches: Vec<String>| c6_api::topology::BatchCycle {
            id: id.into(),
            lead: lead.id.clone(),
            topology_id: topology.id.clone(),
            topology_revision: topology.revision,
            integrator: integrator.into(),
            batches,
            builds: vec![],
            created_at: trial_at,
            updated_at: trial_at + 4,
        };
        let cycles = [
            cycle("stale-integrator", "unrefreshed-integrator", vec!["project-after".into()]),
            cycle("mixed-cohort", &lead.id, vec!["project-after".into(), "stale-owner".into()]),
        ];
        super::super::measure(st, &topology, HOME, &trial, &cycles, 1, trial_at + 10).await.unwrap();
        let measured = crate::decisions::get(st, card.id).await.unwrap().unwrap();
        let outcome = &measured.context["topology_proposal"]["measurement"];
        assert_eq!(outcome["result"], "worse");
        assert_eq!(outcome["after_batches"], 1);
        assert!(
            outcome["metrics"].as_array().unwrap().iter().find(|m| m["metric"] == "builds per cycle").unwrap()["after"].is_null(),
            "stale integrators and cycles outside the observed batch cohort must not contribute"
        );
        let revert = super::super::proposals(st, HOME, &topology.id).await.unwrap().into_iter().find(|d| d.id != card.id).unwrap();
        let p = &revert.context["topology_proposal"];
        assert_eq!(p["reverting"], card.id);
        assert_eq!(p["contract_after"]["contract"], json!(original.content));
        assert_eq!(crate::project_contract::history(st, &project.id, &human).await.unwrap().len(), 2, "revert is only proposed");
        crate::decisions::answer_as(st, revert.id, &answer, "browser", Some(&human)).await.unwrap();
        let suppressed = propose(st, &lead, &evidence, &input, trial_at + 11).await.unwrap().unwrap();
        assert_eq!(suppressed.id, card.id, "the measured worse diff and identical evidence stay suppressed after restoration");
        assert_eq!(crate::topologies::get(st, HOME, &topology.id).await.unwrap(), topology);
        head.shutdown().await.unwrap();
    }
}
