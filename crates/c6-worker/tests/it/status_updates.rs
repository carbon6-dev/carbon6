//! Periodic user-facing updates, with a gated model and explicit sweep times.

use super::{Env, Node, end_after, head, idle_json, model_requested, model_wait, user_prompt_scope};
use c6_api::{ContentBlock, Event, EventKind, TurnEndReason};
use c6_testkit::{Reply, eventually_or};
use reqwest::StatusCode;
use serde_json::{Value, json};

const UPDATE_PROMPT: &str = "Periodic status update";
const UPDATE_REPLY: &str = "The fixture is running; there is nothing to do yet.";

fn url(env: &Env, id: &str) -> String {
    format!("{}/sessions/{id}/updates", env.api)
}

async fn setting(env: &Env, id: &str) -> Value {
    idle_json(env.http.get(url(env, id)).send().await.unwrap()).await
}

async fn enable(env: &Env, id: &str) -> i64 {
    let response = idle_json(env.http.put(url(env, id)).json(&json!({"every_minutes": 5})).send().await.unwrap()).await;
    assert_eq!(response["every_minutes"], 5);
    assert_eq!(setting(env, id).await, response);
    response["next_due_at"].as_i64().expect("a Unix-ms deadline on a configured session")
}

async fn sweep(env: &Env, now: i64) {
    c6_head::status_updates::sweep(head(env), now).await.unwrap();
}

async fn update_reply(env: &Env, id: &str, after: u64) -> u64 {
    let seq = eventually_or(
        "the periodic update reply in the transcript",
        async || {
            env.events(id).await.into_iter().filter(|e| e.seq > after).find_map(|event| match event.kind {
                EventKind::Assistant { blocks, .. }
                    if blocks.iter().any(|block| matches!(block, ContentBlock::Text { text, .. } if text.contains(UPDATE_REPLY))) =>
                {
                    Some(event.seq)
                }
                _ => None,
            })
        },
        || env.mock.log(),
    )
    .await;
    assert_eq!(end_after(env, id, seq).await, TurnEndReason::Completed);
    seq
}

fn delivered(event: &Event, command_id: &str) -> bool {
    matches!(&event.kind, EventKind::User { command_id: id, .. } if id == command_id)
}

#[tokio::test]
async fn update_keeps_a_registered_wait_and_its_completion_delivery() {
    let env = Env::new().await;
    let node = Node::start(&env, "periodic-update-wait").await;
    let project = tempfile::tempdir().unwrap();
    let start = "Delegate the periodic update fixture.";
    let child_prompt = "Check the periodic update fixture in the background.";
    let child_message = format!("{child_prompt}\n\n---\n{}", c6_agent::SUBAGENT_NOTE);
    env.mock.push_about(
        &user_prompt_scope(start),
        Reply::ToolCalls(vec![(
            "task".into(),
            json!({"description": "Check the update fixture", "prompt": child_prompt, "run_in_background": true}).to_string(),
        )]),
    );
    env.mock.push_about(&user_prompt_scope(start), Reply::Text("The background fixture is running.".into()));
    let finish_child = env.mock.push_gated_about(&user_prompt_scope(&child_message), Reply::Text("The update fixture is checked.".into()));
    let parent = env.create(&node.worker, project.path(), start).await;
    assert_eq!(end_after(&env, &parent, 0).await, TurnEndReason::Completed);
    let (child, task) = env
        .events(&parent)
        .await
        .into_iter()
        .find_map(|e| match e.kind {
            EventKind::SubagentSpawned { child_session_id, background_task_id, .. } => Some((child_session_id, background_task_id)),
            _ => None,
        })
        .expect("the parent launched a background child");
    assert!(!task.is_empty());
    model_requested(&env, &child, &child_message).await;
    let response = env.http.put(url(&env, &child)).json(&json!({"every_minutes": 5})).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "children cannot schedule periodic updates");

    let wait = "Subscribe to the check finishing, then wait.";
    env.mock.push_about(
        &user_prompt_scope(wait),
        Reply::ToolCalls(vec![("wait_for".into(), json!({"task": task, "until": "finished", "timeout": 900}).to_string())]),
    );
    let floor = env.events(&parent).await.last().unwrap().seq;
    env.http
        .post(format!("{}/sessions/{parent}/messages", env.api))
        .json(&json!({"text": wait}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(end_after(&env, &parent, floor).await, TurnEndReason::Completed);
    let events = env.events(&parent).await;
    let receipt = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolResult { call_id, tool, is_error: false, output, .. }
                if e.seq > floor && tool == "wait_for" && output.contains(c6_tools::subscriptions::WAIT_ACCEPTED) =>
            {
                Some(format!("subscription:{call_id}"))
            }
            _ => None,
        })
        .expect("wait_for registered a wait on the gated child");

    let due = enable(&env, &parent).await;
    env.mock.push_about(UPDATE_PROMPT, Reply::Text(UPDATE_REPLY.into()));
    sweep(&env, due).await;
    let report = update_reply(&env, &parent, events.last().unwrap().seq).await;
    assert!(!env.events(&parent).await.iter().any(|e| delivered(e, &receipt)), "an update must not wake or resolve the wait");

    let completed = format!("{task} reached finished");
    env.mock.push_about(&completed, Reply::Text("Received the result of the subscribed check.".into()));
    finish_child.notify_one();
    assert_eq!(end_after(&env, &child, 0).await, TurnEndReason::Completed);
    let received = eventually_or(
        "the original wait's finished result in the parent transcript",
        async || env.events(&parent).await.into_iter().find(|e| delivered(e, &receipt)),
        || env.mock.log(),
    )
    .await;
    assert!(received.seq > report);
    assert!(matches!(&received.kind, EventKind::User { text, .. } if text.contains(&completed)));
    assert_eq!(end_after(&env, &parent, received.seq).await, TurnEndReason::Completed);
    assert_eq!(env.events(&parent).await.iter().filter(|e| delivered(e, &receipt)).count(), 1);
}

