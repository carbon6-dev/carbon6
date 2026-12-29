//! Local-only task inspection. Callers supply their task's PGID or launch
//! marker and original command/cwd, never an arbitrary PID or a remote command.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use nix::libc;
use serde::{Deserialize, Serialize};

const MAX_BYTES: usize = 64 * 1024;
const DEFAULT_LINES: usize = 200;
const MAX_PROCESSES: usize = 256;
const MAX_DEPTH: usize = 32;
const MAX_FDS: usize = 256;
const MAX_FILES: usize = 128;
const MAX_SCRIPT_BYTES: usize = 32 * 1024;
const MAX_SCRIPTS: usize = 8;
const MAX_COMMAND_BYTES: usize = 64 * 1024;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_PROC_ARGS: usize = 256 * 1024;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_SCAN_PIDS: usize = 65536;
const MARKER_PREFIX: &str = "C6_TASK_INSPECTION=";
const MARKER_COMMENT: &str = "# C6_TASK_INSPECTION=";

#[cfg(test)]
thread_local! {
    static INSPECTION_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn inspection_calls() -> usize {
    INSPECTION_CALLS.with(std::cell::Cell::get)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InspectOptions {
    #[serde(default)]
    pub processes: bool,
    #[serde(default)]
    pub files: bool,
    pub tail: Option<TailRequest>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskIntrospection {
    pub processes: Vec<TaskProcess>,
    pub files: Vec<TaskFile>,
    pub tail: Option<TaskTail>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskProcess {
    pub pid: i32,
    pub ppid: i32,
    pub command: String,
    pub elapsed_ms: u64,
    /// Lifetime average (one fully used core is 100%), not a sampled rate.
    pub cpu_percent: f64,
    pub rss_bytes: u64,
    pub children: Vec<TaskProcess>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskFile {
    pub path: String,
    pub size: u64,
    /// Unix epoch milliseconds, when available.
    pub modified_ms: Option<u64>,
    /// `open_now` for a writable regular descriptor, otherwise `named`
    /// for an existing literal output candidate (not proof of a write).
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TailRequest {
    /// Exact displayed path from discovery (including any redaction).
    pub path: String,
    /// Defaults to 200; requests for more lines remain bounded by 64 KiB.
    pub lines: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskTail {
    pub path: String,
    pub text: String,
    pub truncated: bool,
}

/// Inspect a local shell task. `marker` is trusted launch metadata, not a
/// caller input; no live process data is returned without a matching leader
/// before and after inspection. Without the leader, literal file hints still
/// work. This does not establish ownership of descendants that leave the group.
pub fn inspect(
    pgid: Option<i32>,
    command: &str,
    cwd: Option<&Path>,
    secrets: &crate::Secrets,
    options: &InspectOptions,
    marker: Option<&str>,
) -> io::Result<TaskIntrospection> {
    #[cfg(test)]
    INSPECTION_CALLS.with(|calls| calls.set(calls.get() + 1));
    inspect_with(&platform::Native, pgid, command, cwd, secrets, options, marker)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity(u64, u64); // device and inode

fn identity(meta: &Metadata) -> Identity {
    Identity(meta.dev(), meta.ino())
}

#[derive(Clone, Debug)]
struct Process {
    pid: i32,
    ppid: i32,
    group: i32,
    live: bool,
    started: u64, // OS-specific identity token, stable throughout process life
    elapsed_ms: u64,
    cpu_ms: f64,
    rss_bytes: u64,
    name: String,
}

impl Process {
    fn still_matches(&self, other: &Self) -> bool {
        self.pid == other.pid && self.group == other.group && self.started == other.started
    }
}

trait Backend {
    fn group_owner(&self, group: i32, marker: &str) -> Option<Process>;
    fn members(&self, group: i32, limit: usize) -> Vec<Process>;
    fn command(&self, process: &Process) -> Option<String>;
    fn writable_files(&self, process: &Process) -> Vec<(PathBuf, Identity)>;
    fn escaped(&self, _: i32, _: &str) -> Vec<Process> {
        Vec::new()
    }
    fn missing_follow(&self, _: &Process) -> Option<PathBuf> {
        None
    }
}

/// Foreground callers own a freshly created group, even after reaping its leader.
/// Unlike background inspection, this snapshot isn't used for acting on a PID.
pub(crate) fn surviving_group(group: i32, secrets: &crate::Secrets) -> (usize, Vec<(i32, String)>) {
    let backend = platform::Native;
    let members = backend.members(group, 65536);
    summarize_live(&backend, &members, secrets)
}

/// Report only; a marker inherited across setpgid/setsid doesn't give us
/// ownership of a new process group. Unreadable or cleared environments are
/// not evidence, and the scan can miss very late detaches.
pub(crate) fn escaped_foreground(group: i32, marker: &str, secrets: &crate::Secrets) -> (usize, Vec<(i32, String)>) {
    let backend = platform::Native;
    let mut escaped = backend.escaped(group, marker);
    escaped.sort_unstable_by_key(|p| p.pid);
    summarize_live(&backend, &escaped, secrets)
}

fn summarize_live(backend: &impl Backend, processes: &[Process], secrets: &crate::Secrets) -> (usize, Vec<(i32, String)>) {
    let live = processes.iter().filter(|p| p.live);
    let count = live.clone().count();
    let has_secrets = secrets.0.lock().unwrap().iter().any(|(_, value)| value.len() >= 4);
    let examples = live
        .take(5)
        .map(|p| {
            let command = backend
                .command(p)
                .unwrap_or_else(|| if has_secrets || p.name.is_empty() { "[command unavailable]".into() } else { p.name.clone() });
            let command = secrets.redact(&command).chars().take(100).map(|c| if c.is_control() { ' ' } else { c }).collect();
            (p.pid, command)
        })
        .collect();
    (count, examples)
}

pub(super) fn owns_group(group: i32, marker: &str) -> bool {
    group > 0 && !marker.is_empty() && platform::Native.group_owner(group, marker).is_some()
}

pub(super) fn missing_follow_paths(group: i32, marker: &str, secrets: &crate::Secrets) -> Vec<(i32, String)> {
    let backend = platform::Native;
    let Some(owner) = backend.group_owner(group, marker) else { return Vec::new() };
    let paths = backend
        .members(group, MAX_PROCESSES)
        .iter()
        .filter(|p| p.live)
        .filter_map(|p| {
            let path = backend.missing_follow(p)?;
            Some((p.pid, bounded_command(secrets.redact(&path.to_string_lossy())).replace(['\n', '\r'], " ")))
        })
        .collect();
    if backend.group_owner(group, marker).is_some_and(|now| owner.still_matches(&now)) { paths } else { Vec::new() }
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn missing_tail_path<'a>(mut argv: impl Iterator<Item = &'a [u8]>, cwd: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    if Path::new(OsStr::from_bytes(argv.next()?)).file_name()? != "tail" {
        return None;
    }
    let (mut options, mut follows, mut path) = (true, false, None);
    for arg in argv {
        if options && arg == b"--" {
            options = false;
        } else if options && arg.starts_with(b"-") && arg != b"-" {
            follows |= matches!(arg, b"-F" | b"-f" | b"--follow") || arg.starts_with(b"--follow=");
        } else {
            path = Some(arg);
        }
    }
    let path = path.filter(|arg| follows && !arg.is_empty() && *arg != b"-")?;
    let path = Path::new(OsStr::from_bytes(path));
    let absolute = if path.is_absolute() { path.to_owned() } else { cwd()?.join(path) };
    std::fs::metadata(absolute).is_err_and(|e| e.kind() == io::ErrorKind::NotFound).then(|| path.to_owned())
}

fn inspect_with(
    backend: &impl Backend,
    pgid: Option<i32>,
    command: &str,
    cwd: Option<&Path>,
    secrets: &crate::Secrets,
    options: &InspectOptions,
    marker: Option<&str>,
) -> io::Result<TaskIntrospection> {
    let want_files = options.files || options.tail.is_some();
    if !options.processes && !want_files {
        return Ok(TaskIntrospection::default());
    }
    let mut result = TaskIntrospection::default();
    let owner = pgid
        .filter(|g| *g > 0)
        .zip(marker.filter(|m| !m.is_empty()))
        .and_then(|(g, marker)| backend.group_owner(g, marker).map(|owner| (owner, marker)));
    let mut members = owner.as_ref().map_or_else(Vec::new, |(owner, _)| {
        let g = owner.group;
        let mut members = backend.members(g, MAX_PROCESSES);
        members.retain(|p| p.group == g && p.pid > 0);
        members.sort_by_key(|p| p.pid);
        members.dedup_by_key(|p| p.pid);
        members.truncate(MAX_PROCESSES);
        members
    });
    if options.processes {
        let mut views = BTreeMap::new();
        let has_secrets = secrets.0.lock().unwrap().iter().any(|(_, value)| value.len() >= 4);
        for p in &mut members {
            // Kernels can truncate the fallback process name mid-secret.
            let command = backend
                .command(p)
                .unwrap_or_else(|| if has_secrets { "[command unavailable]".into() } else { std::mem::take(&mut p.name) });
            views.insert(
                p.pid,
                TaskProcess {
                    pid: p.pid,
                    ppid: p.ppid,
                    command: bounded_command(secrets.redact(&command)),
                    elapsed_ms: p.elapsed_ms,
                    cpu_percent: if p.elapsed_ms == 0 { 0.0 } else { p.cpu_ms * 100.0 / p.elapsed_ms as f64 },
                    rss_bytes: p.rss_bytes,
                    children: Vec::new(),
                },
            );
        }
        result.processes = process_tree(views);
    }
    if !want_files {
        if !owner_matches(backend, owner.as_ref()) {
            result.processes.clear();
        }
        return Ok(result);
    }

    let mut candidates = BTreeMap::new();
    let mut live_paths = Vec::new();
    for p in &members {
        live_paths.extend(backend.writable_files(p));
        if live_paths.len() >= MAX_FILES * 4 {
            break;
        }
    }
    if owner_matches(backend, owner.as_ref()) {
        for (path, id) in live_paths {
            add_candidate(&mut candidates, &path, Some(id));
        }
    } else {
        result.processes.clear();
    }
    if candidates.len() < MAX_FILES {
        for path in named_files(command, cwd) {
            add_candidate(&mut candidates, &path, None);
        }
    }

    let mut matched = None;
    for (path, candidate) in candidates {
        let display = secrets.redact(&path.to_string_lossy());
        if options.tail.as_ref().is_some_and(|r| r.path == display) {
            if matched.is_some() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "ambiguous discovered path"));
            }
            matched = Some((path, candidate.id, display.clone(), candidate.open_now));
        }
        if options.files {
            result.files.push(TaskFile {
                path: display,
                size: candidate.size,
                modified_ms: candidate.modified_ms,
                source: if candidate.open_now { "open_now" } else { "named" }.into(),
            });
        }
    }
    let mut live_tail = false;
    if let Some(request) = &options.tail {
        let (path, id, display, open_now) =
            matched.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "tail path is not a discovered regular file"))?;
        live_tail = open_now;
        result.tail = Some(read_tail(&path, id, display, request.lines, secrets)?);
    }
    // File traversal and tail reads can outlive the earlier ownership check.
    // Never return live-discovered data after losing the launch identity.
    // Static command hints remain available without a running group.
    if owner.is_some() && !owner_matches(backend, owner.as_ref()) {
        result.processes.clear();
        result.files.retain(|file| file.source != "open_now");
        if live_tail {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "task launch identity changed during inspection"));
        }
    }
    Ok(result)
}

fn owner_matches(backend: &impl Backend, owner: Option<&(Process, &str)>) -> bool {
    owner.is_some_and(|(old, marker)| backend.group_owner(old.group, marker).is_some_and(|new| old.still_matches(&new)))
}

fn process_tree(mut remaining: BTreeMap<i32, TaskProcess>) -> Vec<TaskProcess> {
    let mut by_parent: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
    let mut roots = Vec::new();
    for p in remaining.values() {
        if p.pid != p.ppid && remaining.contains_key(&p.ppid) {
            by_parent.entry(p.ppid).or_default().push(p.pid);
        } else {
            roots.push(p.pid);
        }
    }
    fn take(pid: i32, depth: usize, remaining: &mut BTreeMap<i32, TaskProcess>, children: &BTreeMap<i32, Vec<i32>>) -> Option<TaskProcess> {
        let mut node = remaining.remove(&pid)?;
        if depth < MAX_DEPTH
            && let Some(pids) = children.get(&pid)
        {
            node.children = pids.iter().filter_map(|&p| take(p, depth + 1, remaining, children)).collect();
        }
        Some(node)
    }
    let mut result: Vec<_> = roots.into_iter().filter_map(|p| take(p, 1, &mut remaining, &by_parent)).collect();
    // A race during enumeration could yield a cycle; very deep trees are
    // also split into multiple roots to bound recursion and serialization.
    while let Some((&pid, _)) = remaining.first_key_value() {
        result.extend(take(pid, 1, &mut remaining, &by_parent));
    }
    result
}

struct Candidate {
    id: Identity,
    size: u64,
    modified_ms: Option<u64>,
    open_now: bool,
}

fn add_candidate(candidates: &mut BTreeMap<PathBuf, Candidate>, path: &Path, expected: Option<Identity>) {
    let Some(path) = physical_path(path) else { return };
    if candidates.len() >= MAX_FILES || candidates.contains_key(&path) {
        return;
    }
    if let Ok((_, _, stat, id)) = locate_regular(&path, expected) {
        candidates.insert(
            path,
            Candidate {
                id,
                size: stat.st_size.max(0) as u64,
                modified_ms: (stat.st_mtime as i128 * 1000 + stat.st_mtime_nsec as i128 / 1_000_000).try_into().ok(),
                open_now: expected.is_some(),
            },
        );
    }
}

fn bounded_command(mut text: String) -> String {
    let mut end = text.len().min(4096);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// Walk from an already-open root with NOFOLLOW on every component. Check
/// regular type and identity without requiring permissions to read contents.
fn locate_regular(path: &Path, expected: Option<Identity>) -> io::Result<(File, CString, libc::stat, Identity)> {
    let bad_path = || io::Error::new(io::ErrorKind::InvalidInput, "not a safe absolute file path");
    let changed = || io::Error::new(io::ErrorKind::InvalidData, "discovered file changed or is not regular");
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(bad_path());
    }
    let common = libc::O_NOFOLLOW | libc::O_CLOEXEC;
    #[cfg(target_os = "linux")]
    let dir_flags = libc::O_PATH | libc::O_DIRECTORY | common;
    // Darwin O_SEARCH permits traversal without directory read permission.
    #[cfg(target_os = "macos")]
    let dir_flags = libc::O_SEARCH | libc::O_DIRECTORY | common;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | common;
    let mut dir = OpenOptions::new().read(true).custom_flags(dir_flags).open("/")?;
    while let Some(component) = parts.next() {
        let Component::Normal(name) = component else { return Err(bad_path()) };
        let name = CString::new(name.as_bytes()).map_err(|_| bad_path())?;
        if parts.peek().is_some() {
            let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), dir_flags) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            dir = unsafe { File::from_raw_fd(fd) };
            continue;
        }
        let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
        if unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), status.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let status = unsafe { status.assume_init() };
        // Darwin and Linux expose different integer widths for these fields.
        #[allow(clippy::unnecessary_cast)]
        let before = Identity(status.st_dev as u64, status.st_ino as u64);
        if status.st_mode & libc::S_IFMT != libc::S_IFREG || expected.is_some_and(|id| id != before) {
            return Err(changed());
        }
        return Ok((dir, name, status, before));
    }
    Err(bad_path())
}

