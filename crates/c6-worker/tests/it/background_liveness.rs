//! The real Env, worker, counted shell, wait registry, heartbeat and head
//! delivery path, with only kernel observations and elapsed time injected.

use super::{Env, Node, head, sweep};
use c6_proto::{ProcessLivenessIncident, SessionLiveness};
use c6_testkit::{Reply, eventually};
use c6_tools::process_progress::{FdFacts, MarkedProcess, Observation, ProcessFact, ProcessSampler, ProcessTarget, TreeSnapshot};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy)]
enum Fault {
    Runnable,
    Socket,
    SelfDeadlock,
    MissingFollower,
    DeadPipe,
    Zombie,
    Sleeper,
    Orphan,
}

struct Snapshots {
    fault: Fault,
    seen: Mutex<Vec<ProcessTarget>>,
}

impl ProcessSampler for Snapshots {
    fn sample(&self, targets: &[ProcessTarget]) -> Observation {
        self.sample_with_markers(targets, &BTreeSet::new())
    }

    fn sample_with_markers(&self, targets: &[ProcessTarget], _: &BTreeSet<String>) -> Observation {
        if !targets.is_empty() {
            *self.seen.lock().unwrap() = targets.to_vec();
        }
        let mut observation = Observation::default();
        for t in targets {
            let key = (t.owner.clone(), t.id.clone());
            let mut p = ProcessFact {
                pid: t.pgid,
                ppid: 1,
                state: 'S',
                command: "synthetic fixture".into(),
                wchan: Some("ep_poll".into()),
                children_complete: true,
                fds: Some(FdFacts::default()),
                ..Default::default()
            };
            match self.fault {
                Fault::Runnable => p.state = 'R',
                Fault::Socket | Fault::Orphan => p.fds.as_mut().unwrap().has_socket = true,
                Fault::SelfDeadlock => {
                    observation.deadlocked_tasks.insert(key.clone());
                }
                Fault::MissingFollower => p.missing_follow = Some("/synthetic/nonexistent".into()),
                Fault::DeadPipe => p.dead_pipe = Some(417),
                Fault::Zombie => p.zombie_child = Some(t.pgid + 1),
                Fault::Sleeper => p.wchan = Some("hrtimer_nanosleep".into()),
            }
            let mut processes = vec![p];
            if matches!(self.fault, Fault::Runnable) {
                // A sleeping parent must not hide the runnable compiler leaf.
                processes[0].state = 'S';
                processes.push(ProcessFact { pid: t.pgid + 1, ppid: t.pgid, state: 'R', command: "rustc".into(), ..Default::default() });
            }
            observation.trees.insert(key, TreeSnapshot { processes });
        }
        if matches!(self.fault, Fault::Orphan) {
            observation.marked = Some(
                self.seen
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|t| MarkedProcess {
                        marker: t.marker.clone(),
                        pid: t.pgid,
                        start_id: 42,
                        start_time_ms: 1_700_000_000_000,
                        command: "synthetic escaped descendant".into(),
                    })
                    .collect(),
            );
        }
        observation
    }
}

fn paused_clock() -> tokio_util::task::AbortOnDropHandle<()> {
    tokio::time::pause();
    // SQLite, TLS and the mock server need real I/O without automatic time jumps.
    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    }))
}

async fn spin<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = std::time::Instant::now() + c6_testkit::wait::deadline();
    loop {
        if let Some(value) = f() {
            return value;
        }
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::task::yield_now().await;
    }
}

fn actor(node: &Node, id: &str) -> SessionLiveness {
    node.worker.sessions.liveness_report().sessions.into_iter().find(|s| s.session_id == id).unwrap()
}

