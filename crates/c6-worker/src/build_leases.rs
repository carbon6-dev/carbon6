//! Worker-local, deterministic admission for explicitly classified commands.
//! No command names are built in. Namespace identity is canonical filesystem
//! identity, not the spelling of a directory in a shell command.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use c6_api::machines::{MachineBuildLease, MachineSample};
use c6_tools::{CommandLease, CommandScheduler, CommandTicket};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub patterns: Vec<Pattern>,
    pub cores_per_slot: usize,
    pub memory_per_slot: u64,
    pub disk_per_slot: u64,
    pub memory_reserve: u64,
    pub disk_reserve: u64,
    pub warning_percent: f64,
    pub warning_bytes: u64,
    pub critical_percent: f64,
    pub forecast_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            patterns: Vec::new(),
            cores_per_slot: 2,
            memory_per_slot: 4 * GIB,
            disk_per_slot: 8 * GIB,
            memory_reserve: 2 * GIB,
            disk_reserve: 2 * GIB,
            warning_percent: 15.0,
            warning_bytes: 30 * GIB,
            critical_percent: 5.0,
            forecast_secs: 120,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pattern {
    pub command: String,
    /// Absolute target/cache directory. Omitted: use the command's cwd.
    pub namespace: Option<PathBuf>,
}

impl Config {
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.patterns.len() <= 128, "too many command patterns");
        anyhow::ensure!(self.cores_per_slot > 0 && self.memory_per_slot > 0 && self.disk_per_slot > 0, "slot budgets must be positive");
        anyhow::ensure!(
            self.warning_percent.is_finite()
                && self.critical_percent.is_finite()
                && (0.0..=100.0).contains(&self.warning_percent)
                && (0.0..=self.warning_percent).contains(&self.critical_percent),
            "invalid resource thresholds"
        );
        anyhow::ensure!(self.forecast_secs <= 3600, "forecast horizon must not exceed one hour");
        for pattern in &self.patterns {
            anyhow::ensure!(pattern.command.len() <= 4096, "command pattern too long");
            regex::Regex::new(&pattern.command)?;
            if let Some(path) = &pattern.namespace {
                anyhow::ensure!(path.is_absolute(), "namespace must be absolute");
            }
        }
        Ok(())
    }
}

/// The contract integration can supply an explicit namespace here later;
/// settings remain the only implicit command classifier.
pub(crate) fn classify(command: &str, cwd: &Path, config: &Config, contract_namespace: Option<&Path>) -> Option<String> {
    let namespace = contract_namespace.or_else(|| {
        config
            .patterns
            .iter()
            .find(|p| regex::Regex::new(&p.command).is_ok_and(|re| re.is_match(command)))
            .map(|p| p.namespace.as_deref().unwrap_or(cwd))
    })?;
    // Fail closed on unresolved identities: the caller uses a deliberately
    // shared unresolved namespace, never a second independently usable lock.
    Some(namespace_identity(namespace).unwrap_or_else(|| "unresolved namespace".into()))
}