/// Compare fstat with discovery and fstatat; never read a replacement inode.
fn open_regular(path: &Path, expected: Option<Identity>) -> io::Result<(File, Metadata)> {
    let (dir, name, _, before) = locate_regular(path, expected)?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file() || identity(&meta) != before {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "discovered file changed or is not regular"));
    }
    Ok((file, meta))
}

fn read_tail(path: &Path, id: Identity, display: String, lines: Option<usize>, secrets: &crate::Secrets) -> io::Result<TaskTail> {
    let (mut file, meta) = open_regular(path, Some(id))?;
    let start = meta.len().saturating_sub(MAX_BYTES as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(meta.len() - start).read_to_end(&mut bytes)?;
    let redacted = secrets.redact(&String::from_utf8_lossy(&bytes));
    // Only a secret crossing the start of the read can have an unmatched
    // prefix here. Omit that entire potential fragment (lossy UTF-8 can
    // expand a byte threefold), and do not emit a partial first line if it
    // has a newline. Redact before clipping the window/lines.
    let mut cut = 0;
    if start != 0 {
        let overlap = secrets.0.lock().unwrap().iter().map(|(_, value)| value.len()).filter(|&n| n >= 4).max().unwrap_or(0);
        cut = overlap.saturating_mul(3).min(redacted.len());
        while !redacted.is_char_boundary(cut) {
            cut += 1;
        }
        if let Some(i) = redacted[cut..].find('\n') {
            cut += i + 1;
        }
    }
    let keep_lines = lines.unwrap_or(DEFAULT_LINES).clamp(1, MAX_BYTES);
    let remaining = &redacted[cut..];
    let body = remaining.strip_suffix('\n').unwrap_or(remaining);
    if let Some((i, _)) = body.rmatch_indices('\n').nth(keep_lines - 1) {
        cut += i + 1;
    }
    cut = cut.max(redacted.len().saturating_sub(MAX_BYTES));
    while !redacted.is_char_boundary(cut) {
        cut += 1;
    }
    Ok(TaskTail { path: display, text: redacted[cut..].to_owned(), truncated: start != 0 || cut != 0 })
}

// Literal shell hints only. There is intentionally no expansion, execution,
// script sourcing, PATH search, recursive directory scan or interpretation
// of shell/application language. Refuse syntax we cannot tokenize safely.
#[derive(Debug, PartialEq)]
enum Token {
    Word(String, bool), // bool: static literal
    Output,
    OtherRedirect,
    Separator,
}

fn shell_tokens(text: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    let mut word = String::new();
    let mut started = false;
    let mut literal = true;
    let mut quote = None;
    let flush = |tokens: &mut Vec<Token>, word: &mut String, started: &mut bool, literal: &mut bool| {
        if *started {
            tokens.push(Token::Word(std::mem::take(word), *literal));
        }
        *started = false;
        *literal = true;
    };
    while let Some(c) = chars.next() {
        if c == '\0' {
            return None;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if q == '"' && c == '\\' {
                let next = chars.next()?;
                if !matches!(next, '$' | '`' | '"' | '\\' | '\n') {
                    word.push('\\');
                }
                if next != '\n' {
                    word.push(next);
                }
            } else {
                if q == '"' && matches!(c, '$' | '`') {
                    // No command substitutions: the closing quote may be
                    // part of a nested command, not the enclosing word.
                    if c == '`' || chars.peek() == Some(&'(') {
                        return None;
                    }
                    literal = false;
                }
                word.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                started = true;
            }
            '\\' => {
                let next = chars.next()?;
                if next != '\n' {
                    started = true;
                    word.push(next);
                }
            }
            '#' if !started => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        tokens.push(Token::Separator);
                        break;
                    }
                }
            }
            ' ' | '\t' => flush(&mut tokens, &mut word, &mut started, &mut literal),
            '<' if matches!(chars.peek().copied(), Some('<' | '(')) => {
                // Here-documents/strings and process substitutions can
                // otherwise make data look like unrelated shell commands.
                return None;
            }
            '>' if chars.peek() == Some(&'(') => return None,
            '<' | '>' => {
                if started && literal && !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) {
                    word.clear();
                    started = false;
                }
                flush(&mut tokens, &mut word, &mut started, &mut literal);
                let mut output = c == '>';
                if chars.peek() == Some(&'>') || (c == '>' && chars.peek() == Some(&'|')) {
                    chars.next();
                }
                if chars.peek() == Some(&'&') {
                    chars.next();
                    output = false;
                }
                tokens.push(if output { Token::Output } else { Token::OtherRedirect });
            }
            '&' if chars.peek() == Some(&'>') => {
                flush(&mut tokens, &mut word, &mut started, &mut literal);
                chars.next();
                if chars.peek() == Some(&'>') {
                    chars.next();
                }
                tokens.push(Token::Output);
            }
            '\n' | ';' | '|' | '&' | '(' | ')' => {
                flush(&mut tokens, &mut word, &mut started, &mut literal);
                tokens.push(Token::Separator);
            }
            '`' => return None,
            '$' if matches!(chars.peek().copied(), Some('(' | '\'' | '"')) => return None,
            _ => {
                if matches!(c, '$' | '*' | '?' | '[' | '{' | '}' | '~') {
                    literal = false;
                }
                word.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    flush(&mut tokens, &mut word, &mut started, &mut literal);
    Some(tokens)
}

