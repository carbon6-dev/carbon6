//! Fault injection at the sampler boundary, without OS processes or real-time waits.

use std::collections::BTreeMap;

use c6_proto::ProcessLivenessIncident;
use c6_tools::process_progress::{
    FdFacts, LockBlocker, LockFile, MarkedProcess, Observation, ProcessFact, ProcessSampler, ProcessTarget, TaskKey, TaskObservation,
    TreeSnapshot,
};

use super::{Monitor, Policy, Record, Registration, Reports};

const ALPHA: &str = "session-alpha";
const BETA: &str = "session-beta";
const TASK: &str = "bg1"; // Deliberately reused across owners.
const SAMPLE_MS: i64 = 1_000;
const FLOOR: u64 = 10_000;
const START: i64 = 1_700_000_000_000;

#[derive(Default)]
struct FakeSampler(Observation);

impl ProcessSampler for FakeSampler {
    fn sample(&self, _targets: &[ProcessTarget]) -> Observation {
        self.0.clone()
    }
}

struct Harness {
    monitor: Monitor,
    policies: BTreeMap<String, Policy>,
    records: Vec<Record>,
    targets: Vec<ProcessTarget>,
    waits: BTreeMap<TaskKey, Registration>,
    sampler: FakeSampler,
}

impl Default for Harness {
    fn default() -> Self {
        Self {
            monitor: Monitor::default(),
            policies: [ALPHA, BETA].map(|owner| (owner.into(), Policy { sample_ms: SAMPLE_MS, min_budget_ms: FLOOR })).into(),
            records: Vec::new(),
            targets: Vec::new(),
            waits: BTreeMap::new(),
            sampler: FakeSampler::default(),
        }
    }
}

impl Harness {
    fn launch(&mut self, owner: &str, pid: i32, command: &str) {
        self.targets.push(ProcessTarget {
            progress_generation: 0,
            owner: owner.into(),
            id: TASK.into(),
            command: command.into(),
            pgid: pid,
            marker: marker(owner),
            output: None,
        });
    }

    fn tree(&mut self, owner: &str, processes: Vec<ProcessFact>) {
        self.sampler.0.trees.insert(key(owner), TreeSnapshot { processes });
    }

    fn wait(&mut self, owner: &str, id: &str, elapsed_ms: u64) {
        self.waits.insert(
            key(owner),
            Registration {
                id: id.into(),
                command_id: format!("wait-command-{id}"),
                marker: marker(owner),
                elapsed_ms,
                expected_seconds: None,
            },
        );
    }

    fn tick(&mut self, offset_ms: i64) -> Reports {
        self.monitor.update(START + offset_ms, &self.policies, &self.records, &self.targets, &self.waits, &self.sampler, |owner, text| {
            format!("{owner}: {text}")
        });
        self.monitor.reports(&self.policies)
    }
}

fn key(owner: &str) -> TaskKey {
    (owner.into(), TASK.into())
}

fn marker(owner: &str) -> String {
    format!("launch-{owner}-{TASK}")
}

fn process(pid: i32, ppid: i32, state: char, wchan: &str, command: &str) -> ProcessFact {
    ProcessFact { pid, ppid, state, wchan: Some(wchan.into()), command: command.into(), ..Default::default() }
}

fn one_report<'a>(reports: &'a Reports, owner: &str, kind: &str) -> &'a ProcessLivenessIncident {
    let entries = reports.get(owner).expect("incident under its owning session");
    assert_eq!(entries.len(), 1);
    let (launch, incident) = &entries[0];
    assert_eq!(launch, &marker(owner));
    assert_eq!(incident.task_id, TASK);
    assert_eq!(incident.kind, kind);
    assert!(incident.evidence.starts_with(&format!("{owner}: ")), "evidence passed through the owner's redactor");
    assert!(!incident.incident_id.is_empty());
    incident
}

