use super::*;
use crate::realms::HOME;
use crate::work::tests::routing_fixture;
use c6_api::project_contract::{ContractItem, ContractSet, ValidationCommand};
use c6_api::projects::ProjectNew;
use c6_proto::{AssistantMessage, ContentBlock, ToolResult, ToolUse};

fn human() -> Caller {
    Caller { browser: true, authenticated_browser: true, ..Caller::in_realm(HOME) }
}

fn pipeline(gate: Gate) -> Line {
    Line {
        name: "widget".into(),
        stages: vec![Stage {
            name: "check".into(),
            role: StageRole { template: "checker".into(), may_build: true, serial: true, concurrency_limit: 1 },
            exit_gate: vec![gate],
        }],
        failure_rules: vec![FailureRule { exit_code: Some(9), pattern: "BUSY".into(), class: FailureClass::Capacity }],
    }
}

fn contract(line: Line) -> ProjectContract {
    ProjectContract {
        version: 1,
        content: ContractContent {
            lines: vec![ContractItem { value: line, ..Default::default() }],
            build_policy: c6_api::project_contract::BuildPolicy {
                validation: vec![ContractItem {
                    value: ValidationCommand {
                        name: "check".into(),
                        command: "widget-check".into(),
                        when_allowed: "integration".into(),
                        roles: vec!["checker".into()],
                    },
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

fn tool_events(code: Option<i32>, output: &str) -> Vec<SessionEvent> {
    vec![
        SessionEvent {
            seq: 1,
            ts_ms: 120,
            kind: Some(Kind::Assistant(AssistantMessage {
                blocks: vec![ContentBlock {
                    block: Some(content_block::Block::ToolUse(ToolUse {
                        id: "check-1".into(),
                        name: "bash".into(),
                        input_json: r#"{"command":"widget-check"}"#.into(),
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        },
        SessionEvent {
            seq: 2,
            ts_ms: 170,
            kind: Some(Kind::ToolResult(ToolResult {
                call_id: "check-1".into(),
                tool: "bash".into(),
                output: output.into(),
                exit_code: code,
                duration_ms: 50,
                ..Default::default()
            })),
            ..Default::default()
        },
        SessionEvent { seq: 3, ts_ms: 180, kind: Some(Kind::TurnEnded(Default::default())), ..Default::default() },
    ]
}

async fn seed(st: &HeadState, work: &str, contract: &ProjectContract) -> String {
    let id = crate::projects::create(st, &human(), &ProjectNew { title: "Widget".into(), ..Default::default() }, "you").await.unwrap().id;
    crate::project_contract::set(st, &id, &ContractSet { expected_version: 0, contract: contract.content.clone() }, &human())
        .await
        .unwrap();
    crate::work::set_project(st, work, HOME, &id, "", "you").await.unwrap();
    sqlx::query("UPDATE sessions SET worker_id = '00000000-0000-0000-0000-000000000001' WHERE id = 'session'")
        .execute(&st.store.pool)
        .await
        .unwrap();
    id
}

async fn add_run(st: &HeadState, project: &str, work: &str, session: &str, snapshot: &ProjectContract, at: i64, priority: i32) -> String {
    let input = Enroll { work: work.into(), line: snapshot.content.lines[0].value.name.clone(), owner_session: session.into(), priority };
    let run = fresh(project, &input, snapshot.version, 0, at);
    let id = run.id.clone();
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    insert(&mut tx, &run, snapshot).await.unwrap();
    admit(&mut tx, project, at + 10).await.unwrap();
    tx.commit().await.unwrap();
    id
}

async fn read(st: &HeadState, id: &str) -> StageRun {
    let data: String = sqlx::query_scalar("SELECT data FROM line_runs WHERE id = ?").bind(id).fetch_one(&st.store.pool).await.unwrap();
    serde_json::from_str(&data).unwrap()
}

#[tokio::test]
async fn starter_requires_adoption_and_agents_cannot_enroll() {
    let (_dir, head, _mock, work) = routing_fixture().await;
    let st = &head.state;
    let project =
        crate::projects::create(st, &human(), &ProjectNew { title: "Widget".into(), ..Default::default() }, "you").await.unwrap().id;
    crate::work::set_project(st, &work, HOME, &project, "", "you").await.unwrap();
    let input = Enroll { work, line: "starter".into(), owner_session: "session".into(), ..Default::default() };
    assert!(view(st, &project, &human()).await.unwrap().columns.is_empty());
    assert!(enroll(st, &project, &input, &human()).await.is_err());
    let adopted = crate::project_contract::set(
        st,
        &project,
        &ContractSet {
            expected_version: 0,
            contract: ContractContent { lines: vec![ContractItem { value: starter(), ..Default::default() }], ..Default::default() },
        },
        &human(),
    )
    .await
    .unwrap();
    assert_eq!(adopted.version, 1);
    assert_eq!(adopted.content.lines[0].provenance.by, "you");
    assert_eq!(view(st, &project, &human()).await.unwrap().columns.len(), 6);
    assert!(enroll(st, &project, &input, &Caller::in_realm(HOME)).await.is_err());
    assert!(enroll(st, &project, &input, &human()).await.is_ok());
    let work = crate::work::get(st, &input.work, &human()).await.unwrap();
    let state = work.line_state.unwrap();
    assert_eq!(state.current.unwrap().stage_name, "design");
    assert_eq!(state.history.len(), 1);
    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn failing_gate_returns_recorded_evidence_and_only_passing_evidence_advances() {
    let (_dir, head, _mock, work) = routing_fixture().await;
    let st = &head.state;
    let snapshot = contract(pipeline(Gate::CommandPassed { name: "check".into() }));
    let project = seed(st, &work, &snapshot).await;
    let id = add_run(st, &project, &work, "session", &snapshot, 100, 0).await;
    crate::store::tests::insert_events(&st.store, "session", &tool_events(Some(9), "resource BUSY")).await;
    sync(st, "session", 200).await.unwrap();
    let failed = read(st, &id).await;
    assert_eq!(failed.outcome, "returned");
    assert!(failed.failures[0].contains("session:session:event:2"));
    assert_eq!(failed.commands[0].failure, Some(FailureClass::Capacity));
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM commands WHERE session_id = 'session'").fetch_one(&st.store.pool).await.unwrap();
    assert!(count > 0, "a failure must reach its owner through a durable notice");
    let mut retry = tool_events(Some(0), "okay");
    for event in &mut retry {
        event.seq += 3;
        event.ts_ms += 100;
    }
    crate::store::tests::insert_events(&st.store, "session", &retry).await;
    sync(st, "session", 300).await.unwrap();
    assert_eq!(read(st, &id).await.outcome, "complete");
    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn serial_stage_queues_second_item_and_releases_only_after_gate() {
    let (_dir, head, _mock, work) = routing_fixture().await;
    let st = &head.state;
    let snapshot = contract(pipeline(Gate::CommandPassed { name: "check".into() }));
    let project = seed(st, &work, &snapshot).await;
    sqlx::query("INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, realm) SELECT 'second', worker_id, 'Second widget', cwd, connection_id, model, status, 1, 1, realm FROM sessions WHERE id = 'session'")
        .execute(&st.store.pool).await.unwrap();
    let first = add_run(st, &project, &work, "session", &snapshot, 100, 0).await;
    let second = add_run(st, &project, "widget-2", "second", &snapshot, 120, 10).await;
    assert_eq!(read(st, &first).await.outcome, "running");
    assert_eq!(read(st, &second).await.outcome, "queued");
    crate::store::tests::insert_events(&st.store, "session", &tool_events(Some(0), "okay")).await;
    sync(st, "session", 200).await.unwrap();
    let admitted = read(st, &second).await;
    assert_eq!(admitted.outcome, "running");
    assert_eq!(admitted.timings.queue_ms, Some(80));
    assert_eq!(admitted.started_at, Some(200));
    assert!(admitted.commands.is_empty());
    head.shutdown().await.unwrap();
}

#[test]
fn injected_event_times_and_failure_rules_preserve_unknowns() {
    let rules = pipeline(Gate::ApprovedByUser).failure_rules;
    let events = tool_events(Some(9), "resource busy");
    let evidence = commands(&events, 0, "owner", &rules);
    assert_eq!(evidence[0].start, Some(120));
    assert_eq!(evidence[0].end, Some(170));
    assert_eq!(command_time(&evidence), Some(50));
    assert_eq!(classify(Some(9), "resource busy", &rules), Some(FailureClass::Capacity));
    assert_eq!(classify(Some(1), "unmatched", &rules), Some(FailureClass::Unknown));
    assert_eq!(classify(None, "all checks passed; [exit code 0]", &rules), Some(FailureClass::Unknown));
    assert_eq!(classify(Some(0), "busy", &rules), None);
    let unknown = commands(&tool_events(None, "all checks passed"), 0, "owner", &rules);
    assert_eq!(unknown[0].exit_code, None);
    let snapshot = contract(pipeline(Gate::CommandPassed { name: "check".into() }));
    let run = StageRun { commands: unknown, ..Default::default() };
    assert!(!gates(&run, &snapshot.content.lines[0].value.stages[0], &snapshot, &[]).0);
    assert!(commands(&events, 3, "owner", &rules).is_empty());
    let times = Timings::default();
    assert_eq!(times.lease_wait_ms, None);
    assert_eq!(times.review_interaction_ms, None);
}

#[tokio::test]
async fn reordered_stage_keeps_its_serial_slot_across_contract_versions() {
    let (_dir, head, _mock, work) = routing_fixture().await;
    let st = &head.state;
    let snapshot = contract(pipeline(Gate::ApprovedByUser));
    let project = seed(st, &work, &snapshot).await;
    sqlx::query("INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, realm) SELECT 'second', worker_id, 'Second widget', cwd, connection_id, model, status, 1, 1, realm FROM sessions WHERE id = 'session'")
        .execute(&st.store.pool).await.unwrap();
    add_run(st, &project, &work, "session", &snapshot, 100, 0).await;
    let mut revised = snapshot.clone();
    revised.version += 1;
    let mut moved = revised.content.lines[0].value.stages[0].clone();
    moved.role.serial = false;
    moved.role.concurrency_limit = 4;
    revised.content.lines[0].value.stages[0].name = "prepare".into();
    revised.content.lines[0].value.stages.push(moved);
    let input = Enroll { work: "widget-2".into(), line: "widget".into(), owner_session: "second".into(), priority: 0 };
    let run = fresh(&project, &input, revised.version, 1, 120);
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    insert(&mut tx, &run, &revised).await.unwrap();
    admit(&mut tx, &project, 130).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(read(st, &run.id).await.outcome, "queued");
    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_gate_creates_card_and_only_acceptance_advances() {
    let (_dir, head, _mock, work) = routing_fixture().await;
    let st = &head.state;
    let snapshot = contract(pipeline(Gate::ApprovedByUser));
    let project = seed(st, &work, &snapshot).await;
    let id = add_run(st, &project, &work, "session", &snapshot, 100, 0).await;
    sync(st, "session", 150).await.unwrap();
    let run = read(st, &id).await;
    assert_eq!(run.outcome, "running");
    let card = crate::decisions::get(st, run.approval.unwrap()).await.unwrap().unwrap();
    assert_eq!(card.kind, "approve");
    crate::decisions::answer(st, card.id, &c6_api::DecisionAnswer { option: Some("Approve".into()), ..Default::default() }, "test")
        .await
        .unwrap();
    let completed = read(st, &id).await;
    assert_eq!(completed.outcome, "complete");
    assert!(completed.approved);
    assert!(completed.timings.review_interaction_ms.is_some());
    head.shutdown().await.unwrap();
}

#[test]
fn line_view_has_one_current_card_and_elapsed_stage_time() {
    let line = pipeline(Gate::ApprovedByUser);
    let mut previous =
        fresh("project", &Enroll { work: "widget".into(), line: "widget".into(), owner_session: "owner".into(), priority: 0 }, 1, 0, 100);
    previous.outcome = "reassigned".into();
    previous.ended_at = Some(140);
    let mut current = previous.clone();
    current.id = "latest".into();
    current.arrived_at = 150;
    current.ended_at = None;
    current.outcome = "running".into();
    let view = shape(&[line], vec![previous, current], &HashMap::from([("widget".into(), "Small widget".into())]), 220);
    assert_eq!(view.columns.len(), 1);
    assert_eq!(view.columns[0].cards.len(), 1);
    assert_eq!(view.columns[0].cards[0].stage_ms, 70);
    assert_eq!(view.columns[0].cards[0].last_outcome, "running");
    assert_eq!(view.columns[0].cards[0].title, "Small widget");
    assert_eq!(view.ledger.len(), 2);
}

#[test]
fn structured_capability_results_are_required_and_bound_to_the_named_gate() {
    let mut line = pipeline(Gate::CiGreen { capability: "ci-check".into() });
    line.stages[0].exit_gate.push(Gate::ReviewClean);
    let snapshot = contract(line.clone());
    let run = StageRun::default();
    assert!(!gates(&run, &line.stages[0], &snapshot, &[]).0);
    let success = CapabilityEvidence {
        id: "fake-run".into(),
        name: "ci-check".into(),
        result: CapabilityResult {
            status: CapabilityStatus::Succeeded,
            details: json!({"ci_green":true,"review_clean":true,"run_id":"fake-ci-run"}),
        },
    };
    assert!(gates(&run, &line.stages[0], &snapshot, &[success.clone()]).0);
    let mut failed = success;
    failed.result.status = CapabilityStatus::ProductFailed;
    let (passed, evidence) = gates(&run, &line.stages[0], &snapshot, &[failed]);
    assert!(!passed);
    assert!(evidence.iter().all(|f| f.contains("capability:fake-run")));
}