fn literal_path(value: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if value.is_empty() || value == "-" || value.len() > 4096 {
        return None;
    }
    let path = Path::new(value);
    let path = if path.is_absolute() { path.to_owned() } else { cwd?.join(path) };
    physical_path(&path)
}

fn physical_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    // These standard Darwin aliases are not arbitrary user-provided links.
    // Use their physical spellings and still reject all symlinks on open.
    #[cfg(target_os = "macos")]
    for (alias, physical) in [("/tmp", "/private/tmp"), ("/var", "/private/var"), ("/etc", "/private/etc")] {
        if let Ok(rest) = path.strip_prefix(alias) {
            return Some(Path::new(physical).join(rest).components().collect());
        }
    }
    Some(path.components().collect())
}

fn log_flag(word: &str) -> bool {
    matches!(word, "--log-file" | "--logfile" | "--log" | "--output-log" | "--log-path" | "--log_file")
}

fn shell_program(program: &str) -> bool {
    matches!(Path::new(program).file_name().and_then(OsStr::to_str), Some("sh" | "bash" | "zsh" | "dash" | "ksh"))
}

fn shell_shebang(text: &str) -> bool {
    let Some(line) = text.lines().next().and_then(|line| line.strip_prefix("#!")) else { return false };
    let mut words = line.split_whitespace();
    let Some(interpreter) = words.next() else { return false };
    shell_program(interpreter) || (interpreter == "/usr/bin/env" && words.find(|w| *w != "-S").is_some_and(shell_program))
}

