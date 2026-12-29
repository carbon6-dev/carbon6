//! Worker-local observations. Counters are evidence, never a liveness input.

mod budget;
#[cfg(test)]
mod faults;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use c6_proto::ProcessLivenessIncident;
use c6_tools::process_progress::{Observation, ProcessSampler, ProcessTarget, TaskKey, TreeSnapshot};
use c6_tools::{Background, SessionTools};
use serde::{Deserialize, Serialize};

use budget::{Basis, History, command_class};

#[derive(Clone, Copy)]
pub(crate) struct Policy {
    sample_ms: i64,
    min_budget_ms: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self::of(&c6_proto::CreateSession::default())
    }
}

impl Policy {
    pub(crate) fn of(spec: &c6_proto::CreateSession) -> Self {
        Self {
            sample_ms: i64::from(spec.liveness_process_sample_seconds.unwrap_or(c6_api::DEFAULT_LIVENESS_PROCESS_SAMPLE_SECONDS).max(1))
                * 1000,
            min_budget_ms: u64::from(spec.liveness_process_stall_seconds.unwrap_or(c6_api::DEFAULT_LIVENESS_PROCESS_STALL_SECONDS).max(1))
                * 1000,
        }
    }
}

pub(crate) struct Owner {
    pub tools: Arc<SessionTools>,
    pub policy: Policy,
    pub ready: bool,
}

/// The opaque marker scopes task episodes to one launch, even if its ID is reused.
pub(crate) type Reports = HashMap<String, Vec<(String, ProcessLivenessIncident)>>;
type OrphanKey = (String, i32, u64);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Episode {
    id: String,
    kind: String,
    since: i64,
    evidence: String,
    #[serde(default)]
    wait_registration: String,
}

impl Episode {
    fn new(kind: &str, since: i64, evidence: String) -> Self {
        Self { id: uuid::Uuid::now_v7().to_string(), kind: kind.into(), since, evidence, wait_registration: String::new() }
    }