#[test]
fn lock_cycle_reports_each_owning_session_and_keeps_episode_identity() {
    let mut h = Harness::default();
    for (owner, pid) in [(ALPHA, 101), (BETA, 202)] {
        h.launch(owner, pid, "flock lockfile");
        h.tree(owner, vec![process(pid, 1, 'S', "locks_lock_inode_wait", "flock")]);
        h.wait(owner, "lock-wait", 0);
    }
    h.sampler.0.locks_observed = true;
    h.sampler.0.deadlocked_tasks = [key(ALPHA), key(BETA)].into();
    h.sampler.0.blockers = [(ALPHA, BETA, 101, 202, 111), (BETA, ALPHA, 202, 101, 222)]
        .into_iter()
        .map(|(waiter, holder, waiter_pid, holder_pid, inode)| LockBlocker {
            waiter: key(waiter),
            holder: key(holder),
            waiter_pid,
            holder_pid,
            lock: LockFile { major: 0, minor: 1, inode },
        })
        .collect();

    assert!(h.tick(0).is_empty(), "a single sample is not a structural incident");
    assert!(h.tick(SAMPLE_MS - 1).is_empty(), "ticks inside the sample interval must not confirm anything");
    let reports = h.tick(SAMPLE_MS);
    assert_eq!(reports.len(), 2);
    let alpha = one_report(&reports, ALPHA, "hung");
    let beta = one_report(&reports, BETA, "hung");
    assert_ne!(alpha.incident_id, beta.incident_id);
    for incident in [alpha, beta] {
        assert_eq!(incident.stalled_since_ms, START + SAMPLE_MS);
        assert!(incident.evidence.contains("dependency cycle"));
        assert!(incident.evidence.contains("PID 101 waits on PID 202"));
        assert!(incident.evidence.contains("PID 202 waits on PID 101"));
    }

    let repeated = h.tick(2 * SAMPLE_MS);
    assert_eq!(one_report(&repeated, ALPHA, "hung").incident_id, alpha.incident_id);
    assert_eq!(one_report(&repeated, BETA, "hung").incident_id, beta.incident_id);

    h.sampler.0.deadlocked_tasks.clear();
    h.sampler.0.blockers.clear();
    assert!(h.tick(3 * SAMPLE_MS).is_empty(), "a confirmed healthy observation resolves the episode");
}

#[test]
fn progress_breaks_structural_hang_confirmation() {
    let mut h = Harness::default();
    h.launch(ALPHA, 101, "build");
    h.tree(ALPHA, vec![ProcessFact { dead_pipe: Some(417), ..process(101, 1, 'S', "pipe_read", "reader") }]);
    h.wait(ALPHA, "wait", 0);
    assert!(h.tick(0).is_empty());
    h.targets[0].progress_generation += 1;
    assert!(h.tick(SAMPLE_MS).is_empty());
    assert!(h.tick(2 * SAMPLE_MS).is_empty());
    one_report(&h.tick(3 * SAMPLE_MS), ALPHA, "hung");
}

#[test]
fn sleeping_structural_faults_are_hung_only_in_the_waiting_owner() {
    let cases = [
        (
            "missing tail",
            vec![ProcessFact { missing_follow: Some("/missing.log".into()), ..process(101, 1, 'S', "poll_schedule_timeout", "tail") }],
            "follows /missing.log, which does not exist",
        ),
        ("dead pipe", vec![ProcessFact { dead_pipe: Some(417), ..process(101, 1, 'S', "pipe_read", "reader") }], "pipe:[417]"),
        (
            "zombie child",
            vec![ProcessFact { zombie_child: Some(102), ..process(101, 1, 'S', "do_wait", "parent") }, process(102, 101, 'Z', "", "child")],
            "unreaped zombie child PID 102",
        ),
        (
            "pure sleeper",
            vec![sleeping_with_fds(101, 1, "do_wait", false), sleeping_with_fds(102, 101, "hrtimer_nanosleep", false)],
            "Only sleeping leaves and their waiting parents",
        ),
    ];
    for (name, tree, evidence) in cases {
        let mut h = Harness::default();
        h.launch(ALPHA, 101, name);
        h.tree(ALPHA, tree.clone());
        h.launch(BETA, 101, name);
        h.tree(BETA, tree);

        assert!(h.tick(0).is_empty(), "{name}: no explicit wait");
        assert!(h.tick(SAMPLE_MS).is_empty(), "{name}: no structural alert without a wait");
        h.wait(ALPHA, "explicit-wait", 0);
        assert!(h.tick(2 * SAMPLE_MS).is_empty(), "{name}: starting a wait must require fresh confirmation");
        h.wait(ALPHA, "explicit-wait", SAMPLE_MS as u64);
        let reports = h.tick(3 * SAMPLE_MS);
        assert_eq!(reports.len(), 1, "{name}: must not leak to the other session with the same task id");
        assert!(one_report(&reports, ALPHA, "hung").evidence.contains(evidence), "{name}: expected {evidence:?}");
    }
}