async fn tick(env: &Env, node: &Node, id: &str) {
    // Stay below transport watchdogs; each step lets real I/O drain before the next.
    // Heartbeats use the independent control lane. Receiving one does not
    // mean the ordered event lane has committed its outstanding acknowledgments.
    // Do not turn a few milliseconds of real database I/O into an uplink stall
    // by advancing another minute while that work is still in flight.
    let deadline = std::time::Instant::now() + c6_testkit::wait::deadline();
    loop {
        let unacked = node.worker.journal.unacked().await.unwrap();
        if unacked.is_empty() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the real event acknowledgments to drain before advancing time");
        tokio::task::yield_now().await;
    }
    let worker = node.worker.identity.meta.worker_id;
    let before = head(env).registry.get(worker).expect("fixture worker connected").last_seen;
    spin("a distinct heartbeat receipt timestamp", || (c6_core::now_ms() > before).then_some(())).await;
    tokio::time::advance(Duration::from_secs(10)).await;
    spin("the real heartbeat to reach the head", || head(env).registry.get(worker).filter(|w| w.last_seen > before).map(|_| ())).await;
    assert!(env.detail(id).await.is_some());
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

async fn scenario(fault: Fault, history: bool, budget: bool) {
    let env = Env::new().await;
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    // Removal also releases the real fixture if an assertion panics. No
    // detached hour-long sleepers are left behind by a failed injected test.
    struct Release(std::path::PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }
    let hold = project.path().join("hold");
    std::fs::create_dir(&hold).unwrap();
    let _release = Release(hold);
    env.enroll(dir.path()).await;
    if history {
        // The production restart history, not an alternate test-only budget path.
        std::fs::write(
            dir.path().join("process-liveness.json"),
            json!({
            "tasks": [], "marks": {}, "orphans": [], "history": {"while": [400000, 400000]}
            })
            .to_string(),
        )
        .unwrap();
    }
    let (worker, stop) = super::super::run_worker(dir.path()).await;
    let node = Node { worker, _stop_on_drop: stop.clone().drop_guard(), stop, dir };
    let snapshots = Arc::new(Snapshots { fault, seen: Mutex::new(Vec::new()) });
    node.worker.sessions.set_process_sampler(snapshots.clone());
    env.mock.push(Reply::ToolCalls(vec![(
        "bash".into(),
        json!({"command": "while [ -d hold ]; do sleep 0.05; done", "run_in_background": true, "notify": true}).to_string(),
    )]));
    env.mock.push(Reply::ToolCalls(vec![("wait_for".into(), json!({"task": "bg1", "until": "finished", "timeout": 86400}).to_string())]));
    env.mock.push(Reply::Text("Received the fixture observation.".into()));
    let id = env.create(&node.worker, project.path(), "Run the counted fixture and explicitly wait.").await;
    eventually("the worker's real wait registration", async || {
        node.worker.sessions.liveness_report().sessions.iter().any(|s| s.session_id == id && s.waiting_on_background).then_some(())
    })
    .await;
    let wait_command_id = eventually("the durable wait tool call", async || {
        env.events(&id).await.into_iter().find_map(|e| match e.kind {
            c6_api::EventKind::Assistant { blocks, .. } => blocks.into_iter().find_map(|b| match b {
                c6_api::ContentBlock::ToolUse { id, name, .. } if name == "wait_for" => Some(format!("subscription:{id}")),
                _ => None,
            }),
            _ => None,
        })
    })
    .await;
    eventually("the initial event acknowledgments before pausing time", async || {
        node.worker.journal.unacked().await.unwrap().is_empty().then_some(())
    })
    .await;
    let _clock = paused_clock();
    if matches!(fault, Fault::Orphan) {
        for _ in 0..4 {
            tick(&env, &node, &id).await;
        }
        assert!(!snapshots.seen.lock().unwrap().is_empty());
        assert!(env.http.post(format!("{}/sessions/{id}/tasks/bg1/stop", env.api)).send().await.unwrap().status().is_success());
        spin("task completion to clear the counted process", || (actor(&node, &id).running_background_processes == 0).then_some(())).await;
    }
    let seconds = if budget { if history { 800 } else { 600 } } else { 120 };
    let expected = if budget {
        "budget"
    } else if matches!(fault, Fault::Orphan) {
        "orphan"
    } else {
        "hung"
    };
    let negative = matches!(fault, Fault::Runnable | Fault::Socket) && !budget;
    let mut found = None;
    for elapsed in (10..=seconds + 20).step_by(10) {
        tick(&env, &node, &id).await;
        let reports = actor(&node, &id).process_incidents;
        if matches!(fault, Fault::Runnable | Fault::Socket) {
            assert!(reports.iter().all(|p| p.kind != "hung"), "CPU/IO or socket waits are not structural hangs");
        }
        if budget && elapsed < seconds {
            assert!(reports.iter().all(|p| p.kind != "budget"), "budget fired early at {elapsed}");
        }
        if let Some(report) = reports.into_iter().find(|p| p.kind == expected) {
            found = Some(report);
            break;
        }
    }
    if negative {
        assert!(found.is_none());
        assert!(!snapshots.seen.lock().unwrap().is_empty(), "negative control must actually be sampled");
        assert_eq!(actor(&node, &id).running_background_processes, 1);
    } else {
        // Heartbeat receipt is not a process-monitor publication barrier.
        // Hold the injected clock fixed while its spawn_blocking sample and
        // checkpoint finish; more virtual time would hide an early/late budget.
        let report: ProcessLivenessIncident = match found {
            Some(report) => report,
            None => {
                spin("the final fixed-clock process observation to publish", || {
                    actor(&node, &id).process_incidents.into_iter().find(|p| p.kind == expected)
                })
                .await
            }
        };
        if budget {
            assert!(
                report.evidence.contains(if history {
                    "history: 2 completions; p95: 400000 ms"
                } else {
                    "history: 0 completions; p95: unavailable"
                }),
                "{}",
                report.evidence
            );
        }
        // Let the actual heartbeat encode/decode the report, then reconcile it.
        for _ in 0..3 {
            tick(&env, &node, &id).await;
        }
        sweep(&env, c6_core::now_ms()).await;
        let health = c6_head::liveness::snapshot(head(&env)).await.unwrap();
        assert!(health["incidents"].as_array().unwrap().iter().any(|i| i["session_id"] == id && i["kind"] == expected), "{health}");
        let deadline = std::time::Instant::now() + c6_testkit::wait::deadline();
        loop {
            let events = node.worker.journal.events_after(&id, 0, u32::MAX).await.unwrap();
            if let Some(notice) = events.iter().find_map(|e| match &e.kind {
                Some(c6_proto::session_event::Kind::NoticeQueued(n))
                    if n.task_notice.as_ref().is_some_and(|t| t.kind == "liveness" && t.status == expected) =>
                {
                    Some(n)
                }
                _ => None,
            }) {
                assert!(notice.wake);
                if expected != "orphan" {
                    // The report may already have cleared its receipt after
                    // the head delivered it. Compare against the original call.
                    assert_eq!(notice.task_notice.as_ref().unwrap().wait_command_id, wait_command_id);
                    assert!(!actor(&node, &id).waiting_on_background);
                }
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the head notice must reach the owning actor's durable journal");
            tokio::task::yield_now().await;
        }
        // A notice may settle its triggering registration, never the shell itself.
        if expected != "orphan" {
            assert_eq!(actor(&node, &id).running_background_processes, 1);
        }
    }
    let _ = env.http.post(format!("{}/sessions/{id}/tasks/bg1/stop", env.api)).send().await;
    node.stop.cancel();
}

#[tokio::test]
async fn self_deadlock() {
    scenario(Fault::SelfDeadlock, false, false).await;
}
#[tokio::test]
async fn missing_file_follower() {
    scenario(Fault::MissingFollower, false, false).await;
}
#[tokio::test]
async fn dead_pipe_writer() {
    scenario(Fault::DeadPipe, false, false).await;
}
#[tokio::test]
async fn zombie_child() {
    scenario(Fault::Zombie, false, false).await;
}
#[tokio::test]
async fn pure_sleeper() {
    scenario(Fault::Sleeper, false, false).await;
}
#[tokio::test]
async fn orphan() {
    scenario(Fault::Orphan, false, false).await;
}
#[tokio::test]
async fn runnable_compile_tree_is_not_hung() {
    scenario(Fault::Runnable, false, false).await;
}
#[tokio::test]
async fn socket_wait_is_not_hung() {
    scenario(Fault::Socket, false, false).await;
}
#[tokio::test]
async fn socket_wait_gets_only_budget_without_history() {
    scenario(Fault::Socket, false, true).await;
}
#[tokio::test]
async fn over_budget_with_history() {
    scenario(Fault::Runnable, true, true).await;
}

#[tokio::test]
async fn killed_at_launch_is_reported_in_the_foreground_result() {
    let env = Env::new().await;
    let node = Node::start(&env, "foreground-fixture").await;
    let project = tempfile::tempdir().unwrap();
    env.mock.push(Reply::ToolCalls(vec![(
        "bash".into(),
        json!({"command": r#"/bin/sleep 30 &
child=$!
until name=$(ps -p "$child" -o comm=) && [ "${name##*/}" = "sleep" ]; do kill -0 "$child" 2>/dev/null || exit 1; done
echo launched"#})
        .to_string(),
    )]));
    env.mock.push(Reply::Text("The foreground result explains the stopped child.".into()));
    let id = env.create(&node.worker, project.path(), "Start a foreground command with a background child.").await;
    eventually("the stopped-process explanation in the journal", async || {
        env.events(&id).await.into_iter().any(|e| matches!(e.kind, c6_api::EventKind::ToolResult { output, .. } if output.contains("carbon6 stopped 1 process this command left running") && output.contains("sleep"))).then_some(())
    }).await;
    node.stop.cancel();
}
