//! Best-effort advice from local worker resources. Neither agent turns nor kit
//! jobs wait for these measurements.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::time::Instant;

const MIB: u64 = 1024 * 1024;
const RETRY: Duration = Duration::from_secs(1);
pub(crate) const MACHINE_ADVISORY_KEY: &str = "worker_advisory";
const USING_MACOS_CPU: bool = cfg!(target_os = "macos");

#[derive(Clone, Copy, Default)]
pub struct Measurement {
    /// True when a relevant writable partition is below its advisory floor.
    pub disk_nearly_full: bool,
    // Available bytes and capacity, for the most constrained observed domain.
    pub memory: Option<(u64, u64)>,
    pub memory_pressure: bool,
    // One-minute system load divided by the system's online CPUs.
    pub load: Option<f64>,
    // Sampler's whole-machine utilization, 0–100%.
    pub cpu_percent: Option<f64>,
}

impl Measurement {
    pub(crate) fn observed(sample: &c6_api::machines::MachineSample) -> Self {
        Self {
            memory: (sample.memory_total > 0).then_some((sample.memory_available, sample.memory_total)),
            load: (sample.cpu_count > 0).then(|| sample.load[0] / sample.cpu_count as f64),
            cpu_percent: (sample.cpu_count > 0).then_some(sample.cpu_percent),
            ..Self::default()
        }
    }

    pub(crate) fn high_load(self) -> bool {
        let compute = Self { load: self.load, cpu_percent: self.cpu_percent, ..Self::default() };
        !compute.reasons(USING_MACOS_CPU, 0.0).is_empty()
    }

    fn reasons(self, using_macos_cpu: bool, disk_percent: f64) -> Vec<String> {
        let mut reasons = Vec::new();
        if self.disk_nearly_full {
            reasons.push(format!("disk nearly full (less than {disk_percent:.1}% available)"));
        }
        if let Some((available, capacity)) = self.memory.filter(|&(_, capacity)| capacity > 0) {
            let memory_status =
                if available < floor(capacity) { Some("low available memory") } else { self.memory_pressure.then_some("memory pressure") };
            if let Some(status) = memory_status {
                reasons.push(format!("{status} ({available} of {capacity} bytes available)"));
            }
        } else if self.memory_pressure {
            reasons.push("memory pressure reported by OS".into());
        }
        if using_macos_cpu {
            if let Some(cpu) = self.cpu_percent.filter(|cpu| cpu.is_finite() && *cpu >= 90.0) {
                reasons.push(format!("high CPU utilization ({cpu:.1}%)"));
            }
        } else if let Some(load) = self.load.filter(|load| load.is_finite() && *load >= 1.25) {
            reasons.push(format!("high system load ({load:.1}/core)"));
        }
        reasons
    }
}

#[derive(Default)]
struct Cached {
    sample: Option<(Instant, u64, Measurement)>,
    in_flight: bool,
}

struct Probe {
    cache: Mutex<Cached>,
    measure: Arc<dyn Fn() -> Measurement + Send + Sync>,
    // None is only used by deterministic unit tests. All production probes,
    // including the injected worker sampler, run on the blocking pool.
    pool: Option<Arc<tokio::sync::Semaphore>>,
}

impl Probe {
    fn snapshot(self: &Arc<Self>, generation: u64) -> Option<Measurement> {
        let now = Instant::now();
        let mut cache = self.cache.lock().unwrap();
        let sample = cache.sample.filter(|(_, version, _)| *version == generation);
        if sample.is_some_and(|(at, _, _)| now.saturating_duration_since(at) < RETRY) || cache.in_flight {
            return sample.map(|(_, _, m)| m);
        }
        if let Some(pool) = &self.pool {
            let Ok(permit) = pool.clone().try_acquire_owned() else { return sample.map(|(_, _, m)| m) };
            cache.in_flight = true;
            drop(cache);
            let probe = self.clone();
            tokio::task::spawn_blocking(move || {
                // No cache/accounting/path lock is held across OS calls. A
                // hung filesystem consumes one bounded slot, not a waiter or
                // runtime thread. Global and scoped pools are separate.
                let measured = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (probe.measure)()));
                let mut cache = probe.cache.lock().unwrap();
                cache.in_flight = false;
                if let Ok(m) = measured {
                    cache.sample = Some((Instant::now(), generation, m));
                }
                drop(permit);
            });
            sample.map(|(_, _, m)| m)
        } else {
            drop(cache);
            let m = (self.measure)();
            self.cache.lock().unwrap().sample = Some((now, generation, m));
            Some(m)
        }
    }
}

