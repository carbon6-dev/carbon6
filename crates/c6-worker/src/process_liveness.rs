//! Track progress across samples, independently of the worker link and actor turns.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use c6_proto::ProcessLivenessIncident;
use c6_tools::SessionTools;
use c6_tools::process_progress::{self, LockBlocker, ProcessSampler, ProcessTarget, TaskKey, TaskObservation};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy)]
pub(crate) struct Policy {
    pub sample_ms: i64,
    pub stall_ms: i64,
    cpu_progress_permille: u32,
}

impl Policy {
    pub(crate) fn of(spec: &c6_proto::CreateSession) -> Self {
        Self {
            sample_ms: i64::from(spec.liveness_process_sample_seconds.unwrap_or(c6_api::DEFAULT_LIVENESS_PROCESS_SAMPLE_SECONDS).max(1))
                * 1000,
            stall_ms: i64::from(spec.liveness_process_stall_seconds.unwrap_or(c6_api::DEFAULT_LIVENESS_PROCESS_STALL_SECONDS).max(1))
                * 1000,
            cpu_progress_permille: spec
                .liveness_process_cpu_progress_permille
                .unwrap_or(c6_api::DEFAULT_LIVENESS_PROCESS_CPU_PROGRESS_PERMILLE)
                .clamp(1, 1000),
        }
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self::of(&c6_proto::CreateSession::default())
    }
}