fn sleeping_with_fds(pid: i32, ppid: i32, wchan: &str, has_socket: bool) -> ProcessFact {
    ProcessFact {
        children_complete: true,
        fds: Some(FdFacts { has_socket, has_writable_regular: false }),
        ..process(pid, ppid, 'S', wchan, "sleeping")
    }
}

#[test]
fn a_previous_hang_does_not_block_a_new_waits_budget() {
    let mut h = Harness::default();
    h.launch(ALPHA, 101, "sleep 100");
    h.tree(ALPHA, vec![sleeping_with_fds(101, 1, "hrtimer_nanosleep", false)]);
    h.wait(ALPHA, "first", 0);
    assert!(h.tick(0).is_empty());
    let reports = h.tick(SAMPLE_MS);
    assert_eq!(one_report(&reports, ALPHA, "hung").wait_command_id, "wait-command-first");

    h.wait(ALPHA, "second", 0);
    h.tick(2 * SAMPLE_MS);
    h.wait(ALPHA, "second", FLOOR);
    let reports = h.tick(2 * SAMPLE_MS + FLOOR as i64);
    let [(_, budget), (_, hung)] = reports[ALPHA].as_slice() else { panic!("expected both incidents") };
    assert_eq!(budget.kind, "budget");
    assert_eq!(budget.wait_command_id, "wait-command-second");
    assert_eq!(hung.kind, "hung");
    assert!(hung.wait_command_id.is_empty());
}

#[test]
fn runnable_descendant_and_sleeping_socket_are_not_structural_hangs() {
    let mut h = Harness::default();
    h.launch(ALPHA, 101, "active child");
    h.tree(ALPHA, vec![sleeping_with_fds(101, 1, "do_wait", false), process(102, 101, 'R', "", "compute")]);
    h.launch(BETA, 201, "sleeping socket");
    h.tree(BETA, vec![sleeping_with_fds(201, 1, "hrtimer_nanosleep", true)]);

    for (owner, live_pids) in [(ALPHA, vec![101, 102]), (BETA, vec![201])] {
        h.sampler
            .0
            .tasks
            .insert(key(owner), TaskObservation { cpu_ns: Some(0), io_bytes: Some(0), output_bytes: Some(0), live_pids: Some(live_pids) });
    }
    for offset in [0, SAMPLE_MS, 2 * SAMPLE_MS, FLOOR as i64 - 1] {
        h.wait(ALPHA, "quiet-wait", offset as u64);
        h.wait(BETA, "quiet-wait", offset as u64);
        assert!(h.tick(offset).is_empty(), "unchanged counters are not evidence of a structural hang at {offset} ms");
    }
}

#[test]
fn orphan_is_reported_under_ended_launch_not_live_task_with_same_id() {
    let mut h = Harness::default();
    h.launch(ALPHA, 101, "sh detached-job");
    h.launch(BETA, 202, "sh active-job");
    h.records.push(Record {
        key: key(ALPHA),
        marker: marker(ALPHA),
        command: "sh detached-job".into(),
        live: true,
        completed_ms: None,
        completed_at: None,
    });
    h.sampler.0.marked = Some(vec![
        MarkedProcess { marker: marker(ALPHA), pid: 111, start_time_ms: START, start_id: 42, command: "detached-job".into() },
        MarkedProcess { marker: marker(BETA), pid: 202, start_time_ms: START, start_id: 43, command: "active-job".into() },
        MarkedProcess { marker: "unknown".into(), pid: 303, start_time_ms: START, start_id: 44, command: "unowned-job".into() },
    ]);
    assert!(h.tick(0).is_empty(), "marked process is not orphaned while the launch is live");

    h.targets.retain(|target| target.owner == BETA);
    h.records[0].live = false;
    h.records[0].completed_ms = Some(500);
    let reports = h.tick(SAMPLE_MS);
    assert_eq!(reports.len(), 1);
    let orphan = one_report(&reports, ALPHA, "orphan");
    assert_eq!(orphan.stalled_since_ms, START + SAMPLE_MS);
    assert!(orphan.wait_command_id.is_empty());
    assert!(orphan.evidence.contains("PID 111"));
    assert!(orphan.evidence.contains("Command: detached-job"));

    assert_eq!(one_report(&h.tick(2 * SAMPLE_MS), ALPHA, "orphan").incident_id, orphan.incident_id);
    h.sampler.0.marked = None;
    assert_eq!(one_report(&h.tick(3 * SAMPLE_MS), ALPHA, "orphan").incident_id, orphan.incident_id);
    h.sampler.0.marked = Some(vec![]);
    assert!(h.tick(4 * SAMPLE_MS).is_empty());
}