fn named_files(command: &str, cwd: Option<&Path>) -> BTreeSet<PathBuf> {
    #[derive(Default)]
    struct Hints {
        files: BTreeSet<PathBuf>,
        scripts: BTreeSet<PathBuf>,
    }
    impl Hints {
        fn add(&mut self, word: &str, cwd: Option<&Path>) {
            if self.files.len() < MAX_FILES {
                self.files.extend(literal_path(word, cwd));
            }
        }

        fn scan(&mut self, command: &str, mut cwd: Option<&Path>, depth: usize) {
            if command.len() > MAX_COMMAND_BYTES || depth >= 3 {
                return;
            }
            let Some(tokens) = shell_tokens(command) else { return };
            for segment in tokens.split(|t| *t == Token::Separator) {
                let mut argv = Vec::new();
                let mut iter = segment.iter();
                while let Some(token) = iter.next() {
                    match token {
                        Token::Output => {
                            if let Some(Token::Word(word, true)) = iter.next() {
                                self.add(word, cwd);
                            }
                        }
                        Token::OtherRedirect => {
                            iter.next();
                        }
                        Token::Word(word, literal) => argv.push((word.as_str(), *literal)),
                        Token::Separator => unreachable!(),
                    }
                }
                let argv = argv.as_slice();
                let argv = argv
                    .iter()
                    .position(|(word, _)| {
                        !matches!(*word, "exec" | "command" | "env" | "then" | "do" | "else" | "if") && !word.contains('=')
                    })
                    .map_or(&[][..], |i| &argv[i..]);
                let Some((&(program, true), args)) = argv.split_first() else { continue };
                let basename = Path::new(program).file_name().and_then(OsStr::to_str).unwrap_or("");
                if matches!(basename, "cd" | "pushd" | "popd") {
                    // Do not resolve later relative paths against a cwd
                    // the shell may have changed (conditional success, etc).
                    cwd = None;
                    continue;
                }
                let mut want_log = false;
                let mut positional = false;
                for &(arg, literal) in args {
                    if want_log {
                        if literal && !arg.starts_with('-') {
                            self.add(arg, cwd);
                        }
                        want_log = false;
                    }
                    if !literal {
                        continue;
                    }
                    if arg == "--" && !positional {
                        positional = true;
                    } else if basename == "tee" {
                        if positional || !arg.starts_with('-') {
                            self.add(arg, cwd);
                        }
                    } else if !positional && log_flag(arg) {
                        want_log = true;
                    } else if !positional
                        && let Some((flag, path)) = arg.split_once('=')
                        && log_flag(flag)
                    {
                        self.add(path, cwd);
                    }
                }
                let shell = shell_program(program);
                let script = if shell {
                    match args {
                        [(flag, true), (inline, true), ..] if matches!(*flag, "-c" | "-lc" | "-cl") => {
                            self.scan(inline, cwd, depth + 1);
                            None
                        }
                        [("--", true), (script, true), ..] => Some(*script),
                        [(script, true), ..] if !script.starts_with('-') => Some(*script),
                        _ => None,
                    }
                } else if program.contains('/') {
                    Some(program)
                } else {
                    None
                };
                if let Some(path) = script.and_then(|word| literal_path(word, cwd))
                    && self.scripts.len() < MAX_SCRIPTS
                    && self.scripts.insert(path.clone())
                    && let Ok((file, meta)) = open_regular(&path, None)
                    && meta.len() <= MAX_SCRIPT_BYTES as u64
                {
                    let mut text = String::new();
                    if file.take(MAX_SCRIPT_BYTES as u64 + 1).read_to_string(&mut text).is_ok()
                        && text.len() <= MAX_SCRIPT_BYTES
                        && (shell || path.extension() == Some(OsStr::new("sh")) || shell_shebang(&text))
                    {
                        self.scan(&text, cwd, depth + 1);
                    }
                }
            }
        }
    }
    let mut hints = Hints::default();
    hints.scan(command, cwd, 0);
    hints.files
}

#[cfg(any(test, target_os = "linux"))]
fn linux_stat(pid: i32, stat: &str, uptime_ms: u64, hz: u64, page_bytes: u64) -> Option<Process> {
    let (head, rest) = stat.rsplit_once(')')?;
    let (id, name) = head.split_once(" (")?;
    if id.parse::<i32>().ok()? != pid || hz == 0 {
        return None;
    }
    let mut fields = rest.split_ascii_whitespace();
    let live = !matches!(fields.next()?, "Z" | "X" | "x"); // field 3: state
    let ppid = fields.next()?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    let user = fields.nth(8)?.parse::<u64>().ok()?; // field 14
    let system = fields.next()?.parse::<u64>().ok()?;
    let started = fields.nth(6)?.parse::<u64>().ok()?; // field 22
    let rss = fields.nth(1)?.parse::<i64>().ok()?; // field 24
    Some(Process {
        pid,
        ppid,
        group,
        live,
        started,
        elapsed_ms: uptime_ms.saturating_sub(started.saturating_mul(1000) / hz),
        cpu_ms: (user as f64 + system as f64) * 1000.0 / hz as f64,
        rss_bytes: (rss.max(0) as u64).saturating_mul(page_bytes),
        name: name.to_owned(),
    })
}

