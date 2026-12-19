//! A completed template call is not proof that the child is still idle.

use super::*;

const ROOT: &str = "Delegate a review of the example.";
const CHILD: &str = "Review the example.";
const LEAF: &str = "Check the details.";

fn delegate(template: &str, prompt: &str) -> Reply {
    let task = json!({"description": "Review example", "template": template, "prompt": prompt});
    Reply::ToolCalls(vec![("task".into(), task.to_string())])
}

async fn child_of(env: &Env, parent: &str, worker: &TestWorker) -> String {
    let children: Vec<Session> = env.get(&format!("sessions/{parent}/children")).await;
    assert_eq!(children.len(), 1, "{}", env.mock.log());
    let child = children.into_iter().next().unwrap();
    assert_eq!(child.worker_id, worker.id);
    env.ended(&child.id, 1).await;
    child.id
}

// Foreground delegation leaves no parent background task that could independently
// block placement. Resume the leaf directly, without waking its parent.
async fn completed_tree(env: &Env, nested: bool) -> (String, String) {
    let review = env.target.state.join("review");
    let details = env.source.state.join("details");
    std::fs::create_dir(&review).unwrap();
    std::fs::create_dir(&details).unwrap();
    let templates = json!([
        {"name":"review", "workers":["move-target"], "cwd":review, "connection":"move-test", "model":"m", "agents":true},
        {"name":"details", "workers":["move-source"], "cwd":details, "connection":"move-test", "model":"m", "agents":true}
    ]);
    env.http.put(format!("{}/settings/templates", env.api)).json(&templates).send().await.unwrap().error_for_status().unwrap();
    env.mock.push(delegate("review", CHILD));
    if nested {
        env.mock.push(delegate("details", LEAF));
        env.mock.push(Reply::Text("Details checked.".into()));
    }
    env.mock.push(Reply::Text("Review complete.".into()));
    env.mock.push(Reply::Text("Review received.".into()));
    let root = env.start(&env.source, None, ROOT).await.id;
    env.ended(&root, 1).await;
    let child = child_of(env, &root, &env.target).await;
    report_delivered(env, &root, &child).await;
    let leaf = if nested { child_of(env, &child, &env.source).await } else { child };
    (root, leaf)
}