struct Scope {
    probe: Arc<Probe>,
}

type DiskMeasure = dyn Fn(&Path, f64) -> bool + Send + Sync;

struct Shared {
    advised_sessions: Mutex<BTreeSet<String>>,
    macos_sample: Mutex<Option<(Instant, Measurement)>>,
    global: Arc<Probe>,
    disk_percent: Arc<std::sync::atomic::AtomicU64>,
    paths: Vec<PathBuf>,
    scopes: Mutex<BTreeMap<PathBuf, Weak<Scope>>>,
    scope_pool: Arc<tokio::sync::Semaphore>,
    disk_measure: Option<Arc<DiskMeasure>>,
}

#[derive(Clone)]
pub(crate) struct Gate {
    shared: Arc<Shared>,
    scope: Option<Arc<Scope>>,
}

impl Default for Gate {
    fn default() -> Self {
        Self::for_state(&std::env::temp_dir())
    }
}

impl Gate {
    pub(crate) fn for_state(state_dir: &std::path::Path) -> Self {
        let paths = vec![
            state_dir.to_owned(),
            state_dir.join("worktrees"),
            state_dir.join("kitjobs"),
            std::env::temp_dir(),
            dirs::home_dir().unwrap_or_else(|| state_dir.to_owned()),
        ];
        let disk_paths = paths.clone();
        let disk_percent = Arc::new(std::sync::atomic::AtomicU64::new(disk_hold_percent().to_bits()));
        let threshold = disk_percent.clone();
        let mut gate = Self::new(move || {
            let mut m = system();
            m.disk_nearly_full = disk_nearly_full(&paths, f64::from_bits(threshold.load(std::sync::atomic::Ordering::Relaxed)));
            m
        });
        let shared = Arc::get_mut(&mut gate.shared).unwrap();
        shared.disk_percent = disk_percent;
        shared.paths = disk_paths;
        shared.disk_measure = Some(Arc::new(|path, percent| disk_nearly_full(&[path.to_owned()], percent)));
        gate
    }

    /// Original folders and externally mounted worktrees need a disk check on
    /// their own filesystem, not just the partition containing the journal.
    /// A view checks only this cwd plus the mandatory global paths. Views of
    /// the same cwd share a probe; their last drop retires its registration,
    /// even if an OS call is still blocked. Never aggregate cwd checks into
    /// global advice: an unrelated session must not inherit this disk.
    pub(crate) fn scoped(&self, path: &Path) -> Self {
        let Some(measure) = self.shared.disk_measure.clone().filter(|_| path.is_absolute()) else { return self.clone() };
        let mut scopes = self.shared.scopes.lock().unwrap();
        scopes.retain(|_, scope| scope.strong_count() > 0);
        let scope = scopes.get(path).and_then(Weak::upgrade).unwrap_or_else(|| {
            let path = path.to_owned();
            let key = path.clone();
            let percent = self.shared.disk_percent.clone();
            let scope = Arc::new(Scope {
                probe: Arc::new(Probe {
                    cache: Mutex::default(),
                    measure: Arc::new(move || Measurement {
                        disk_nearly_full: measure(&path, f64::from_bits(percent.load(std::sync::atomic::Ordering::Relaxed))),
                        ..Default::default()
                    }),
                    pool: Some(self.shared.scope_pool.clone()),
                }),
            });
            scopes.insert(key, Arc::downgrade(&scope));
            scope
        });
        Self { shared: self.shared.clone(), scope: Some(scope) }
    }

