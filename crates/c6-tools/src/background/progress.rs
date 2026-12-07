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
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSampler;

impl ProcessSampler for SystemSampler {
    fn sample(&self, tasks: &[ProcessTarget]) -> Observation {
        platform::sample(tasks)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    /// Missing or default entries mean unknown, not that a process exited.
    pub tasks: BTreeMap<TaskKey, TaskObservation>,
    /// Direct observed lock dependencies between supplied task groups.
    pub blockers: Vec<LockBlocker>,
    /// An empty lock graph is conclusive only if the kernel table was read.
    pub locks_observed: bool,
    /// Tasks in a cycle of attributed lock dependencies, including self edges.
    /// This is task-level evidence, not a guarantee about all threads of a task.
    pub deadlocked_tasks: BTreeSet<TaskKey>,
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
        pub group: i32,
        pub started: u64,
        pub state: char,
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
        let group = fields.nth(1)?.parse().ok()?; // field 5
        let user = fields.nth(8)?.parse::<u64>().ok()?; // field 14
        let system = fields.next()?.parse::<u64>().ok()?;
        let started = fields.nth(6)?.parse().ok()?; // field 22
        Some(Stat { pid, group, started, state, cpu_ticks: user.saturating_add(system) })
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
    use std::fs::{self, File, Metadata};
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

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

    fn writable_files(pid: i32) -> Option<FileSizes> {
        let mut files = FileSizes::new();
        let base = proc_path(pid);
        for fd in fds(pid)? {
            let fd = fd.to_string();
            let path = base.join("fd").join(&fd);
            let Ok(meta) = fs::metadata(&path) else { continue };
            if !meta.is_file() || meta.nlink() == 0 {
                continue;
            }
            let Some(info) = bounded(&base.join("fdinfo").join(fd), 4096) else { continue };
            let info = String::from_utf8_lossy(&info);
            let flags = info.lines().find_map(|line| line.strip_prefix("flags:")).and_then(|f| u32::from_str_radix(f.trim(), 8).ok());
            let inode = info.lines().find_map(|line| line.strip_prefix("ino:")).and_then(|n| n.trim().parse::<u64>().ok());
            if matches!(flags.map(|f| f & 0o3), Some(1 | 2))
                && inode == Some(meta.ino())
                && fs::metadata(path).is_ok_and(|now| identity(&now) == identity(&meta))
            {
                files.insert(identity(&meta), meta.len());
            }
        }
        Some(files)
    }

    pub(super) fn sample(targets: &[ProcessTarget]) -> Observation {
        let mut observation = Observation::default();
        let mut groups = BTreeMap::new();
        for target in targets {
            if let Some(leader) = leader(target.pgid, &target.marker) {
                // Ambiguous attribution must not connect tasks through a PID.
                groups.entry(target.pgid).and_modify(|entry| *entry = None).or_insert(Some((target, leader, Vec::new())));
            }
        }
        if groups.is_empty() {
            return observation;
        }
        let Ok(proc) = fs::read_dir("/proc") else { return observation };
        for entry in proc.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else { continue };
            let Some(p) = stat(pid).filter(|p| p.live()) else { continue };
            if let Some(Some((_, _, members))) = groups.get_mut(&p.group) {
                members.push(p);
            }
        }
        let locks = bounded(Path::new("/proc/locks"), 4 * 1024 * 1024);
        let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok().filter(|&hz| hz != 0);
        let mut owners = BTreeMap::new();
        for (target, original, mut members) in groups.into_values().flatten() {
            let mut pids = Vec::new();
            let mut ticks = 0u64;
            let mut io = None;
            let mut files = FileSizes::new();
            let mut read_files = false;
            if let Some((id, len)) = known_output(target) {
                files.insert(id, len);
                read_files = true;
            }
            members.sort_unstable_by_key(|p| p.pid);
            for p in members {
                let bytes = bounded(&proc_path(p.pid).join("io"), 4096).and_then(|b| linux_format::io_bytes(&String::from_utf8_lossy(&b)));
                let outputs = writable_files(p.pid);
                if !current(p) {
                    continue;
                }
                pids.push(p.pid);
                ticks = ticks.saturating_add(p.cpu_ticks);
                if let Some(bytes) = bytes {
                    io = Some(io.unwrap_or(0u64).saturating_add(bytes));
                }
                if let Some(outputs) = outputs {
                    read_files = true;
                    files.extend(outputs);
                }
            }
            if !pids.contains(&original.pid) || !leader(target.pgid, &target.marker).is_some_and(|now| now.same_process(original)) {
                continue;
            }
            let key = target.key();
            owners.extend(pids.iter().map(|&pid| (pid, key.clone())));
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
        if let Some(locks) = locks {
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
            let wchan = bounded(&proc_path(pid).join("wchan"), 256).and_then(|b| {
                let value = std::str::from_utf8(&b).ok()?.trim();
                // Return kernel symbols only; zero means unavailable/running.
                (value != "0" && !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.')))
                    .then(|| value.to_owned())
            });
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