#[test]
fn declared_wait_raises_the_floor_and_fires_one_episode_at_expiry() {
    let mut h = Harness::default();
    h.launch(ALPHA, 101, "bash watch.sh $(git rev-parse HEAD)");
    h.tree(ALPHA, vec![process(101, 1, 'R', "", "bash")]);
    h.monitor.history.record("bash watch.sh", 400_000);
    h.wait(ALPHA, "ci", 0);
    let key = key(ALPHA);
    h.waits.get_mut(&key).unwrap().expected_seconds = Some(2400);
    for elapsed in [0, FLOOR, 800_000, 2_399_999] {
        h.waits.get_mut(&key).unwrap().elapsed_ms = elapsed;
        assert!(h.tick(elapsed as i64).is_empty());
    }
    h.waits.get_mut(&key).unwrap().elapsed_ms = 2_400_000;
    let reports = h.tick(2_400_000);
    let incident = one_report(&reports, ALPHA, "budget");
    assert!(incident.evidence.contains("declared 2400 s"));
    assert!(incident.evidence.contains("deadline budget: 2400000 ms"));
    h.waits.get_mut(&key).unwrap().elapsed_ms += 1000;
    assert_eq!(one_report(&h.tick(2_401_000), ALPHA, "budget").incident_id, incident.incident_id);
}

#[test]
fn budget_without_history_uses_floor_and_backs_off_without_spam() {
    let mut h = Harness::default();
    h.launch(ALPHA, 101, "tool work");
    h.tree(ALPHA, vec![process(101, 1, 'R', "", "tool")]);
    assert!(h.tick(0).is_empty());
    assert!(h.tick(60_000).is_empty(), "task age without a waiter cannot trigger a wait budget");

    let start = 60_000;
    h.wait(ALPHA, "first", FLOOR - 1);
    assert!(h.tick(start + FLOOR as i64 - 1).is_empty());
    h.wait(ALPHA, "first", FLOOR);
    let first = h.tick(start + FLOOR as i64);
    assert_eq!(first.len(), 1);
    let first = one_report(&first, ALPHA, "budget");
    assert_eq!(first.stalled_since_ms, START + start + FLOOR as i64);
    assert_eq!(first.wait_command_id, "wait-command-first");
    assert!(first.evidence.contains("deadline budget: 10000 ms"));
    assert!(first.evidence.contains("history: 0 completions; p95: unavailable"));

    for elapsed in [FLOOR, FLOOR + 1, 2 * FLOOR, 3 * FLOOR - 1] {
        h.wait(ALPHA, "first", elapsed);
        let reports = h.tick(start + elapsed as i64);
        let repeated = one_report(&reports, ALPHA, "budget");
        assert_eq!(repeated.incident_id, first.incident_id, "heartbeat must not create another incident at {elapsed} ms");
        assert_eq!(repeated.stalled_since_ms, first.stalled_since_ms);
    }

    let next_wait = start + 3 * FLOOR as i64;
    h.wait(ALPHA, "second", 2 * FLOOR - 1);
    let reports = h.tick(next_wait + 2 * FLOOR as i64 - 1);
    let old = one_report(&reports, ALPHA, "budget");
    assert_eq!(old.incident_id, first.incident_id, "a new wait gets the doubled budget");
    assert!(old.wait_command_id.is_empty(), "an old budget episode must not be attributed to the new wait");
    h.wait(ALPHA, "second", 2 * FLOOR);
    let reports = h.tick(next_wait + 2 * FLOOR as i64);
    let second = one_report(&reports, ALPHA, "budget");
    assert_ne!(second.incident_id, first.incident_id);
    assert_eq!(second.wait_command_id, "wait-command-second");
    assert!(second.evidence.contains("deadline budget: 20000 ms"));
}