    pub(crate) fn disk_paths(&self) -> Vec<std::path::PathBuf> {
        let mut scopes = self.shared.scopes.lock().unwrap();
        scopes.retain(|_, scope| scope.strong_count() > 0);
        self.shared.paths.iter().cloned().chain(scopes.keys().cloned()).collect()
    }

    pub(crate) fn configure_disk(&self, percent: Option<f64>) {
        let percent = percent.filter(|v| v.is_finite() && (0.0..=100.0).contains(v)).unwrap_or_else(disk_hold_percent);
        self.shared.disk_percent.store(percent.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn new(measure: impl Fn() -> Measurement + Send + Sync + 'static) -> Self {
        Self {
            shared: Arc::new(Shared {
                advised_sessions: Mutex::default(),
                macos_sample: Mutex::default(),
                global: Arc::new(Probe {
                    cache: Mutex::default(),
                    measure: Arc::new(measure),
                    pool: Some(Arc::new(tokio::sync::Semaphore::new(1))),
                }),
                disk_percent: Arc::new(std::sync::atomic::AtomicU64::new(5.0f64.to_bits())),
                paths: Vec::new(),
                scopes: Mutex::default(),
                scope_pool: Arc::new(tokio::sync::Semaphore::new(2)),
                disk_measure: None,
            }),
            scope: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn immediate(measure: impl Fn() -> Measurement + Send + Sync + 'static) -> Self {
        let mut gate = Self::new(measure);
        Arc::get_mut(&mut Arc::get_mut(&mut gate.shared).unwrap().global).unwrap().pool = None;
        gate
    }

    fn measurements(&self, version: u64) -> (Option<Measurement>, Option<Option<Measurement>>) {
        let global = self.shared.global.snapshot(version);
        let scoped = self.scope.as_ref().map(|scope| scope.probe.snapshot(version));
        (global, scoped)
    }

    #[cfg(test)]
    fn disk_full(&self) -> Option<bool> {
        let version = self.shared.disk_percent.load(std::sync::atomic::Ordering::Relaxed);
        let (global, scoped) = self.measurements(version);
        if global.is_some_and(|m| m.disk_nearly_full) || scoped.flatten().is_some_and(|m| m.disk_nearly_full) {
            Some(true)
        } else {
            (global.is_some() && !matches!(scoped, Some(None))).then_some(false)
        }
    }

    /// Check the cache and kick off a bounded refresh, never wait for a probe.
    /// A quiet journal notice does not participate in the turn's result.
    pub(crate) async fn advise(&self, writer: &crate::session::Writer) {
        use c6_agent::EventSink;
        use c6_proto::{Notice, session_event};
        let Some(message) = self.session_advice(&writer.session_id, USING_MACOS_CPU) else { return };
        let notice =
            Notice { title: "Worker resource pressure".into(), message, priority: "low".into(), quiet: true, ..Default::default() };
        if let Err(error) = writer.append(session_event::Kind::Notice(notice)).await {
            tracing::warn!(session = %writer.session_id, %error, "recording worker resource advisory");
        }
    }

    fn session_advice(&self, session_id: &str, using_macos_cpu: bool) -> Option<String> {
        let mut advised = self.shared.advised_sessions.lock().unwrap();
        let version = self.shared.disk_percent.load(std::sync::atomic::Ordering::Relaxed);
        let (global, scoped) = self.measurements(version);
        let mut m = global.unwrap_or_default();
        m.disk_nearly_full |= scoped.flatten().is_some_and(|m| m.disk_nearly_full);
        if using_macos_cpu {
            // Reuse the Machines sampler's utilization deltas, not loadavg.
            if let Some((at, observed)) = *self.shared.macos_sample.lock().unwrap()
                && at.elapsed() <= Duration::from_secs(30)
            {
                m.cpu_percent = m.cpu_percent.or(observed.cpu_percent);
                m.memory = m.memory.or(observed.memory);
            }
        }
        let reasons = m.reasons(using_macos_cpu, f64::from_bits(version));
        if reasons.is_empty() {
            // Loading or a failed probe is not an observation of recovery.
            if global.is_some() && !matches!(scoped, Some(None)) && (!using_macos_cpu || m.cpu_percent.is_some()) {
                advised.remove(session_id);
            }
            return None;
        }
        if advised.contains(session_id) {
            return None;
        }
        advised.insert(session_id.to_owned());
        Some(format!("{}; started anyway.", reasons.join(", ")))
    }

    /// Surface the same advisory in Machines using its periodic telemetry.
    /// `sample` includes only the disks relevant to this worker and its cwd scopes.
    pub(crate) fn machine_advice(&self, sample: &c6_api::machines::MachineSample) -> Option<String> {
        let version = self.shared.disk_percent.load(std::sync::atomic::Ordering::Relaxed);
        let observed = Measurement {
            disk_nearly_full: sample.disks.iter().any(|d| below_disk_floor(d.available, d.total, f64::from_bits(version))),
            ..Measurement::observed(sample)
        };
        if USING_MACOS_CPU {
            *self.shared.macos_sample.lock().unwrap() = Some((Instant::now(), observed));
        }
        let mut m = self.shared.global.snapshot(version).unwrap_or_default();
        m.disk_nearly_full |= observed.disk_nearly_full;
        m.memory = m.memory.or(observed.memory);
        m.load = m.load.or(observed.load);
        m.cpu_percent = m.cpu_percent.or(observed.cpu_percent);
        let reasons = m.reasons(USING_MACOS_CPU, f64::from_bits(version));
        if reasons.is_empty() {
            // An idle session need not run during recovery to learn that a
            // new episode has begun later. Periodic healthy telemetry ends
            // the worker-wide episode for all previously advised sessions.
            self.shared.advised_sessions.lock().unwrap().clear();
        }
        (!reasons.is_empty()).then(|| reasons.join(", "))
    }
}

pub(crate) fn disk_hold_percent() -> f64 {
    std::env::var("C6_MACHINE_DISK_HOLD_PERCENT")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && (0.0..=100.0).contains(v))
        .unwrap_or(5.0)
}

fn below_disk_floor(available: u64, total: u64, percent: f64) -> bool {
    total > 0 && (available as f64) < total as f64 * percent / 100.0
}

// Filesystem counter widths differ across supported Unix targets.
#[allow(clippy::unnecessary_cast)]
fn disk_nearly_full(paths: &[std::path::PathBuf], percent: f64) -> bool {
    #[cfg(unix)]
    for path in paths {
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { continue };
        let mut stat = std::mem::MaybeUninit::<nix::libc::statvfs>::uninit();
        // SAFETY: path is terminated; statvfs initializes stat on success.
        if unsafe { nix::libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } == 0 {
            let stat = unsafe { stat.assume_init() };
            if stat.f_flag & nix::libc::ST_RDONLY == 0 && below_disk_floor(stat.f_bavail as u64, stat.f_blocks as u64, percent) {
                return true;
            }
        }
    }
    false
}

fn floor(capacity: u64) -> u64 {
    (capacity / 10).clamp(128 * MIB, 512 * MIB).min(capacity / 4)
}

pub(crate) fn memory_tight() -> bool {
    let m = system();
    m.memory_pressure || m.memory.is_some_and(|(free, total)| total > 0 && free < floor(total))
}

fn system() -> Measurement {
    let mut m = Measurement::default();
    #[cfg(target_os = "linux")]
    {
        use nix::libc;
        let mut load = 0.0f64;
        // SAFETY: load points to one writable double; sysconf takes a constant.
        let (count, cpus) = unsafe { (libc::getloadavg(&mut load, 1), libc::sysconf(libc::_SC_NPROCESSORS_ONLN)) };
        m.load = (count == 1 && cpus > 0 && load.is_finite() && load >= 0.0).then_some(load / cpus as f64);
    }
    #[cfg(target_os = "linux")]
    {
        m.memory = std::fs::read_to_string("/proc/meminfo").ok().as_deref().and_then(meminfo);
        // A healthy host can have a constrained worker cgroup or ancestor.
        if let Ok(groups) = std::fs::read_to_string("/proc/self/cgroup")
            && let Some(path) = groups.lines().find_map(|line| line.strip_prefix("0::/"))
        {
            let root = std::path::Path::new("/sys/fs/cgroup");
            let group = root.join(path);
            for dir in group.ancestors().take_while(|d| d.starts_with(root)) {
                let read = |name: &str| std::fs::read_to_string(dir.join(name)).ok()?.trim().parse::<u64>().ok();
                let limit = [read("memory.high"), read("memory.max")].into_iter().flatten().min();
                if let Some((limit, used)) = limit.zip(read("memory.current")) {
                    let remaining = limit.saturating_sub(used);
                    let headroom = |available, capacity| i128::from(available) - i128::from(floor(capacity));
                    if m.memory.is_none_or(|(a, c)| headroom(remaining, limit) < headroom(a, c)) {
                        m.memory = Some((remaining, limit));
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        use nix::libc;
        let mut level = 0i32;
        let mut len = std::mem::size_of_val(&level);
        // SAFETY: this read-only sysctl writes at most len bytes into level.
        let result = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&mut level as *mut i32).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        // Darwin levels: normal=1, warning=2, critical=4.
        m.memory_pressure = result == 0 && len == std::mem::size_of_val(&level) && level >= 2;
    }
    m
}

#[cfg(target_os = "linux")]
fn meminfo(text: &str) -> Option<(u64, u64)> {
    let read = |name: &str| {
        text.lines().find_map(|line| line.strip_prefix(name))?.split_whitespace().next()?.parse::<u64>().ok()?.checked_mul(1024)
    };
    Some((read("MemAvailable:")?, read("MemTotal:")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn disk_floor_is_strict_and_handles_unknown_capacity() {
        assert!(below_disk_floor(4, 100, 5.0));
        assert!(!below_disk_floor(5, 100, 5.0));
        assert!(!below_disk_floor(0, 0, 5.0));
        assert!(!below_disk_floor(0, 100, 0.0));
    }

    #[tokio::test(start_paused = true)]
    async fn advice_is_per_session_and_resets_only_after_a_healthy_observation() {
        let stage = Arc::new(AtomicUsize::new(0));
        let gate = Gate::immediate({
            let stage = stage.clone();
            move || match stage.load(Ordering::Relaxed) {
                0 => Measurement { disk_nearly_full: true, memory: Some((64 * MIB, 4096 * MIB)), load: Some(2.0), ..Default::default() },
                1 => Measurement { load: Some(2.0), ..Default::default() },
                _ => Measurement::default(),
            }
        });
        assert_eq!(
            gate.session_advice("a", false).as_deref(),
            Some(
                "disk nearly full (less than 5.0% available), low available memory (67108864 of 4294967296 bytes available), high system load (2.0/core); started anyway."
            )
        );
        assert_eq!(gate.session_advice("a", false), None);
        assert!(gate.session_advice("b", false).is_some());

        // Invalidate a cached observation while a probe is in flight.
        gate.configure_disk(Some(4.0));
        gate.shared.global.cache.lock().unwrap().in_flight = true;
        assert_eq!(gate.session_advice("a", false), None);
        gate.shared.global.cache.lock().unwrap().in_flight = false;
        stage.store(1, Ordering::Relaxed);
        assert_eq!(gate.session_advice("a", false), None, "missing data and changed reasons are not recovery");
        stage.store(2, Ordering::Relaxed);
        tokio::time::advance(RETRY).await;
        assert_eq!(gate.session_advice("a", false), None);
        stage.store(1, Ordering::Relaxed);
        tokio::time::advance(RETRY).await;
        assert_eq!(gate.session_advice("a", false).as_deref(), Some("high system load (2.0/core); started anyway."));
    }

    #[test]
    fn macos_uses_cpu_utilization_and_memory_not_load_average() {
        let high_load = Measurement { load: Some(50.0), cpu_percent: Some(2.0), ..Default::default() };
        assert!(high_load.reasons(true, 5.0).is_empty());
        assert_eq!(high_load.reasons(false, 5.0), ["high system load (50.0/core)"]);
        let busy = Measurement { load: Some(0.0), cpu_percent: Some(90.0), memory_pressure: true, ..Default::default() };
        assert_eq!(busy.reasons(true, 5.0), ["memory pressure reported by OS", "high CPU utilization (90.0%)"]);
        assert_eq!(busy.reasons(false, 5.0), ["memory pressure reported by OS"]);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_macos_cpu_sample_does_not_reset_but_healthy_telemetry_ends_episode() {
        let busy = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let gate = Gate::immediate({
            let busy = busy.clone();
            move || {
                if busy.load(Ordering::Relaxed) {
                    Measurement { cpu_percent: Some(100.0), load: Some(2.0), ..Default::default() }
                } else {
                    Measurement::default()
                }
            }
        });
        assert!(gate.session_advice("idle-session", true).is_some());
        busy.store(false, Ordering::Relaxed);
        tokio::time::advance(RETRY).await;
        assert_eq!(gate.session_advice("idle-session", true), None);
        busy.store(true, Ordering::Relaxed);
        tokio::time::advance(RETRY).await;
        assert_eq!(gate.session_advice("idle-session", true), None, "missing CPU data is not recovery");

        busy.store(false, Ordering::Relaxed);
        tokio::time::advance(RETRY).await;
        let healthy = c6_api::machines::MachineSample { cpu_count: 1, cpu_percent: 5.0, ..Default::default() };
        assert!(gate.machine_advice(&healthy).is_none());
        busy.store(true, Ordering::Relaxed);
        tokio::time::advance(RETRY).await;
        assert!(gate.session_advice("idle-session", true).is_some(), "periodic telemetry observed the intervening healthy episode");
    }

    #[tokio::test]
    async fn external_full_disk_is_scoped_shared_and_released() {
        let mut gate = Gate::immediate(Measurement::default);
        let shared = Arc::get_mut(&mut gate.shared).unwrap();
        shared.paths = vec![PathBuf::from("/mandatory")];
        shared.disk_measure = Some(Arc::new(|path, _| path == Path::new("/full")));
        let full = gate.scoped(Path::new("/full"));
        let same = gate.scoped(Path::new("/full"));
        assert!(Arc::ptr_eq(full.scope.as_ref().unwrap(), same.scope.as_ref().unwrap()));
        let healthy = gate.scoped(Path::new("/healthy"));
        tokio::time::timeout(Duration::from_secs(2), async {
            while full.disk_full().is_none() || healthy.disk_full().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(full.disk_full(), Some(true));
        assert_eq!(gate.disk_full(), Some(false), "external full disks never poison global disk checks");
        assert_eq!(healthy.disk_full(), Some(false));
        drop(full);
        assert!(gate.disk_paths().contains(&PathBuf::from("/full")));
        drop(same);
        assert!(!gate.disk_paths().contains(&PathBuf::from("/full")));
        drop(healthy);
        assert_eq!(gate.disk_paths(), vec![PathBuf::from("/mandatory")]);
    }

    #[tokio::test]
    async fn blocked_measurement_does_not_block_advice_or_hold_cache_locks() {
        let count = Arc::new(AtomicUsize::new(0));
        let (entered, started) = tokio::sync::oneshot::channel();
        let entered = Mutex::new(Some(entered));
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocked = Mutex::new(blocked);
        let gate = Arc::new(Gate::new({
            let count = count.clone();
            move || {
                count.fetch_add(1, Ordering::Relaxed);
                if let Some(entered) = entered.lock().unwrap().take() {
                    let _ = entered.send(());
                }
                let _ = blocked.lock().unwrap().recv();
                Measurement::default()
            }
        }));
        assert_eq!(gate.session_advice("first", USING_MACOS_CPU), None);
        started.await.unwrap();
        for _ in 0..64 {
            assert_eq!(gate.session_advice("second", USING_MACOS_CPU), None);
        }
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(gate.shared.advised_sessions.try_lock().is_ok());
        assert!(gate.shared.global.cache.try_lock().is_ok());
        gate.configure_disk(Some(4.0));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        drop(release);
        tokio::time::timeout(Duration::from_secs(2), async {
            while gate.disk_full() != Some(false) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 2, "a configuration change discards the old in-flight result");
    }

    #[tokio::test(start_paused = true)]
    async fn background_samples_are_cached_and_refreshed_using_the_shared_clock() {
        let full = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Gate::new({
            let (full, calls) = (full.clone(), calls.clone());
            move || {
                calls.fetch_add(1, Ordering::Relaxed);
                Measurement { disk_nearly_full: full.load(Ordering::Relaxed), ..Default::default() }
            }
        });
        assert_eq!(gate.disk_full(), None);
        while gate.shared.global.cache.lock().unwrap().in_flight {
            tokio::task::yield_now().await;
        }
        assert_eq!(gate.disk_full(), Some(true));
        full.store(false, Ordering::Relaxed);
        for _ in 0..64 {
            assert_eq!(gate.disk_full(), Some(true));
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        tokio::time::advance(RETRY).await;
        assert_eq!(gate.disk_full(), Some(true), "refresh returns the last known sample without waiting");
        while gate.shared.global.cache.lock().unwrap().in_flight {
            tokio::task::yield_now().await;
        }
        assert_eq!(gate.disk_full(), Some(false));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn scoped_probes_are_bounded_and_pending_probes_do_not_keep_scopes_alive() {
        let mut gate = Gate::immediate(Measurement::default);
        let count = Arc::new(AtomicUsize::new(0));
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocked = Mutex::new(blocked);
        Arc::get_mut(&mut gate.shared).unwrap().disk_measure = Some(Arc::new({
            let count = count.clone();
            move |_, _| {
                count.fetch_add(1, Ordering::Relaxed);
                let _ = blocked.lock().unwrap().recv();
                false
            }
        }));
        let scopes: Vec<_> = (0..64).map(|n| gate.scoped(Path::new(&format!("/external/{n}")))).collect();
        for scope in &scopes {
            assert_eq!(scope.disk_full(), None);
        }
        assert_eq!(gate.shared.scope_pool.available_permits(), 0);
        assert!(count.load(Ordering::Relaxed) <= 2);
        assert_eq!(gate.disk_full(), Some(false), "scoped probes cannot starve the global probe");
        drop(scopes);
        assert!(gate.disk_paths().is_empty(), "blocking tasks own caches, not active-path registrations");
        drop(release);
    }

    #[tokio::test]
    async fn root_child_head_inputs_and_local_delegates_complete_while_pressure_persists() {
        use crate::{
            journal::Journal,
            link::{HeadLink, LocalHead},
            session::{ActorMsg, SessionManager},
        };
        use c6_agent::PendingInput;
        use c6_proto::{CreateSession, CredentialGrant, SessionCommand, TurnEndReason, UserInput, session_command, session_event};

        struct Head(String);
        #[async_trait::async_trait]
        impl LocalHead for Head {
            async fn call(&self, _method: &str, _params: serde_json::Value) -> Result<serde_json::Value, String> {
                Err("not needed by this test".into())
            }

            async fn credential(&self, connection_id: &str) -> CredentialGrant {
                CredentialGrant {
                    connection_id: connection_id.into(),
                    kind: "openai_compat".into(),
                    base_url: self.0.clone(),
                    ..Default::default()
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mock = c6_testkit::MockLlm::start().await;
        let journal = Arc::new(Journal::open(&dir.path().join("journal.db")).await.unwrap());
        let link = Arc::new(HeadLink::local(Arc::new(Head(mock.base_url()))));
        let mut manager = SessionManager::new(journal.clone(), link, dir.path().join("worktrees"));
        manager.launch_pressure = Arc::new(Gate::immediate(|| Measurement {
            disk_nearly_full: true,
            memory: Some((0, 4096 * MIB)),
            memory_pressure: true,
            load: Some(50.0),
            cpu_percent: Some(100.0),
        }));
        let uncapped: Vec<_> = (0..65).map(|i| manager.working("uncapped", 0, &i.to_string(), "test", "bg1").unwrap()).collect();
        assert_eq!(uncapped.len(), 65);
        let capped = manager.working("capped", 1, "a", "test", "bg1").unwrap();
        assert!(manager.working("capped", 1, "b", "test", "bg2").is_err());
        drop(capped);
        assert!(manager.working("capped", 1, "b", "test", "bg2").is_ok());
        let command = |session: &str, id: String, kind| SessionCommand {
            session_id: session.into(),
            command_id: id,
            kind: Some(kind),
            ..Default::default()
        };
        for child in ["root-session", "remote-child", "local-child"] {
            let local = child == "local-child";
            let spec = CreateSession {
                cwd: dir.path().display().to_string(),
                depth: if child == "remote-child" { 1 } else { 0 },
                delegation: local.then(|| c6_proto::Delegation {
                    parent_session_id: "root-session".into(),
                    root_session_id: "root-session".into(),
                    depth: 1,
                    ..Default::default()
                }),
                model: Some(c6_proto::ModelSpec {
                    connection_id: "test".into(),
                    connection_kind: "openai_compat".into(),
                    model: "test".into(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            if local {
                // Local Tasks install durable report tracking when they start;
                // a head Create command is not the local subagent protocol.
                let started = c6_proto::SessionStarted { cwd: spec.cwd.clone(), ..Default::default() };
                manager.start_subagent(child, spec, started, Vec::new()).await.unwrap();
            } else {
                manager.handle(command(child, format!("create-{child}"), session_command::Kind::Create(spec))).await.unwrap();
            }
            for turn in 1..=2 {
                let text = format!("Task {turn} for {child}.");
                let report = format!("Finished task {turn} for {child}.");
                let id = uuid::Uuid::now_v7().to_string();
                // Match the actual chat user message, not a naming request quoting it.
                mock.push_about(&format!("{text}\",\"role\":\"user\""), c6_testkit::Reply::Text(report.clone()));
                if local {
                    let actor = manager.actor_for(child).await.unwrap().unwrap();
                    let (done, outcome) = tokio::sync::oneshot::channel();
                    actor
                        .send(ActorMsg::Delegate(
                            Box::new(PendingInput { command_id: id.clone(), text, ..Default::default() }),
                            Some(done),
                            None,
                        ))
                        .unwrap();
                    let outcome = c6_testkit::within("local child report under pressure", outcome).await.unwrap();
                    assert_eq!(outcome.reason, TurnEndReason::Completed);
                    assert_eq!(outcome.report, report);
                } else {
                    manager
                        .handle(command(child, id.clone(), session_command::Kind::Input(UserInput { text, ..Default::default() })))
                        .await
                        .unwrap();
                }
                let events = c6_testkit::eventually("completed child turn under pressure", async || {
                    let events = journal.events_after(child, 0, u32::MAX).await.unwrap();
                    events.iter().any(|e| matches!(&e.kind, Some(session_event::Kind::TurnEnded(end)) if end.turn == turn && end.reason == TurnEndReason::Completed as i32)).then_some(events)
                }).await;
                assert!(events.iter().any(|e| matches!(&e.kind, Some(session_event::Kind::User(u)) if u.command_id == id)));
                let notices: Vec<_> = events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        Some(session_event::Kind::Notice(n)) if n.title == "Worker resource pressure" => Some(n),
                        _ => None,
                    })
                    .collect();
                assert_eq!(notices.len(), 1, "{child} turn {turn}");
                let notice = notices[0];
                assert!(notice.quiet);
                assert_eq!(notice.priority, "low");
                let cpu = if USING_MACOS_CPU { "high CPU utilization (100.0%)" } else { "high system load (50.0/core)" };
                assert_eq!(
                    notice.message,
                    format!(
                        "disk nearly full (less than 5.0% available), low available memory (0 of 4294967296 bytes available), {cpu}; started anyway."
                    )
                );
            }
        }
    }
}