fn namespace_identity(path: &Path) -> Option<String> {
    if !path.is_absolute() || path.components().any(|p| matches!(p, std::path::Component::ParentDir | std::path::Component::CurDir)) {
        return None;
    }
    let mut suffix = Vec::new();
    let mut ancestor = path;
    loop {
        match ancestor.canonicalize() {
            Ok(mut resolved) => {
                for part in suffix.into_iter().rev() {
                    resolved.push(part);
                }
                return Some(resolved.to_string_lossy().into_owned());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // An existing dangling symlink has an unknown final identity.
                if std::fs::symlink_metadata(ancestor).is_ok() {
                    return None;
                }
                suffix.push(ancestor.file_name()?.to_owned());
                ancestor = ancestor.parent()?;
            }
            Err(_) => return None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Estimate {
    memory: u64,
    disk: u64,
    duration_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
    id: u64,
    session_id: String,
    command: String,
    namespace: String,
    since_ms: i64,
    pgid: Option<i32>,
    memory: u64,
    disk: u64,
    initial_free: Option<u64>,
    peak_memory: u64,
    peak_disk: u64,
}

impl Entry {
    fn key(&self) -> String {
        // JSON tuple avoids separator collisions in arbitrary commands/paths.
        serde_json::to_string(&(&self.command, &self.namespace)).unwrap_or_default()
    }

    fn view(&self, position: usize, sample: &MachineSample) -> MachineBuildLease {
        MachineBuildLease {
            session_id: self.session_id.clone(),
            command: self.command.clone(),
            namespace: self.namespace.clone(),
            since_ms: self.since_ms,
            queued: position > 0,
            position,
            disk_headroom_unknown: disk_for(sample, Path::new(&self.namespace)).is_none(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    active: BTreeMap<u64, Entry>,
    estimates: BTreeMap<String, Estimate>,
}

struct State {
    config: Config,
    saved: Saved,
    queue: VecDeque<Entry>,
    next: u64,
    sample: Option<MachineSample>,
    slots: usize,
    critical: bool,
    storage_fault: bool,
    config_fault: bool,
}

pub(crate) struct Manager {
    redactors: Mutex<BTreeMap<String, c6_tools::Secrets>>,
    roles: Mutex<BTreeMap<String, c6_api::topology::Role>>,
    state: Mutex<State>,
    changed: Notify,
    directory: PathBuf,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    worker_label: Mutex<String>,
}

impl Manager {
    pub(crate) fn open(directory: &Path) -> Arc<Self> {
        Self::with_clock(directory, Arc::new(c6_core::now_ms))
    }

    fn with_clock(directory: &Path, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Arc<Self> {
        let configured = (|| -> anyhow::Result<Config> {
            match std::fs::read(directory.join("build-slots.json")) {
                Ok(bytes) => {
                    let config: Config = serde_json::from_slice(&bytes)?;
                    config.validate()?;
                    Ok(config)
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
                Err(error) => Err(error.into()),
            }
        })();
        let config_fault = configured.is_err();
        if let Err(error) = &configured {
            tracing::error!(%error, "build slot settings are unreadable; shell admission remains closed");
        }
        let config = configured.unwrap_or_default();
        let recovered = match std::fs::read(directory.join("build-leases.json")) {
            Ok(bytes) => serde_json::from_slice::<Saved>(&bytes).map_err(std::io::Error::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
            Err(error) => Err(error),
        };
        let storage_fault = recovered.is_err();
        if let Err(error) = &recovered {
            tracing::error!(%error, "build lease recovery failed; admission remains closed");
        }
        let saved = recovered.unwrap_or_default();
        let next = saved.active.keys().next_back().copied().unwrap_or(0) + 1;
        Arc::new(Self {
            redactors: Mutex::default(),
            roles: Mutex::default(),
            state: Mutex::new(State {
                config,
                saved,
                next,
                queue: VecDeque::new(),
                sample: None,
                slots: 0,
                critical: false,
                storage_fault,
                config_fault,
            }),
            changed: Notify::new(),
            directory: directory.to_owned(),
            clock,
            worker_label: Mutex::new("worker".into()),
        })
    }

    pub(crate) fn config(&self) -> Config {
        self.state.lock().unwrap().config.clone()
    }

    pub(crate) fn register_secrets(&self, session: &str, secrets: c6_tools::Secrets) {
        self.redactors.lock().unwrap().insert(session.into(), secrets);
    }

    /// Replace policy in place. Existing Bash schedulers and native hook
    /// requests look this up per command, not when the actor/process starts.
    pub(crate) fn register_role(&self, session: &str, role: c6_api::topology::Role) {
        self.roles.lock().unwrap().insert(session.into(), role);
    }

    pub(crate) fn redact(&self, session: &str, command: &str) -> String {
        self.redactors.lock().unwrap().get(session).map_or_else(|| command.into(), |secrets| secrets.redact(command))
    }

    pub(crate) fn set_worker_label(&self, label: String) {
        *self.worker_label.lock().unwrap() = label;
    }

    pub(crate) fn configure(&self, config: Config) -> anyhow::Result<()> {
        config.validate()?;
        atomic_write(&self.directory.join("build-slots.json"), &serde_json::to_vec_pretty(&config)?)?;
        let mut state = self.state.lock().unwrap();
        state.config = config;
        state.config_fault = false;
        if let Some(sample) = state.sample.clone() {
            capacity(&mut state, &sample, &self.directory);
        }
        drop(state);
        self.changed.notify_waiters();
        Ok(())
    }

    fn save(&self, state: &State) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(&state.saved).map_err(std::io::Error::other)?;
        atomic_write(&self.directory.join("build-leases.json"), &bytes)
    }

    pub(crate) fn scheduler(self: &Arc<Self>, session_id: &str) -> Arc<dyn CommandScheduler> {
        Arc::new(Scheduler { manager: self.clone(), session_id: session_id.into(), leases: true })
    }

    pub(crate) fn remote_role_guard(self: &Arc<Self>, session_id: &str) -> Arc<dyn CommandScheduler> {
        Arc::new(Scheduler { manager: self.clone(), session_id: session_id.into(), leases: false })
    }

    /// Called on the sampler's blocking pool. Unknown/permission errors are
    /// not death: only a positively absent process group releases a lease.
    pub(crate) fn observe(&self, sample: &mut MachineSample) -> std::io::Result<Option<String>> {
        self.observe_with(sample, |pgid| nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None) == Err(nix::errno::Errno::ESRCH))
    }

    fn observe_with(&self, sample: &mut MachineSample, dead: impl Fn(i32) -> bool) -> std::io::Result<Option<String>> {
        let mut state = self.state.lock().unwrap();
        let old_slots = state.slots;
        let had_sample = state.sample.is_some();
        let capacity_changed = state.sample.as_ref().is_none_or(|old| {
            old.cpu_count != sample.cpu_count
                || old.memory_total != sample.memory_total
                || old.disks.iter().map(|d| (&d.mount, d.total)).collect::<Vec<_>>()
                    != sample.disks.iter().map(|d| (&d.mount, d.total)).collect::<Vec<_>>()
        });
        capacity(&mut state, sample, &self.directory);
        let now = (self.clock)();
        let finished: Vec<_> = state.saved.active.values().filter(|e| e.pgid.is_some_and(&dead)).map(|e| e.id).collect();
        for entry in state.saved.active.values_mut() {
            let rss = sample.sessions.iter().find(|s| s.session_id == entry.session_id).map_or(0, |s| s.rss);
            entry.peak_memory = entry.peak_memory.max(rss);
            if let Some(disk) = disk_for(sample, Path::new(&entry.namespace)) {
                let initial = entry.initial_free.get_or_insert(disk.available);
                entry.peak_disk = entry.peak_disk.max(initial.saturating_sub(disk.available));
            }
        }
        for id in finished {
            if let Some(entry) = state.saved.active.remove(&id) {
                let estimate = state.saved.estimates.entry(entry.key()).or_default();
                estimate.memory = estimate.memory.max(entry.peak_memory);
                estimate.disk = estimate.disk.max(entry.peak_disk);
                estimate.duration_ms = estimate.duration_ms.max(now.saturating_sub(entry.since_ms));
            }
        }
        while state.saved.estimates.len() > 4096 {
            state.saved.estimates.pop_first();
        }
        if !state.storage_fault
            && let Err(error) = self.save(&state)
        {
            // Never admit using an old sample after persistence failed.
            state.storage_fault = true;
            return Err(error);
        }
        sample.build_slots = state.slots;
        sample.build_leases = state
            .saved
            .active
            .values()
            .map(|e| e.view(0, sample))
            .chain(state.queue.iter().enumerate().map(|(i, e)| e.view(i + 1, sample)))
            .take(512)
            .collect();
        state.sample = Some(sample.clone());
        // The first observation establishes capacity; it is not a change.
        // Broadcasting startup telemetry races unrelated session input and
        // appends notices even to already archived or stopped actors.
        let notice = (had_sample && (capacity_changed || old_slots != state.slots))
            .then(|| format!("Build capacity updated: {} slots (was {old_slots}).", state.slots));
        drop(state);
        self.changed.notify_waiters();
        Ok(notice)
    }

    pub(crate) fn available_disk(&self) -> Option<u64> {
        self.state.lock().unwrap().sample.as_ref().and_then(|s| disk_for(s, &self.directory)).map(|d| d.available)
    }

    pub(crate) fn scoped_sample(&self, sample: &MachineSample) -> MachineSample {
        let state = self.state.lock().unwrap();
        let mut scoped = sample.clone();
        let mut mounts = std::collections::BTreeSet::new();
        if let Some(disk) = disk_for(sample, &self.directory) {
            mounts.insert(disk.mount.clone());
        }
        for entry in state.saved.active.values().chain(state.queue.iter()) {
            if let Some(disk) = disk_for(sample, Path::new(&entry.namespace)) {
                mounts.insert(disk.mount.clone());
            }
        }
        scoped.disks.retain(|d| mounts.contains(&d.mount));
        scoped
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().ok_or_else(|| std::io::Error::other("missing state directory"))?)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn disk_for<'a>(sample: &'a MachineSample, path: &Path) -> Option<&'a c6_api::machines::MachineDisk> {
    sample.disks.iter().filter(|d| d.total > 0 && path.starts_with(&d.mount)).max_by_key(|d| d.mount.len())
}

fn capacity(state: &mut State, sample: &MachineSample, directory: &Path) {
    let c = &state.config;
    let disk = disk_for(sample, directory);
    state.slots = (if sample.cpu_count == 0 { 0 } else { (sample.cpu_count / c.cores_per_slot).max(1) })
        .min(sample.memory_total.saturating_sub(c.memory_reserve).checked_div(c.memory_per_slot).unwrap_or(0) as usize)
        .min(disk.map_or(usize::MAX, |d| (d.available.saturating_sub(c.disk_reserve) / c.disk_per_slot) as usize));
    state.critical = disk.is_some_and(|d| (d.available as f64) < d.total as f64 * c.critical_percent / 100.0);
    state.critical |= sample.memory_total > 0 && sample.memory_available < c.memory_reserve;
}

struct Scheduler {
    manager: Arc<Manager>,
    session_id: String,
    leases: bool,
}

impl CommandScheduler for Scheduler {
    fn refusal(&self, command: &str, cwd: &Path) -> Option<String> {
        let role = self.manager.roles.lock().unwrap().get(&self.session_id).cloned()?;
        if !role.capabilities.may_build && self.classified(command, cwd).is_some() {
            return Some(format!("Topology role {:?} may not run classified build commands.", role.name));
        }
        // Best effort, not shell sandboxing: catch direct pushes and common
        // mutations without banning read-only shell inspection.
        static PUSH: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"(?:^|[\s;&|()])(?:\S*/)?git\s+(?:-[^\s]+\s+)*push(?:\s|$)").unwrap());
        static MUTATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"(?:^|[\s;&|()])(?:\S*/)?(?:rm|mv|cp|mkdir|rmdir|touch|truncate|tee|chmod|chown)(?:\s|$)|(?:^|[^0-9&])>{1,2}",
            )
            .unwrap()
        });
        if (!role.capabilities.may_push || role.capabilities.read_only) && PUSH.is_match(command) {
            return Some(format!("Topology role {:?} may not push; ask the user, or a role that may push.", role.name));
        }
        if role.capabilities.read_only && MUTATION.is_match(command) {
            return Some(format!("Topology role {:?} is read-only.", role.name));
        }
        None
    }

    fn namespace(&self, command: &str, cwd: &Path) -> Option<String> {
        self.leases.then(|| self.classified(command, cwd)).flatten()
    }

    fn enqueue(&self, command: &str, namespace: String) -> Box<dyn CommandTicket> {
        self.enqueue_local(command, namespace)
    }
}

impl Scheduler {
    fn classified(&self, command: &str, cwd: &Path) -> Option<String> {
        if self.manager.state.lock().unwrap().config_fault {
            return Some("unresolved namespace".into());
        }
        classify(command, cwd, &self.manager.config(), None)
    }

    fn enqueue_local(&self, command: &str, namespace: String) -> Box<dyn CommandTicket> {
        let mut state = self.manager.state.lock().unwrap();
        let id = state.next;
        state.next += 1;
        let key = serde_json::to_string(&(command, &namespace)).unwrap_or_default();
        let estimate = state.saved.estimates.get(&key).cloned().unwrap_or_default();
        let entry = Entry {
            id,
            command: command.into(),
            namespace,
            session_id: self.session_id.clone(),
            since_ms: (self.manager.clock)(),
            pgid: None,
            memory: estimate.memory.max(state.config.memory_per_slot),
            disk: estimate.disk.max(state.config.disk_per_slot),
            initial_free: None,
            peak_memory: 0,
            peak_disk: 0,
        };
        state.queue.push_back(entry);
        Box::new(Ticket { manager: self.manager.clone(), id })
    }
}

struct Ticket {
    manager: Arc<Manager>,
    id: u64,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.manager.state.lock().unwrap().queue.retain(|e| e.id != self.id);
        self.manager.changed.notify_waiters();
    }
}