#[cfg(any(test, target_os = "linux"))]
fn linux_fd_writable(info: &str, id: Identity) -> bool {
    let flags = info.lines().find_map(|line| line.strip_prefix("flags:")).and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok());
    let ino = info.lines().find_map(|line| line.strip_prefix("ino:")).and_then(|ino| ino.trim().parse::<u64>().ok());
    flags.is_some_and(|f| matches!((f as i32) & libc::O_ACCMODE, libc::O_WRONLY | libc::O_RDWR)) && ino.is_none_or(|i| i == id.1)
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn env_owns(bytes: &[u8], marker: &str) -> bool {
    bytes
        .split_inclusive(|&b| b == 0)
        .any(|item| item.strip_prefix(MARKER_PREFIX.as_bytes()).and_then(|v| v.strip_suffix(&[0])) == Some(marker.as_bytes()))
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn visible_arg(arg: &[u8]) -> &[u8] {
    if arg.starts_with(MARKER_COMMENT.as_bytes()) {
        return arg.iter().position(|&b| b == b'\n').map_or(&[], |i| &arg[i + 1..]);
    }
    arg
}

#[cfg(any(test, target_os = "macos"))]
fn mac_procargs(bytes: &[u8]) -> Option<(Vec<&[u8]>, &[u8])> {
    let count = i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?);
    if !(1..=MAX_COMMAND_BYTES as i32).contains(&count) {
        return None;
    }
    let rest = bytes.get(4..)?;
    // XNU's exec_extract_strings aligns argv to the target pointer width.
    // sysctl_procargsx strips exactly the 16-byte `executable_path=` prefix
    // and prepends argc, so padding is relative to `rest`, not `bytes`.
    // Both supported macOS architectures use 8-byte pointers. Don't skip
    // arbitrary NULs: an empty argv[0] would shift envp into displayed argv.
    let path_end = rest.iter().position(|&b| b == 0)?;
    let arg_start = (path_end + 1).next_multiple_of(8);
    if path_end == 0 || rest.get(path_end..arg_start)?.iter().any(|&b| b != 0) {
        return None;
    }
    let mut rest = rest.get(arg_start..)?;
    let mut argv = Vec::new();
    for _ in 0..count {
        let end = rest.iter().position(|&b| b == 0)?;
        argv.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    Some((argv, rest))
}

#[cfg(any(test, target_os = "macos"))]
fn mac_argv(bytes: &[u8]) -> Option<String> {
    let (argv, _) = mac_procargs(bytes)?;
    Some(argv.into_iter().map(visible_arg).map(String::from_utf8_lossy).collect::<Vec<_>>().join(" "))
}

#[cfg(any(test, target_os = "macos"))]
fn mac_fd_writable(openflags: u32) -> bool {
    // libproc exposes kernel FREAD/FWRITE, not the userspace O_ACCMODE.
    const FWRITE: u32 = 2;
    openflags & FWRITE != 0
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::fs;

    pub(super) struct Native;

    fn bounded(path: &Path, limit: usize) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        File::open(path).ok()?.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() <= limit).then_some(bytes)
    }

    fn number(name: &OsStr) -> Option<i32> {
        name.to_str()?.parse::<i32>().ok().filter(|n| *n >= 0)
    }

    fn proc_path(pid: i32) -> PathBuf {
        Path::new("/proc").join(pid.to_string())
    }

    fn stat(pid: i32, uptime: u64, hz: u64, page: u64) -> Option<Process> {
        let path = proc_path(pid);
        if fs::metadata(&path).ok()?.uid() != unsafe { libc::geteuid() } {
            return None;
        }
        let bytes = bounded(&path.join("stat"), 4096)?;
        linux_stat(pid, &String::from_utf8_lossy(&bytes), uptime, hz, page)
    }

    fn matches(process: &Process) -> bool {
        stat(process.pid, 0, 1, 0).is_some_and(|current| process.still_matches(&current))
    }

    impl Backend for Native {
        fn group_owner(&self, group: i32, marker: &str) -> Option<Process> {
            let leader = stat(group, 0, 1, 0).filter(|p| p.group == group)?;
            let env = bounded(&proc_path(group).join("environ"), MAX_PROC_ARGS)?;
            (env_owns(&env, marker) && matches(&leader)).then_some(leader)
        }

        fn members(&self, group: i32, limit: usize) -> Vec<Process> {
            let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as u64;
            let uptime = bounded(Path::new("/proc/uptime"), 128)
                .and_then(|bytes| {
                    let time = std::str::from_utf8(&bytes).ok()?.split_whitespace().next()?.parse::<f64>().ok()?;
                    Some((time * 1000.0) as u64)
                })
                .unwrap_or(0);
            let Ok(entries) = fs::read_dir("/proc") else { return Vec::new() };
            // /proc cannot filter by PGID. Retain only matching PIDs, with
            // deterministic preference for smaller/usually older PIDs.
            let mut matched = BTreeMap::new();
            for pid in entries.flatten().filter_map(|e| number(&e.file_name())).filter(|&pid| pid > 0) {
                if let Some(p) = stat(pid, uptime, hz, page).filter(|p| p.group == group) {
                    matched.insert(pid, p);
                    if matched.len() > limit {
                        matched.pop_last();
                    }
                }
            }
            matched.into_values().collect()
        }

        fn command(&self, process: &Process) -> Option<String> {
            let bytes = bounded(&proc_path(process.pid).join("cmdline"), MAX_COMMAND_BYTES)?;
            if bytes.is_empty() || bytes.last() != Some(&0) || !matches(process) {
                return None;
            }
            let args = bytes[..bytes.len() - 1].split(|&b| b == 0).map(visible_arg).map(String::from_utf8_lossy).collect::<Vec<_>>();
            Some(args.join(" "))
        }

        fn escaped(&self, group: i32, marker: &str) -> Vec<Process> {
            let Ok(entries) = fs::read_dir("/proc") else { return Vec::new() };
            entries
                .flatten()
                .filter_map(|e| number(&e.file_name()))
                .filter(|&pid| pid > 0)
                .take(MAX_SCAN_PIDS)
                .filter_map(|pid| {
                    let p = stat(pid, 0, 1, 0).filter(|p| p.live && p.group != group)?;
                    let env = bounded(&proc_path(pid).join("environ"), MAX_PROC_ARGS)?;
                    (env_owns(&env, marker) && stat(pid, 0, 1, 0).is_some_and(|now| now.live && p.still_matches(&now))).then_some(p)
                })
                .collect()
        }

        fn missing_follow(&self, process: &Process) -> Option<PathBuf> {
            let proc = proc_path(process.pid);
            let bytes = bounded(&proc.join("cmdline"), MAX_COMMAND_BYTES)?;
            let bytes = bytes.strip_suffix(&[0])?;
            let path = missing_tail_path(bytes.split(|&b| b == 0), || fs::read_link(proc.join("cwd")).ok())?;
            matches(process).then_some(path)
        }

        fn writable_files(&self, process: &Process) -> Vec<(PathBuf, Identity)> {
            if !matches(process) {
                return Vec::new();
            }
            let proc = proc_path(process.pid);
            let dir = proc.join("fd");
            let mut files = Vec::new();
            let Ok(entries) = fs::read_dir(&dir) else { return files };
            let mut fds = BTreeSet::new();
            for fd in entries.flatten().filter_map(|e| number(&e.file_name())) {
                fds.insert(fd);
                if fds.len() > MAX_FDS {
                    fds.pop_last();
                }
            }
            for fd in fds {
                let fd = fd.to_string();
                let link = dir.join(&fd);
                let Ok(meta) = fs::metadata(&link) else { continue };
                if !meta.is_file() || meta.nlink() == 0 {
                    continue;
                }
                let id = identity(&meta);
                let Some(info) = bounded(&proc.join("fdinfo").join(&fd), 1024) else { continue };
                if !linux_fd_writable(&String::from_utf8_lossy(&info), id) {
                    continue;
                }
                let Ok(path) = fs::read_link(&link) else { continue };
                if path.is_absolute() && fs::metadata(&link).is_ok_and(|now| identity(&now) == id) {
                    files.push((path, id));
                }
            }
            if matches(process) { files } else { Vec::new() }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[derive(Default)]
    struct Fake {
        members: Vec<Process>,
        argv: BTreeMap<i32, String>,
        fds: BTreeMap<i32, Vec<(PathBuf, Identity)>>,
        scans: Cell<usize>,
        argv_reads: Cell<usize>,
        fd_reads: Cell<usize>,
        owner_reads: Cell<usize>,
        replace_owner: bool,
        replace_owner_after: Option<usize>,
    }

    impl Backend for Fake {
        fn group_owner(&self, group: i32, marker: &str) -> Option<Process> {
            let reads = self.owner_reads.get();
            self.owner_reads.set(reads + 1);
            if marker != "owned" {
                return None;
            }
            let mut leader = self.members.iter().find(|p| p.pid == group && p.group == group)?.clone();
            if (self.replace_owner && reads > 0) || self.replace_owner_after.is_some_and(|after| reads >= after) {
                leader.started += 1;
            }
            Some(leader)
        }
        fn members(&self, _: i32, _: usize) -> Vec<Process> {
            self.scans.set(self.scans.get() + 1);
            self.members.clone()
        }
        fn command(&self, p: &Process) -> Option<String> {
            self.argv_reads.set(self.argv_reads.get() + 1);
            self.argv.get(&p.pid).cloned()
        }
        fn writable_files(&self, p: &Process) -> Vec<(PathBuf, Identity)> {
            self.fd_reads.set(self.fd_reads.get() + 1);
            self.fds.get(&p.pid).cloned().unwrap_or_default()
        }
    }

    fn process(pid: i32, parent: i32, group: i32) -> Process {
        Process {
            pid,
            ppid: parent,
            group,
            live: true,
            started: 1230,
            elapsed_ms: 1000,
            cpu_ms: 100.0,
            rss_bytes: 4096,
            name: "worker".into(),
        }
    }

    #[test]
    fn reports_a_missing_tail_follow_target_relative_to_the_process_cwd() {
        let cwd = tempfile::tempdir().unwrap();
        let missing = PathBuf::from("build output.log");
        let argv: &[&[u8]] = &[b"/usr/bin/tail", b"-n", b"+1", b"--follow=name", b"--retry", b"build output.log"];
        let check = |argv: &[&[u8]]| missing_tail_path(argv.iter().copied(), || Some(cwd.path().to_owned()));
        assert_eq!(check(argv), Some(missing.clone()));
        assert_eq!(check(&[b"tail", b"-F", b"--", b"-log"]), Some(PathBuf::from("-log")));
        assert_eq!(check(&[b"tail", b"--", b"-F", b"build output.log"]), None);
        assert_eq!(check(&[b"other", b"-F", b"build output.log"]), None);
        fs::write(cwd.path().join(missing), "data").unwrap();
        assert_eq!(check(argv), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_only_exactly_marked_live_processes_outside_the_original_group() {
        use std::os::unix::process::CommandExt;
        use std::process::{Child, Command, Stdio};

        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let marker = format!("fg-fixture-{}-{}", std::process::id(), dir.path().display());
        let spawn = |marker: &str| {
            Fixture(
                Command::new("/bin/cat")
                    .arg0("cat example-sensitive-value")
                    .env("C6_TASK_INSPECTION", marker)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            )
        };
        // Independently created groups model the original group, an escapee,
        // and a same-UID unrelated process. Open stdin keeps each one live.
        let original = spawn(&marker);
        let escaped = spawn(&marker);
        let _unrelated = spawn(&format!("{marker}-different"));
        let secrets = crate::Secrets::default();
        secrets.0.lock().unwrap().push(("FIXTURE".into(), "example-sensitive-value".into()));
        let (count, examples) = escaped_foreground(original.0.id() as i32, &marker, &secrets);
        assert_eq!(count, 1);
        assert_eq!(examples, vec![(escaped.0.id() as i32, "cat [secret:FIXTURE]".into())]);
    }

    fn labeled(path: &Path) -> String {
        physical_path(path).unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn linux_fixture_parses_group_cpu_rss_and_open_modes() {
        let fields =
            ["S", "10", "10", "1", "0", "0", "0", "0", "0", "0", "0", "25", "5", "0", "0", "20", "0", "1", "0", "100", "8192", "3"];
        let p = linux_stat(11, &format!("11 (child ) stage) {}", fields.join(" ")), 3000, 100, 4096).unwrap();
        assert_eq!((p.pid, p.ppid, p.group, p.name.as_str()), (11, 10, 10, "child ) stage"));
        assert_eq!((p.elapsed_ms, p.cpu_ms, p.rss_bytes), (2000, 300.0, 12288));
        let id = Identity(7, 55);
        assert!(linux_fd_writable("pos:\t4\nflags:\t0100001\nino:\t55\n", id));
        assert!(linux_fd_writable("flags:\t0100002\nino:\t55\n", id));
        assert!(!linux_fd_writable("flags:\t0100000\nino:\t55\n", id));
        assert!(!linux_fd_writable("flags:\t0100001\nino:\t56\n", id));
        let fake = Fake { members: vec![process(10, 1, 10), p], ..Fake::default() };
        let result = inspect_with(
            &fake,
            Some(10),
            "",
            None,
            &crate::Secrets::default(),
            &InspectOptions { processes: true, ..InspectOptions::default() },
            Some("owned"),
        )
        .unwrap();
        assert_eq!(result.processes[0].children[0].cpu_percent, 15.0);
        assert_eq!(result.processes[0].children[0].rss_bytes, 12288);
    }

    #[test]
    fn mac_fixture_parses_only_argv_and_kernel_write_flags() {
        let mut bytes = 3i32.to_ne_bytes().to_vec();
        bytes.extend_from_slice(b"/bin/bash\0\0\0\0\0\0\0bash\0child.sh\0\0PASS=not-an-argument\0C6_TASK_INSPECTION=owned\0");
        assert_eq!(mac_argv(&bytes).as_deref(), Some("bash child.sh "));
        let (_, env) = mac_procargs(&bytes).unwrap();
        assert!(env_owns(env, "owned"));
        assert!(!env_owns(env, "own"));
        assert!(!env_owns(b"OTHER_C6_TASK_INSPECTION=owned\0", "owned"));
        assert!(!env_owns(b"C6_TASK_INSPECTION=owned", "owned"));
        assert!(mac_fd_writable(2)); // FWRITE
        assert!(mac_fd_writable(3)); // FREAD | FWRITE
        assert!(!mac_fd_writable(1)); // FREAD
        assert!(mac_argv(&bytes[..15]).is_none());
        let mut padded = bytes.clone();
        padded[4 + 10] = b'X'; // Nonzero byte inside /bin/bash's required padding.
        assert!(mac_argv(&padded).is_none());
        let mut empty_first = 2i32.to_ne_bytes().to_vec();
        empty_first.extend_from_slice(b"/bin/sh\0\0# C6_TASK_INSPECTION=owned\necho ok\0SECRET=value\0");
        assert_eq!(mac_argv(&empty_first).as_deref(), Some(" echo ok"));
        let mut fake = Fake { members: vec![process(10, 1, 10)], ..Fake::default() };
        fake.argv.insert(10, mac_argv(&bytes).unwrap());
        let result = inspect_with(
            &fake,
            Some(10),
            "",
            None,
            &crate::Secrets::default(),
            &InspectOptions { processes: true, ..InspectOptions::default() },
            Some("owned"),
        )
        .unwrap();
        assert_eq!(result.processes[0].command, "bash child.sh ");
        assert!(!serde_json::to_string(&result).unwrap().contains("not-an-argument"));
    }

    #[test]
    fn fake_backend_only_inspects_requested_owned_group_and_roots_orphans() {
        let mut fake =
            Fake { members: vec![process(11, 10, 10), process(15, 2, 10), process(12, 11, 12), process(10, 2, 10)], ..Fake::default() };
        fake.argv.insert(11, "sh child.sh payload_value".into());
        let secrets = crate::Secrets::default();
        secrets.0.lock().unwrap().push(("TEST".into(), "payload_value".into()));
        assert_eq!(
            inspect_with(&fake, Some(10), "", None, &secrets, &InspectOptions::default(), Some("owned")).unwrap(),
            TaskIntrospection::default()
        );
        assert_eq!((fake.scans.get(), fake.owner_reads.get()), (0, 0));
        let result = inspect_with(
            &fake,
            Some(10),
            "",
            None,
            &secrets,
            &InspectOptions { processes: true, ..InspectOptions::default() },
            Some("owned"),
        )
        .unwrap();
        assert_eq!(result.processes.iter().map(|p| p.pid).collect::<Vec<_>>(), [10, 15]);
        assert_eq!(result.processes[0].children[0].command, "sh child.sh [secret:TEST]");
        assert_eq!(result.processes[0].children[0].cpu_percent, 10.0);
        assert!(result.processes[0].children[0].children.is_empty());
        assert_eq!((fake.scans.get(), fake.argv_reads.get(), fake.fd_reads.get()), (1, 3, 0));
    }

    #[test]
    fn fails_closed_without_marker_or_if_group_is_recycled() {
        let fake = Fake { members: vec![process(10, 1, 10)], replace_owner: true, ..Fake::default() };
        let secrets = crate::Secrets::default();
        let opts = InspectOptions { processes: true, ..InspectOptions::default() };
        assert!(inspect_with(&fake, Some(10), "", None, &secrets, &opts, None).unwrap().processes.is_empty());
        assert_eq!(fake.owner_reads.get(), 0);
        assert!(inspect_with(&fake, Some(10), "", None, &secrets, &opts, Some("owned")).unwrap().processes.is_empty());
        assert_eq!(fake.owner_reads.get(), 2);
        assert_eq!(fake.scans.get(), 1);
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn native_backend_inspects_only_the_marked_fixture_group() {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        use std::process::{Child, Command, Stdio};

        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = physical_path(dir.path()).unwrap().join("native.log");
        fs::write(&path, "fixture output\n").unwrap();
        let marker = format!("fixture-{}-{}", std::process::id(), path.display());
        // The shell itself holds the file as its output and says ready on
        // the pipe, then waits on stdin. It never execs: macOS hides the
        // environment of Apple binaries such as cat, so only the shell's
        // marker comment identifies the group. One inspection after the
        // line must find the file: no polling.
        let command = format!("# {MARKER_PREFIX}{marker}\nexec 3>&1 >>native.log\necho ready >&3\nexec 3>&-\nread -r _");
        let child = Command::new("/bin/sh")
            .args(["-c", &command])
            .current_dir(dir.path())
            .env("C6_TASK_INSPECTION", &marker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut fixture = Fixture(child);
        let mut ready = String::new();
        std::io::BufReader::new(fixture.0.stdout.take().unwrap()).read_line(&mut ready).unwrap();
        assert_eq!(ready, "ready\n", "fixture exited before opening its file");
        let pgid = fixture.0.id() as i32;
        let options = InspectOptions { processes: true, files: true, tail: None };
        let result = inspect(Some(pgid), "", None, &crate::Secrets::default(), &options, Some(&marker)).unwrap();
        assert!(
            result.files.iter().any(|file| file.source == "open_now" && file.path == labeled(&path)),
            "marked fixture's writable file was not discovered: {:?}",
            result.files
        );
        assert!(result.processes.iter().any(|process| process.pid == pgid));
        let result = inspect(Some(pgid), "", None, &crate::Secrets::default(), &options, Some("different-launch")).unwrap();
        assert!(result.processes.is_empty());
        assert!(result.files.is_empty());
    }

    #[test]
    fn loses_live_files_and_tail_if_owner_changes_after_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let path = physical_path(dir.path()).unwrap().join("output.log");
        fs::write(&path, "fixture output\n").unwrap();
        let id = identity(&fs::metadata(&path).unwrap());
        let fake = Fake {
            members: vec![process(10, 1, 10)],
            fds: BTreeMap::from([(10, vec![(path.clone(), id)])]),
            replace_owner_after: Some(2),
            ..Fake::default()
        };
        let options = InspectOptions { processes: true, files: true, tail: None };
        let result = inspect_with(&fake, Some(10), "", None, &crate::Secrets::default(), &options, Some("owned")).unwrap();
        assert!(result.processes.is_empty());
        assert!(result.files.is_empty());
        fake.owner_reads.set(0);
        let options = InspectOptions { tail: Some(TailRequest { path: labeled(&path), lines: None }), ..options };
        let error = inspect_with(&fake, Some(10), "", None, &crate::Secrets::default(), &options, Some("owned")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn static_files_are_literal_bounded_and_do_not_run_scripts() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("wrapper"), "#!/bin/sh\nprintf x > script.log\nsh child\n").unwrap();
        fs::write(dir.path().join("child"), "echo x | tee -a 'nested log'\n").unwrap();
        fs::write(dir.path().join("program.py"), "#!/usr/bin/python3\nprint('x'); echo q > should-not-find\n").unwrap();
        let command = "./wrapper; ./program.py; sh -lc 'exec stage --log-file inline.log'; echo x 2>>err.log 2>&1 <input; \
                       runner --log-file=run.log; echo x > \"$VAR\"; # > comment.log\n cd elsewhere; echo > no.log";
        let paths = named_files(command, Some(dir.path()));
        let names = paths.iter().map(|p| p.file_name().unwrap().to_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(names, ["err.log", "inline.log", "nested log", "run.log", "script.log"]);
        assert!(!dir.path().join("script.log").exists());
        assert!(named_files("cat <<EOF\ntee fake\nEOF", Some(dir.path())).is_empty());
    }

    #[test]
    fn files_and_tails_are_scoped_deduplicated_and_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let secret = "secret_value";
        let open = dir.path().join(format!("{secret}.log"));
        let named = dir.path().join("named.log");
        let unrelated = dir.path().join("unrelated.log");
        fs::write(&open, format!("first\n{secret}\nlast\n")).unwrap();
        fs::write(&named, "unused\n").unwrap();
        fs::write(&unrelated, "do not read\n").unwrap();
        let mut fake = Fake { members: vec![process(10, 1, 10)], ..Fake::default() };
        fake.fds.insert(10, vec![(open.clone(), identity(&fs::metadata(&open).unwrap()))]);
        let secrets = crate::Secrets::default();
        secrets.0.lock().unwrap().push(("TEST".into(), secret.into()));
        let command = format!("tee -a named.log {secret}.log");
        let display = secrets.redact(&labeled(&open));
        let opts =
            InspectOptions { files: true, tail: Some(TailRequest { path: display.clone(), lines: Some(2) }), ..InspectOptions::default() };
        let result = inspect_with(&fake, Some(10), &command, Some(dir.path()), &secrets, &opts, Some("owned")).unwrap();
        assert_eq!(result.files.len(), 2);
        assert!(result.files.iter().any(|f| f.path == display && f.source == "open_now"));
        assert!(result.files.iter().any(|f| f.path == labeled(&named) && f.source == "named" && f.size == 7));
        assert_eq!(result.tail.unwrap(), TaskTail { path: display, text: "[secret:TEST]\nlast\n".into(), truncated: true });
        assert_eq!(fake.argv_reads.get(), 0);
        let opts = InspectOptions { tail: Some(TailRequest { path: labeled(&unrelated), lines: None }), ..InspectOptions::default() };
        assert_eq!(
            inspect_with(&fake, Some(10), &command, Some(dir.path()), &secrets, &opts, Some("owned")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn refuses_symlink_components_special_files_and_discovery_inode_swaps() {
        let dir = tempfile::tempdir().unwrap();
        let path = physical_path(dir.path()).unwrap();
        let real = path.join("real");
        fs::create_dir(&real).unwrap();
        let log = real.join("log");
        fs::write(&log, "old").unwrap();
        let (_, _, _, old) = locate_regular(&log, None).unwrap();
        fs::rename(&log, real.join("old")).unwrap(); // keep the old inode allocated
        fs::write(&log, "new").unwrap();
        assert!(open_regular(&log, Some(old)).is_err());
        symlink(&log, path.join("link.log")).unwrap();
        symlink(&real, path.join("alias")).unwrap();
        assert!(open_regular(&path.join("link.log"), None).is_err());
        assert!(open_regular(&path.join("alias/log"), None).is_err());
        let pipe = path.join("pipe");
        let name = CString::new(pipe.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(open_regular(&pipe, None).is_err());
    }

    #[test]
    fn tail_is_bounded_and_omits_a_secret_crossing_the_read_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = physical_path(dir.path()).unwrap().join("long.log");
        let secret = "secret_at_window";
        let secrets = crate::Secrets::default();
        secrets.0.lock().unwrap().push(("TEST".into(), secret.into()));
        let rest = format!("\n{}\nlast\n", "x".repeat(MAX_BYTES - (secret.len() - 5) - 7));
        fs::write(&path, format!("{secret}{rest}")).unwrap();
        let (_, _, _, id) = locate_regular(&path, None).unwrap();
        let result = read_tail(&path, id, labeled(&path), None, &secrets).unwrap();
        assert!(result.truncated && result.text.len() <= MAX_BYTES);
        assert!(!result.text.contains("at_window"));
        assert!(result.text.ends_with("last\n"));

        fs::write(&path, "x\n".repeat(300)).unwrap();
        let default = read_tail(&path, id, labeled(&path), None, &secrets).unwrap();
        assert_eq!(default.text.lines().count(), DEFAULT_LINES);
        assert!(default.truncated);
        let requested = read_tail(&path, id, labeled(&path), Some(500), &secrets).unwrap();
        assert_eq!(requested.text.lines().count(), 300);
        assert!(!requested.truncated);
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::OsString;
    use std::mem::{MaybeUninit, size_of, size_of_val};
    use std::os::unix::ffi::OsStringExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    pub(super) struct Native;

    // These SDK constants and the prefix of vnode_fdinfowithpath are
    // not currently exposed by libc. The nested vnode layout is from libc.
    const PROC_PGRP_ONLY: u32 = 2;
    const PROC_UID_ONLY: u32 = 4;
    const PROC_PIDFDVNODEPATHINFO: i32 = 2;
    #[repr(C)]
    struct ProcFileInfo {
        openflags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guardflags: u32,
    }
    #[repr(C)]
    struct VnodeFdInfoWithPath {
        file: ProcFileInfo,
        vnode: libc::vnode_info_path,
    }

    // Match sys/proc_info.h on the supported 64-bit Darwin ABIs. Keep the
    // handwritten prefix and libc's nested layout checked at compile time.
    const _: () = {
        assert!(size_of::<ProcFileInfo>() == 24);
        assert!(std::mem::offset_of!(ProcFileInfo, offset) == 8);
        assert!(std::mem::offset_of!(VnodeFdInfoWithPath, vnode) == 24);
        assert!(std::mem::offset_of!(libc::vnode_info_path, vip_path) == 152);
        assert!(size_of::<VnodeFdInfoWithPath>() == 1200);
        assert!(size_of::<libc::proc_fdinfo>() == 8);
    };

    fn snapshot(pid: i32) -> Option<Process> {
        let mut data = MaybeUninit::<libc::proc_taskallinfo>::uninit();
        let size = size_of::<libc::proc_taskallinfo>() as i32;
        if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKALLINFO, 0, data.as_mut_ptr().cast(), size) } != size {
            return None;
        }
        let data = unsafe { data.assume_init() };
        let bsd = &data.pbsd;
        if bsd.pbi_pid != pid as u32 || bsd.pbi_uid != unsafe { libc::geteuid() } {
            return None;
        }
        let started = bsd.pbi_start_tvsec.saturating_mul(1_000_000).saturating_add(bsd.pbi_start_tvusec);
        let elapsed_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|now| u64::try_from(now.as_micros()).ok())
            .map_or(0, |now| now.saturating_sub(started) / 1000);
        let name = bsd.pbi_name.iter().copied().take_while(|&c| c != 0).map(|c| c as u8).collect::<Vec<_>>();
        Some(Process {
            pid,
            ppid: bsd.pbi_ppid as i32,
            group: bsd.pbi_pgid as i32,
            live: bsd.pbi_status != 5, // SZOMB
            started,
            elapsed_ms,
            cpu_ms: (data.ptinfo.pti_total_user as f64 + data.ptinfo.pti_total_system as f64) / 1_000_000.0,
            rss_bytes: data.ptinfo.pti_resident_size,
            name: String::from_utf8_lossy(&name).into_owned(),
        })
    }

    fn matches(process: &Process) -> bool {
        snapshot(process.pid).is_some_and(|current| process.still_matches(&current))
    }

    fn procargs(pid: i32) -> Option<Vec<u8>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // XNU can return a truncated snapshot as success with a full
        // buffer. Reject such snapshots rather than displaying a fragment.
        let mut bytes = vec![0u8; MAX_PROC_ARGS];
        let mut size = bytes.len();
        let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), mib.len() as u32, bytes.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
        if rc != 0 || size >= bytes.len() {
            return None;
        }
        bytes.truncate(size);
        Some(bytes)
    }

    fn listed_pids(kind: u32, filter: u32, limit: usize) -> Vec<i32> {
        let mut pids = vec![0i32; limit];
        let size = size_of_val(pids.as_slice()) as i32;
        let count = unsafe { libc::proc_listpids(kind, filter, pids.as_mut_ptr().cast(), size) };
        pids.truncate(count.clamp(0, size) as usize / size_of::<i32>());
        pids.retain(|&pid| pid > 0);
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    fn writable_vnode(pid: i32, fd: i32) -> Option<(PathBuf, Identity)> {
        let mut data = MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
        let size = size_of::<VnodeFdInfoWithPath>() as i32;
        if unsafe { libc::proc_pidfdinfo(pid, fd, PROC_PIDFDVNODEPATHINFO, data.as_mut_ptr().cast(), size) } != size {
            return None;
        }
        let data = unsafe { data.assume_init() };
        let stat = &data.vnode.vip_vi.vi_stat;
        if !mac_fd_writable(data.file.openflags) || stat.vst_mode & libc::S_IFMT != libc::S_IFREG || stat.vst_nlink == 0 {
            return None;
        }
        let bytes = data.vnode.vip_path.iter().flatten().copied().take_while(|&c| c != 0).map(|c| c as u8).collect::<Vec<_>>();
        let path = PathBuf::from(OsString::from_vec(bytes));
        path.is_absolute().then_some((path, Identity(stat.vst_dev as libc::dev_t as u64, stat.vst_ino)))
    }

    impl Backend for Native {
        fn group_owner(&self, group: i32, marker: &str) -> Option<Process> {
            let leader = snapshot(group).filter(|p| p.group == group)?;
            let bytes = procargs(group)?;
            let (argv, env) = mac_procargs(&bytes)?;
            // XNU may omit envp for restricted Apple executables. Use an
            // exact marker comment on the launched shell's command argument
            // as the fallback; it is stripped from displayed commands.
            let marked_arg = argv.iter().any(|arg| {
                arg.strip_prefix(MARKER_COMMENT.as_bytes()).and_then(|rest| rest.split(|&b| b == b'\n').next()) == Some(marker.as_bytes())
            });
            ((marked_arg || env_owns(env, marker)) && matches(&leader)).then_some(leader)
        }

        fn members(&self, group: i32, limit: usize) -> Vec<Process> {
            listed_pids(PROC_PGRP_ONLY, group as u32, limit.saturating_mul(4).min(MAX_SCAN_PIDS))
                .into_iter()
                .filter_map(snapshot)
                .filter(|p| p.group == group)
                .take(limit)
                .collect()
        }

        fn command(&self, process: &Process) -> Option<String> {
            let bytes = procargs(process.pid)?;
            if matches(process) { mac_argv(&bytes) } else { None }
        }

        fn escaped(&self, group: i32, marker: &str) -> Vec<Process> {
            listed_pids(PROC_UID_ONLY, unsafe { libc::geteuid() }, MAX_SCAN_PIDS)
                .into_iter()
                .filter_map(|pid| {
                    let p = snapshot(pid).filter(|p| p.live && p.group != group)?;
                    let bytes = procargs(pid)?;
                    let (_, env) = mac_procargs(&bytes)?;
                    (env_owns(env, marker) && snapshot(pid).is_some_and(|now| now.live && p.still_matches(&now))).then_some(p)
                })
                .collect()
        }

        fn missing_follow(&self, process: &Process) -> Option<PathBuf> {
            let bytes = procargs(process.pid)?;
            let (argv, _) = mac_procargs(&bytes)?;
            let path = missing_tail_path(argv.into_iter(), || {
                let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
                let size = size_of::<libc::proc_vnodepathinfo>() as i32;
                if unsafe { libc::proc_pidinfo(process.pid, libc::PROC_PIDVNODEPATHINFO, 0, info.as_mut_ptr().cast(), size) } != size {
                    return None;
                }
                let info = unsafe { info.assume_init() };
                let bytes: Vec<u8> =
                    info.pvi_cdir.vip_path.as_flattened().iter().copied().take_while(|&b| b != 0).map(|b| b as u8).collect();
                (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(&bytes)))
            })?;
            matches(process).then_some(path)
        }

        fn writable_files(&self, process: &Process) -> Vec<(PathBuf, Identity)> {
            if !matches(process) {
                return Vec::new();
            }
            let mut fds: [MaybeUninit<libc::proc_fdinfo>; MAX_FDS] = [const { MaybeUninit::uninit() }; MAX_FDS];
            let size = size_of_val(&fds) as i32;
            let count = unsafe { libc::proc_pidinfo(process.pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size) };
            let count = count.clamp(0, size) as usize / size_of::<libc::proc_fdinfo>();
            let files = fds
                .into_iter()
                .take(count)
                .filter_map(|entry| {
                    let entry = unsafe { entry.assume_init() };
                    if entry.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                        return None;
                    }
                    writable_vnode(process.pid, entry.proc_fd)
                })
                .collect();
            if matches(process) { files } else { Vec::new() }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;
    pub(super) struct Native;
    impl Backend for Native {
        fn group_owner(&self, _: i32, _: &str) -> Option<Process> {
            None
        }
        fn members(&self, _: i32, _: usize) -> Vec<Process> {
            Vec::new()
        }
        fn command(&self, _: &Process) -> Option<String> {
            None
        }
        fn writable_files(&self, _: &Process) -> Vec<(PathBuf, Identity)> {
            Vec::new()
        }
    }
}