    fn report(&self, task_id: &str) -> ProcessLivenessIncident {
        ProcessLivenessIncident {
            task_id: task_id.into(),
            incident_id: self.id.clone(),
            kind: self.kind.clone(),
            stalled_since_ms: self.since,
            evidence: self.evidence.clone(),
            wait_command_id: String::new(),
        }
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Track {
    #[serde(skip)]
    progress_generation: u64,
    marker: String,
    hung: Option<Episode>,
    budget: Option<Episode>,
    #[serde(skip)]
    sampled_at: Option<i64>,
    #[serde(skip)]
    sleeping: bool,
    #[serde(skip)]
    wait: Option<BudgetWait>,
}

#[derive(Clone, PartialEq)]
struct BudgetWait {
    id: String,
    command_id: String,
    basis: Basis,
    next_ms: u64,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Mark {
    key: TaskKey,
    recorded_completion: bool,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Saved {
    tasks: Vec<(TaskKey, Track)>,
    marks: BTreeMap<String, Mark>,
    orphans: Vec<(OrphanKey, Episode)>,
    history: History,
}

#[derive(Default)]
pub(crate) struct Monitor {
    tasks: BTreeMap<TaskKey, Track>,
    marks: BTreeMap<String, Mark>,
    orphans: BTreeMap<OrphanKey, Episode>,
    history: History,
    saved: Saved,
    path: Option<PathBuf>,
    orphan_sampled_at: Option<i64>,
}

struct Registration {
    expected_seconds: Option<u64>,
    id: String,
    command_id: String,
    marker: String,
    elapsed_ms: u64,
}

struct Record {
    key: TaskKey,
    marker: String,
    command: String,
    live: bool,
    completed_ms: Option<u64>,
    completed_at: Option<std::time::Instant>,
}

fn all_sleeping(tree: &TreeSnapshot) -> Option<bool> {
    let mut live = tree.processes.iter().filter(|p| !matches!(p.state, 'Z' | 'X' | 'x')).peekable();
    live.peek()?;
    if live.clone().any(|p| !matches!(p.state, 'S' | 'R' | 'D' | 'T' | 't' | 'I' | 'P' | 'W')) {
        return None;
    }
    Some(live.all(|p| p.state == 'S'))
}

/// Called only with two consecutive, affirmative all-S observations.
fn structural_reason(tree: &TreeSnapshot, self_or_cycle: bool) -> Option<String> {
    if self_or_cycle {
        return Some("Observed a lock self-deadlock or dependency cycle.".into());
    }
    let live: Vec<_> = tree.processes.iter().filter(|p| p.state == 'S').collect();
    for p in &live {
        if let Some(pipe) = p.dead_pipe {
            return Some(format!("PID {} is blocked reading pipe:[{pipe}], with no observed live writer.", p.pid));
        }
        if let Some(zombie) = p.zombie_child {
            return Some(format!("PID {} is waiting with unreaped zombie child PID {zombie}.", p.pid));
        }
        if let Some(path) = &p.missing_follow {
            return Some(format!("PID {} follows {path}, which does not exist.", p.pid));
        }
    }
    // No work-capable leaf: each leaf is in a kernel sleep and any
    // intermediary is waiting on its children. All FD inventories must be known.
    if !live.is_empty()
        && live.iter().all(|p| {
            p.children_complete
                && p.fds.as_ref().is_some_and(|fds| !fds.has_socket && !fds.has_writable_regular)
                && if live.iter().any(|child| child.ppid == p.pid) {
                    matches!(p.wchan.as_deref(), Some("do_wait" | "kernel_wait4" | "__do_wait"))
                } else {
                    matches!(p.wchan.as_deref(), Some("hrtimer_nanosleep" | "do_nanosleep"))
                }
        })
    {
        return Some("Only sleeping leaves and their waiting parents; no open sockets or writable regular files.".into());
    }
    None
}

fn task_evidence(target: &ProcessTarget, observed: &Observation, reason: &str) -> String {
    let key = (target.owner.clone(), target.id.clone());
    let mut text =
        format!("Task `{}`\nCommand: {}\n{reason}\n\nProcess tree (PID, parent PID, state, wait channel):", target.id, target.command);
    if let Some(tree) = observed.trees.get(&key) {
        for p in tree.processes.iter().take(80) {
            let _ = write!(text, "\n{} {} {} {} {}", p.pid, p.ppid, p.state, p.wchan.as_deref().unwrap_or("unknown"), p.command);
        }
    } else {
        text.push_str("\nUnavailable");
    }
    for b in observed.blockers.iter().filter(|b| b.waiter == key || b.holder == key).take(20) {
        let _ = write!(text, "\nLock {}: PID {} waits on PID {}", b.lock, b.waiter_pid, b.holder_pid);
    }
    if let Some(counters) = observed.tasks.get(&key) {
        let _ = write!(
            text,
            "\nMeasured CPU ns: {:?}; storage I/O bytes: {:?}; output bytes: {:?}",
            counters.cpu_ns, counters.io_bytes, counters.output_bytes
        );
    }
    text.truncate(text.floor_char_boundary(16 * 1024));
    text
}

fn checkpoint(path: &Path, state: &Saved) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    serde_json::to_writer(&mut file, state)?;
    file.flush()?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

impl Monitor {
    pub(crate) fn open(path: PathBuf) -> Self {
        // Legacy rate-based stall episodes are deliberately not restored.
        let saved: Saved = std::fs::read(&path).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default();
        Self {
            tasks: saved.tasks.iter().cloned().collect(),
            marks: saved.marks.clone(),
            orphans: saved.orphans.iter().cloned().collect(),
            history: saved.history.clone(),
            saved,
            path: Some(path),
            orphan_sampled_at: None,
        }
    }

    pub(crate) fn observe(&mut self, now: i64, owners: &HashMap<String, Owner>, sampler: &dyn ProcessSampler) -> Reports {
        let mut records = Vec::new();
        let mut targets = Vec::new();
        let mut waits = BTreeMap::new();
        let mut policies = BTreeMap::new();
        for (owner, actor) in owners.iter().filter(|(_, actor)| actor.ready) {
            let background = &actor.tools.background;
            policies.insert(owner.clone(), actor.policy);
            records.extend(background.process_records().into_iter().map(|r| Record {
                key: (owner.clone(), r.id),
                marker: r.marker,
                command: r.command,
                live: r.live,
                completed_ms: r.completed_ms,
                completed_at: r.completed_at,
            }));
            targets.extend(background.process_targets(owner));
            waits.extend(background.process_waits().into_iter().map(|w| {
                (
                    (owner.clone(), w.task_id),
                    Registration {
                        id: w.id,
                        command_id: w.command_id,
                        marker: w.marker,
                        elapsed_ms: w.elapsed_ms,
                        expected_seconds: w.expected_seconds,
                    },
                )
            }));
        }
        self.update(now, &policies, &records, &targets, &waits, sampler, |owner, text| owners[owner].tools.secrets().redact(text));
        self.persist();
        self.reports(&policies)
    }

    #[allow(clippy::too_many_arguments)]
    fn update(
        &mut self,
        now: i64,
        policies: &BTreeMap<String, Policy>,
        records: &[Record],
        targets: &[ProcessTarget],
        waits: &BTreeMap<TaskKey, Registration>,
        sampler: &dyn ProcessSampler,
        redact: impl Fn(&str, &str) -> String,
    ) {
        let by_key: BTreeMap<_, _> = targets.iter().map(|t| ((t.owner.clone(), t.id.clone()), t)).collect();
        self.tasks.retain(|key, t| !policies.contains_key(&key.0) || by_key.get(key).is_some_and(|target| t.marker == target.marker));
        let mut ordered: Vec<_> = records.iter().collect();
        ordered.sort_unstable_by(|a, b| a.completed_at.cmp(&b.completed_at).then_with(|| a.marker.cmp(&b.marker)));
        for record in ordered {
            let mark =
                self.marks.entry(record.marker.clone()).or_insert_with(|| Mark { key: record.key.clone(), recorded_completion: false });
            if !mark.recorded_completion
                && let Some(ms) = record.completed_ms
            {
                self.history.record(&command_class(&record.command), ms);
                mark.recorded_completion = true;
            }
        }
        for (key, target) in &by_key {
            let track = self.tasks.entry(key.clone()).or_insert_with(|| Track { marker: target.marker.clone(), ..Default::default() });
            if let Some(wait) = waits.get(key).filter(|w| w.marker == target.marker) {
                if track.wait.as_ref().is_none_or(|old| old.id != wait.id) {
                    let class = command_class(&target.command);
                    let minimum = policies[&key.0].min_budget_ms.max(wait.expected_seconds.unwrap_or_default().saturating_mul(1000));
                    let basis = self.history.budget(&class, minimum);
                    // After a notice the next explicit wait gets at least double its budget.
                    let next_ms = if track.budget.is_some() { basis.budget_ms.saturating_mul(2) } else { basis.budget_ms };
                    track.wait = Some(BudgetWait { id: wait.id.clone(), command_id: wait.command_id.clone(), basis, next_ms });
                    track.sleeping = false;
                }
            } else {
                track.wait = None;
            }
        }
        let due: BTreeSet<_> = by_key
            .keys()
            .filter(|key| {
                let t = &self.tasks[*key];
                let deadline = waits.get(*key).zip(t.wait.as_ref()).is_some_and(|(w, b)| w.elapsed_ms >= b.next_ms);
                deadline || t.sampled_at.is_none_or(|at| now.saturating_sub(at) >= policies[&key.0].sample_ms)
            })
            .cloned()
            .collect();
        // Also sample with no live target: that is precisely when detached
        // descendants of ended tasks would otherwise become invisible.
        let scan_orphans = !policies.is_empty() && self.orphan_scan_due(now, policies);
        if due.is_empty() && !scan_orphans {
            return;
        }
        let markers = self.marks.keys().cloned().collect();
        let observed = sampler.sample_with_markers(targets, &markers);
        if scan_orphans {
            self.update_orphans(now, policies, records, targets, &observed, &redact);
        }
        for key in due {
            let target = by_key[&key];
            let track = self.tasks.get_mut(&key).unwrap();
            let sample_due = track.sampled_at.is_none_or(|at| now.saturating_sub(at) >= policies[&key.0].sample_ms);
            if sample_due {
                track.sampled_at = Some(now);
                let tree = observed.trees.get(&key);
                let advanced = target.progress_generation != track.progress_generation;
                track.progress_generation = target.progress_generation;
                let sleeping = tree.and_then(all_sleeping);
                let reason = tree
                    .filter(|_| sleeping == Some(true))
                    .and_then(|tree| structural_reason(tree, observed.deadlocked_tasks.contains(&key)));
                if advanced || sleeping == Some(false) || (sleeping == Some(true) && reason.is_none()) {
                    track.hung = None;
                }
                if !advanced
                    && track.sleeping
                    && track.hung.is_none()
                    && let Some(wait) = &track.wait
                    && let Some(reason) = reason
                {
                    let text = task_evidence(target, &observed, &reason);
                    track.hung = Some(Episode { wait_registration: wait.id.clone(), ..Episode::new("hung", now, redact(&key.0, &text)) });
                }
                track.sleeping = !advanced && sleeping == Some(true) && track.wait.is_some();
            }
            if let Some((wait, budget)) = waits.get(&key).zip(track.wait.as_mut())
                && wait.elapsed_ms >= budget.next_ms
            {
                let declaration = wait.expected_seconds.map_or_else(String::new, |s| format!("; declared {s} s"));
                let reason = format!(
                    "Elapsed wait: {} ms; deadline budget: {} ms{declaration}. Command class: {}; base budget: {} ms; history: {} completions; p95: {}. History key: {}.",
                    wait.elapsed_ms,
                    budget.next_ms,
                    command_class(&target.command),
                    budget.basis.budget_ms,
                    budget.basis.samples,
                    budget.basis.p95_ms.map_or("unavailable".into(), |ms| format!("{ms} ms")),
                    budget.basis.class
                );
                let text = task_evidence(target, &observed, &reason);
                track.budget = Some(Episode { wait_registration: wait.id.clone(), ..Episode::new("budget", now, redact(&key.0, &text)) });
                budget.next_ms = wait.elapsed_ms.saturating_add(budget.basis.budget_ms.saturating_mul(2));
            }
        }
    }

    fn orphan_scan_due(&self, now: i64, policies: &BTreeMap<String, Policy>) -> bool {
        let interval = policies.values().map(|p| p.sample_ms).min().unwrap_or(30_000);
        self.orphan_sampled_at.is_none_or(|at| now.saturating_sub(at) >= interval)
    }

    fn update_orphans(
        &mut self,
        now: i64,
        policies: &BTreeMap<String, Policy>,
        records: &[Record],
        targets: &[ProcessTarget],
        observed: &Observation,
        redact: &impl Fn(&str, &str) -> String,
    ) {
        self.orphan_sampled_at = Some(now);
        let Some(marked) = &observed.marked else { return };
        let live: BTreeSet<_> =
            records.iter().filter(|r| r.live).map(|r| r.marker.as_str()).chain(targets.iter().map(|t| t.marker.as_str())).collect();
        let mut current = BTreeSet::new();
        for p in marked {
            let Some(mark) = self.marks.get(&p.marker) else {
                // A held marker can survive a worker crash before the first
                // sample. Give an in-flight spawn one scan to register itself.
                if let Some(owner) = Background::process_marker_owner(&p.marker)
                    && policies.contains_key(&owner)
                    && let Some((_, task)) = p.marker.rsplit_once('-')
                    && task.strip_prefix("bg").and_then(|n| n.parse::<u64>().ok()).is_some()
                {
                    self.marks.insert(p.marker.clone(), Mark { key: (owner, task.into()), recorded_completion: false });
                }
                continue;
            };
            let (owner, task) = &mark.key;
            if !policies.contains_key(owner) || live.contains(p.marker.as_str()) {
                continue;
            }
            let key = (p.marker.clone(), p.pid, p.start_id);
            current.insert(key.clone());
            self.orphans.entry(key).or_insert_with(|| {
                let start = chrono::DateTime::from_timestamp_millis(p.start_time_ms)
                    .map_or_else(|| p.start_time_ms.to_string(), |t| t.to_rfc3339());
                let evidence = format!(
                    "PID {}\nCommand: {}\nStarted: {start}\nTask `{task}` ended or is no longer live in this session.",
                    p.pid, p.command
                );
                Episode::new("orphan", now, redact(owner, &evidence))
            });
        }
        self.orphans.retain(|key, _| current.contains(key) || self.marks.get(&key.0).is_some_and(|m| !policies.contains_key(&m.key.0)));
        let observed_markers: BTreeSet<_> =
            marked.iter().map(|p| p.marker.as_str()).chain(records.iter().map(|r| r.marker.as_str())).collect();
        self.marks.retain(|marker, m| observed_markers.contains(marker.as_str()) || !policies.contains_key(&m.key.0));
    }

    fn reports(&self, policies: &BTreeMap<String, Policy>) -> Reports {
        let mut reports = Reports::new();
        for ((owner, task), track) in &self.tasks {
            if !policies.contains_key(owner) {
                continue;
            }
            for episode in track.budget.iter().chain(track.hung.iter()) {
                let mut report = episode.report(task);
                if let Some(wait) = track.wait.as_ref().filter(|w| w.id == episode.wait_registration) {
                    report.wait_command_id.clone_from(&wait.command_id);
                }
                reports.entry(owner.clone()).or_default().push((track.marker.clone(), report));
            }
        }
        for ((marker, _, _), episode) in &self.orphans {
            if let Some(mark) = self.marks.get(marker)
                && policies.contains_key(&mark.key.0)
            {
                reports.entry(mark.key.0.clone()).or_default().push((marker.clone(), episode.report(&mark.key.1)));
            }
        }
        reports
    }

    fn persist(&mut self) {
        let Some(path) = &self.path else { return };
        let tasks = self
            .tasks
            .iter()
            .filter(|(_, t)| t.hung.is_some() || t.budget.is_some())
            .map(|(key, t)| (key.clone(), Track { sampled_at: None, sleeping: false, wait: None, ..t.clone() }))
            .collect();
        let state = Saved {
            tasks,
            marks: self.marks.clone(),
            orphans: self.orphans.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            history: self.history.clone(),
        };
        if self.saved != state {
            match checkpoint(path, &state) {
                Ok(()) => self.saved = state,
                Err(error) => tracing::warn!(%error, "could not checkpoint background process liveness"),
            }
        }
    }
}
