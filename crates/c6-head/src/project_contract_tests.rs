use c6_api::DecisionAnswer;
use c6_api::project_contract::{Capability, CapabilityLocation, ContractContent, ContractItem, ContractSet, ProjectContract, Provenance};
use c6_api::projects::ProjectNew;
use c6_proto::{CreateSession, session_command};
use serde_json::json;

use crate::project_contract as contract;
use crate::realms::{Caller, HOME, ROOT};
use crate::work::tests::routing_fixture;
use crate::{HeadState, UserError};

fn human() -> Caller {
    Caller { browser: true, authenticated_browser: true, ..Caller::in_realm(HOME) }
}

#[tokio::test]
async fn principle_requires_a_user_and_an_unchanged_contract() {
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    let id = project(st).await;
    let mut p: c6_api::principles::Proposal = serde_json::from_value(json!({
        "scope":"project", "scope_ref":id, "statement":"Document public interfaces."
    }))
    .unwrap();
    let card = crate::principles::propose(st, HOME, p.clone(), "api").await.unwrap();
    let yes = DecisionAnswer { option: Some("Confirm".into()), ..Default::default() };
    assert!(crate::decisions::answer(st, card.id, &yes, "api").await.is_err());
    contract::set(st, &id, &change(0, &[]), &human()).await.unwrap();
    assert!(crate::decisions::answer_as(st, card.id, &yes, "web", Some(&human())).await.is_err());
    assert_eq!(crate::decisions::get(st, card.id).await.unwrap().unwrap().state, "open");
    p.expected_contract_version = 1;
    let fresh = crate::principles::propose(st, HOME, p, "api").await.unwrap();
    crate::decisions::answer_as(st, fresh.id, &yes, "web", Some(&human())).await.unwrap();
    let history = contract::history(st, &id, &human()).await.unwrap();
    assert!(history[0].content.principles.is_empty());
    assert_eq!(history[1].content.principles.len(), 1);
    assert!(!serde_json::to_string(&history).unwrap().contains("Document public interfaces"));
    let next = contract::set(st, &id, &change(2, &[]), &human()).await.unwrap();
    assert_eq!(next.content.principles, history[1].content.principles);
}

#[tokio::test]
async fn principle_revision_conflicts_dismissal_and_retirement_are_atomic() {
    let (_dir, head, _mock, _) = routing_fixture().await;
    let st = &head.state;
    let pid = project(st).await;
    let notes = crate::memory::list(st, &human()).await.unwrap();
    let proposal = |statement: &str| {
        serde_json::from_value::<c6_api::principles::Proposal>(json!({
            "scope":"project","scope_ref":pid,"statement":statement
        }))
        .unwrap()
    };
    let confirm = DecisionAnswer { option: Some("Confirm".into()), ..Default::default() };
    let first = crate::principles::propose(st, HOME, proposal("Keep APIs stable."), "api").await.unwrap();
    crate::decisions::answer_as(st, first.id, &confirm, "web", Some(&human())).await.unwrap();
    let history = contract::history(st, &pid, &human()).await.unwrap();
    let original = history.last().unwrap().content.principles[0].clone();
    let mut revision = proposal("Document compatibility guarantees.");
    revision.action = "refine".into();
    revision.reason = "Clarify the accepted rule.".into();
    revision.previous = Some(original.clone());
    revision.expected_contract_version = 1;
    let a = crate::principles::propose(st, HOME, revision.clone(), "api").await.unwrap();
    revision.statement = "Document all compatibility guarantees.".into();
    let b = crate::principles::propose(st, HOME, revision, "api").await.unwrap();
    crate::decisions::answer_as(st, a.id, &confirm, "web", Some(&human())).await.unwrap();
    assert!(crate::decisions::answer_as(st, b.id, &confirm, "web", Some(&human())).await.is_err());
    assert_eq!(crate::decisions::get(st, b.id).await.unwrap().unwrap().state, "open");
    let current = contract::history(st, &pid, &human()).await.unwrap();
    assert_eq!(current.len(), history.len() + 1);
    let accepted = current.last().unwrap().content.principles[0].clone();
    assert_eq!(accepted.id, original.id);
    assert!(accepted.version > original.version);
    let dismiss = DecisionAnswer { option: Some("Dismiss".into()), ..Default::default() };
    crate::decisions::answer_as(st, b.id, &dismiss, "web", Some(&human())).await.unwrap();
    assert_eq!(contract::history(st, &pid, &human()).await.unwrap().len(), current.len());
    let mut retire = proposal("Document compatibility guarantees.");
    retire.action = "retire".into();
    retire.reason = "No longer applicable.".into();
    retire.previous = Some(accepted);
    retire.expected_contract_version = 2;
    let card = crate::principles::propose(st, HOME, retire, "api").await.unwrap();
    crate::decisions::answer_as(st, card.id, &confirm, "web", Some(&human())).await.unwrap();
    let final_history = contract::history(st, &pid, &human()).await.unwrap();
    assert!(final_history.last().unwrap().content.principles.is_empty());
    assert_eq!(serde_json::to_value(crate::memory::list(st, &human()).await.unwrap()).unwrap(), serde_json::to_value(notes).unwrap());
    head.shutdown().await.unwrap();
}