async fn resume(env: &Env, leaf: &str) -> Arc<tokio::sync::Notify> {
    let prompt = "Review one more example.";
    // Match the serialized user message, not an automatic naming request.
    let scope = format!(r#"{prompt}","role":"user"}}"#);
    let gate = env.mock.push_gated_about(&scope, Reply::Text("Second review complete.".into()));
    let (status, text) = env.post(&format!("sessions/{leaf}/messages"), json!({"text":prompt, "wake":false})).await;
    assert!(status.is_success(), "{text}");
    eventually("the resumed leaf to reach its gated reply", async || {
        (env.detail(leaf).await.session.status == SessionStatus::Running
            && env.mock.requests().iter().any(|r| r["messages"].to_string().contains(&scope)))
        .then_some(())
    })
    .await;
    gate
}

async fn refused(env: &Env, root: &str, request: Value, expected: &str) {
    let before = env.placements(root).await;
    let command = env.request_move(root, request).await;
    let (state, error) = eventually("the remote child check to refuse placement", async || env.move_outcome(&command).await).await;
    assert_eq!(state, "failed", "{error:?}");
    let reason = error.unwrap().to_lowercase();
    assert!(reason.contains("remote subagent") && reason.contains(expected), "{reason}\n{}", env.mock.log());
    env.assert_source_unchanged(root, &before, 0).await;
}

#[tokio::test]
async fn completed_template_child_allows_placement() {
    let env = Env::new().await;
    let (root, child) = completed_tree(&env, false).await;
    let before = env.placements(&root).await;
    env.moved(&root, worker_move(&before[0]["seq"], &env.target), &env.target).await;
    assert_eq!(child_of(&env, &root, &env.target).await, child);
}

#[tokio::test]
async fn offline_child_worker_cannot_confirm_an_idle_child() {
    let mut env = Env::new().await;
    let (root, child) = completed_tree(&env, false).await;
    let mut target = Env::worker(env.head(), env.root.path().join("destination"), "destination", None).await;
    let before = env.placements(&root).await;
    // Keep the destination online: only the child's worker is unreachable.
    env.target.stop().await;
    env.target.wait_disconnected(env.head()).await;
    refused(&env, &root, worker_move(&before[0]["seq"], &target), &child).await;
    target.stop().await;
}

#[tokio::test]
async fn running_grandchild_blocks_placement_through_an_idle_remote_child() {
    let env = Env::new().await;
    let (root, leaf) = completed_tree(&env, true).await;
    let gate = resume(&env, &leaf).await;
    child_of(&env, &root, &env.target).await;
    let before = env.placements(&root).await;
    let request = worker_move(&before[0]["seq"], &env.target);
    refused(&env, &root, request, &leaf).await;
    gate.notify_one();
    env.ended(&leaf, 2).await;
}

#[tokio::test]
async fn running_child_needs_explicit_stop_then_confirmed_idle_before_retry() {
    let env = Env::new().await;
    let (root, child) = completed_tree(&env, false).await;
    let _gate = resume(&env, &child).await;
    let before = env.placements(&root).await;
    let request = worker_move(&before[0]["seq"], &env.target);
    refused(&env, &root, request.clone(), "running").await;
    assert_eq!(env.detail(&child).await.session.status, SessionStatus::Running);
    let mut stop = request.clone();
    stop["stop_children"] = json!(true);
    let command = env.request_move(&root, stop).await;
    eventually("the child to confirm interruption", async || {
        let detail = env.detail(&child).await;
        let events = env.events(&child).await;
        if detail.session.status == SessionStatus::Idle
            && events.iter().any(|e| matches!(e.kind, EventKind::TurnEnded { reason: TurnEndReason::Interrupted, .. }))
        {
            return Some(());
        }
        if let Some((state, error)) = env.move_outcome(&command).await {
            panic!(
                "move {state} without interruption: {error:?}; child={:?}; queued={:?}; {}",
                detail.session.status,
                detail.queued,
                env.mock.log()
            );
        }
        None
    })
    .await;
    // The hub waits for TurnEnded. The report may already have settled, or
    // the worker may still need to confirm that the child is quiescent.
    let (state, error) = eventually("the interrupting move to settle", async || env.move_outcome(&command).await).await;
    if state == "done" {
        env.wait_moved(&root, &command, &env.target).await;
    } else {
        assert!(error.is_some_and(|e| e.contains(&child) && e.contains("unconfirmed")));
        env.assert_source_unchanged(&root, &before, 0).await;
        // The moving parent refused the child's report. Replay the real
        // retained delivery record after rollback, then consume its quiet notice.
        c6_head::remote::recover(&env.head().state).await.unwrap();
        acknowledge_report(&env, &root, &child).await;
        env.moved(&root, request, &env.target).await;
    }
}

async fn report_delivered(env: &Env, root: &str, child: &str) {
    eventually("the remote report and its parent command to settle", async || {
        (env.head().state.store.waiting_delegations(child).await.unwrap().is_empty()
            && env.head().state.store.pending_commands(WorkerId(env.source.id), 0).await.unwrap().is_empty()
            && env.detail(root).await.session.status == SessionStatus::Idle)
            .then_some(())
    })
    .await;
}

async fn acknowledge_report(env: &Env, root: &str, child: &str) {
    report_delivered(env, root, child).await;
    let turns = env.events(root).await.iter().filter(|e| matches!(e.kind, EventKind::TurnEnded { .. })).count();
    env.mock.push(Reply::Text("Review update received.".into()));
    env.message(root, "Acknowledge the review update.").await;
    env.ended(root, turns + 1).await;
}

#[tokio::test]
async fn idle_remote_child_with_running_background_task_blocks_placement() {
    let env = Env::new().await;
    let (root, child) = completed_tree(&env, false).await;
    let shell = crate::shell_gate::ShellGate::new();
    let command = shell.command(&env.target.state.join("unreleased"), "exit 0");
    let args = json!({"command":command, "run_in_background":true, "notify":false});
    env.mock.push(Reply::ToolCalls(vec![("bash".into(), args.to_string())]));
    env.mock.push(Reply::Text("The reader is running.".into()));
    env.message(&child, "Start the background reader.").await;
    env.ended(&child, 2).await;
    acknowledge_report(&env, &root, &child).await;
    let task = format!("sessions/{child}/tasks/bg1");
    assert_eq!(env.get::<Value>(&task).await["running"], true);
    let before = env.placements(&root).await;
    let request = worker_move(&before[0]["seq"], &env.target);
    refused(&env, &root, request.clone(), "background").await;
    assert_eq!(env.get::<Value>(&task).await["running"], true);
    let (status, text) = env.post(&format!("{task}/stop"), Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    eventually("the child's background task to stop", async || {
        env.events(&child)
            .await
            .into_iter()
            .find(|e| matches!(&e.kind, EventKind::BackgroundTask { task_id, state, .. } if task_id == "bg1" && state == "stopped_by_user"))
    })
    .await;
    acknowledge_report(&env, &root, &child).await;
    env.moved(&root, request, &env.target).await;
}
