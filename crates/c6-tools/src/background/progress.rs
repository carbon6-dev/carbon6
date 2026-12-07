//! Best-effort OS observations of owned, local background process groups.
//! This module does not decide when a task is stuck or take action on it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::introspection::{TailRequest, TaskFile, TaskProcess, TaskTail};
use super::{Background, InspectOptions, TaskKind};

/// Source metadata from a trusted local launch, not an arbitrary PID request.
#[derive(Clone)]
pub struct ProcessTarget {
    pub owner: String,
    pub id: String,
    pub command: String,
    pub pgid: i32,
    pub marker: String,
    pub output: Option<PathBuf>,
}

impl fmt::Debug for ProcessTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessTarget").field("owner", &self.owner).field("id", &self.id).field("pgid", &self.pgid).finish_non_exhaustive()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ProcessTarget {
    fn key(&self) -> TaskKey {
        (self.owner.clone(), self.id.clone())
    }
}

/// (Session owner, task ID). Task IDs alone are not unique across sessions.
pub type TaskKey = (String, String);

pub trait ProcessSampler: Send + Sync {
    fn sample(&self, tasks: &[ProcessTarget]) -> Observation;

    /// Additional known launch markers, including launches without a current
    /// process target. Keep attribution of those markers in the caller.
    fn sample_with_markers(&self, tasks: &[ProcessTarget], _markers: &BTreeSet<String>) -> Observation {
        self.sample(tasks)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSampler;

impl ProcessSampler for SystemSampler {
    fn sample(&self, tasks: &[ProcessTarget]) -> Observation {
        self.sample_with_markers(tasks, &BTreeSet::new())
    }

    fn sample_with_markers(&self, tasks: &[ProcessTarget], _markers: &BTreeSet<String>) -> Observation {
        #[cfg(target_os = "linux")]
        return platform::sample(tasks, _markers);
        #[cfg(not(target_os = "linux"))]
        platform::sample(tasks)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    /// Missing or default entries mean unknown, not that a process exited.
    pub tasks: BTreeMap<TaskKey, TaskObservation>,
    pub trees: BTreeMap<TaskKey, TreeSnapshot>,
    /// Positive matches for known markers and well-formed held markers from
    /// the worker-UID survey. Only the caller can attribute an unknown held
    /// marker. `None` means no survey; absence does not prove exit.
    pub marked: Option<Vec<MarkedProcess>>,
    /// Direct observed lock dependencies between supplied task groups.
    pub blockers: Vec<LockBlocker>,
    /// An empty lock graph is conclusive only if the kernel table was read.
    pub locks_observed: bool,
    /// Tasks in a cycle of attributed lock dependencies, including self edges.
    /// This is task-level evidence, not a guarantee about all threads of a task.
    pub deadlocked_tasks: BTreeSet<TaskKey>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeSnapshot {
    pub processes: Vec<ProcessFact>,
}

/// Raw structural evidence, deliberately independent of alert policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessFact {
    pub pid: i32,
    pub ppid: i32,
    /// Linux `/proc/PID/stat` start ticks (boot-relative PID identity).
    pub start_id: u64,
    pub state: char,
    pub wchan: Option<String>,
    pub command: String,
    /// Anonymous pipe inode; a blocked single-threaded reader retains a writer
    /// itself and no peer in the observed task tree owns a writer.
    pub dead_pipe: Option<u64>,
    pub zombie_child: Option<i32>,
    pub missing_follow: Option<String>,
    /// All observed direct children were accounted for in this tree.
    pub children_complete: bool,
    /// `None` means the descriptor inventory could not be verified.
    pub fds: Option<FdFacts>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FdFacts {
    pub has_socket: bool,
    pub has_writable_regular: bool,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct MarkedProcess {
    pub marker: String,
    pub pid: i32,
    pub start_time_ms: i64,
    pub start_id: u64,
    pub command: String,
}

impl fmt::Debug for MarkedProcess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MarkedProcess").field("pid", &self.pid).field("start_id", &self.start_id).finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct TaskObservation {
    /// Summed user + system lifetime CPU for sampled live group members.
    /// This can fall when a child exits; it is not a group lifetime counter.
    pub cpu_ns: Option<u64>,
    /// Linux storage read_bytes + write_bytes, not application-level traffic.
    pub io_bytes: Option<u64>,
    /// Aggregate size of discovered writable regular files and known output,
    /// deduplicated by file identity. Best effort; not an append-only counter.
    pub output_bytes: Option<u64>,
    /// Sorted live PIDs. `None` means ownership or membership was not verified.
    pub live_pids: Option<Vec<i32>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct LockFile {
    pub major: u64,
    pub minor: u64,
    pub inode: u64,
}

impl fmt::Display for LockFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}:{:02x}:{}", self.major, self.minor, self.inode)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct LockBlocker {
    pub waiter: TaskKey,
    pub holder: TaskKey,
    pub waiter_pid: i32,
    pub holder_pid: i32,
    pub lock: LockFile,
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use nix::libc;
    use std::mem::{MaybeUninit, size_of, size_of_val};

    const PROC_PGRP_ONLY: u32 = 2;
    const PROC_PIDFDVNODEPATHINFO: i32 = 2;
    const MAX_FDS: usize = 256;

    #[derive(Clone, Copy)]
    struct Process {
        pid: i32,
        group: i32,
        started: (u64, u64),
        cpu_ns: u64,
    }

    impl Process {
        fn same_process(self, other: Self) -> bool {
            (self.pid, self.group, self.started) == (other.pid, other.group, other.started)
        }
    }

    fn process(pid: i32) -> Option<Process> {
        if pid <= 0 {
            return None;
        }
        let mut data = MaybeUninit::<libc::proc_taskallinfo>::uninit();
        let size = size_of::<libc::proc_taskallinfo>() as i32;
        if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKALLINFO, 0, data.as_mut_ptr().cast(), size) } != size {
            return None;
        }
        let data = unsafe { data.assume_init() };
        let bsd = data.pbsd;
        const SZOMB: u32 = 5;
        if bsd.pbi_pid != pid as u32 || bsd.pbi_uid != unsafe { libc::geteuid() } || bsd.pbi_status == SZOMB {
            return None;
        }
        Some(Process {
            pid,
            group: bsd.pbi_pgid as i32,
            started: (bsd.pbi_start_tvsec, bsd.pbi_start_tvusec),
            cpu_ns: data.ptinfo.pti_total_user.saturating_add(data.ptinfo.pti_total_system),
        })
    }

    // KERN_PROCARGS2 layout and the exact argv marker fallback match
    // introspection's libproc backend. Never search arbitrary argv substrings.
    fn owns(pid: i32, marker: &str) -> Option<bool> {
        if marker.is_empty() {
            return Some(false);
        }
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut bytes = vec![0u8; 256 * 1024];
        let mut size = bytes.len();
        let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), mib.len() as u32, bytes.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
        if rc != 0 || size >= bytes.len() {
            return None;
        }
        let bytes = bytes.get(..size)?;
        let argc = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
        if !(1..=65536).contains(&argc) {
            return None;
        }
        let rest = bytes.get(4..)?;
        let path_end = rest.iter().position(|&b| b == 0)?;
        let start = (path_end + 1).next_multiple_of(8);
        if path_end == 0 || rest.get(path_end..start)?.iter().any(|&b| b != 0) {
            return None;
        }
        let mut rest = rest.get(start..)?;
        let mut marked_arg = false;
        for _ in 0..argc {
            let end = rest.iter().position(|&b| b == 0)?;
            marked_arg |=
                rest[..end].strip_prefix(b"# C6_TASK_INSPECTION=").and_then(|s| s.split(|&b| b == b'\n').next()) == Some(marker.as_bytes());
            rest = &rest[end + 1..];
        }
        Some(marked_arg || marker_in_env(rest, marker))
    }