async fn project(st: &HeadState) -> String {
    crate::projects::create(st, &human(), &ProjectNew { title: "Widget".into(), ..Default::default() }, "you").await.unwrap().id
}

fn change(expected_version: u64, rules: &[&str]) -> ContractSet {
    ContractSet {
        expected_version,
        contract: ContractContent {
            architecture_rules: rules
                .iter()
                .map(|rule| ContractItem {
                    value: (*rule).into(),
                    // Client-provided provenance must not become accepted provenance.
                    provenance: Provenance { by: "synthetic caller".into(), at: -1, suggested_by: Some("synthetic request".into()) },
                })
                .collect(),
            ..Default::default()
        },
    }
}

async fn child_row(st: &HeadState, id: &str, parent: &str, realm: &str) {
    // Keep these test sessions offline: the test only builds head snapshots.
    sqlx::query(
        "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, realm, \
         parent_id, parent_call_id, root_id) SELECT ?, worker_id, ?, cwd, connection_id, model, status, 1, 1, ?, id, ?, \
         coalesce(root_id, id) FROM sessions WHERE id = ?",
    )
    .bind(id)
    .bind(id)
    .bind(realm)
    .bind(format!("call-{id}"))
    .bind(parent)
    .execute(&st.store.pool)
    .await
    .unwrap();
}

async fn snapshot(st: &HeadState, id: &str) -> CreateSession {
    let row = st.store.session(id).await.unwrap().unwrap();
    let command = crate::sessions::refresh_spec(st, &row).await.unwrap().unwrap();
    let Some(session_command::Kind::RefreshSpec(spec)) = command.kind else { panic!("expected a refresh snapshot") };
    spec
}

const CI_CAPABILITY: &str = "check CI";
const OTHER_CAPABILITY: &str = "inspect widget";
const CI_CHILD: &str = "ci-observer";
const CI_RUN: &str = "check-ci-run";

async fn ci_run_fixture(st: &HeadState) -> (String, ProjectContract) {
    let project_id = project(st).await;
    crate::projects::add_session(st, &project_id, "session", "you").await.unwrap();
    let mut draft = change(0, &["Keep the widget interface stable."]);
    for (name, template, command) in [(CI_CAPABILITY, CI_CHILD, "gh run view"), (OTHER_CAPABILITY, "inspect", "widget-check")] {
        draft.contract.capabilities.push(ContractItem {
            value: Capability {
                name: name.into(),
                description: name.into(),
                location: CapabilityLocation::Template { name: template.into() },
                inputs: json!({"type":"object","properties":{}}),
                result_schema: json!({"type":"object","properties":{}}),
                trigger_phrases: vec![],
                command_patterns: vec![command.into()],
            },
            provenance: Provenance::default(),
        });
    }
    let accepted = contract::set(st, &project_id, &draft, &human()).await.unwrap();
    child_row(st, CI_CHILD, "session", HOME).await;
    sqlx::query("UPDATE sessions SET parent_call_id = ?, remote_template = ? WHERE id = ?")
        .bind(CI_RUN)
        .bind(CI_CHILD)
        .bind(CI_CHILD)
        .execute(&st.store.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO project_capability_runs (id,parent_id,child_id,project_id,capability,contract,created_at) VALUES (?,'session',?,?,?,?,1)",
    )
    .bind(CI_RUN)
    .bind(CI_CHILD)
    .bind(&project_id)
    .bind(CI_CAPABILITY)
    .bind(serde_json::to_string(&accepted).unwrap())
    .execute(&st.store.pool)
    .await
    .unwrap();
    (project_id, accepted)
}