#[tokio::test]
async fn update_preserves_a_counted_shell_wait_until_its_later_completion() {
    let env = Env::new().await;
    let node = Node::start(&env, "periodic-update-shell").await;
    let project = tempfile::tempdir().unwrap();
    struct Release(std::path::PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }
    let hold = project.path().join("hold");
    std::fs::create_dir(&hold).unwrap();
    let _release = Release(hold.clone());
    let start = "Launch the counted shell and register a long wait.";
    env.mock.push_about(
        &user_prompt_scope(start),
        Reply::ToolCalls(vec![(
            "bash".into(),
            json!({"command": "while [ -d hold ]; do sleep 0.05; done; echo fixture-complete", "run_in_background": true}).to_string(),
        )]),
    );
    env.mock.push_about(
        &user_prompt_scope(start),
        Reply::ToolCalls(vec![("wait_for".into(), json!({"task": "bg1", "until": "finished", "timeout": 86400}).to_string())]),
    );
    let id = env.create(&node.worker, project.path(), start).await;
    assert_eq!(end_after(&env, &id, 0).await, TurnEndReason::Completed);
    let before = env.events(&id).await;
    let receipt = before
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolResult { call_id, tool, is_error: false, output, .. }
                if tool == "wait_for" && output.contains(c6_tools::subscriptions::WAIT_ACCEPTED) =>
            {
                Some(format!("subscription:{call_id}"))
            }
            _ => None,
        })
        .expect("a durable long-wait receipt");
    let actor = || node.worker.sessions.liveness_report().sessions.into_iter().find(|s| s.session_id == id).unwrap();
    assert!(actor().waiting_on_background);
    assert_eq!(actor().running_background_processes, 1);
    env.mock.push_about(UPDATE_PROMPT, Reply::Text(UPDATE_REPLY.into()));
    let due = enable(&env, &id).await;
    sweep(&env, due).await;
    let update = update_reply(&env, &id, before.last().unwrap().seq).await;
    assert!(actor().waiting_on_background, "the periodic reply must leave the original wait registered");
    assert_eq!(actor().running_background_processes, 1);
    assert!(!env.events(&id).await.iter().any(|e| delivered(e, &receipt)));
    env.mock.push_about("bg1 reached finished", Reply::Text("The counted fixture has finished.".into()));
    std::fs::remove_dir(&hold).unwrap();
    let received = eventually_or(
        "the original shell wait to receive its later completion",
        async || env.events(&id).await.into_iter().find(|e| delivered(e, &receipt)),
        || env.mock.log(),
    )
    .await;
    assert!(received.seq > update);
    assert!(matches!(&received.kind, EventKind::User { text, .. } if text.contains("bg1 reached finished")));
    assert_eq!(end_after(&env, &id, received.seq).await, TurnEndReason::Completed);
    assert_eq!(env.events(&id).await.iter().filter(|e| delivered(e, &receipt)).count(), 1);
    assert!(!actor().waiting_on_background);
    assert_eq!(actor().running_background_processes, 0);
}