pub(crate) struct Owner {
    pub tools: Arc<SessionTools>,
    pub policy: Policy,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Episode {
    id: String,
    deadlock: bool,
    since: i64,
    evidence: String,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Track {
    marker: String,
    sample: Option<TaskObservation>,
    #[serde(default)]
    counters: Counters,
    last_progress: i64,
    episode: Option<Episode>,
    // Never restore a scheduling deadline from another runtime's clock.
    #[serde(skip)]
    sampled_at: Option<i64>,
}

type Tracks = BTreeMap<TaskKey, Track>;
pub(crate) type Reports = HashMap<String, Vec<(String, ProcessLivenessIncident)>>;

pub(crate) struct Monitor {
    tracks: Tracks,
    saved: Vec<(TaskKey, Track)>,
    path: Option<PathBuf>,
}

fn increase(before: Option<u64>, after: Option<u64>) -> bool {
    matches!((before, after), (Some(before), Some(after)) if after > before)
}

// Ignore a handful of CPU ticks, and small metadata/polling I/O, even on a short interval.
const MIN_CPU_PROGRESS_NS: u64 = 30_000_000;
const MIN_IO_PROGRESS_BYTES: u64 = 4096;

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
struct Counters {
    cpu_ns: Option<u64>,
    io_bytes: Option<u64>,
}

impl Counters {
    fn observe(&mut self, before: Option<&TaskObservation>, after: Option<&TaskObservation>, reset: bool) {
        // A missing or reset counter cannot bridge a gap in observation.
        fn baseline(base: Option<u64>, before: Option<u64>, after: Option<u64>, reset: bool) -> Option<u64> {
            if !reset && matches!((before, after), (Some(a), Some(b)) if b >= a) { base.or(before) } else { after }
        }
        self.cpu_ns = baseline(self.cpu_ns, before.and_then(|s| s.cpu_ns), after.and_then(|s| s.cpu_ns), reset);
        self.io_bytes = baseline(self.io_bytes, before.and_then(|s| s.io_bytes), after.and_then(|s| s.io_bytes), reset);
    }
}

fn progressed(track: &Track, after: &TaskObservation, now: i64, policy: Policy) -> bool {
    let Some(before) = &track.sample else { return false };
    let elapsed_ms = now.saturating_sub(track.last_progress).max(0) as u128;
    let cpu_threshold_ns = (elapsed_ms * 1000 * u128::from(policy.cpu_progress_permille)).max(u128::from(MIN_CPU_PROGRESS_NS));
    fn delta(base: Option<u64>, before: Option<u64>, after: Option<u64>) -> u64 {
        match (before, after) {
            (Some(a), Some(b)) if b >= a => b.saturating_sub(base.unwrap_or(a)),
            _ => 0,
        }
    }
    u128::from(delta(track.counters.cpu_ns, before.cpu_ns, after.cpu_ns)) >= cpu_threshold_ns
        || delta(track.counters.io_bytes, before.io_bytes, after.io_bytes) >= MIN_IO_PROGRESS_BYTES
        || increase(before.output_bytes, after.output_bytes)
        || matches!((&before.live_pids, &after.live_pids), (Some(before), Some(after)) if before != after)
}

fn known(sample: &TaskObservation) -> bool {
    sample.live_pids.as_ref().is_some_and(|pids| !pids.is_empty())
        && (sample.cpu_ns.is_some() || sample.io_bytes.is_some() || sample.output_bytes.is_some())
}

fn checkpoint(path: &Path, active: &[(TaskKey, Track)]) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    serde_json::to_writer(&mut file, active)?;
    file.flush()?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

impl Monitor {
    pub(crate) fn open(path: PathBuf) -> Self {
        let saved: Vec<(TaskKey, Track)> =
            std::fs::read(&path).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default();
        Self { tracks: saved.iter().cloned().collect(), saved, path: Some(path) }
    }

    pub(crate) fn observe(&mut self, now: i64, owners: &HashMap<String, Owner>, sampler: &dyn ProcessSampler) -> Reports {
        let targets: Vec<_> = owners.iter().flat_map(|(id, owner)| owner.tools.background.process_targets(id)).collect();
        self.update(now, &targets, |owner| owners[owner].policy, sampler, |target, blockers| format_evidence(target, blockers, owners));
        self.persist();
        let mut reports = Reports::new();
        for ((owner, task), track) in &self.tracks {
            let Some(episode) = track.episode.as_ref().filter(|_| owners.contains_key(owner)) else { continue };
            reports.entry(owner.clone()).or_default().push((
                track.marker.clone(),
                ProcessLivenessIncident {
                    task_id: task.clone(),
                    incident_id: episode.id.clone(),
                    kind: if episode.deadlock { "deadlock" } else { "stall" }.into(),
                    stalled_since_ms: episode.since,
                    evidence: episode.evidence.clone(),
                },
            ));
        }
        reports
    }

    fn update(
        &mut self,
        now: i64,
        targets: &[ProcessTarget],
        policy: impl Fn(&str) -> Policy,
        sampler: &dyn ProcessSampler,
        evidence: impl Fn(&ProcessTarget, &[&LockBlocker]) -> String,
    ) {
        let targets_by_key: BTreeMap<_, _> = targets.iter().map(|t| ((t.owner.clone(), t.id.clone()), t)).collect();
        self.tracks.retain(|key, track| targets_by_key.get(key).is_some_and(|t| t.marker == track.marker));
        let due: BTreeSet<_> = targets_by_key
            .iter()
            .filter_map(|(key, t)| {
                self.tracks
                    .get(key)
                    .and_then(|track| track.sampled_at)
                    .is_none_or(|at| now.saturating_sub(at) >= policy(&t.owner).sample_ms)
                    .then_some(key.clone())
            })
            .collect();
        if due.is_empty() {
            return;
        }

        // One process-table/lock snapshot across realms: comparing independent
        // snapshots could create a cycle that did not actually coexist.
        let observed = sampler.sample(targets);
        let mut advancing: BTreeSet<_> = targets_by_key
            .iter()
            .filter(|(key, target)| {
                let sample = observed.tasks.get(*key).filter(|s| known(s));
                let old = self.tracks.get(*key);
                !observed.deadlocked_tasks.contains(*key)
                    && matches!((old, sample), (Some(a), Some(b)) if progressed(a, b, now, policy(&target.owner)))
            })
            .map(|(key, _)| key.clone())
            .collect();
        // A chain of waiters inherits movement from its active end, but a
        // waiter on a stationary or cyclic holder earns no such credit.
        loop {
            let mut changed = false;
            for edge in &observed.blockers {
                if !observed.deadlocked_tasks.contains(&edge.waiter) && advancing.contains(&edge.holder) {
                    changed |= advancing.insert(edge.waiter.clone());
                }
            }
            if !changed {
                break;
            }
        }

        for (key, target) in targets_by_key {
            let track = self.tracks.entry(key.clone()).or_insert_with(|| Track { marker: target.marker.clone(), ..Default::default() });
            if due.contains(&key) {
                track.sampled_at = Some(now);
            }
            let deadlock = observed.deadlocked_tasks.contains(&key);
            let sample = observed.tasks.get(&key).filter(|s| known(s));
            if !observed.locks_observed && track.episode.as_ref().is_some_and(|e| e.deadlock) {
                continue;
            }
            if !deadlock && sample.is_none() {
                // Do not accumulate a stall window while blind. Preserve an
                // already issued episode, but do not open one on missing data.
                if track.episode.is_none() {
                    track.last_progress = now;
                }
                track.sample = None;
                track.counters = Counters::default();
                continue;
            }
            let recovered = !deadlock && (advancing.contains(&key) || track.episode.as_ref().is_some_and(|e| e.deadlock));
            if recovered {
                track.episode = None;
                track.last_progress = now;
            }
            if track.sample.is_none() && track.episode.is_none() {
                track.last_progress = now;
            }
            track.counters.observe(track.sample.as_ref(), sample, recovered);
            track.sample = sample.cloned();
            let stall = due.contains(&key) && now.saturating_sub(track.last_progress) >= policy(&target.owner).stall_ms;
            if (deadlock || stall) && track.episode.as_ref().is_none_or(|e| deadlock && !e.deadlock) {
                let blockers: Vec<_> = observed
                    .blockers
                    .iter()
                    .filter(|edge| {
                        edge.waiter == key
                            || deadlock
                                && observed.deadlocked_tasks.contains(&edge.waiter)
                                && observed.deadlocked_tasks.contains(&edge.holder)
                    })
                    .collect();
                track.episode = Some(Episode {
                    id: uuid::Uuid::now_v7().to_string(),
                    deadlock,
                    since: if deadlock { now } else { track.last_progress },
                    evidence: evidence(target, &blockers),
                });
            }
        }
    }

    fn persist(&mut self) {
        let Some(path) = &self.path else { return };
        let active: Vec<_> = self
            .tracks
            .iter()
            .filter_map(|(key, track)| {
                let episode = track.episode.as_ref()?;
                let saved = self.saved.iter().find(|(saved_key, saved)| saved_key == key && saved.episode.as_ref() == Some(episode));
                Some(saved.cloned().unwrap_or_else(|| (key.clone(), Track { sampled_at: None, ..track.clone() })))
            })
            .collect();
        if self.saved != active {
            match checkpoint(path, &active) {
                Ok(()) => self.saved = active,
                Err(error) => tracing::warn!(%error, "could not checkpoint background process liveness"),
            }
        }
    }
}

fn format_evidence(target: &ProcessTarget, blockers: &[&LockBlocker], owners: &HashMap<String, Owner>) -> String {
    use std::fmt::Write;

    let background = &owners[&target.owner].tools.background;
    let evidence = process_progress::collect_evidence(background, &target.id);
    let mut text = format!("Task `{}`\nCommand: {}\n\nProcess tree (PID, parent PID, state, wait channel):", target.id, target.command);
    let mut todo: Vec<_> = evidence.processes.iter().rev().map(|p| (0, p)).collect();
    for _ in 0..80 {
        let Some((depth, p)) = todo.pop() else { break };
        let wait = evidence.waits.iter().find(|w| w.pid == p.pid);
        let state = wait.map_or('?', |w| w.state);
        let channel = wait.and_then(|w| w.wchan.as_deref()).unwrap_or("unknown");
        let _ = write!(text, "\n{}{} {} {} {} {}", "  ".repeat(depth), p.pid, p.ppid, state, channel, p.command);
        todo.extend(p.children.iter().rev().map(|child| (depth + 1, child)));
    }
    if evidence.processes.is_empty() {
        text.push_str("\nUnavailable");
    }
    if !todo.is_empty() {
        text.push_str("\n…");
    }
    for (pid, path) in evidence.missing_follow_paths.iter().take(5) {
        let _ = write!(text, "\nPID {pid} follows {path}, which does not exist");
    }
    for edge in blockers.iter().take(40) {
        let mut lock = owners.get(&edge.holder.0).map_or_else(
            || edge.lock.to_string(),
            |owner| process_progress::lock_label(&owner.tools.background, &edge.holder.1, edge.holder_pid, edge.lock),
        );
        if lock == edge.lock.to_string()
            && let Some(owner) = owners.get(&edge.waiter.0)
        {
            lock = process_progress::lock_label(&owner.tools.background, &edge.waiter.1, edge.waiter_pid, edge.lock);
        }
        let _ = write!(
            text,
            "\nLock {lock}: PID {} ({}/{}) waits on PID {} ({}/{})",
            edge.waiter_pid, edge.waiter.0, edge.waiter.1, edge.holder_pid, edge.holder.0, edge.holder.1
        );
    }
    let tail = evidence.output_tail.as_ref().map_or(evidence.captured_tail.as_str(), |file| file.text.as_str());
    let tail = &tail[tail.ceil_char_boundary(tail.len().saturating_sub(4096))..];
    let _ = write!(text, "\n\nOutput tail:\n{}", if tail.is_empty() { "(no captured output)" } else { tail });
    text.truncate(text.floor_char_boundary(16 * 1024));
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_tools::process_progress::{LockFile, Observation};

    struct Fake(Observation);

    impl ProcessSampler for Fake {
        fn sample(&self, _: &[ProcessTarget]) -> Observation {
            self.0.clone()
        }
    }

    fn target(owner: &str) -> ProcessTarget {
        ProcessTarget { owner: owner.into(), id: "bg1".into(), command: "work".into(), pgid: 17, marker: owner.into(), output: None }
    }

    fn key(target: &ProcessTarget) -> TaskKey {
        (target.owner.clone(), target.id.clone())
    }

    fn sample(cpu: u64) -> TaskObservation {
        TaskObservation { cpu_ns: Some(cpu), io_bytes: Some(20), output_bytes: Some(30), live_pids: Some(vec![17, 18]) }
    }

    fn tick(monitor: &mut Monitor, now: i64, targets: &[ProcessTarget], observation: &Fake) {
        monitor.update(
            now,
            targets,
            |_| Policy { sample_ms: 10, stall_ms: 100, ..Policy::default() },
            observation,
            |_, edges| format!("{} locks", edges.len()),
        );
    }

    fn monitor() -> Monitor {
        Monitor { tracks: Tracks::new(), saved: Vec::new(), path: None }
    }

    #[test]
    fn progress_counts_meaningful_signals_but_not_a_missing_counter() {
        let before = sample(10);
        let track = Track { sample: Some(before.clone()), ..Track::default() };
        let moves = |after: &TaskObservation| progressed(&track, after, 30_000, Policy::default());
        assert!(!moves(&before));
        assert!(!moves(&sample(10 + 149_999_999)));
        assert!(moves(&sample(10 + 150_000_000)));
        assert!(!moves(&TaskObservation { io_bytes: Some(21), ..before.clone() }));
        assert!(moves(&TaskObservation { io_bytes: Some(20 + 4096), ..before.clone() }));
        assert!(moves(&TaskObservation { output_bytes: Some(31), ..before.clone() }));
        assert!(moves(&TaskObservation { live_pids: Some(vec![17]), ..before.clone() }));
        assert!(!moves(&TaskObservation { io_bytes: None, ..before.clone() }));
        let policy = Policy::of(&c6_proto::CreateSession { liveness_process_cpu_progress_permille: Some(20), ..Default::default() });
        assert!(!progressed(&track, &sample(10 + 150_000_000), 30_000, policy));
        assert!(progressed(&track, &sample(10 + 600_000_000), 30_000, policy));
    }

    #[test]
    fn sparse_waiter_ticks_and_metadata_io_do_not_prevent_a_stall() {
        let target = target("waiter");
        let key = key(&target);
        let mut monitor = monitor();
        let mut fake = Fake(Observation::default());
        for i in 0..=20 {
            fake.0
                .tasks
                .insert(key.clone(), TaskObservation { io_bytes: Some(i / 4 * 128), output_bytes: Some(0), ..sample(i / 4 * 10_000_000) });
            monitor.update(i as i64 * 30_000, std::slice::from_ref(&target), |_| Policy::default(), &fake, |_, _| String::new());
            assert_eq!(monitor.tracks[&key].episode.is_some(), i == 20);
        }
    }

    #[test]
    fn compile_like_cpu_keeps_the_task_live() {
        let target = target("compiler");
        let key = key(&target);
        let mut monitor = monitor();
        let mut fake = Fake(Observation::default());
        for i in 0..=40 {
            fake.0.tasks.insert(key.clone(), sample(i * 20_000_000_000));
            let now = i as i64 * 30_000;
            monitor.update(now, std::slice::from_ref(&target), |_| Policy::default(), &fake, |_, _| String::new());
            assert_eq!(monitor.tracks[&key].last_progress, now);
            assert!(monitor.tracks[&key].episode.is_none());
        }
    }

    #[test]
    fn slow_but_meaningful_cpu_or_io_accumulates_between_samples() {
        let target = target("trickle");
        let key = key(&target);
        for use_cpu in [true, false] {
            let mut monitor = monitor();
            let mut fake = Fake(Observation::default());
            let policy = Policy { sample_ms: 1_000, stall_ms: 6_000, ..Policy::default() };
            for i in 0..=18 {
                fake.0.tasks.insert(
                    key.clone(),
                    if use_cpu {
                        sample(i * 6_000_000) // 0.6% of a core; needs five samples to clear the CPU floor.
                    } else {
                        TaskObservation { io_bytes: Some(i * 1024), ..sample(0) }
                    },
                );
                let now = i as i64 * 1_000;
                monitor.update(now, std::slice::from_ref(&target), |_| policy, &fake, |_, _| String::new());
                let progress_interval = if use_cpu { 5_000 } else { 4_000 };
                assert_eq!(monitor.tracks[&key].last_progress, now - now % progress_interval);
                assert!(monitor.tracks[&key].episode.is_none());
            }
        }
    }

    #[test]
    fn stall_is_one_episode_until_progress_then_rearms() {
        let target = target("child");
        let key = key(&target);
        let targets = [target];
        let mut monitor = monitor();
        let mut fake = Fake(Observation::default());
        tick(&mut monitor, 0, &targets, &fake);
        tick(&mut monitor, 300, &targets, &fake);
        assert!(monitor.tracks[&key].episode.is_none(), "unknown is not stalled");
        fake.0.tasks.insert(key.clone(), sample(1));
        tick(&mut monitor, 400, &targets, &fake);
        tick(&mut monitor, 490, &targets, &fake);
        assert!(monitor.tracks[&key].episode.is_none());
        tick(&mut monitor, 500, &targets, &fake);
        let first = monitor.tracks[&key].episode.clone().unwrap();
        assert_eq!(first.since, 400);
        tick(&mut monitor, 600, &targets, &fake);
        assert_eq!(monitor.tracks[&key].episode.as_ref(), Some(&first));
        fake.0.tasks.insert(key.clone(), sample(1 + MIN_CPU_PROGRESS_NS));
        tick(&mut monitor, 610, &targets, &fake);
        assert!(monitor.tracks[&key].episode.is_none());
        tick(&mut monitor, 710, &targets, &fake);
        assert_ne!(monitor.tracks[&key].episode.as_ref().unwrap().id, first.id);
        tick(&mut monitor, 720, &[], &fake);
        assert!(monitor.tracks.is_empty());
    }

    #[test]
    fn a_surviving_task_retains_its_episode_after_reopening_the_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("process-liveness.json");
        let mut monitor = Monitor::open(path.clone());
        let targets = [target("owner")];
        let key = key(&targets[0]);
        let fake = Fake(Observation { tasks: [(key.clone(), sample(1))].into(), ..Default::default() });
        tick(&mut monitor, 0, &targets, &fake);
        tick(&mut monitor, 100, &targets, &fake);
        monitor.persist();
        let before = monitor.tracks[&key].episode.clone().unwrap();
        let mut reopened = Monitor::open(path);
        tick(&mut reopened, 200, &targets, &fake);
        assert_eq!(reopened.tracks[&key].episode.as_ref(), Some(&before));
    }

    #[test]
    fn a_lock_wait_inherits_holder_progress_but_a_cycle_does_not() {
        let targets = [target("waiter"), target("holder")];
        let (waiter, holder) = (key(&targets[0]), key(&targets[1]));
        let mut monitor = monitor();
        let mut fake = Fake(Observation {
            tasks: [(waiter.clone(), sample(0)), (holder.clone(), sample(0))].into(),
            blockers: vec![LockBlocker {
                waiter: waiter.clone(),
                holder: holder.clone(),
                waiter_pid: 17,
                holder_pid: 19,
                lock: LockFile { major: 0, minor: 1, inode: 100 },
            }],
            ..Default::default()
        });
        tick(&mut monitor, 0, &targets, &fake);
        fake.0.tasks.insert(holder.clone(), sample(MIN_CPU_PROGRESS_NS));
        tick(&mut monitor, 100, &targets, &fake);
        assert!(monitor.tracks[&waiter].episode.is_none());
        tick(&mut monitor, 200, &targets, &fake);
        let stall = monitor.tracks[&waiter].episode.as_ref().unwrap();
        assert!(!stall.deadlock);
        assert_eq!(stall.evidence, "1 locks");
        fake.0.deadlocked_tasks = [waiter.clone(), holder].into();
        tick(&mut monitor, 210, &targets, &fake);
        assert!(monitor.tracks[&waiter].episode.as_ref().unwrap().deadlock);
    }
}