#[tokio::test]
async fn capability_reuses_an_active_or_completed_run_only_for_matching_recent_input() {
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    let (project, _) = ci_run_fixture(st).await;
    let mut parent = st.store.session("session").await.unwrap().unwrap();
    parent.repo.clear();
    let checkout = json!({"cwd":"/work/product","origin":"github.com/example-org/product","branch":"main","sha":"abc"});
    let context = contract::caller_context(&parent, &project, "Widget", &checkout);
    assert_eq!(context["repository"], checkout["origin"]);
    assert!(context["repo_label"].is_null());
    assert_eq!(context["repository"], "github.com/example-org/product");
    assert_eq!(context["session_id"], "session");
    assert_eq!(context["project_id"], project);
    let key = contract::input_key(&json!({}), &json!("Check the latest result."), &context);
    sqlx::query("UPDATE project_capability_runs SET created_at = 1000, input_key = ?, caller_context = ? WHERE id = ?")
        .bind(key)
        .bind(context.to_string())
        .bind(CI_RUN)
        .execute(&st.store.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET status = 'running' WHERE id = ?").bind(CI_CHILD).execute(&st.store.pool).await.unwrap();

    let request = json!({"name":CI_CAPABILITY,"input":{"rerun":false,"notes":"Check the latest result."},"caller_context":checkout});
    let running = contract::capability_at(st, &parent, &request, || 2000).await.unwrap();
    assert_eq!(running["status"], "running");
    assert_eq!(running["run_id"], CI_RUN);
    assert_eq!(running["reused"], true);
    assert_eq!(running["age_ms"], 1000);
    assert_eq!(running["caller_context"], context);

    sqlx::query("UPDATE project_capability_runs SET result = ? WHERE id = ?")
        .bind(r#"{"status":"succeeded","details":{}}"#)
        .bind(CI_RUN)
        .execute(&st.store.pool)
        .await
        .unwrap();
    let mut request = request;
    request["input"].as_object_mut().unwrap().remove("rerun");
    let completed = contract::capability_at(st, &parent, &request, || 601000).await.unwrap();
    assert_eq!(completed["run_id"], CI_RUN);
    assert_eq!(completed["reused"], true);
    assert_eq!(completed["age_ms"], 600000);
    assert_eq!(completed["status"], "succeeded");
    assert_eq!(completed["details"], json!({}));

    let mut changed = request.clone();
    changed["caller_context"]["sha"] = json!("def");
    let mut forced = request.clone();
    forced["input"]["rerun"] = json!(true);
    for (input, now) in [(&changed, 2000), (&forced, 2000), (&request, 601001)] {
        let fresh = contract::capability_at(st, &parent, input, || now).await.unwrap();
        assert!(fresh.get("reused").is_none());
        // A new attempt reaches placement, which fails because the fixture has no template.
        assert_eq!(fresh["status"], "infrastructure-failed");
        assert!(fresh["details"]["error"].as_str().unwrap().contains(CI_CHILD));
    }

    let mut unknown = request.clone();
    unknown["input"]["repository"] = json!("example-org/product");
    let err = contract::capability_at(st, &parent, &unknown, || 2000).await.unwrap_err().to_string();
    assert!(err.contains("repository") && err.contains("accepted fields: notes, rerun"));
    let mut too_long = request.clone();
    too_long["input"]["notes"] = json!("é".repeat(2001));
    let err = contract::capability_at(st, &parent, &too_long, || 2000).await.unwrap_err().to_string();
    assert!(err.contains("notes") && err.contains("2000"));
    let listed = contract::capability(st, &parent, &json!({"action":"list"})).await.unwrap();
    assert_eq!(listed["capabilities"][0]["value"]["inputs"]["properties"]["notes"]["maxLength"], 2000);
    assert_eq!(listed["capabilities"][0]["value"]["inputs"]["properties"]["rerun"]["type"], "boolean");
    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn capability_run_scope_hides_its_own_capability_and_rejects_reentry() {
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    let (project_id, accepted) = ci_run_fixture(st).await;
    child_row(st, "ci-observer-leaf", CI_CHILD, HOME).await;
    child_row(st, "ci-observer-sibling", "session", HOME).await;

    let mut filtered = accepted.clone();
    filtered.content.capabilities.retain(|cap| cap.value.name != CI_CAPABILITY);
    let filtered_prompt = contract::render(st, HOME, &filtered).await;
    let full_prompt = contract::render(st, HOME, &accepted).await;
    assert_ne!(filtered_prompt, full_prompt);
    let session_count = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sessions").fetch_one(&st.store.pool);
    let run_count = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM project_capability_runs").fetch_one(&st.store.pool);
    let before = (session_count().await.unwrap(), run_count().await.unwrap());

    for (id, running) in [("session", false), (CI_CHILD, true), ("ci-observer-leaf", true), ("ci-observer-sibling", false)] {
        let row = st.store.session(id).await.unwrap().unwrap();
        let names = if running { vec![CI_CAPABILITY.to_owned()] } else { vec![] };
        assert_eq!(contract::running_capabilities(st, &row).await.unwrap(), names, "{id}");
        let spec = snapshot(st, id).await;
        assert_eq!(spec.running_capabilities, names, "{id}");
        let effective: ProjectContract = serde_json::from_str(spec.project_contract_json.as_deref().unwrap()).unwrap();
        let (expected, prompt) = if running { (&filtered, &filtered_prompt) } else { (&accepted, &full_prompt) };
        let expected_worker: ProjectContract = serde_json::from_str(&contract::worker_json(expected).unwrap()).unwrap();
        assert_eq!(effective, expected_worker, "{id}");
        assert_eq!(spec.project_contract_prompt.as_ref(), Some(prompt), "{id}");
        let ci_reminders = if running { vec![] } else { vec![CI_CAPABILITY.to_owned()] };
        assert_eq!(effective.reminders("gh run view"), ci_reminders, "{id}");
        assert_eq!(effective.reminders("widget-check"), [OTHER_CAPABILITY.to_owned()], "{id}");
        let list = contract::capability(st, &row, &json!({"action":"list"})).await.unwrap();
        assert_eq!(list, json!({"version":effective.version,"capabilities":effective.content.capabilities}), "{id}");
        if running {
            let err = contract::capability(st, &row, &json!({"name":CI_CAPABILITY,"input":{}})).await.unwrap_err();
            assert!(
                matches!(err.downcast_ref::<UserError>(), Some(UserError::BadRequest(message))
                    if message == "you are this capability's runner; perform the procedure here"),
                "{id}: {err:#}"
            );
        }
    }
    assert_eq!((session_count().await.unwrap(), run_count().await.unwrap()), before);
    assert_eq!(contract::for_session(st, CI_CHILD).await.unwrap(), Some((project_id, accepted)));
    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn capability_runner_cannot_relaunch_its_own_template_through_either_tool_route() {
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    ci_run_fixture(st).await;
    let counts = || async {
        let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions").fetch_one(&st.store.pool).await.unwrap();
        let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM project_capability_runs").fetch_one(&st.store.pool).await.unwrap();
        (sessions, runs)
    };
    let before = counts().await;
    let worker = c6_core::WorkerId::new();
    sqlx::query("UPDATE sessions SET worker_id = ? WHERE id = ?")
        .bind(worker.to_string())
        .bind(CI_CHILD)
        .execute(&st.store.pool)
        .await
        .unwrap();

    // template_start and TemplateStart share the first RPC; Task(template=...)
    // uses the second one. No model, online worker, or template is needed.
    for method in ["session.template_start", "session.subagent_start"] {
        for template in [CI_CHILD, "infra-tools"] {
            let params = json!({"session_id":CI_CHILD,"template":template,"call_id":"ci-retry","prompt":"Check CI again"});
            let error = crate::fabric::handle(st, worker, method, params).await.unwrap_err();
            if template == CI_CHILD {
                assert!(
                    matches!(error.downcast_ref::<UserError>(), Some(UserError::BadRequest(message))
                    if message == "you are this capability's runner; perform the procedure here"),
                    "{method}: {error:#}"
                );
            } else {
                assert!(error.to_string().contains("no template named"), "{method}: {error:#}");
            }
        }
    }
    assert_eq!(counts().await, before, "refused retries must not create sessions or capability runs");
    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn capability_run_reports_dedupe_without_swallowing_explicit_followups() {
    use c6_proto::TurnEndReason;

    assert_capability_report_deduplication(TurnEndReason::Error, "infrastructure-failed").await;
    assert_capability_report_deduplication(TurnEndReason::Completed, "unknown").await;
}

async fn assert_capability_report_deduplication(reason: c6_proto::TurnEndReason, expected_status: &str) {
    use c6_proto::{SessionEvent, TurnEnded, TurnStarted, UserMessage, session_event::Kind};

    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    ci_run_fixture(st).await;
    let worker = c6_core::WorkerId::new();
    sqlx::query("UPDATE sessions SET worker_id = ? WHERE id IN ('session', ?)")
        .bind(worker.to_string())
        .bind(CI_CHILD)
        .execute(&st.store.pool)
        .await
        .unwrap();
    st.store.add_remote_delegation("ci-input", CI_CHILD, "session", CI_RUN).await.unwrap();

    const FOLLOWUP_INPUT: &str = "explicit-ci-message";
    const FOLLOWUP_CALL: &str = "ci-follow-up";
    let event = |seq, kind| SessionEvent { seq, ts_ms: seq as i64, kind: Some(kind) };
    let user =
        |command_id: &str| Kind::User(UserMessage { command_id: command_id.into(), delegated_by: "session".into(), ..Default::default() });
    let start = |turn| Kind::TurnStarted(TurnStarted { turn, ..Default::default() });
    let reason = reason as i32;
    let end = |turn| Kind::TurnEnded(TurnEnded { turn, reason });
    let first = [event(1, user("ci-input")), event(2, start(1)), event(3, end(1))];
    let retry = [event(4, start(2)), event(5, end(2))];
    let followup = [event(6, user(FOLLOWUP_INPUT)), event(7, start(3)), event(8, end(3))];
    for (events, explicit) in [(&first[..], false), (&retry[..], false), (&followup[..], true)] {
        if explicit {
            st.store.add_remote_delegation(FOLLOWUP_INPUT, CI_CHILD, "session", FOLLOWUP_CALL).await.unwrap();
        }
        let end_seq = events.last().unwrap().seq;
        assert_eq!(st.store.ingest(worker, CI_CHILD, events).await.unwrap().unwrap().last_seq, end_seq);
        let marker = crate::remote::turn_report_id(CI_CHILD, end_seq);
        assert!(st.store.waiting_delegations(CI_CHILD).await.unwrap().iter().any(|(id, _)| id == &marker));
        crate::remote::turn_ended(st, CI_CHILD, end_seq, reason).await;
        assert!(st.store.waiting_delegations(CI_CHILD).await.unwrap().is_empty(), "end {end_seq} left an obligation waiting");

        let rows: Vec<Vec<u8>> =
            sqlx::query_scalar("SELECT data FROM commands WHERE session_id = 'session'").fetch_all(&st.store.pool).await.unwrap();
        let reports: Vec<_> = rows
            .iter()
            .map(|data| c6_proto::decode_stored_command(data).unwrap())
            .filter_map(|cmd| match cmd.kind {
                Some(session_command::Kind::DelegationEnded(report)) if report.child_session_id == CI_CHILD => {
                    Some((cmd.command_id, report))
                }
                _ => None,
            })
            .collect();
        assert_eq!(reports.len(), if explicit { 2 } else { 1 }, "end {end_seq}");
        let (id, report) = reports.iter().find(|(_, report)| report.call_id == CI_RUN).expect("run report");
        assert_eq!(id.as_str(), format!("capability:{CI_RUN}:report"));
        assert_eq!(report.reason, reason);
        if explicit {
            let (id, report) = reports.iter().find(|(_, report)| report.call_id == FOLLOWUP_CALL).expect("explicit follow-up report");
            assert_eq!(id.as_str(), format!("subagent:{CI_CHILD}:{end_seq}:{FOLLOWUP_CALL}"));
            assert_eq!(report.reason, reason);
        }
        let parent = st.store.session("session").await.unwrap().unwrap();
        let result = contract::capability(st, &parent, &json!({"run_id":CI_RUN})).await.unwrap();
        assert_eq!(result["status"], expected_status);
    }
    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn human_edits_persist_version_and_provenance_but_stale_edits_do_not() {
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    let id = project(st).await;
    let caller = human();

    assert!(contract::history(st, &id, &caller).await.unwrap().is_empty());
    let first = contract::set(st, &id, &change(0, &["Keep the widget interface stable."]), &caller).await.unwrap();
    assert_eq!(first.version, 1);
    assert_eq!(first.provenance.by, "you");
    assert!(first.provenance.at > 0);
    assert_eq!(first.provenance.suggested_by, None);
    assert_eq!(first.content.architecture_rules[0].provenance, first.provenance);

    let second_change = change(1, &["Keep the widget interface stable.", "Keep widget adapters separate."]);
    let second = contract::set(st, &id, &second_change, &caller).await.unwrap();
    assert_eq!(second.version, 2);
    assert_eq!(second.content.architecture_rules[0], first.content.architecture_rules[0]);
    assert_eq!(second.content.architecture_rules[1].provenance, second.provenance);
    assert!(contract::set(st, &id, &second_change, &caller).await.is_err());
    assert_eq!(contract::history(st, &id, &caller).await.unwrap(), vec![first, second]);
}

#[tokio::test]
async fn agents_and_tokens_cannot_set_contract_and_other_realms_cannot_see_it() {
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    let id = project(st).await;
    let first = change(0, &["Keep the widget interface stable."]);

    let agent = Caller::in_realm(HOME);
    let token = Caller { api_token_name: Some("widget token".into()), ..human() };
    for caller in [&agent, &token] {
        let denied = contract::set(st, &id, &first, caller).await.unwrap_err();
        assert!(matches!(denied.downcast_ref::<UserError>(), Some(UserError::Forbidden(_))));
    }
    let accepted = contract::set(st, &id, &first, &human()).await.unwrap();

    let outside = Caller::in_realm(ROOT);
    let hidden = contract::history(st, &id, &outside).await.unwrap_err();
    assert!(matches!(hidden.downcast_ref::<UserError>(), Some(UserError::NotFound(_))));
    assert!(contract::propose(st, &id, &change(1, &[]), &outside, "session:widget-other").await.is_err());
    assert_eq!(contract::history(st, &id, &agent).await.unwrap(), vec![accepted]);
}

#[tokio::test]
async fn proposal_changes_policy_only_after_card_acceptance() {
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    let id = project(st).await;
    let caller = Caller::in_realm(HOME);
    let source = "session:session";
    let draft = change(0, &["Keep widget adapters separate."]);

    for (option, expected_revisions) in [("Keep current", 0), ("Accept", 1)] {
        let card = contract::propose(st, &id, &draft, &caller, source).await.unwrap();
        assert_eq!(card.state, "open");
        assert!(contract::history(st, &id, &caller).await.unwrap().is_empty());
        let answer = DecisionAnswer { option: Some(option.into()), ..Default::default() };
        let card = crate::decisions::answer(st, card.id, &answer, "test").await.unwrap();
        assert_eq!(card.state, "answered");
        assert_eq!(contract::history(st, &id, &caller).await.unwrap().len(), expected_revisions);
    }

    let revisions = contract::history(st, &id, &caller).await.unwrap();
    let accepted = &revisions[0];
    assert_eq!(accepted.version, 1);
    assert_eq!(accepted.provenance.by, "you");
    assert_eq!(accepted.provenance.suggested_by.as_deref(), Some(source));
    assert_eq!(accepted.content.architecture_rules[0].provenance, accepted.provenance);
    assert_eq!(accepted.content.architecture_rules[0].value, "Keep widget adapters separate.");
}

#[tokio::test]
async fn covered_failure_proposes_a_ledger_note_without_changing_policy_until_accepted() {
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    let id = project(st).await;
    let caller = human();
    let session = st.store.session("session").await.unwrap().unwrap();
    crate::projects::add_session(st, &id, &session.id, "you").await.unwrap();

    let covered = json!({"capabilities": ["inspect-widget"]});
    assert_eq!(contract::failure(st, &session, &covered).await.unwrap(), json!({"proposed": false}));
    assert!(crate::decisions::list(st, "open", &caller).await.unwrap().is_empty());

    let mut draft = change(0, &[]);
    draft.contract.decisions.push(ContractItem { value: "Keep the widget interface stable.".into(), ..Default::default() });
    let schema = json!({"type": "object", "properties": {}});
    draft.contract.capabilities.push(ContractItem {
        value: Capability {
            name: "inspect-widget".into(),
            description: "Inspect a widget".into(),
            location: CapabilityLocation::Template { name: "widget-procedure".into() },
            inputs: schema.clone(),
            result_schema: schema,
            trigger_phrases: vec![],
            command_patterns: vec![],
        },
        provenance: Provenance::default(),
    });
    let first = contract::set(st, &id, &draft, &caller).await.unwrap();

    for uncovered in [json!({}), json!({"capabilities": ["inspect-other"]})] {
        assert_eq!(contract::failure(st, &session, &uncovered).await.unwrap(), json!({"proposed": false}));
    }
    assert!(crate::decisions::list(st, "open", &caller).await.unwrap().is_empty());

    let mixed = json!({"capabilities": ["inspect-other", "inspect-widget"]});
    let proposed = contract::failure(st, &session, &mixed).await.unwrap();
    assert_eq!(proposed["proposed"], true);
    let card_id = proposed["decision"].as_i64().expect("proposal decision id");
    let card = crate::decisions::get(st, card_id).await.unwrap().unwrap();
    assert_eq!(card.state, "open");
    assert_eq!(card.context["project"], id);
    let proposed_change: ContractSet = serde_json::from_value(card.context["contract_change"].clone()).unwrap();
    assert_eq!(proposed_change.expected_version, first.version);
    let note = &proposed_change.contract.decisions[1].value;
    assert!(note.contains("inspect-widget") && !note.contains("inspect-other"));
    assert_eq!(contract::history(st, &id, &caller).await.unwrap(), vec![first.clone()]);

    let answer = DecisionAnswer { option: Some("Accept".into()), ..Default::default() };
    let card = crate::decisions::answer(st, card_id, &answer, "test").await.unwrap();
    assert_eq!(card.state, "answered");
    let revisions = contract::history(st, &id, &caller).await.unwrap();
    assert_eq!(revisions.len(), 2);
    assert_eq!(revisions[0], first);
    let second = &revisions[1];
    assert_eq!(second.version, 2);
    assert_eq!(second.content.capabilities, first.content.capabilities);
    assert_eq!(second.content.decisions.len(), 2);
    assert_eq!(second.content.decisions[0], first.content.decisions[0]);
    assert_eq!(&second.content.decisions[1].value, note);
    assert_eq!(second.content.decisions[1].provenance, second.provenance);
    assert_eq!(second.provenance.suggested_by.as_deref(), Some("session:session"));

    assert_eq!(contract::failure(st, &session, &covered).await.unwrap(), json!({"proposed": false}));
    assert!(crate::decisions::list(st, "open", &caller).await.unwrap().is_empty());
}

#[tokio::test]
async fn capability_run_transitions_publish_schema_validated_observations_to_the_current_parent_owner() {
    use c6_proto::{AssistantMessage, ContentBlock, SessionEvent, TurnEnded, TurnStarted, content_block, head_msg, session_event};
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    let worker = c6_core::WorkerId::new();
    sqlx::query("UPDATE sessions SET worker_id = ?, ownership_epoch = 7 WHERE id = 'session'")
        .bind(worker.to_string())
        .execute(&st.store.pool)
        .await
        .unwrap();
    child_row(st, "capability-child", "session", HOME).await;
    let project_id = project(st).await;
    let mut proposed = change(0, &[]);
    proposed.contract.capabilities.push(ContractItem {
        value: Capability {
            name: "inspect widget".into(),
            description: "Inspect the widget".into(),
            location: CapabilityLocation::Template { name: "inspect".into() },
            inputs: json!({"type":"object","properties":{}}),
            result_schema: json!({"type":"object","required":["observation"],"properties":{"observation":{"type":"string"}}}),
            trigger_phrases: vec![],
            command_patterns: vec![],
        },
        provenance: Provenance::default(),
    });
    let snapshot = contract::set(st, &project_id, &proposed, &human()).await.unwrap();
    sqlx::query("INSERT INTO project_capability_runs (id,parent_id,child_id,project_id,capability,contract,created_at) VALUES ('run-a','session','capability-child',?,?,?,1)")
        .bind(&project_id).bind("inspect widget").bind(serde_json::to_string(&snapshot).unwrap())
        .execute(&st.store.pool).await.unwrap();
    let started =
        SessionEvent { seq: 1, ts_ms: 1, kind: Some(session_event::Kind::TurnStarted(TurnStarted { turn: 1, ..Default::default() })) };
    st.store.ingest(worker, "capability-child", &[started]).await.unwrap().unwrap();
    let (old_tx, mut old_rx) = crate::registry::HeadTx::new();
    let _old = st.registry.attach(worker, 1, old_tx, vec![], "worker").await;
    contract::observe(st, "capability-child").await.unwrap();
    assert!(old_rx.try_recv().is_err(), "old workers must not receive an unknown command");
    let (tx, mut rx) = crate::registry::HeadTx::new();
    let _live = st
        .registry
        .attach(
            worker,
            2,
            tx,
            vec![c6_proto::BACKGROUND_SUBSCRIPTIONS_CAPABILITY.into(), c6_proto::SESSION_MOVE_CAPABILITY.into()],
            "worker",
        )
        .await;
    contract::observe(st, "capability-child").await.unwrap();
    let command = c6_testkit::within("running capability observation", rx.recv()).await.unwrap().unwrap();
    let Some(head_msg::Msg::Command(command)) = command.msg else { panic!("expected observation command") };
    assert_eq!(command.session_id, "session");
    assert_eq!(command.ownership_epoch, 7);
    let Some(session_command::Kind::CapabilityObservation(observation)) = command.kind else { panic!("expected capability observation") };
    assert_eq!(observation.run_id, "run-a");
    assert_eq!(observation.status, "running");
    // A completed turn with a malformed structured result is unknown, not success.
    let raw_reply = r#"{"status":"product-failed","details":{"reason":"Unit check failed"}}"#;
    let events = [
        SessionEvent {
            seq: 2,
            ts_ms: 2,
            kind: Some(session_event::Kind::Assistant(AssistantMessage {
                blocks: vec![ContentBlock { block: Some(content_block::Block::Text(raw_reply.into())), ..Default::default() }],
                ..Default::default()
            })),
        },
        SessionEvent {
            seq: 3,
            ts_ms: 3,
            kind: Some(session_event::Kind::TurnEnded(TurnEnded { turn: 1, reason: c6_proto::TurnEndReason::Completed as i32 })),
        },
    ];
    st.store.ingest(worker, "capability-child", &events).await.unwrap().unwrap();
    contract::observe(st, "capability-child").await.unwrap();
    let command = c6_testkit::within("terminal capability observation", rx.recv()).await.unwrap().unwrap();
    let Some(head_msg::Msg::Command(command)) = command.msg else { panic!("expected observation command") };
    let Some(session_command::Kind::CapabilityObservation(observation)) = command.kind else { panic!("expected capability observation") };
    assert_eq!(observation.status, "unknown");
    let summary: serde_json::Value = serde_json::from_str(&observation.summary).unwrap();
    assert!(summary["error"].as_str().unwrap().contains("without a valid terminal structured result"));
    assert_eq!(summary["reply"], raw_reply);
    let parent = st.store.session("session").await.unwrap().unwrap();
    let result = contract::capability(st, &parent, &json!({"run_id":"run-a"})).await.unwrap();
    assert_eq!(result["status"], "unknown");
    assert_eq!(result["details"], summary);
}

#[tokio::test]
async fn descendant_refresh_snapshots_pick_up_only_same_realm_contract_changes() {
    let (_dir, head, _mock, _work) = routing_fixture().await;
    let st = &head.state;
    let id = project(st).await;
    child_row(st, "widget-child", "session", HOME).await;
    child_row(st, "widget-leaf", "widget-child", HOME).await;
    child_row(st, "widget-other", "session", ROOT).await;
    crate::projects::add_session(st, &id, "session", "you").await.unwrap();

    let no_contract = snapshot(st, "widget-leaf").await;
    assert!(contract::for_session(st, "widget-leaf").await.unwrap().is_none());
    assert!(no_contract.project_contract_json.is_none());
    assert!(no_contract.project_contract_prompt.is_none());
    assert!(!no_contract.base_prompt.is_empty());

    let mut previous_prompt = None;
    for (version, rule) in [(1, "Keep the widget interface stable."), (2, "Keep widget adapters separate.")] {
        let accepted = contract::set(st, &id, &change(version - 1, &[rule]), &human()).await.unwrap();
        assert_eq!(contract::for_session(st, "widget-leaf").await.unwrap(), Some((id.clone(), accepted.clone())));
        let next = snapshot(st, "widget-leaf").await;
        assert_eq!(next.base_prompt, no_contract.base_prompt);
        let resolved: ProjectContract = serde_json::from_str(next.project_contract_json.as_deref().unwrap()).unwrap();
        assert_eq!(resolved, accepted);
        let prompt = next.project_contract_prompt.unwrap();
        assert_eq!(prompt, contract::render(st, HOME, &accepted).await);
        assert!(prompt.contains(&format!("v{version}")) && prompt.contains(rule));
        assert_ne!(previous_prompt.as_ref(), Some(&prompt));
        previous_prompt = Some(prompt);
    }

    assert!(contract::for_session(st, "widget-other").await.unwrap().is_none());
    let other = snapshot(st, "widget-other").await;
    assert!(other.project_contract_json.is_none());
    assert!(other.project_contract_prompt.is_none());
    assert!(other.topology_json.is_none());
    assert!(other.topology_role_json.is_none());
}