#[async_trait::async_trait]
impl CommandTicket for Ticket {
    fn message(&self) -> String {
        let state = self.manager.state.lock().unwrap();
        let position = state.queue.iter().position(|e| e.id == self.id).map_or(0, |i| i + 1);
        let remaining = state
            .saved
            .active
            .values()
            .filter_map(|e| {
                state
                    .saved
                    .estimates
                    .get(&e.key())
                    .map(|estimate| estimate.duration_ms.saturating_sub((self.manager.clock)().saturating_sub(e.since_ms)))
            })
            .min();
        let eta =
            remaining.map(|ms| format!(", ~{} min", (ms.max(0) + 59_999) / 60_000)).unwrap_or_else(|| ", estimate unavailable".into());
        let worker = self.manager.worker_label.lock().unwrap();
        let reason = if state.storage_fault {
            "; lease recovery needs review"
        } else if state.config_fault {
            "; repair build slot settings"
        } else if state.critical {
            "; waiting for resource headroom"
        } else if state.queue.iter().find(|e| e.id == self.id).is_some_and(|e| e.namespace == "unresolved namespace") {
            "; namespace cannot be resolved"
        } else {
            ""
        };
        let disk_note = state
            .queue
            .iter()
            .find(|e| e.id == self.id)
            .filter(|e| state.sample.as_ref().is_some_and(|sample| disk_for(sample, Path::new(&e.namespace)).is_none()))
            .map_or("", |_| "; disk headroom unknown (CPU, memory and namespace limits still apply)");
        format!("queued: build slot busy on {worker}, position {position}{eta}{reason}{disk_note}")
    }