    fn leader(group: i32, marker: &str) -> Option<Process> {
        let original = process(group).filter(|p| p.group == group)?;
        (owns(group, marker)? && process(group).is_some_and(|now| now.same_process(original))).then_some(original)
    }

    // Same Darwin SDK ABI as the existing introspection backend.
    #[repr(C)]
    struct VnodeFdInfoWithPath {
        openflags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guardflags: u32,
        vnode: libc::vnode_info_path,
    }

    const _: () = {
        assert!(std::mem::offset_of!(VnodeFdInfoWithPath, vnode) == 24);
        assert!(size_of::<VnodeFdInfoWithPath>() == 1200);
    };

    fn writable_files(pid: i32) -> Option<FileSizes> {
        let mut fds = [MaybeUninit::<libc::proc_fdinfo>::uninit(); MAX_FDS];
        let size = size_of_val(&fds) as i32;
        let count = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size) };
        if count <= 0 {
            return None;
        }
        let count = count.min(size) as usize / size_of::<libc::proc_fdinfo>();
        let mut files = FileSizes::new();
        for fd in fds.into_iter().take(count) {
            let fd = unsafe { fd.assume_init() };
            if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                continue;
            }
            let mut data = MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
            let size = size_of::<VnodeFdInfoWithPath>() as i32;
            if unsafe { libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, data.as_mut_ptr().cast(), size) } != size {
                continue;
            }
            let data = unsafe { data.assume_init() };
            let stat = data.vnode.vip_vi.vi_stat;
            const FWRITE: u32 = 2;
            if data.openflags & FWRITE != 0 && stat.vst_mode & libc::S_IFMT == libc::S_IFREG && stat.vst_nlink != 0 {
                files.insert((stat.vst_dev as libc::dev_t as u64, stat.vst_ino), stat.vst_size.max(0) as u64);
            }
        }
        Some(files)
    }

    pub(super) fn sample(targets: &[ProcessTarget]) -> Observation {
        let mut observation = Observation::default();
        for target in targets {
            let Some(original) = leader(target.pgid, &target.marker) else { continue };
            let mut pids = vec![0i32; 1024];
            let count = loop {
                let size = (pids.len() * size_of::<i32>()) as i32;
                let count = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, target.pgid as u32, pids.as_mut_ptr().cast(), size) };
                if count <= 0 || count < size || pids.len() >= 65536 {
                    break count.clamp(0, size) as usize / size_of::<i32>();
                }
                pids.resize(pids.len() * 2, 0);
            };
            pids.truncate(count);
            pids.sort_unstable();
            pids.dedup();
            let mut live = Vec::new();
            let mut cpu_ns = 0u64;
            let mut files = FileSizes::new();
            let mut read_files = false;
            if let Some((identity, len)) = known_output(target) {
                files.insert(identity, len);
                read_files = true;
            }
            for pid in pids {
                let Some(p) = process(pid).filter(|p| p.group == target.pgid) else { continue };
                let outputs = writable_files(pid);
                if !process(pid).is_some_and(|now| now.same_process(p)) {
                    continue;
                }
                live.push(pid);
                cpu_ns = cpu_ns.saturating_add(p.cpu_ns);
                if let Some(outputs) = outputs {
                    read_files = true;
                    files.extend(outputs);
                }
            }
            if !live.contains(&original.pid) || !leader(target.pgid, &target.marker).is_some_and(|now| now.same_process(original)) {
                continue;
            }
            observation.tasks.insert(
                target.key(),
                TaskObservation {
                    cpu_ns: Some(cpu_ns),
                    io_bytes: None,
                    output_bytes: read_files.then(|| file_total(&files)),
                    live_pids: Some(live),
                },
            );
        }
        observation
    }

    pub(super) fn waits(_: i32, _: &str, _: &[i32]) -> Vec<ProcessWait> {
        Vec::new()
    }

    pub(super) fn lock_path(_: i32, _: &str, _: i32, _: LockFile) -> Option<PathBuf> {
        None
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;

    pub(super) fn sample(_: &[ProcessTarget]) -> Observation {
        Observation::default()
    }

    pub(super) fn waits(_: i32, _: &str, _: &[i32]) -> Vec<ProcessWait> {
        Vec::new()
    }

    pub(super) fn lock_path(_: i32, _: &str, _: i32, _: LockFile) -> Option<PathBuf> {
        None
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct EpisodeEvidence {
    pub processes: Vec<TaskProcess>,
    pub waits: Vec<ProcessWait>,
    pub missing_follow_paths: Vec<(i32, String)>,
    pub files: Vec<TaskFile>,
    pub output_tail: Option<TaskTail>,
    pub captured_tail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProcessWait {
    pub pid: i32,
    pub state: char,
    pub wchan: Option<String>,
}

/// Collect richer, redacted evidence on demand, not on every sample.
pub fn collect_evidence(background: &Background, id: &str) -> EpisodeEvidence {
    let Some(proc) = background.get(id).filter(|p| p.kind == TaskKind::Shell && p.remote.is_none()) else {
        return EpisodeEvidence::default();
    };
    let options = InspectOptions { processes: true, files: true, tail: None };
    let inspection = background.snapshot_with_options(id, &options).ok().flatten().and_then(|s| s.introspection).unwrap_or_default();
    let mut evidence = EpisodeEvidence {
        processes: inspection.processes,
        files: inspection.files,
        captured_tail: proc.tail(&background.secrets),
        ..EpisodeEvidence::default()
    };
    let candidate = evidence.files.iter().max_by_key(|file| (file.source == "open_now", file.modified_ms, file.size));
    if let Some(file) = candidate {
        let options = InspectOptions { tail: Some(TailRequest { path: file.path.clone(), lines: Some(30) }), ..InspectOptions::default() };
        evidence.output_tail =
            background.snapshot_with_options(id, &options).ok().flatten().and_then(|s| s.introspection).and_then(|i| i.tail);
    }
    if let (Some(pgid), Some(marker)) = (proc.pgid, proc.inspection_marker.as_deref()) {
        let mut pids = Vec::new();
        let mut todo = evidence.processes.iter().collect::<Vec<_>>();
        while let Some(process) = todo.pop() {
            pids.push(process.pid);
            todo.extend(&process.children);
        }
        evidence.waits = platform::waits(pgid.as_raw(), marker, &pids);
        evidence.missing_follow_paths = super::introspection::missing_follow_paths(pgid.as_raw(), marker, &background.secrets);
    }
    evidence
}

/// Resolve an observed lock through a still-owned endpoint's descriptors.
/// Falls back to the kernel's dev:inode identity, never an unrelated path.
pub fn lock_label(background: &Background, id: &str, pid: i32, lock: LockFile) -> String {
    background
        .get(id)
        .filter(|p| p.kind == TaskKind::Shell && p.remote.is_none() && p.status.lock().unwrap().is_none())
        .and_then(|proc| platform::lock_path(proc.pgid?.as_raw(), proc.inspection_marker.as_deref()?, pid, lock))
        .map_or_else(|| lock.to_string(), |path| background.secrets.redact(&path.to_string_lossy()))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn marker_in_env(env: &[u8], marker: &str) -> bool {
    !marker.is_empty()
        && env
            .split_inclusive(|&b| b == 0)
            .any(|item| item.strip_prefix(b"C6_TASK_INSPECTION=").and_then(|value| value.strip_suffix(&[0])) == Some(marker.as_bytes()))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn known_output(target: &ProcessTarget) -> Option<((u64, u64), u64)> {
    use std::os::unix::fs::MetadataExt;

    let path = target.output.as_ref().filter(|path| path.is_absolute())?;
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_file().then(|| ((meta.dev(), meta.ino()), meta.len()))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
type FileSizes = BTreeMap<(u64, u64), u64>;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn file_total(files: &FileSizes) -> u64 {
    files.values().copied().fold(0, u64::saturating_add)
}

#[cfg(any(target_os = "linux", test))]
mod linux_format {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Stat {
        pub pid: i32,
        pub ppid: i32,
        pub group: i32,
        pub started: u64,
        pub state: char,
        pub threads: usize,
        pub cpu_ticks: u64,
    }

    impl Stat {
        pub(super) fn live(self) -> bool {
            !matches!(self.state, 'Z' | 'X' | 'x')
        }

        pub(super) fn same_process(self, other: Self) -> bool {
            (self.pid, self.group, self.started) == (other.pid, other.group, other.started)
        }
    }

    pub(super) fn stat(pid: i32, text: &str) -> Option<Stat> {
        // comm can contain spaces, parentheses and even line breaks.
        let (head, fields) = text.rsplit_once(')')?;
        if head.split_once(" (")?.0.parse::<i32>().ok()? != pid {
            return None;
        }
        let mut fields = fields.split_ascii_whitespace();
        let state = fields.next()?.parse().ok()?;
        let ppid = fields.next()?.parse().ok()?;
        let group = fields.next()?.parse().ok()?; // field 5
        let user = fields.nth(8)?.parse::<u64>().ok()?; // field 14
        let system = fields.next()?.parse::<u64>().ok()?;
        let threads = fields.nth(4)?.parse().ok()?; // field 20
        let started = fields.nth(1)?.parse().ok()?; // field 22
        Some(Stat { pid, ppid, group, started, state, threads, cpu_ticks: user.saturating_add(system) })
    }

    pub(super) fn io_bytes(text: &str) -> Option<u64> {
        let mut read = None;
        let mut write = None;
        for (field, value) in text.lines().filter_map(|line| line.split_once(':')) {
            match field {
                "read_bytes" => read = Some(value.trim().parse::<u64>().ok()?),
                "write_bytes" => write = Some(value.trim().parse::<u64>().ok()?),
                _ => {}
            }
        }
        Some(read?.saturating_add(write?))
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Namespace {
        Flock,
        Record,
    }

    struct LockRecord<'a> {
        row: &'a str,
        namespace: Namespace,
        exclusive: bool,
        pid: i32,
        file: LockFile,
        start: u64,
        end: u64,
    }

    fn record<'a>(row: &'a str, kind: &'a str, mut fields: impl Iterator<Item = &'a str>) -> Option<LockRecord<'a>> {
        let namespace = match kind {
            "FLOCK" => Namespace::Flock,
            "POSIX" | "OFDLCK" => Namespace::Record,
            _ => return None,
        };
        fields.next()?; // ADVISORY (or legacy MANDATORY)
        let exclusive = match fields.next()? {
            "WRITE" => true,
            "READ" => false,
            _ => return None,
        };
        let pid = fields.next()?.parse().ok()?;
        let (major, rest) = fields.next()?.split_once(':')?;
        let (minor, inode) = rest.split_once(':')?;
        let file = LockFile {
            major: u64::from_str_radix(major, 16).ok()?,
            minor: u64::from_str_radix(minor, 16).ok()?,
            inode: inode.parse().ok()?,
        };
        let start = fields.next()?.parse().ok()?;
        let end = match fields.next()? {
            "EOF" => u64::MAX,
            value => value.parse().ok()?,
        };
        (start <= end).then_some(LockRecord { row, namespace, exclusive, pid, file, start, end })
    }

    pub(super) fn blockers(text: &str, owners: &BTreeMap<i32, TaskKey>) -> Vec<LockBlocker> {
        let mut holder = None;
        let mut blockers = BTreeSet::new();
        for line in text.lines() {
            let mut fields = line.split_ascii_whitespace();
            let row = fields.next().and_then(|s| s.strip_suffix(':')).filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
            let (Some(row), Some(kind)) = (row, fields.next()) else {
                holder = None;
                continue;
            };
            if kind != "->" {
                // Row numbers can repeat later. Only the contiguous group
                // headed by this granted record is evidence of a dependency.
                holder = record(row, kind, fields);
                continue;
            }
            if holder.as_ref().is_some_and(|held| held.row != row) {
                holder = None;
            }
            let Some(waiter) = fields.next().and_then(|kind| record(row, kind, fields)) else { continue };
            let Some(held) = holder.as_ref().filter(|held| {
                held.row == waiter.row
                    && held.namespace == waiter.namespace
                    && held.file == waiter.file
                    && (held.exclusive || waiter.exclusive)
                    && held.start <= waiter.end
                    && waiter.start <= held.end
            }) else {
                continue;
            };
            // An OFD owner is printed as -1. Don't guess who owns it; never
            // reinterpret a queued request as a granted lock, either.
            if waiter.pid <= 0 || held.pid <= 0 {
                continue;
            }
            let (Some(waiter_key), Some(holder_key)) = (owners.get(&waiter.pid), owners.get(&held.pid)) else { continue };
            blockers.insert(LockBlocker {
                waiter: waiter_key.clone(),
                holder: holder_key.clone(),
                waiter_pid: waiter.pid,
                holder_pid: held.pid,
                lock: held.file,
            });
        }
        blockers.into_iter().collect()
    }

    pub(super) fn cycles(blockers: &[LockBlocker]) -> BTreeSet<TaskKey> {
        let mut graph: BTreeMap<&TaskKey, BTreeSet<&TaskKey>> = BTreeMap::new();
        for blocker in blockers {
            graph.entry(&blocker.waiter).or_default().insert(&blocker.holder);
        }
        let mut cycles = BTreeSet::new();
        for (&start, edges) in &graph {
            let mut seen = BTreeSet::new();
            let mut todo: Vec<_> = edges.iter().copied().collect();
            while let Some(node) = todo.pop() {
                if node == start {
                    cycles.insert(start.clone());
                    break;
                }
                if seen.insert(node)
                    && let Some(edges) = graph.get(node)
                {
                    todo.extend(edges.iter().copied());
                }
            }
        }
        cycles
    }
}

#[cfg(test)]
mod tests {
    use super::linux_format::{blockers, cycles, io_bytes, stat};
    use super::*;

    fn key(owner: &str) -> TaskKey {
        (owner.into(), "bg1".into())
    }

    #[test]
    fn linux_stat_and_io_counters() {
        let fields = "42 (name with ) and\na newline) S 1 42 42 0 -1 0 123 0 456 0 126 27 500 600 20 0 1 0 900 4096 10";
        let p = stat(42, fields).unwrap();
        assert_eq!((p.pid, p.group, p.state, p.started, p.cpu_ticks), (42, 42, 'S', 900, 153));
        assert!(p.live());
        assert!(!stat(42, &fields.replace(") S ", ") Z ")).unwrap().live());
        assert!(p.same_process(stat(42, &fields.replace(") S ", ") R ")).unwrap()));
        assert!(!p.same_process(stat(42, &fields.replace(" 900 ", " 901 ")).unwrap()));
        assert!(stat(43, fields).is_none());
        assert_eq!(io_bytes("rchar: 500\nwchar: 90\nread_bytes: 30\nwrite_bytes: 40\ncancelled_write_bytes: 10\n"), Some(70));
        assert_eq!(io_bytes("rchar: 500\nwrite_bytes: 0\n"), None);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn launch_marker_requires_an_exact_terminated_environment_entry() {
        assert!(marker_in_env(b"OTHER=1\0C6_TASK_INSPECTION=foo\0", "foo"));
        assert!(!marker_in_env(b"OTHER=C6_TASK_INSPECTION=foo\0C6_TASK_INSPECTION=foobar\0", "foo"));
        assert!(!marker_in_env(b"C6_TASK_INSPECTION=foo", "foo"));
        assert!(!marker_in_env(b"C6_TASK_INSPECTION=\0", ""));
    }

    #[test]
    fn blocker_rows_require_a_contiguous_conflicting_grant() {
        let owners = BTreeMap::from([(10, key("a")), (11, key("b")), (12, key("c")), (13, key("d"))]);
        let lock_table = "\
1: -> FLOCK ADVISORY WRITE 12 08:01:147 0 EOF
1: FLOCK ADVISORY READ 10 08:01:147 0 EOF
1: -> POSIX ADVISORY WRITE 13 08:01:147 0 EOF
1: -> FLOCK ADVISORY WRITE 13 08:01:148 0 EOF
1: -> FLOCK ADVISORY READ 13 08:01:147 0 EOF
1: -> FLOCK ADVISORY WRITE 11 08:01:147 0 EOF
2: -> FLOCK ADVISORY WRITE 13 08:01:147 0 EOF
1: -> FLOCK ADVISORY WRITE 13 08:01:147 0 EOF
3: POSIX ADVISORY WRITE 11 08:01:147 8 14
3: -> POSIX ADVISORY WRITE 13 08:01:147 15 EOF
3:   -> POSIX ADVISORY WRITE 12 08:01:147 14 EOF
4: OFDLCK ADVISORY WRITE -1 08:01:147 0 EOF
4: -> POSIX ADVISORY WRITE 13 08:01:147 0 99
5: FLOCK ADVISORY WRITE 99 08:01:147 0 EOF
5: -> FLOCK ADVISORY WRITE 13 08:01:147 0 EOF
";
        let edges = blockers(lock_table, &owners);
        let lock = LockFile { major: 8, minor: 1, inode: 147 };
        assert_eq!(lock.to_string(), "08:01:147");
        assert_eq!(
            edges,
            [
                LockBlocker { waiter: key("b"), holder: key("a"), waiter_pid: 11, holder_pid: 10, lock },
                LockBlocker { waiter: key("c"), holder: key("b"), waiter_pid: 12, holder_pid: 11, lock },
            ]
        );
        assert!(cycles(&edges).is_empty());
    }

    #[test]
    fn cycles_include_self_and_scoped_cross_task_cycles_but_not_inbound_waiters() {
        let owners = BTreeMap::from([(10, key("a")), (11, key("a")), (12, key("b")), (13, key("c")), (14, key("d"))]);
        let lock_table = "\
1: FLOCK ADVISORY WRITE 10 08:01:147 0 EOF
1: -> FLOCK ADVISORY WRITE 11 08:01:147 0 EOF
2: FLOCK ADVISORY WRITE 12 08:01:148 0 EOF
2: -> FLOCK ADVISORY WRITE 13 08:01:148 0 EOF
2: -> FLOCK ADVISORY WRITE 14 08:01:148 0 EOF
3: FLOCK ADVISORY WRITE 13 08:01:149 0 EOF
3: -> FLOCK ADVISORY WRITE 12 08:01:149 0 EOF
";
        let edges = blockers(lock_table, &owners);
        assert_eq!(edges.len(), 4);
        assert_eq!(cycles(&edges), BTreeSet::from([key("a"), key("b"), key("c")]));
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::linux_format::{self, Stat};
    use super::*;
    use nix::libc;
    use std::ffi::OsStr;
    use std::fs::{self, File, Metadata};
    use std::io::{self, Read};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    const MAX_FDS: usize = 256;

    fn bounded(path: &Path, limit: usize) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        File::open(path).ok()?.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() <= limit).then_some(bytes)
    }

    fn proc_path(pid: i32) -> PathBuf {
        Path::new("/proc").join(pid.to_string())
    }

    fn stat(pid: i32) -> Option<Stat> {
        if pid <= 0 {
            return None;
        }
        let path = proc_path(pid);
        if fs::metadata(&path).ok()?.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        let bytes = bounded(&path.join("stat"), 4096)?;
        linux_format::stat(pid, &String::from_utf8_lossy(&bytes))
    }

    fn current(old: Stat) -> bool {
        stat(old.pid).is_some_and(|p| p.live() && p.same_process(old))
    }

    fn leader(group: i32, marker: &str) -> Option<Stat> {
        let leader = stat(group).filter(|p| p.group == group && p.live())?;
        let env = bounded(&proc_path(group).join("environ"), 256 * 1024)?;
        (marker_in_env(&env, marker) && current(leader)).then_some(leader)
    }

    fn fds(pid: i32) -> Option<BTreeSet<i32>> {
        let mut fds = BTreeSet::new();
        for fd in fs::read_dir(proc_path(pid).join("fd")).ok()?.flatten().filter_map(|entry| entry.file_name().to_str()?.parse().ok()) {
            fds.insert(fd);
            if fds.len() > MAX_FDS {
                fds.pop_last();
            }
        }
        Some(fds)
    }

    fn identity(meta: &Metadata) -> (u64, u64) {
        (meta.dev(), meta.ino())
    }

    fn fd_numbers(pid: i32) -> Option<BTreeSet<i32>> {
        let mut result = BTreeSet::new();
        for entry in fs::read_dir(proc_path(pid).join("fd")).ok()? {
            let n = entry.ok()?.file_name().to_str()?.parse().ok()?;
            result.insert(n);
            if result.len() > MAX_FDS {
                return None;
            }
        }
        Some(result)
    }

    #[derive(Default)]
    struct Inventory {
        facts: FdFacts,
        files: FileSizes,
        regular_input: bool,
        pipes: BTreeMap<i32, ((u64, u64), u32)>,
    }

    fn inventory(pid: i32, capture: &BTreeSet<(u64, u64)>) -> Option<Inventory> {
        let mut result = Inventory::default();
        let base = proc_path(pid);
        let numbers = fd_numbers(pid)?;
        for &fd in &numbers {
            let name = fd.to_string();
            let path = base.join("fd").join(&name);
            let meta = fs::metadata(&path).ok()?;
            let kind = meta.file_type();
            result.facts.has_socket |= kind.is_socket();
            if !meta.is_file() && !kind.is_fifo() {
                continue;
            }
            let info = bounded(&base.join("fdinfo").join(name), 4096)?;
            let info = std::str::from_utf8(&info).ok()?;
            let flags = info.lines().find_map(|line| line.strip_prefix("flags:")).and_then(|f| u32::from_str_radix(f.trim(), 8).ok())?;
            let inode = info.lines().find_map(|line| line.strip_prefix("ino:")).and_then(|n| n.trim().parse::<u64>().ok())?;
            if inode != meta.ino() || identity(&fs::metadata(&path).ok()?) != identity(&meta) {
                return None;
            }
            if flags & libc::O_PATH as u32 != 0 {
                continue;
            }
            let access = flags & libc::O_ACCMODE as u32;
            if meta.is_file() {
                result.regular_input |= access != libc::O_WRONLY as u32;
                if matches!(access, 1 | 2) {
                    // Held tasks inherit harness-owned stdout/stderr files.
                    // Those transport FDs alone aren't evidence of work.
                    result.facts.has_writable_regular |= !(matches!(fd, 1 | 2) && capture.contains(&identity(&meta)));
                    if meta.nlink() != 0 {
                        result.files.insert(identity(&meta), meta.len());
                    }
                }
            } else if fs::read_link(path).ok()?.as_os_str().as_bytes().starts_with(b"pipe:[") {
                // Only anonymous pipes. A named FIFO can acquire a new writer.
                result.pipes.insert(fd, (identity(&meta), access));
            }
        }
        (fd_numbers(pid)? == numbers).then_some(result)
    }

    fn wchan(pid: i32) -> Option<String> {
        let bytes = bounded(&proc_path(pid).join("wchan"), 256)?;
        let value = std::str::from_utf8(&bytes).ok()?.trim();
        (value != "0" && !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')))
            .then(|| value.to_owned())
    }

    fn cmdline(pid: i32) -> Option<Vec<u8>> {
        let mut bytes = bounded(&proc_path(pid).join("cmdline"), 64 * 1024)?;
        (bytes.pop()? == 0 && !bytes.is_empty()).then_some(bytes)
    }

    fn display_command(bytes: Option<&[u8]>) -> String {
        let Some(bytes) = bytes else { return "[command unavailable]".into() };
        bytes
            .split(|&b| b == 0)
            .map(|arg| {
                if arg.starts_with(b"# C6_TASK_INSPECTION=") {
                    arg.iter().position(|&byte| byte == b'\n').map_or(&[][..], |end| &arg[end + 1..])
                } else {
                    arg
                }
            })
            .map(String::from_utf8_lossy)
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn missing_follow(pid: i32, argv: &[u8]) -> Option<String> {
        let proc = proc_path(pid);
        if fs::read_link(proc.join("exe")).ok()?.file_name()? != "tail" {
            return None;
        }
        let same_location = |a: &Path, b: &Path| identity(&fs::metadata(a).ok()?).eq(&identity(&fs::metadata(b).ok()?)).then_some(());
        same_location(&proc.join("ns/mnt"), Path::new("/proc/self/ns/mnt"))?;
        same_location(&proc.join("root"), Path::new("/"))?;
        let (mut options, mut follow, mut operand) = (true, false, None);
        let mut args = argv.split(|&b| b == 0).skip(1);
        let count = |arg: &[u8]| {
            let value = arg.strip_prefix(b"+").or_else(|| arg.strip_prefix(b"-")).unwrap_or(arg);
            !value.is_empty() && value.iter().all(u8::is_ascii_digit)
        };
        while let Some(arg) = args.next() {
            match arg {
                b"--" if options => options = false,
                b"-f" | b"-F" | b"--follow" | b"--follow=name" | b"--follow=descriptor" if options => follow = true,
                b"--retry" | b"-q" | b"-v" if options => {}
                b"-n" | b"-c" | b"--lines" | b"--bytes" if options => {
                    if !count(args.next()?) {
                        return None;
                    }
                }
                _ if options
                    && [b"-n".as_slice(), b"-c", b"--lines=", b"--bytes="]
                        .iter()
                        .any(|prefix| arg.strip_prefix(*prefix).is_some_and(count)) => {}
                _ if options && arg.starts_with(b"-") => return None,
                _ if operand.is_none() && !arg.is_empty() && arg != b"-" => operand = Some(arg),
                _ => return None,
            }
        }
        let path = Path::new(OsStr::from_bytes(operand.filter(|_| follow)?));
        let lookup = if path.is_absolute() { proc.join("root").join(path.strip_prefix("/").ok()?) } else { proc.join("cwd").join(path) };
        // A dangling procfs root/cwd link isn't evidence about the operand.
        let base = if path.is_absolute() { "root" } else { "cwd" };
        if !fs::metadata(proc.join(base)).ok()?.is_dir() {
            return None;
        }
        fs::metadata(lookup).is_err_and(|e| e.kind() == io::ErrorKind::NotFound).then(|| path.to_string_lossy().into_owned())
    }

    fn child_ids(p: Stat) -> Option<BTreeSet<i32>> {
        // For a multithreaded process the leader's children file is not the
        // entire set. Never infer absence of children from that partial view.
        if p.threads != 1 {
            return None;
        }
        let bytes = bounded(&proc_path(p.pid).join("task").join(p.pid.to_string()).join("children"), 64 * 1024)?;
        std::str::from_utf8(&bytes).ok()?.split_ascii_whitespace().map(|pid| pid.parse().ok()).collect()
    }

    fn syscall<const N: usize>(pid: i32) -> Option<(i64, [u64; N])> {
        let bytes = bounded(&proc_path(pid).join("syscall"), 512)?;
        let mut words = std::str::from_utf8(&bytes).ok()?.split_ascii_whitespace();
        let call = words.next()?.parse().ok()?;
        let mut args = [0; N];
        for arg in &mut args {
            *arg = u64::from_str_radix(words.next()?.strip_prefix("0x")?, 16).ok()?;
        }
        Some((call, args))
    }

    fn blocked_pipe(pid: i32, fds: &Inventory) -> Option<((u64, u64), bool)> {
        let (call, [read_fd]) = syscall::<1>(pid)?;
        if call != libc::SYS_read as i64 && call != libc::SYS_readv as i64 {
            return None;
        }
        let &(pipe, mode) = fds.pipes.get(&i32::try_from(read_fd).ok()?)?;
        if mode == libc::O_WRONLY as u32 {
            return None;
        }
        let keeps_writer = fds.pipes.values().any(|&(id, access)| id == pipe && matches!(access, 1 | 2));
        Some((pipe, keeps_writer))
    }

    // None for selectors whose matching child we can't establish (including
    // process-group and pidfd selectors); Some(None) means any child.
    fn wait_target(pid: i32) -> Option<Option<i32>> {
        let (call, [first, second]) = syscall::<2>(pid)?;
        if call == libc::SYS_wait4 as i64 {
            return match first as i32 {
                -1 => Some(None),
                pid if pid > 0 => Some(Some(pid)),
                _ => None,
            };
        }
        if call == libc::SYS_waitid as i64 {
            return match first {
                0 => Some(None),                                                  // P_ALL
                1 => i32::try_from(second).ok().filter(|&pid| pid > 0).map(Some), // P_PID
                _ => None,
            };
        }
        None
    }

    fn boot_ms() -> Option<i64> {
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } != 0 {
            return None;
        }
        let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()?;
        Some(now.saturating_sub((time.tv_sec as i64).saturating_mul(1000).saturating_add(time.tv_nsec as i64 / 1_000_000)))
    }

    fn held_marker(marker: &str) -> Option<()> {
        let (_, suffix) = marker.strip_prefix("v1:")?.split_once(':')?;
        let mut parts = suffix.split('-');
        let pid = parts.next()?;
        let nonce = parts.next()?;
        let sequence = parts.next()?;
        let task = parts.next()?.strip_prefix("bg")?;
        if parts.next().is_some() || [pid, nonce, sequence, task].iter().any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit())) {
            return None;
        }
        let valid = pid.parse::<u32>().ok()? != 0
            && nonce.parse::<u128>().is_ok()
            && sequence.parse::<usize>().is_ok()
            && task.parse::<u64>().ok()? != 0;
        (valid && Background::process_marker_owner(marker).is_some_and(|owner| !owner.is_empty())).then_some(())
    }

    fn sample_marker(pid: i32, known: &BTreeSet<&str>) -> Option<String> {
        let env = bounded(&proc_path(pid).join("environ"), 256 * 1024)?;
        let mut values = env.split_inclusive(|&b| b == 0).filter_map(|entry| entry.strip_prefix(b"C6_TASK_INSPECTION="));
        let marker = std::str::from_utf8(values.next()?.strip_suffix(&[0])?).ok()?;
        (values.next().is_none() && (known.contains(marker) || held_marker(marker).is_some())).then(|| marker.to_owned())
    }

    pub(super) fn sample(targets: &[ProcessTarget], markers: &BTreeSet<String>) -> Observation {
        let mut observation = Observation::default();
        let known: BTreeSet<_> =
            targets.iter().map(|t| t.marker.as_str()).chain(markers.iter().map(String::as_str)).filter(|m| !m.is_empty()).collect();
        let Ok(proc) = fs::read_dir("/proc") else { return observation };
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok().filter(|&hz| hz != 0);
        let start_clock = boot_ms().zip(hz);
        let mut surveyed = Vec::new();
        let mut survey_read = true;
        let mut processes = BTreeMap::new();
        let mut children = BTreeMap::<i32, BTreeSet<i32>>::new();
        let mut marks = BTreeMap::new();
        for entry in proc {
            let Ok(entry) = entry else {
                survey_read = false;
                continue;
            };
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else { continue };
            let Some(p) = stat(pid) else { continue };
            if p.live()
                && let Some(marker) = sample_marker(pid, &known)
            {
                let command = display_command(cmdline(pid).as_deref());
                if !current(p) {
                    continue;
                }
                if let Some((boot, hz)) = start_clock {
                    let since_boot = (u128::from(p.started) * 1000 / u128::from(hz)).min(i64::MAX as u128) as i64;
                    surveyed.push(MarkedProcess {
                        marker: marker.clone(),
                        pid,
                        start_time_ms: boot.saturating_add(since_boot),
                        start_id: p.started,
                        command,
                    });
                }
                marks.insert(pid, marker);
            }
            children.entry(p.ppid).or_default().insert(pid);
            processes.insert(pid, p);
        }
        if survey_read && start_clock.is_some() {
            surveyed.sort_unstable_by_key(|p| p.pid);
            observation.marked = Some(surveyed);
        }

        let mut groups = BTreeMap::new();
        let mut by_marker = BTreeMap::new();
        for (index, target) in targets.iter().enumerate() {
            by_marker.entry(target.marker.as_str()).and_modify(|entry| *entry = None).or_insert(Some(index));
            if let Some(original) = processes
                .get(&target.pgid)
                .copied()
                .filter(|leader| leader.group == target.pgid && marks.get(&leader.pid) == Some(&target.marker))
            {
                groups.entry(target.pgid).and_modify(|entry| *entry = None).or_insert(Some((index, original)));
            }
        }
        let mut assigned = BTreeMap::new();
        for p in processes.values() {
            let owner = match marks.get(&p.pid) {
                Some(marker) => by_marker.get(marker.as_str()).copied().flatten(),
                None => groups.get(&p.group).copied().flatten().and_then(|(index, leader)| (p.started >= leader.started).then_some(index)),
            };
            if let Some(owner) = owner {
                assigned.insert(p.pid, owner);
            }
        }
        let mut todo: Vec<_> = assigned.keys().copied().collect();
        while let Some(parent) = todo.pop() {
            let owner = assigned[&parent];
            for &pid in children.get(&parent).into_iter().flatten() {
                // A known marker is a stronger anchor than ancestry. Never
                // appropriate another launch's process, even if nested.
                if !marks.contains_key(&pid)
                    && processes[&pid].started >= processes[&parent].started
                    && let std::collections::btree_map::Entry::Vacant(entry) = assigned.entry(pid)
                {
                    entry.insert(owner);
                    todo.push(pid);
                }
            }
        }
        let mut members = BTreeMap::<usize, Vec<Stat>>::new();
        for (pid, owner) in assigned {
            members.entry(owner).or_default().push(processes[&pid]);
        }
        let mut owners = BTreeMap::new();
        // Share the worker-UID descriptor census across blocked pipe reads.
        let mut writer_inventory = BTreeMap::new();
        for (index, members) in members {
            let target = &targets[index];
            let mut facts = BTreeMap::new();
            let mut child_ids_by_pid = BTreeMap::new();
            let mut waits = BTreeMap::new();
            let mut pipe_reads = BTreeMap::new();
            let mut pids = Vec::new();
            let mut ticks = 0u64;
            let mut io = None;
            let mut files = FileSizes::new();
            let mut read_files = false;
            let capture: BTreeSet<_> = target
                .output
                .as_ref()
                .into_iter()
                .flat_map(|out| [out.clone(), out.with_file_name("err")])
                .filter_map(|path| fs::metadata(path).ok())
                .filter(|m| m.is_file())
                .map(|m| identity(&m))
                .collect();
            if let Some((id, len)) = known_output(target) {
                files.insert(id, len);
                read_files = true;
            }
            for p in members {
                let base = proc_path(p.pid);
                let bytes = p
                    .live()
                    .then(|| bounded(&base.join("io"), 4096).and_then(|b| linux_format::io_bytes(&String::from_utf8_lossy(&b))))
                    .flatten();
                let inventory = p.live().then(|| inventory(p.pid, &capture)).flatten();
                let command = cmdline(p.pid);
                let wait = (p.state == 'S').then(|| wchan(p.pid)).flatten();
                let follow = inventory.as_ref().filter(|fds| !fds.regular_input).and_then(|_| missing_follow(p.pid, command.as_deref()?));
                let ids = (p.state == 'S').then(|| child_ids(p)).flatten();
                let pipe =
                    (p.threads == 1 && wait.as_deref() == Some("pipe_read")).then(|| blocked_pipe(p.pid, inventory.as_ref()?)).flatten();
                let target_pid = (p.threads == 1 && wait.as_deref() == Some("do_wait")).then(|| wait_target(p.pid)).flatten();
                let Some(now) = stat(p.pid).filter(|now| now.same_process(p) && now.ppid == p.ppid) else {
                    facts.insert(p.pid, ProcessFact { pid: p.pid, ppid: p.ppid, start_id: p.started, state: '?', ..Default::default() });
                    continue;
                };
                if now.state != p.state
                    || now.threads != p.threads
                    || (p.state == 'S' && !wait.as_ref().is_some_and(|wait| wchan(p.pid).as_ref() == Some(wait)))
                {
                    facts.insert(
                        p.pid,
                        ProcessFact {
                            pid: p.pid,
                            ppid: p.ppid,
                            start_id: p.started,
                            state: now.state,
                            command: display_command(command.as_deref()),
                            ..ProcessFact::default()
                        },
                    );
                } else {
                    if let Some(ids) = ids.filter(|ids| child_ids(now).as_ref() == Some(ids)) {
                        child_ids_by_pid.insert(p.pid, ids);
                    }
                    if let Some(pid) = target_pid.filter(|pid| wait_target(p.pid).as_ref() == Some(pid)) {
                        waits.insert(p.pid, pid);
                    }
                    if let Some(pipe) =
                        pipe.filter(|pipe| inventory.as_ref().is_some_and(|fds| blocked_pipe(p.pid, fds).as_ref() == Some(pipe)))
                    {
                        pipe_reads.insert(p.pid, pipe);
                    }
                    facts.insert(
                        p.pid,
                        ProcessFact {
                            pid: p.pid,
                            ppid: p.ppid,
                            start_id: p.started,
                            state: p.state,
                            wchan: wait,
                            command: display_command(command.as_deref()),
                            missing_follow: follow,
                            fds: inventory.as_ref().map(|fd| fd.facts),
                            ..ProcessFact::default()
                        },
                    );
                }
                if !now.live() {
                    continue;
                }
                pids.push(p.pid);
                ticks = ticks.saturating_add(now.cpu_ticks);
                if let Some(bytes) = bytes {
                    io = Some(io.unwrap_or(0u64).saturating_add(bytes));
                }
                if let Some(fd) = inventory {
                    read_files = true;
                    files.extend(fd.files.iter().map(|(&id, &len)| (id, len)));
                }
            }
            let still_owned = if let Some((_, original)) = groups.get(&target.pgid).copied().flatten() {
                leader(target.pgid, &target.marker).is_some_and(|now| now.same_process(original))
            } else {
                pids.iter().any(|pid| {
                    marks.get(pid) == Some(&target.marker)
                        && sample_marker(*pid, &known).as_ref() == Some(&target.marker)
                        && current(processes[pid])
                })
            };
            if !still_owned || facts.is_empty() {
                continue;
            }
            for (pid, ids) in child_ids_by_pid {
                let accounted = ids.iter().all(|child| facts.get(child).is_some_and(|p| p.ppid == pid))
                    && children.get(&pid).is_none_or(|seen| seen.is_subset(&ids));
                let zombie = waits.get(&pid).and_then(|selector| {
                    if let Some(child) = selector {
                        (ids.contains(child) && facts.get(child).is_some_and(|p| p.ppid == pid && p.state == 'Z')).then_some(*child)
                    } else if accounted && ids.iter().all(|child| facts[child].state == 'Z') {
                        ids.first().copied()
                    } else {
                        None
                    }
                });
                let fact = facts.get_mut(&pid).expect("recorded child set has a process fact");
                fact.children_complete = accounted;
                fact.zombie_child = zombie;
            }
            for (pid, (pipe, _)) in pipe_reads {
                // A blocked single-threaded reader cannot itself write, but
                // an inherited self-held writer can prevent EOF. Any other
                // live writer, or an unreadable descriptor table, is unknown.
                if survey_read
                    && processes.values().filter(|p| p.pid != pid && p.live()).all(|p| {
                        writer_inventory
                            .entry(p.pid)
                            .or_insert_with(|| {
                                let fd = inventory(p.pid, &BTreeSet::new())?;
                                current(*p).then(|| {
                                    fd.pipes
                                        .into_values()
                                        .filter_map(|(id, mode)| matches!(mode, 1 | 2).then_some(id))
                                        .collect::<BTreeSet<_>>()
                                })
                            })
                            .as_ref()
                            .is_some_and(|writers| !writers.contains(&pipe))
                    })
                    && current(processes[&pid])
                    && wchan(pid).as_deref() == Some("pipe_read")
                {
                    facts.get_mut(&pid).expect("recorded pipe has a process fact").dead_pipe = Some(pipe.1);
                }
            }
            let key = target.key();
            owners.extend(pids.iter().map(|&pid| (pid, (key.clone(), processes[&pid]))));
            observation.trees.insert(key.clone(), TreeSnapshot { processes: facts.into_values().collect() });
            observation.tasks.insert(
                key,
                TaskObservation {
                    cpu_ns: hz.map(|hz| ((ticks as u128 * 1_000_000_000) / hz as u128).min(u64::MAX as u128) as u64),
                    io_bytes: io,
                    output_bytes: read_files.then(|| file_total(&files)),
                    live_pids: Some(pids),
                },
            );
        }
        if let Some(locks) = bounded(Path::new("/proc/locks"), 4 * 1024 * 1024) {
            let owners = owners.into_iter().filter_map(|(pid, (key, old))| current(old).then_some((pid, key))).collect();
            observation.locks_observed = true;
            observation.blockers = linux_format::blockers(&String::from_utf8_lossy(&locks), &owners);
            observation.deadlocked_tasks = linux_format::cycles(&observation.blockers);
        }
        observation
    }

    pub(super) fn waits(group: i32, marker: &str, pids: &[i32]) -> Vec<ProcessWait> {
        let Some(original) = leader(group, marker) else { return Vec::new() };
        let mut waits = Vec::new();
        for &pid in pids {
            let Some(p) = stat(pid).filter(|p| p.group == group && p.live()) else { continue };
            let wchan = wchan(pid);
            if current(p) {
                waits.push(ProcessWait { pid, state: p.state, wchan });
            }
        }
        waits.sort_unstable_by_key(|p| p.pid);
        if leader(group, marker).is_some_and(|now| now.same_process(original)) { waits } else { Vec::new() }
    }

    pub(super) fn lock_path(group: i32, marker: &str, pid: i32, lock: LockFile) -> Option<PathBuf> {
        let original = leader(group, marker)?;
        let process = stat(pid).filter(|p| p.group == group && p.live())?;
        let matches = |meta: &Metadata| {
            meta.is_file()
                && meta.ino() == lock.inode
                && u64::from(libc::major(meta.dev())) == lock.major
                && u64::from(libc::minor(meta.dev())) == lock.minor
        };
        for fd in fds(pid)? {
            let link = proc_path(pid).join("fd").join(fd.to_string());
            let Ok(path) = fs::read_link(&link) else { continue };
            if path.is_absolute()
                && fs::metadata(&link).is_ok_and(|meta| matches(&meta))
                && fs::metadata(&path).is_ok_and(|meta| matches(&meta))
                && current(process)
                && leader(group, marker).is_some_and(|now| now.same_process(original))
            {
                return Some(path);
            }
        }
        None
    }
}