#[tokio::test]
async fn failed_schedule_commit_rolls_back_its_command_and_a_retry_fires_once() {
    let env = Env::new().await;
    let node = Node::start(&env, "periodic-update-transaction").await;
    let project = tempfile::tempdir().unwrap();
    let start = "Complete the transaction fixture's initial turn.";
    env.mock.push_about(&user_prompt_scope(start), Reply::Text("The transaction fixture is ready.".into()));
    let id = env.create(&node.worker, project.path(), start).await;
    assert_eq!(end_after(&env, &id, 0).await, TurnEndReason::Completed);
    let floor = env.events(&id).await.last().unwrap().seq;
    let due = enable(&env, &id).await;
    let command = format!("status-update:{id}:{due}");
    // Fault after command insertion but before the schedule write commits.
    // Both must roll back; a retry must not collide with a stranded command.
    sqlx::query("CREATE TRIGGER synthetic_update_failure BEFORE UPDATE ON session_updates BEGIN SELECT RAISE(ABORT, 'synthetic update failure'); END")
        .execute(head(&env).store.pool()).await.unwrap();
    sweep(&env, due).await;
    assert_eq!(setting(&env, &id).await["next_due_at"], due);
    assert_eq!(setting(&env, &id).await["last_update_at"], Value::Null);
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM commands WHERE id = ?").bind(&command).fetch_one(head(&env).store.pool()).await.unwrap();
    assert_eq!(count, 0, "the failed schedule write cannot leave a deliverable command");
    sqlx::query("DROP TRIGGER synthetic_update_failure").execute(head(&env).store.pool()).await.unwrap();
    env.mock.push_about(UPDATE_PROMPT, Reply::Text(UPDATE_REPLY.into()));
    sweep(&env, due).await;
    update_reply(&env, &id, floor).await;
    sweep(&env, due).await;
    let schedule = setting(&env, &id).await;
    assert_eq!(schedule["last_update_at"], due);
    assert_eq!(schedule["next_due_at"], due + 300_000);
    assert_eq!(env.events(&id).await.iter().filter(|e| delivered(e, &command)).count(), 1);
}

#[tokio::test]
async fn due_update_waits_for_the_turn_boundary_and_clear_removes_the_schedule() {
    let env = Env::new().await;
    let node = Node::start(&env, "periodic-update-busy").await;
    let project = tempfile::tempdir().unwrap();
    let (id, finish_turn) = model_wait(&env, &node, project.path(), "Hold this turn open for the periodic update.").await;
    assert_eq!(setting(&env, &id).await, Value::Null);
    let due = enable(&env, &id).await;
    let command_id = format!("status-update:{id}:{due}");
    env.mock.push_about(UPDATE_PROMPT, Reply::Text(UPDATE_REPLY.into()));

    sweep(&env, due - 1).await;
    assert_eq!(setting(&env, &id).await["next_due_at"], due);
    sweep(&env, due).await;
    let queued = eventually_or(
        "the busy worker to journal a pending status update",
        async || {
            env.events(&id).await.into_iter().find(|e| {
                matches!(&e.kind,
            EventKind::NoticeQueued { command_id: queued, task_notice: Some(notice), .. }
                if queued == &command_id && notice.kind == "status_update")
            })
        },
        || env.mock.log(),
    )
    .await;
    assert!(!env.events(&id).await.iter().any(|e| delivered(e, &command_id)), "the gated turn must not receive the update");
    let schedule = setting(&env, &id).await;
    assert_eq!(schedule["last_update_at"], due);
    let next = schedule["next_due_at"].as_i64().expect("the schedule advances after firing");
    assert!(next > due);
    sweep(&env, due).await; // A repeated observation of the same time is not another update.

    finish_turn.notify_one();
    let reply = update_reply(&env, &id, queued.seq).await;
    let events = env.events(&id).await;
    let first_end = events.iter().find(|e| matches!(e.kind, EventKind::TurnEnded { .. })).unwrap().seq;
    let delivery = events.iter().find(|e| delivered(e, &command_id)).unwrap().seq;
    assert!(queued.seq < first_end && first_end < delivery && delivery < reply, "the update starts only after the original turn ends");

    assert_eq!(env.http.delete(url(&env, &id)).send().await.unwrap().status(), StatusCode::NO_CONTENT);
    assert_eq!(setting(&env, &id).await, Value::Null);
    sweep(&env, next).await;
    assert_eq!(setting(&env, &id).await, Value::Null);
    let events = env.events(&id).await;
    assert!(!events.iter().any(|e| matches!(&e.kind,
        EventKind::NoticeQueued { command_id: queued, task_notice: Some(notice), .. }
            if queued != &command_id && notice.kind == "status_update")));
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(&e.kind,
        EventKind::User { command_id, .. } if command_id.starts_with("status-update:")))
            .count(),
        1
    );
}