    async fn wait(&self, cancel: &CancellationToken) -> std::io::Result<Box<dyn CommandLease>> {
        loop {
            let changed = self.manager.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if cancel.is_cancelled() {
                return Err(std::io::Error::other("build canceled while queued"));
            }
            if let Some(lease) = self.try_acquire()? {
                return Ok(Box::new(lease));
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(std::io::Error::other("build canceled while queued")),
                _ = changed => {}
            }
        }
    }
}

impl Ticket {
    fn try_acquire(&self) -> std::io::Result<Option<Lease>> {
        let mut state = self.manager.state.lock().unwrap();
        // FIFO is deliberate: a large build must not starve behind small ones.
        let Some(entry) = state.queue.front().filter(|e| e.id == self.id) else { return Ok(None) };
        let Some(sample) = &state.sample else { return Ok(None) };
        let disk = disk_for(sample, Path::new(&entry.namespace));
        // Session RSS and partition growth are shared observations, not
        // exclusive command accounting. Crediting them to every concurrent
        // lease could under-reserve; retain the full budgets until death.
        let memory = state.saved.active.values().fold(0u64, |sum, e| sum.saturating_add(e.memory));
        let reserved_disk = state.saved.active.values().fold(0u64, |sum, e| sum.saturating_add(e.disk));
        let namespace_busy = state
            .saved
            .active
            .values()
            .any(|e| Path::new(&e.namespace).starts_with(&entry.namespace) || Path::new(&entry.namespace).starts_with(&e.namespace));
        if state.storage_fault
            || state.config_fault
            || state.critical
            || state.saved.active.len() >= state.slots
            || namespace_busy
            || entry.namespace == "unresolved namespace"
            || sample.memory_available < memory.saturating_add(entry.memory).saturating_add(state.config.memory_reserve)
            || disk.is_some_and(|disk| {
                disk.available < reserved_disk.saturating_add(entry.disk).saturating_add(state.config.disk_reserve)
                    || (disk.available as f64) < disk.total as f64 * state.config.critical_percent / 100.0
            })
        {
            return Ok(None);
        }
        let free = disk.map(|disk| disk.available);
        let mut entry = state.queue.pop_front().expect("front checked");
        entry.since_ms = (self.manager.clock)();
        entry.initial_free = free;
        state.saved.active.insert(self.id, entry);
        if let Err(error) = self.manager.save(&state) {
            let entry = state.saved.active.remove(&self.id).expect("just inserted");
            state.queue.push_front(entry);
            return Err(error);
        }
        Ok(Some(Lease { manager: self.manager.clone(), id: self.id, launched: false }))
    }
}