#[test]
fn wait_budget_uses_twice_the_completion_p95_for_the_command_class() {
    let mut h = Harness::default();
    h.launch(ALPHA, 101, "env MODE=ci /opt/bin/tool now");
    h.tree(ALPHA, vec![process(101, 1, 'R', "", "tool")]);
    for (id, command, completed_ms) in [(2, "/bin/tool then", 3_000), (3, "tool old", 12_000), (4, "other unrelated", 300_000)] {
        let id = format!("bg{id}");
        h.records.push(Record {
            key: (ALPHA.into(), id.clone()),
            marker: format!("completed-{id}"),
            command: command.into(),
            live: false,
            completed_ms: Some(completed_ms),
            completed_at: None,
        });
    }
    // Heartbeats repeat the same completion records. Start the wait after
    // multiple updates so the reported sample count verifies deduplication.
    assert!(h.tick(0).is_empty());
    assert!(h.tick(SAMPLE_MS).is_empty());
    let wait_start = 2 * SAMPLE_MS;
    let budget = 24_000;
    for elapsed in [0, FLOOR, budget - 1] {
        h.wait(ALPHA, "with-history", elapsed);
        assert!(h.tick(wait_start + elapsed as i64).is_empty());
    }
    h.wait(ALPHA, "with-history", budget);
    let reports = h.tick(wait_start + budget as i64);
    assert_eq!(reports.len(), 1);
    let incident = one_report(&reports, ALPHA, "budget");
    assert_eq!(incident.stalled_since_ms, START + wait_start + budget as i64);
    assert!(incident.evidence.contains("Command class: tool; base budget: 24000 ms; history: 2 completions; p95: 12000 ms"));
}

/// Run on a real Linux kernel (also as an unprivileged UID): these are the
/// production held launcher, inherited marker, /proc sampler and adoption path.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_real_missing_follower_is_hung_before_and_after_adoption() {
    use c6_tools::{SessionTools, process_progress::SystemSampler};
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    struct Stop(Arc<SessionTools>, String);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.background.kill_by_user(&self.1);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let held = dir.path().join(ALPHA);
    let original = Arc::new(SessionTools::new(dir.path().to_owned()));
    original.background.set_held_dir(held.clone());
    let task =
        original.background.spawn("exec tail -F /synthetic-c6-nonexistent", dir.path(), true, &CancellationToken::new()).await.unwrap();
    let _stop = Stop(original.clone(), task.clone());
    let adopted = Arc::new(SessionTools::new(dir.path().to_owned()));
    adopted.background.set_held_dir(held);
    for tools in [original, adopted.clone()] {
        if Arc::ptr_eq(&tools, &adopted) {
            assert!(tools.background.adopt(&task));
        }
        let targets = tools.background.process_targets(ALPHA);
        assert_eq!(targets.len(), 1);
        let tree = c6_testkit::eventually("real sleeping follower and complete FD facts", async || {
            let snapshot = SystemSampler.sample(&targets);
            let tree = snapshot.trees.get(&key(ALPHA))?;
            (super::all_sleeping(tree) == Some(true) && tree.processes.iter().any(|p| p.missing_follow.is_some() && p.fds.is_some()))
                .then(|| tree.clone())
        })
        .await;
        // The held wrapper is our same-UID child even after adoption. Reading
        // its wait syscall is subject to the same ptrace permissions as pipe
        // and zombie classification; do not silently accept EACCES here.
        assert!(tree.processes.iter().any(|p| {
            std::fs::read_to_string(format!("/proc/{}/syscall", p.pid))
                .is_ok_and(|s| s.split_whitespace().next().is_some_and(|n| n.parse::<i64>().is_ok()))
        }));
        tools.background.subscriptions().subscribe(&task, "finished", std::time::Duration::from_secs(86400)).unwrap();
        let owners = HashMap::from([(
            ALPHA.into(),
            super::Owner { tools: tools.clone(), policy: Policy { sample_ms: 1, min_budget_ms: 600_000 }, ready: true },
        )]);
        let mut monitor = Monitor::default();
        assert!(monitor.observe(START, &owners, &SystemSampler).is_empty());
        let reports = c6_testkit::eventually("two real sleeping snapshots classify the follower", async || {
            let reports = monitor.observe(START + 1000, &owners, &SystemSampler);
            reports.get(ALPHA).is_some_and(|r| r.iter().any(|(_, p)| p.kind == "hung")).then_some(reports)
        })
        .await;
        let entries = &reports[ALPHA];
        assert_eq!(entries.len(), 1);
        let (marker, report) = &entries[0];
        assert_eq!(marker, &targets[0].marker);
        assert_eq!(report.task_id, task);
        assert_eq!(report.kind, "hung");
        assert!(report.evidence.contains("/synthetic-c6-nonexistent"));
        assert!(!report.wait_command_id.is_empty());
    }
}