struct Lease {
    manager: Arc<Manager>,
    id: u64,
    launched: bool,
}

impl CommandLease for Lease {
    fn notice(&self) -> Option<String> {
        let state = self.manager.state.lock().unwrap();
        let entry = state.saved.active.get(&self.id)?;
        let sample = state.sample.as_ref()?;
        disk_for(sample, Path::new(&entry.namespace))
            .is_none()
            .then(|| "disk headroom unknown (CPU, memory and namespace limits still apply)".into())
    }

    fn launched(&mut self, pgid: Option<i32>) -> std::io::Result<()> {
        self.launched = true;
        let mut state = self.manager.state.lock().unwrap();
        if let Some(entry) = state.saved.active.get_mut(&self.id) {
            entry.pgid = pgid.filter(|id| *id > 0);
        }
        self.manager.save(&state)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.launched {
            let mut state = self.manager.state.lock().unwrap();
            state.saved.active.remove(&self.id);
            if let Err(error) = self.manager.save(&state) {
                tracing::warn!(%error, "saving released build lease");
            }
            drop(state);
            self.manager.changed.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_api::machines::{MachineDisk, MachineSessionUsage};
    use std::sync::atomic::{AtomicI64, Ordering};

    fn fixture() -> (tempfile::TempDir, Arc<Manager>, Arc<AtomicI64>) {
        let directory = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicI64::new(1000));
        let manager = Manager::with_clock(directory.path(), {
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::Relaxed))
        });
        manager
            .configure(Config {
                cores_per_slot: 2,
                memory_per_slot: 100,
                disk_per_slot: 100,
                memory_reserve: 10,
                disk_reserve: 10,
                warning_bytes: 0,
                ..Default::default()
            })
            .unwrap();
        (directory, manager, clock)
    }

    fn sample() -> MachineSample {
        MachineSample {
            at_ms: 1000,
            cpu_count: 8,
            memory_total: 1000,
            memory_available: 1000,
            disks: vec![MachineDisk { mount: "/".into(), total: 10_000, available: 10_000, ..Default::default() }],
            ..Default::default()
        }
    }

    fn ticket(manager: &Arc<Manager>, session: &str, namespace: &str) -> Box<dyn CommandTicket> {
        manager.scheduler(session).enqueue("compile-widget", namespace.into())
    }

    #[tokio::test]
    async fn shared_namespace_waits_visibly_and_runs_when_the_holder_dies() {
        let (_directory, manager, clock) = fixture();
        manager.observe_with(&mut sample(), |_| false).unwrap();
        let first = ticket(&manager, "one", "/output/shared");
        let mut lease = first.wait(&CancellationToken::new()).await.unwrap();
        lease.launched(Some(123)).unwrap();
        drop(lease);
        let second = ticket(&manager, "two", "/output/shared");
        assert!(second.message().contains("queued: build slot busy"));
        assert!(second.message().contains("position 1"));
        let cancel = CancellationToken::new();
        let mut wait = Box::pin(second.wait(&cancel));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        let mut observation = sample();
        manager.observe_with(&mut observation, |_| false).unwrap();
        assert_eq!(observation.build_leases.len(), 2);
        assert!(!observation.build_leases[0].queued);
        assert!(observation.build_leases[1].queued);
        assert_eq!(observation.build_leases[1].session_id, "two");
        clock.store(61_000, Ordering::Relaxed);
        manager.observe_with(&mut sample(), |pgid| pgid == 123).unwrap();
        let _lease = c6_testkit::within("the shared namespace to be released by holder death", wait).await.unwrap();
    }

    #[tokio::test]
    async fn a_third_build_waits_for_learned_memory_headroom() {
        let (_directory, manager, _clock) = fixture();
        manager.observe_with(&mut sample(), |_| false).unwrap();
        let first = ticket(&manager, "one", "/output/one");
        let mut one = first.wait(&CancellationToken::new()).await.unwrap();
        one.launched(Some(101)).unwrap();
        let second = ticket(&manager, "two", "/output/two");
        let mut two = second.wait(&CancellationToken::new()).await.unwrap();
        two.launched(Some(102)).unwrap();
        let key = serde_json::to_string(&("compile-widget", "/output/three")).unwrap();
        manager.state.lock().unwrap().saved.estimates.insert(key, Estimate { memory: 850, ..Default::default() });
        let third = ticket(&manager, "three", "/output/three");
        let cancel = CancellationToken::new();
        let mut wait = Box::pin(third.wait(&cancel));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        manager.observe_with(&mut sample(), |pgid| pgid == 101).unwrap();
        let _three = c6_testkit::within("memory budget after an existing holder exits", wait).await.unwrap();
    }

    #[tokio::test]
    async fn unknown_disk_headroom_admits_with_visible_notes_but_keeps_cpu_memory_and_namespace_limits() {
        let (_directory, manager, _clock) = fixture();
        let mut observation = sample();
        observation.disks.clear();
        observation.cpu_count = 2;
        manager.observe_with(&mut observation, |_| false).unwrap();
        assert_eq!(observation.build_slots, 1, "unmeasured disk must not turn CPU capacity into zero");
        let first = ticket(&manager, "one", "/output/shared");
        assert!(first.message().contains("disk headroom unknown"));
        let mut lease = first.wait(&CancellationToken::new()).await.unwrap();
        assert!(lease.notice().unwrap().contains("disk headroom unknown"));
        lease.launched(Some(101)).unwrap();
        drop(lease);
        let other = ticket(&manager, "two", "/output/other");
        let cancel = CancellationToken::new();
        let mut wait = Box::pin(other.wait(&cancel));
        assert!(futures::poll!(wait.as_mut()).is_pending(), "CPU slots still apply");
        observation.cpu_count = 8;
        observation.memory_available = 150;
        manager.observe_with(&mut observation, |_| false).unwrap();
        assert_eq!(observation.build_slots, 4);
        assert!(futures::poll!(wait.as_mut()).is_pending(), "live memory reservations still apply");
        observation.memory_available = 1000;
        manager.observe_with(&mut observation, |_| false).unwrap();
        let mut other_lease = c6_testkit::within("memory headroom to admit an unmeasured partition", wait).await.unwrap();
        other_lease.launched(Some(102)).unwrap();
        drop(other_lease);
        let shared = ticket(&manager, "three", "/output/shared/nested");
        let mut wait = Box::pin(shared.wait(&cancel));
        assert!(futures::poll!(wait.as_mut()).is_pending(), "overlapping namespaces still exclude each other");
        manager.observe_with(&mut observation, |_| false).unwrap();
        assert_eq!(observation.build_leases.len(), 3);
        assert!(observation.build_leases.iter().all(|lease| lease.disk_headroom_unknown));
        manager.observe_with(&mut observation, |pgid| pgid == 101).unwrap();
        let _shared = c6_testkit::within("the unmeasured namespace to release after holder death", wait).await.unwrap();
    }

    #[tokio::test]
    async fn returning_disk_telemetry_reinstates_checks_without_inventing_growth_from_an_unknown_baseline() {
        let (_directory, manager, _clock) = fixture();
        let mut unknown = sample();
        unknown.disks.clear();
        manager.observe_with(&mut unknown, |_| false).unwrap();
        let first = ticket(&manager, "one", "/output/one");
        let mut lease = first.wait(&CancellationToken::new()).await.unwrap();
        lease.launched(Some(101)).unwrap();
        let mut measured = sample();
        measured.disks[0].available = 50;
        manager.observe_with(&mut measured, |_| false).unwrap();
        assert!(lease.notice().is_none());
        assert!(!measured.build_leases[0].disk_headroom_unknown);
        {
            let state = manager.state.lock().unwrap();
            let entry = state.saved.active.values().next().unwrap();
            assert_eq!(entry.initial_free, Some(50));
            assert_eq!(entry.peak_disk, 0, "unknown initial free space is not a measured zero");
            // Pre-change persisted numeric baselines still deserialize.
            let mut legacy = serde_json::to_value(entry).unwrap();
            legacy["initial_free"] = serde_json::json!(1000);
            assert_eq!(serde_json::from_value::<Entry>(legacy).unwrap().initial_free, Some(1000));
        }
        let second = ticket(&manager, "two", "/output/two");
        let cancel = CancellationToken::new();
        let mut wait = Box::pin(second.wait(&cancel));
        assert!(futures::poll!(wait.as_mut()).is_pending(), "measured disk limits resume for new admissions");
        manager.observe_with(&mut sample(), |_| false).unwrap();
        let _second = c6_testkit::within("measured free space recovery", wait).await.unwrap();
    }

    #[tokio::test]
    async fn critical_disk_holds_new_leases_and_free_space_wakes_them() {
        let (_directory, manager, _clock) = fixture();
        let mut full = sample();
        full.disks[0].available = 400;
        manager.observe_with(&mut full, |_| false).unwrap();
        let build = ticket(&manager, "one", "/output/one");
        let cancel = CancellationToken::new();
        let mut wait = Box::pin(build.wait(&cancel));
        assert!(futures::poll!(wait.as_mut()).is_pending());
        manager.observe_with(&mut sample(), |_| false).unwrap();
        let _lease = c6_testkit::within("space recovery to wake queued builds", wait).await.unwrap();
    }

    #[test]
    fn starter_lead_may_push_but_implementer_may_not() {
        let (dir, manager, _clock) = fixture();
        let starter: c6_api::topology::Topology =
            serde_json::from_str(include_str!("../../c6-head/src/topologies/supervised.json")).unwrap();
        let lead = starter.roles.iter().find(|r| r.name == "lead").unwrap();
        let implementer = starter.roles.iter().find(|r| r.name == "implementer").unwrap();
        manager.register_role("lead-session", lead.clone());
        manager.register_role("implementer-session", implementer.clone());
        for guard in [manager.scheduler("lead-session"), manager.remote_role_guard("lead-session")] {
            assert!(guard.refusal("git push origin widget", dir.path()).is_none());
        }
        for guard in [manager.scheduler("implementer-session"), manager.remote_role_guard("implementer-session")] {
            assert_eq!(
                guard.refusal("git push origin widget", dir.path()).as_deref(),
                Some("Topology role \"implementer\" may not push; ask the user, or a role that may push.")
            );
        }
    }

    #[test]
    fn an_existing_shell_scheduler_uses_the_replaced_role_policy() {
        let (dir, manager, _clock) = fixture();
        manager
            .configure(Config { patterns: vec![Pattern { command: "^compile-widget$".into(), namespace: None }], ..Default::default() })
            .unwrap();
        let local = manager.scheduler("widget-role");
        let remote = manager.remote_role_guard("widget-role");
        let mut role = c6_api::topology::Role {
            name: "writer".into(),
            count: 1,
            prompt: "Check widget labels".into(),
            capabilities: c6_api::topology::RoleCapabilities { may_build: true, may_push: true, ..Default::default() },
        };
        manager.register_role("widget-role", role.clone());
        for guard in [&local, &remote] {
            assert!(guard.refusal("compile-widget", dir.path()).is_none());
            assert!(guard.refusal("git push --dry-run", dir.path()).is_none());
        }
        role.capabilities = c6_api::topology::RoleCapabilities { read_only: true, ..Default::default() };
        manager.register_role("widget-role", role);
        for guard in [&local, &remote] {
            assert!(guard.refusal("compile-widget", dir.path()).unwrap().contains("classified build"));
            assert!(guard.refusal("git push --dry-run", dir.path()).unwrap().contains("may not push"));
            assert!(guard.refusal("touch widget", dir.path()).unwrap().contains("read-only"));
        }
        assert!(local.namespace("compile-widget", dir.path()).is_some());
        assert!(remote.namespace("compile-widget", dir.path()).is_none());
    }

    #[test]
    fn capacity_changes_recompute_slots_from_cores_memory_and_disk() {
        let (_directory, manager, _clock) = fixture();
        let mut observation = sample();
        assert!(manager.observe_with(&mut observation, |_| false).unwrap().is_none(), "initial telemetry is not a capacity change");
        assert_eq!(observation.build_slots, 4);
        observation.cpu_count = 4;
        let notice = manager.observe_with(&mut observation, |_| false).unwrap().unwrap();
        assert_eq!(observation.build_slots, 2);
        assert!(notice.contains("2 slots (was 4)"));
        observation.memory_total = 150;
        manager.observe_with(&mut observation, |_| false).unwrap();
        assert_eq!(observation.build_slots, 1);
        observation.disks[0].available = 50;
        manager.observe_with(&mut observation, |_| false).unwrap();
        assert_eq!(observation.build_slots, 0);
    }

    #[tokio::test]
    async fn restart_retains_live_holder_and_learns_peak_usage_after_death() {
        let (directory, manager, clock) = fixture();
        manager.observe_with(&mut sample(), |_| false).unwrap();
        let build = ticket(&manager, "one", "/output/shared");
        let mut lease = build.wait(&CancellationToken::new()).await.unwrap();
        lease.launched(Some(123)).unwrap();
        drop(lease);
        let mut busy = sample();
        busy.sessions.push(MachineSessionUsage { session_id: "one".into(), rss: 250, ..Default::default() });
        busy.disks[0].available -= 300;
        clock.store(61_000, Ordering::Relaxed);
        manager.observe_with(&mut busy, |_| false).unwrap();
        let reopened = Manager::with_clock(directory.path(), Arc::new(|| 121_000));
        let mut observation = sample();
        reopened.observe_with(&mut observation, |_| false).unwrap();
        assert_eq!(observation.build_leases.len(), 1);
        reopened.observe_with(&mut observation, |_| true).unwrap();
        assert!(observation.build_leases.is_empty());
        let key = serde_json::to_string(&("compile-widget", "/output/shared")).unwrap();
        let state = reopened.state.lock().unwrap();
        let estimate = &state.saved.estimates[&key];
        assert_eq!(estimate.memory, 250);
        assert_eq!(estimate.disk, 300);
        assert_eq!(estimate.duration_ms, 120_000);
    }

    #[tokio::test]
    async fn canceling_a_waiter_removes_its_position_without_spawning() {
        let (_directory, manager, _clock) = fixture();
        let first = ticket(&manager, "one", "/output/one");
        let second = ticket(&manager, "two", "/output/two");
        assert!(second.message().contains("position 2"));
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(first.wait(&cancel).await.is_err());
        drop(first);
        assert!(second.message().contains("position 1"));
        assert!(manager.state.lock().unwrap().saved.active.is_empty());
    }

    #[test]
    fn classification_is_opt_in_and_resolves_aliases_to_one_namespace() {
        let (directory, _manager, _clock) = fixture();
        let cwd = directory.path();
        assert!(classify("compile-widget", cwd, &Config::default(), None).is_none());
        let config = Config { patterns: vec![Pattern { command: "^compile-widget$".into(), namespace: None }], ..Default::default() };
        let namespace = classify("compile-widget", cwd, &config, None).unwrap();
        assert_eq!(namespace, cwd.canonicalize().unwrap().to_string_lossy());
        let alias = cwd.join("alias");
        std::os::unix::fs::symlink(cwd, &alias).unwrap();
        assert_eq!(classify("compile-widget", &alias, &config, None), Some(namespace.clone()));
        let dangling = cwd.join("dangling");
        std::os::unix::fs::symlink(cwd.join("missing"), &dangling).unwrap();
        assert_eq!(classify("compile-widget", &dangling, &config, None), Some("unresolved namespace".into()));
        assert_eq!(namespace_identity(&cwd.join("new-output")), Some(format!("{namespace}/new-output")));
        assert!(classify("inspect-widget", cwd, &config, None).is_none());
        assert_eq!(classify("inspect-widget", cwd, &Config::default(), Some(cwd)), Some(namespace));
    }

    #[test]
    fn corrupted_lease_state_is_not_overwritten_or_treated_as_free_capacity() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("build-leases.json"), "incomplete").unwrap();
        let manager = Manager::open(directory.path());
        manager.observe_with(&mut sample(), |_| true).unwrap();
        assert!(manager.state.lock().unwrap().storage_fault);
        assert_eq!(std::fs::read_to_string(directory.path().join("build-leases.json")).unwrap(), "incomplete");
    }
}
