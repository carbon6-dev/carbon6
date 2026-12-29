//! Background tasks: shell commands started by `bash` with
//! `run_in_background`, and subagents started by Task with
//! `run_in_background`. Read with `bash_output`, stopped with `kill_shell`.
//! Claude Code's CLI-owned tasks are also observed here for read-only UI
//! inspection; they keep their own notification and cancellation lifecycle.
//!
//! The runtime can register a sink to hear when tasks start and end; the
//! worker logs them and, when a task asked to be noticed, tells the agent.

use std::collections::HashMap;
use std::io::Read as _;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use c6_llm::ToolSpec;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{Concurrency, Tool, ToolCtx, ToolOutput};

pub mod introspection;
pub mod progress;
pub use introspection::{InspectOptions, TaskIntrospection};

/// Output kept per stream (and combined model buffer); older bytes are dropped.
const KEEP_BYTES: usize = 1024 * 1024;
/// How much of the end of a task's output goes into its notice.
const TAIL_LINES: usize = 40;
const TAIL_BYTES: usize = 4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskKind {
    Shell,
    Agent,
    /// Observed, not executed or individually stoppable by carbon6.
    ClaudeCode,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Shell => "shell",
            TaskKind::Agent => "agent",
            TaskKind::ClaudeCode => "claude_code",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Started,
    /// Observation only: never replaces the task's lifecycle in the journal.
    Progress,
    Stalled,
    /// A one-shot wait result, not a task lifecycle event.
    Subscription,
    /// Ended by itself (exit code in `exit_code`).
    Finished,
    /// Upstream reported failure without a process exit code.
    Failed,
    /// Its owning CLI exited without reporting an outcome.
    Lost,
    /// Stopped by the agent (`kill_shell`).
    Stopped,
    /// Stopped by the user (from the UI).
    StoppedByUser,
}

/// A background task started or ended.
#[derive(Clone, Debug)]
pub struct TaskEvent {
    pub id: String,
    /// For a wait result carrying a subagent's terminal report: the task
    /// whose ordinary report this replaces, and its terminal state.
    pub settled_agent: Option<(String, TaskState)>,
    pub kind: TaskKind,
    /// The command, or the subagent's description.
    pub description: String,
    pub state: TaskState,
    /// Tell the agent when it ends.
    pub notify: bool,
    pub exit_code: Option<i32>,
    pub elapsed: Duration,
    /// The end of its output (a subagent: its report).
    pub output: String,
    /// A shell task's process group.
    pub pgid: Option<i32>,
    /// A Claude Code task's kind as the CLI names it (`local_bash`,
    /// `local_agent`, ...); empty for carbon6's own.
    pub native_type: String,
    /// That Claude Code task holds its turn (a foreground command or
    /// subagent, until the CLI moves it to the background).
    pub foreground: bool,
}

pub type TaskSink = tokio::sync::mpsc::UnboundedSender<TaskEvent>;

/// Worker-local writer ownership, independent of asynchronous task notices.
/// Reserve before creating a process; unknown ownership survives cancellation.
#[async_trait]
pub trait ShellOwner: Send + Sync {
    async fn reserve(&self, task_id: &str) -> std::io::Result<String>;
    async fn launched(&self, reservation: &str, local_pgid: Option<i32>) -> std::io::Result<()>;
    /// Only a failed spawn, before any child exists, may abandon a reservation.
    async fn not_launched(&self, reservation: &str) -> std::io::Result<()>;
}

/// Read-only inspection of a background task; matches the API DTO.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<crate::subscriptions::Progress>,
    pub task_id: String,
    pub kind: String,
    pub command: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub stdin: TaskStream,
    pub stdout: TaskStream,
    pub stderr: TaskStream,
    /// CLI-owned tasks expose a combined file, never separate pipes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combined: Option<TaskStream>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub introspection: Option<TaskIntrospection>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskStream {
    pub text: String,
    pub dropped_bytes: u64,
    pub note: String,
}

/// Launch identity and outcome for a counted local shell, retained even when
/// it completes before the process monitor's first sample.
#[derive(Clone, Debug)]
pub struct ProcessRecord {
    pub id: String,
    pub marker: String,
    pub command: String,
    pub live: bool,
    pub completed_ms: Option<u64>,
    pub completed_at: Option<Instant>,
}

/// Snapshot of an exact, unexpired `wait_for` on a counted local shell.
#[derive(Clone, Debug)]
pub struct ProcessWaitRegistration {
    pub expected_seconds: Option<u64>,
    pub id: String,
    pub command_id: String,
    pub task_id: String,
    pub marker: String,
    /// Age and time left, both from the same monotonic clock reading. A
    /// monitor can subtract/add these to its own injected timestamp.
    pub elapsed_ms: u64,
    pub remaining_ms: u64,
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

pub struct BackgroundProc {
    spool: Mutex<Option<std::fs::File>>,
    restored_agent: bool,
    expected_seconds: Option<u64>,
    pub command: String,
    pub kind: TaskKind,
    pub notify: bool,
    started: Instant,
    pgid: Option<Pid>,
    cwd: Option<std::path::PathBuf>,
    /// Inherited launch evidence, checked only when inspection is requested.
    /// A numeric process group alone is unsafe after PID reuse or adoption.
    inspection_marker: Option<String>,
    cancel: Option<CancellationToken>,
    out: Mutex<Output>,
    status: Mutex<Option<i32>>,
    finished_elapsed: Mutex<Option<Duration>>,
    /// Set by kill: by whom.
    stopped: Mutex<Option<TaskState>>,
    /// Readers whose drain finished (EOF, or explicitly incomplete output).
    eof: AtomicUsize,
    eof_changed: tokio::sync::Notify,
    output_incomplete: AtomicBool,
    /// On an SSH target: where it recorded its process group there.
    remote: Option<(Arc<crate::remote::SshHost>, String)>,
    progress: Mutex<Option<(String, Arc<crate::subscriptions::Subscriptions>)>>,
}

#[derive(Default)]
struct Output {
    combined: Buf,
    stdout: Buf,
    stderr: Buf,
}

#[derive(Default)]
struct Buf {
    data: Vec<u8>,
    /// Bytes dropped from the front, so `read` positions stay absolute.
    dropped: usize,
    /// Absolute position up to which the model has seen output.
    read: usize,
}

impl Buf {
    fn push(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
        if self.data.len() > KEEP_BYTES {
            let excess = self.data.len() - KEEP_BYTES;
            self.data.drain(..excess);
            self.dropped += excess;
        }
    }

    fn snapshot(&self, secrets: &crate::Secrets, note: &str) -> TaskStream {
        TaskStream { text: secrets.redact(&String::from_utf8_lossy(&self.data)), dropped_bytes: self.dropped as u64, note: note.to_owned() }
    }
}

impl BackgroundProc {
    fn new(command: &str, kind: TaskKind, notify: bool, pgid: Option<Pid>, cancel: Option<CancellationToken>) -> Self {
        Self {
            spool: Mutex::default(),
            restored_agent: false,
            expected_seconds: None,
            command: command.to_owned(),
            kind,
            notify,
            started: Instant::now(),
            pgid,
            cwd: None,
            inspection_marker: None,
            cancel,
            out: Mutex::default(),
            status: Mutex::new(None),
            finished_elapsed: Mutex::new(None),
            stopped: Mutex::new(None),
            eof: AtomicUsize::new(0),
            eof_changed: tokio::sync::Notify::new(),
            output_incomplete: AtomicBool::new(false),
            remote: None,
            progress: Mutex::default(),
        }
    }

    fn counted_local_marker(&self) -> Option<&str> {
        (self.kind == TaskKind::Shell && self.notify && self.remote.is_none()).then_some(())?;
        self.inspection_marker.as_deref()
    }

    fn push_output(&self, bytes: &[u8], stderr: bool) {
        use std::io::Write;
        if let Some(file) = self.spool.lock().unwrap().as_mut()
            && file.write_all(bytes).is_err()
        {
            self.output_incomplete.store(true, Ordering::Release);
        }
        let mut out = self.out.lock().unwrap();
        out.combined.push(bytes);
        if stderr {
            out.stderr.push(bytes);
        } else {
            out.stdout.push(bytes);
        }
        drop(out);
        if let Some((id, events)) = self.progress.lock().unwrap().as_ref() {
            events.output(id, &String::from_utf8_lossy(bytes));
        }
    }

    fn reader_finished(&self) {
        self.eof.fetch_add(1, Ordering::Release);
        self.eof_changed.notify_one();
    }

    async fn wait_for_readers(&self) {
        while self.eof.load(Ordering::Acquire) != 2 {
            self.eof_changed.notified().await;
        }
    }

    /// File-backed held tasks have no pipe HUP to observe. Preserve the
    /// historical exit-file boundary, but label surviving writers honestly.
    fn stop_held_descendants(&self) {
        if let Some(pg) = self.pgid
            && killpg(pg, None).is_ok()
        {
            let _ = killpg(pg, Signal::SIGKILL);
            self.output_incomplete.store(true, Ordering::Release);
        }
    }

    /// The last lines of its output (without marking them read).
    fn tail(&self, secrets: &crate::Secrets) -> String {
        let out = self.out.lock().unwrap();
        // Redact before clipping: clipping first could expose part of a secret.
        let text = secrets.redact(&String::from_utf8_lossy(&out.combined.data));
        let lines: Vec<&str> = text.lines().collect();
        let mut t = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
        if t.len() > TAIL_BYTES {
            let mut cut = t.len() - TAIL_BYTES;
            while !t.is_char_boundary(cut) {
                cut += 1;
            }
            t = format!("…{}", &t[cut..]);
        }
        t
    }
}

#[derive(Default)]
pub struct Background {
    procs: Mutex<HashMap<String, Arc<BackgroundProc>>>,
    native: Mutex<NativeTasks>,
    next: std::sync::atomic::AtomicU64,
    sink: Arc<crate::subscriptions::Subscriptions>,
    shell_owner: Mutex<Option<Arc<dyn ShellOwner>>>,
    shell_contexts: Mutex<Vec<CancellationToken>>,
    secrets: crate::Secrets,
    /// Non-secret local defaults, shared with the session's foreground tools.
    command_env: Mutex<Vec<(String, String)>>,
    /// Commands run here, or on this SSH target.
    ssh: Option<Arc<crate::remote::SshHost>>,
    /// Where shell commands keep their output and exit code, so they outlive
    /// the worker and a restarted one takes them up again (docs/restarts.md
    /// §3). None: through pipes, ending with the worker.
    held: Mutex<Option<std::path::PathBuf>>,
}

/// What a held shell command records about itself (`meta.json`).
#[derive(Serialize, Deserialize)]
struct HeldMeta {
    #[serde(default)]
    call_id: String,
    expected_seconds: Option<u64>,
    command: String,
    notify: bool,
    pgid: i32,
    #[serde(default)]
    cwd: Option<std::path::PathBuf>,
    #[serde(default)]
    inspection_marker: Option<String>,
    #[serde(default)]
    started_wall: Option<SystemTime>,
}

/// New wrappers rename a complete marker into place. The newline check also
/// avoids accepting an empty/partial marker from a pre-upgrade wrapper.
fn held_exit(code: &std::path::Path) -> Option<i32> {
    let text = std::fs::read_to_string(code).ok()?;
    text.strip_suffix('\n')?.trim().parse().ok()
}

/// Follows a held command's output file as it grows, until its exit code is
/// written (or its process group is gone), then reads that final file snapshot.
/// Unlike pipe EOF, a regular file cannot prove all inherited writers closed.
fn follow(path: std::path::PathBuf, code: std::path::PathBuf, pgid: Option<Pid>, proc: Arc<BackgroundProc>, is_stderr: bool) {
    std::thread::spawn(move || {
        let Ok(mut f) = std::fs::File::open(&path) else {
            proc.output_incomplete.store(true, Ordering::Release);
            proc.reader_finished();
            return;
        };
        let mut buf = [0u8; 16 * 1024];
        let mut read = 0u64;
        let mut end = None;
        loop {
            if end.is_none() && (held_exit(&code).is_some() || pgid.is_some_and(|g| killpg(g, None).is_err())) {
                match f.metadata() {
                    Ok(meta) => end = Some(meta.len()),
                    Err(_) => {
                        proc.output_incomplete.store(true, Ordering::Release);
                        break;
                    }
                }
            }
            let len = end.map_or(buf.len(), |end| end.saturating_sub(read).min(buf.len() as u64) as usize);
            if len == 0 {
                break;
            }
            match f.read(&mut buf[..len]) {
                Ok(0) if end.is_some() => break,
                Ok(0) => std::thread::sleep(Duration::from_millis(50)),
                Ok(n) => {
                    proc.push_output(&buf[..n], is_stderr);
                    read += n as u64;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    proc.output_incomplete.store(true, Ordering::Release);
                    break;
                }
            }
        }
        proc.reader_finished();
    });
}

/// Stream while the command runs, then use the same EOF drain as foreground
/// Bash and SSH. Completion is acknowledged only after output is stored.
async fn capture_pipe(
    mut reader: tokio::io::unix::AsyncFd<std::io::PipeReader>,
    proc: Arc<BackgroundProc>,
    is_stderr: bool,
    exited: CancellationToken,
) {
    let capture = async {
        let mut buf = [0u8; 16 * 1024];
        loop {
            tokio::select! {
                biased;
                _ = exited.cancelled() => break,
                result = crate::bash::read_pipe(&mut reader, &mut buf) => match result? {
                    0 => return Ok(true),
                    n => proc.push_output(&buf[..n], is_stderr),
                },
            }
        }
        crate::bash::drain_pipe(&mut reader, |chunk| proc.push_output(chunk, is_stderr)).await
    };
    match capture.await {
        Ok(true) => {}
        Ok(false) => proc.output_incomplete.store(true, Ordering::Release),
        Err(error) => {
            proc.push_output(format!("\n[pipe read failed: {error}]\n").as_bytes(), true);
            proc.output_incomplete.store(true, Ordering::Release);
        }
    }
    proc.reader_finished();
}

async fn finish_shell(
    proc: &BackgroundProc,
    code: i32,
    sink: &Arc<crate::subscriptions::Subscriptions>,
    secrets: &crate::Secrets,
    id: &str,
    completed_elapsed: Option<Duration>,
) {
    proc.wait_for_readers().await;
    proc.spool.lock().unwrap().take();
    if proc.output_incomplete.load(Ordering::Acquire) {
        // Put the warning last, after *both* readers, so it survives tail
        // clipping and is also visible to read_new and inspection clients.
        proc.push_output(crate::bash::INCOMPLETE_OUTPUT.as_bytes(), true);
    }
    *proc.finished_elapsed.lock().unwrap() = Some(completed_elapsed.unwrap_or_else(|| proc.started.elapsed()));
    *proc.status.lock().unwrap() = Some(code);
    let state = proc.stopped.lock().unwrap().unwrap_or(TaskState::Finished);
    emit(sink, secrets, id, proc, state);
}

#[derive(Default)]
struct NativeTasks {
    tasks: HashMap<String, NativeTask>,
    latest: HashMap<(String, String), String>,
}

struct NativeTask {
    scope: String,
    /// The CLI's id for it.
    task_id: String,
    /// You asked the CLI to stop it.
    stop_asked: bool,
    /// The CLI's `task_type`, and whether it holds the turn.
    native_type: String,
    foreground: bool,
    description: String,
    started: Instant,
    elapsed: Option<Duration>,
    state: TaskState,
    /// Upstream progress/completion summaries, not process output.
    summary: Buf,
    combined: Option<TaskStream>,
}

/// A running task, as the UI lists it.
#[derive(Clone, Debug)]
pub struct TaskInfo {
    pub id: String,
    pub kind: TaskKind,
    pub description: String,
    pub running: bool,
    /// Its end is to be told (false: a server or watcher meant to keep
    /// running, which an update need not wait for).
    pub notify: bool,
}

fn emit(sink: &Arc<crate::subscriptions::Subscriptions>, secrets: &crate::Secrets, id: &str, p: &BackgroundProc, state: TaskState) {
    if state == TaskState::Started && p.kind == TaskKind::Shell {
        *p.progress.lock().unwrap() = Some((id.to_owned(), sink.clone()));
    }
    sink.send(proc_event(secrets, id, p, state));
    if state == TaskState::Started {
        let out = p.out.lock().unwrap();
        sink.output(id, &String::from_utf8_lossy(&out.combined.data));
    }
}

fn proc_event(secrets: &crate::Secrets, id: &str, p: &BackgroundProc, state: TaskState) -> TaskEvent {
    let output = if state == TaskState::Started { String::new() } else { p.tail(secrets) };
    TaskEvent {
        id: id.to_owned(),
        settled_agent: None,
        kind: p.kind,
        description: secrets.redact(&p.command),
        state,
        notify: p.notify,
        exit_code: *p.status.lock().unwrap(),
        elapsed: p.finished_elapsed.lock().unwrap().unwrap_or_else(|| p.started.elapsed()),
        output,
        pgid: p.pgid.map(|g| g.as_raw()),
        native_type: String::new(),
        foreground: false,
    }
}

impl Background {
    pub fn with_secrets(secrets: crate::Secrets, ssh: Option<Arc<crate::remote::SshHost>>) -> Self {
        let mut bg = Self { secrets, ssh, ..Default::default() };
        Arc::get_mut(&mut bg.sink).unwrap().secrets = bg.secrets.clone();
        bg
    }

    pub(crate) fn set_command_env(&self, env: Vec<(String, String)>) {
        *self.command_env.lock().unwrap() = env;
    }

    pub(crate) fn command_defaults(&self) -> Vec<(String, String)> {
        self.command_env.lock().unwrap().clone()
    }

    pub(crate) fn command_env(&self) -> Vec<(String, String)> {
        let mut env = self.command_defaults();
        for (name, value) in self.secrets.env() {
            env.retain(|(key, _)| key != &name);
            env.push((name, value));
        }
        env
    }

    /// Keeps shell commands' output and exit code in `dir`, so they outlive
    /// the worker (docs/restarts.md §3).
    pub fn set_held_dir(&self, dir: std::path::PathBuf) {
        *self.held.lock().unwrap() = Some(dir);
    }

    /// Only a matching launch can settle a dispatch. Never match by command
    /// string, process id alone, or the order parallel calls were started.
    pub fn held_call(root: &std::path::Path, call: &str) -> Option<(String, Option<i32>, String, bool, i32)> {
        if call.is_empty() {
            return None;
        }
        let mut matches = std::fs::read_dir(root).ok()?.flatten().filter_map(|entry| {
            let meta: HeldMeta = serde_json::from_slice(&std::fs::read(entry.path().join("meta.json")).ok()?).ok()?;
            (meta.call_id == call).then_some((entry, meta))
        });
        let (entry, meta) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let exit = held_exit(&entry.path().join("code"));
        if exit.is_none() && !introspection::owns_group(meta.pgid, meta.inspection_marker.as_deref()?) {
            return None;
        }
        Some((entry.file_name().into_string().ok()?, exit, meta.command, meta.notify, meta.pgid))
    }

    /// Takes up a held shell command a previous worker started (`id` as it
    /// was), following its output to its end. False: there is none to take
    /// up (it wasn't held, or its files are gone).
    pub fn adopt(&self, id: &str) -> bool {
        let Some(dir) = self.held.lock().unwrap().clone().map(|d| d.join(id)) else { return false };
        let Some(meta) = std::fs::read(dir.join("meta.json")).ok().and_then(|b| serde_json::from_slice::<HeldMeta>(&b).ok()) else {
            return false;
        };
        let pgid = (meta.pgid > 0).then(|| Pid::from_raw(meta.pgid));
        let mut proc = BackgroundProc::new(&meta.command, TaskKind::Shell, meta.notify, pgid, None);
        proc.expected_seconds = meta.expected_seconds;
        if let Some(started_wall) = meta.started_wall
            && let Ok(elapsed) = started_wall.elapsed()
            && let Some(started) = proc.started.checked_sub(elapsed)
        {
            proc.started = started;
        }
        proc.cwd = meta.cwd;
        proc.inspection_marker = meta.inspection_marker;
        let proc = Arc::new(proc);
        *proc.progress.lock().unwrap() = Some((id.to_owned(), self.sink.clone()));
        self.sink.restore(proc_event(&self.secrets, id, &proc, TaskState::Started));
        let code = dir.join("code");
        follow(dir.join("out"), code.clone(), pgid, proc.clone(), false);
        follow(dir.join("err"), code.clone(), pgid, proc.clone(), true);
        self.procs.lock().unwrap().insert(id.to_owned(), proc.clone());
        let (sink, secrets, task_id) = (self.sink.clone(), self.secrets.clone(), id.to_owned());
        tokio::spawn(async move {
            // Not our child: its end shows as its exit code, or as its
            // process group gone without one (stopped).
            let exit = loop {
                if let Some(exit) = held_exit(&code) {
                    break exit;
                }
                if pgid.is_none_or(|g| killpg(g, None).is_err()) {
                    break held_exit(&code).unwrap_or(-1);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            // If the wrapper ended while no worker was following it, don't
            // count downtime after its atomic exit code was published.
            let completed_elapsed = meta.started_wall.and_then(|started| {
                held_exit(&code)?;
                std::fs::metadata(&code).ok()?.modified().ok()?.duration_since(started).ok()
            });
            proc.stop_held_descendants();
            finish_shell(&proc, exit, &sink, &secrets, &task_id, completed_elapsed).await;
            let _ = std::fs::remove_dir_all(dir);
        });
        true
    }

    /// Where task starts and ends are reported.
    pub fn set_sink(&self, sink: Option<TaskSink>) {
        self.sink.set_sink(sink);
    }

    pub fn subscriptions(&self) -> &Arc<crate::subscriptions::Subscriptions> {
        &self.sink
    }

    /// Native tool results name the upstream task, not our scope/run-qualified
    /// UI id. Resolve only an unambiguous current run; never guess between two
    /// live native tasks with the same upstream id.
    pub fn subscription_target(&self, supplied: &str) -> Result<String, String> {
        if self.sink.contains(supplied) {
            return Ok(supplied.into());
        }
        let native = self.native.lock().unwrap();
        let mut candidates: Vec<_> = native
            .tasks
            .iter()
            .filter(|(id, task)| task.task_id == supplied && native.latest.get(&(task.scope.clone(), task.task_id.clone())) == Some(*id))
            .collect();
        if candidates.iter().any(|(_, task)| task.state == TaskState::Started) {
            candidates.retain(|(_, task)| task.state == TaskState::Started);
        }
        match candidates.as_slice() {
            [(id, _)] => Ok(id.to_string()),
            [] => Err(crate::subscriptions::OBSERVER_UNAVAILABLE.into()),
            _ => Err("Ambiguous native task id: use its fully qualified background task id.".into()),
        }
    }

    pub fn set_shell_owner(&self, owner: Arc<dyn ShellOwner>) {
        *self.shell_owner.lock().unwrap() = Some(owner);
    }

    /// Register before exposing a worker turn's tools, including MCP calls.
    pub fn shell_context(&self, cancel: &CancellationToken) {
        self.shell_contexts.lock().unwrap().push(cancel.clone());
    }

    /// Old ToolCtx tokens never reopen when the reset is confirmed. New
    /// turns register new tokens; callbacks from an old actor stay canceled.
    pub fn cancel_shell_contexts(&self) {
        for cancel in self.shell_contexts.lock().unwrap().drain(..) {
            cancel.cancel();
        }
    }

    /// Makes new ids start after `bg{n}` (ids from before a restart stay
    /// unique).
    pub fn reserve_ids(&self, n: u64) {
        self.next.fetch_max(n, Ordering::Relaxed);
    }

    /// Observe an official Claude Code SDK task event. `scope` is the CLI
    /// conversation id; `run_id` distinguishes resumed runs of a task. No
    /// numeric exit code is available in this protocol. These records never
    /// notify the model: Claude Code delivers its own task notifications.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_native(
        &self,
        scope: &str,
        task_id: &str,
        run_id: Option<&str>,
        description: Option<&str>,
        summary: Option<&str>,
        elapsed: Option<Duration>,
        state: TaskState,
    ) -> String {
        self.observe(scope, task_id, run_id, description, summary, elapsed, state, None)
    }

    /// A running native task the CLI moved to the background (it held the
    /// turn until now): reported again as started, no longer in the
    /// foreground. False: no such running task in the foreground.
    pub fn background_native(&self, scope: &str, task_id: &str, run_id: Option<&str>) -> bool {
        let mut native = self.native.lock().unwrap();
        let id = match run_id {
            Some(run) => format!("claude:{}", json!([scope, task_id, "run", run])),
            None => match native.latest.get(&(scope.to_owned(), task_id.to_owned())) {
                Some(id) => id.clone(),
                None => return false,
            },
        };
        let Some(task) = native.tasks.get_mut(&id).filter(|t| t.state == TaskState::Started && t.foreground) else { return false };
        task.foreground = false;
        {
            self.sink.send(TaskEvent {
                settled_agent: None,
                id,
                kind: TaskKind::ClaudeCode,
                description: self.secrets.redact(&task.description),
                state: TaskState::Started,
                notify: false,
                exit_code: None,
                elapsed: task.started.elapsed(),
                output: String::new(),
                pgid: None,
                native_type: task.native_type.clone(),
                foreground: false,
            });
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn observe(
        &self,
        scope: &str,
        task_id: &str,
        run_id: Option<&str>,
        description: Option<&str>,
        summary: Option<&str>,
        elapsed: Option<Duration>,
        state: TaskState,
        kind: Option<(&str, bool)>,
    ) -> String {
        let mut native = self.native.lock().unwrap();
        let key = (scope.to_owned(), task_id.to_owned());
        // JSON array encoding is injective even if upstream ids contain our
        // separators. The prefix is disjoint from carbon6's bgN ids.
        let id = match run_id {
            Some(run) => format!("claude:{}", json!([scope, task_id, "run", run])),
            None => {
                native.latest.get(&key).cloned().unwrap_or_else(|| format!("claude:{}", json!([scope, task_id, "legacy", self.new_id()])))
            }
        };
        // Known delayed events never redirect a later run-id-less message.
        // A new explicit start authoritatively selects latest in start_native.
        if !native.tasks.contains_key(&id) {
            native.latest.insert(key, id.clone());
        }
        let is_new = !native.tasks.contains_key(&id);
        let task = native.tasks.entry(id.clone()).or_insert_with(|| NativeTask {
            scope: scope.to_owned(),
            task_id: task_id.to_owned(),
            stop_asked: false,
            native_type: String::new(),
            foreground: false,
            description: String::new(),
            started: Instant::now(),
            elapsed: None,
            state: TaskState::Started,
            summary: Buf::default(),
            combined: None,
        });
        if let Some(description) = description {
            task.description = description.to_owned();
        }
        if let Some((native_type, foreground)) = kind {
            task.native_type = native_type.to_owned();
            task.foreground = foreground;
        }
        if let Some(summary) = summary {
            // Each upstream summary replaces the previous one, rather than
            // pretending repeated progress snapshots are process writes.
            task.summary = Buf::default();
            // Metadata arrives as a complete string: redact BEFORE its
            // bounded tail is retained so trimming cannot expose a suffix.
            task.summary.push(self.secrets.redact(summary).as_bytes());
        }
        if let Some(elapsed) = elapsed {
            task.elapsed = Some(elapsed);
        }
        let finished = state != TaskState::Started && matches!(task.state, TaskState::Started | TaskState::Lost);
        // A stop you asked for reads as yours.
        let state = if state == TaskState::Stopped && task.stop_asked { TaskState::StoppedByUser } else { state };
        if finished {
            task.state = state;
            task.elapsed = Some(task.elapsed.unwrap_or_else(|| task.started.elapsed()));
        }
        {
            let event = |state| TaskEvent {
                settled_agent: None,
                id: id.clone(),
                kind: TaskKind::ClaudeCode,
                description: self.secrets.redact(&task.description),
                state,
                notify: false,
                exit_code: None,
                elapsed: task.elapsed.unwrap_or_else(|| task.started.elapsed()),
                output: if state == TaskState::Started {
                    String::new()
                } else {
                    crate::util::truncate_middle(&self.secrets.redact(&String::from_utf8_lossy(&task.summary.data)), TAIL_BYTES).0
                },
                pgid: None,
                native_type: task.native_type.clone(),
                foreground: task.foreground,
            };
            if is_new {
                self.sink.send(event(TaskState::Started));
            }
            if let Some(summary) = summary {
                self.sink.output(&id, summary);
            }
            if finished {
                self.sink.send(event(state));
            }
        }
        id
    }

    /// A running native task you asked to stop: the CLI's id for it, to ask
    /// its process. `None`: not a running native task.
    pub fn native_stop(&self, id: &str) -> Option<String> {
        let mut native = self.native.lock().unwrap();
        let task = native.tasks.get_mut(id).filter(|t| t.state == TaskState::Started)?;
        task.stop_asked = true;
        Some(task.task_id.clone())
    }

    /// The CLI process is gone. Do not manufacture a successful completion
    /// for tasks whose notifications never arrived.
    pub fn close_native(&self, scope: &str, state: TaskState) {
        assert!(matches!(state, TaskState::Lost | TaskState::Stopped));
        let mut native = self.native.lock().unwrap();
        let sink = self.sink.clone();
        for (id, task) in native.tasks.iter_mut().filter(|(_, t)| t.scope == scope && t.state == TaskState::Started) {
            task.state = state;
            let elapsed = task.elapsed.unwrap_or_else(|| task.started.elapsed());
            task.elapsed = Some(elapsed);
            {
                sink.send(TaskEvent {
                    settled_agent: None,
                    id: id.clone(),
                    kind: TaskKind::ClaudeCode,
                    description: self.secrets.redact(&task.description),
                    state,
                    notify: false,
                    exit_code: None,
                    elapsed,
                    output: "Claude Code exited without a task completion notification; numeric exit status unavailable.".into(),
                    pgid: None,
                    native_type: task.native_type.clone(),
                    foreground: task.foreground,
                });
            }
        }
    }

    /// Capture only a path supplied by the CLI task_notification, rooted in
    /// the private CLAUDE_CODE_TMPDIR assigned to that process. Descriptor
    /// traversal refuses symlinks in EVERY component and never opens files
    /// outside that root, including during concurrent path replacement.
    pub fn capture_native_output(&self, id: &str, root: &std::path::Path, path: &std::path::Path, task_id: &str) {
        let captured = self.read_native_output(root, path, task_id);
        if let Some(task) = self.native.lock().unwrap().tasks.get_mut(id) {
            if let Ok(stream) = &captured
                && task.combined.as_ref() != Some(stream)
            {
                let fresh = task.combined.as_ref().map_or(stream.text.as_str(), |previous| {
                    if let Some(suffix) = stream.text.strip_prefix(&previous.text) {
                        return suffix;
                    }
                    // Bounded native log tails rotate. Align their retained
                    // suffix instead of replaying old phase lines as new.
                    let mut start = previous.text.len().saturating_sub(256);
                    while !previous.text.is_char_boundary(start) {
                        start += 1;
                    }
                    let anchor = &previous.text[start..];
                    stream
                        .text
                        .rfind(anchor)
                        .filter(|_| !anchor.is_empty())
                        .map_or(stream.text.as_str(), |at| &stream.text[at + anchor.len()..])
                });
                self.sink.output(id, fresh);
            }
            task.combined = Some(match captured {
                Ok(stream) => stream,
                Err(e) => {
                    task.summary.snapshot(&self.secrets, &format!("Task summary metadata only; combined CLI output file unavailable: {e}"))
                }
            });
        }
    }

    fn read_native_output(&self, root: &std::path::Path, path: &std::path::Path, task_id: &str) -> std::io::Result<TaskStream> {
        use std::io::{Error, ErrorKind, Seek, SeekFrom};
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        use std::path::Component;

        let reject = || Error::new(ErrorKind::PermissionDenied, "not a regular CLI task output in its private directory");
        if task_id.is_empty() || !task_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return Err(reject());
        }
        let relative = path.strip_prefix(root).map_err(|_| reject())?;
        let parts: Vec<_> = relative.components().collect();
        if parts.len() < 3
            || parts.iter().any(|c| !matches!(c, Component::Normal(_)))
            || path.file_name() != Some(std::ffi::OsStr::new(&format!("{task_id}.output")))
            || path.parent().and_then(|p| p.file_name()) != Some(std::ffi::OsStr::new("tasks"))
        {
            return Err(reject());
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
            .open(root)?;
        for (i, component) in parts.iter().enumerate() {
            let name = std::ffi::CString::new(component.as_os_str().as_bytes()).map_err(|_| reject())?;
            let flags = nix::libc::O_RDONLY
                | nix::libc::O_NOFOLLOW
                | nix::libc::O_CLOEXEC
                | nix::libc::O_NONBLOCK
                | if i + 1 < parts.len() { nix::libc::O_DIRECTORY } else { 0 };
            // SAFETY: the directory fd stays open through openat; name is a
            // NUL-terminated single component, and the returned fd is owned.
            let fd = unsafe { nix::libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
            if fd < 0 {
                return Err(Error::last_os_error());
            }
            file = unsafe { std::fs::File::from_raw_fd(fd) };
        }
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(reject());
        }
        let overlap = self.secrets.0.lock().unwrap().iter().map(|(_, value)| value.len()).max().unwrap_or(0);
        if overlap > KEEP_BYTES {
            return Err(Error::new(ErrorKind::InvalidData, "configured secret exceeds safe output inspection limit"));
        }
        let start = metadata.len().saturating_sub((KEEP_BYTES + overlap) as u64);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take((KEEP_BYTES + overlap) as u64).read_to_end(&mut bytes)?;
        // Redact with overlap before clipping. If the read itself began
        // inside a secret, conservatively omit the first overlap redacted
        // bytes too: even shrinking replacements cannot leave that suffix.
        let text = self.secrets.redact(&String::from_utf8_lossy(&bytes));
        let mut cut = if start > 0 { overlap.min(text.len()) } else { 0 };
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        let mut buf = Buf::default();
        buf.push(&text.as_bytes()[cut..]);
        let mut stream =
            buf.snapshot(&self.secrets, "Combined CLI task output file (stdout/stderr are not separable). Read-only cached bounded tail.");
        stream.dropped_bytes = stream.dropped_bytes.saturating_add(start).saturating_add(cut as u64);
        Ok(stream)
    }

    /// A new legacy start after completion is a new run, even when old CLIs
    /// do not supply run_id. Progress/notifications without run_id still map
    /// to the last observed run, including across carbon6 turns.
    /// `native_type` is the CLI's `task_type`; `foreground`: it holds the
    /// turn (`is_backgrounded: false`).
    pub fn start_native(
        &self,
        scope: &str,
        task_id: &str,
        run_id: Option<&str>,
        description: &str,
        native_type: &str,
        foreground: bool,
    ) -> String {
        if run_id.is_none() {
            let mut native = self.native.lock().unwrap();
            let key = (scope.to_owned(), task_id.to_owned());
            if native.latest.get(&key).and_then(|id| native.tasks.get(id)).is_some_and(|t| t.state != TaskState::Started) {
                native.latest.remove(&key);
            }
        }
        let id = self.observe(scope, task_id, run_id, Some(description), None, None, TaskState::Started, Some((native_type, foreground)));
        self.native.lock().unwrap().latest.insert((scope.to_owned(), task_id.to_owned()), id.clone());
        id
    }

    fn native_snapshot(&self, id: &str) -> Option<TaskSnapshot> {
        let native = self.native.lock().unwrap();
        let task = native.tasks.get(id)?;
        Some(TaskSnapshot {
            progress: self.sink.progress(id).1,
            task_id: id.to_owned(),
            kind: TaskKind::ClaudeCode.as_str().to_owned(),
            command: self.secrets.redact(&task.description),
            running: task.state == TaskState::Started,
            exit_code: None,
            elapsed_ms: task.elapsed.unwrap_or_else(|| task.started.elapsed()).as_millis().min(u64::MAX as u128) as u64,
            stdin: TaskStream { note: "Claude Code owns this task; stdin is unavailable and not writable.".into(), ..Default::default() },
            stdout: TaskStream { note: "Separate stdout is unavailable for CLI-managed tasks.".into(), ..Default::default() },
            stderr: TaskStream {
                note: format!("Claude Code lifecycle state: {:?}. Separate stdout/stderr are unavailable.", task.state),
                ..Default::default()
            },
            combined: Some(task.combined.clone().unwrap_or_else(|| {
                task.summary.snapshot(&self.secrets, "Task summary metadata only; combined CLI output file unavailable.")
            })),
            introspection: None,
        })
    }

    fn new_id(&self) -> String {
        format!("bg{}", self.next.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn inspection_marker(id: &str, held: Option<&std::path::Path>) -> String {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let nonce = format!("{}-{now}-{}-{id}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        // The worker configures STATE/held/SESSION. Encode the directory
        // name so the marker is safe in an environment value and a comment.
        match held.and_then(std::path::Path::file_name).and_then(std::ffi::OsStr::to_str) {
            Some(owner) => format!("v1:{}:{nonce}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(owner)),
            None => nonce,
        }
    }

    /// Owner embedded by new held launches. Legacy markers stay opaque;
    /// never change a marker inherited by an already running process.
    pub fn process_marker_owner(marker: &str) -> Option<String> {
        let (owner, _) = marker.strip_prefix("v1:")?.split_once(':')?;
        String::from_utf8(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(owner).ok()?).ok()
    }

    /// Transfer ownership without closing, replacing or re-reading the combined pipe.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn promote(
        &self,
        command: &str,
        cwd: std::path::PathBuf,
        started: Instant,
        mut child: tokio::process::Child,
        reader: tokio::io::unix::AsyncFd<std::io::PipeReader>,
        captured: &[u8],
        marker: Option<String>,
        cwd_file: Option<std::path::PathBuf>,
        remote: Option<(Arc<crate::remote::SshHost>, String)>,
        expected: Option<u64>,
    ) -> std::io::Result<crate::ToolOutput> {
        let id = self.new_id();
        let pgid = child.id().map(|pid| Pid::from_raw(pid as i32));
        let owner = self.shell_owner.lock().unwrap().clone();
        if let Some(owner) = owner {
            let token = owner.reserve(&id).await?;
            owner.launched(&token, if remote.is_some() { None } else { pgid.map(Pid::as_raw) }).await?;
        }
        let mut proc = BackgroundProc::new(command, TaskKind::Shell, true, pgid, None);
        proc.started = started;
        proc.expected_seconds = expected;
        proc.cwd = Some(cwd);
        proc.remote = remote;
        proc.inspection_marker = marker;
        // A pipe-backed launch has no detached exit wrapper: retain the worker
        // output file, but never advertise it as restart-adoptable via meta.json.
        if let Some(dir) = self.held.lock().unwrap().as_ref().map(|root| root.join(&id)) {
            match std::fs::create_dir_all(&dir).and_then(|_| std::fs::File::create(dir.join("out"))) {
                Ok(file) => *proc.spool.lock().unwrap() = Some(file),
                Err(_) => proc.output_incomplete.store(true, Ordering::Release),
            }
        }
        proc.push_output(captured, false);
        proc.reader_finished(); // stdout and stderr share one reader
        let tail = proc.tail(&self.secrets);
        let proc = Arc::new(proc);
        self.procs.lock().unwrap().insert(id.clone(), proc.clone());
        emit(&self.sink, &self.secrets, &id, &proc, TaskState::Started);
        let exited = CancellationToken::new();
        tokio::spawn(capture_pipe(reader, proc.clone(), false, exited.clone()));
        let (sink, secrets, task_id) = (self.sink.clone(), self.secrets.clone(), id.clone());
        tokio::spawn(async move {
            let code = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1);
            if let Some(pg) = pgid {
                let _ = killpg(pg, Signal::SIGKILL);
            }
            exited.cancel();
            if let Some(path) = cwd_file {
                let _ = std::fs::remove_file(path);
            }
            finish_shell(&proc, code, &sink, &secrets, &task_id, None).await;
        });
        Ok(crate::ToolOutput::ok(format!("Continuing in the background as {id}. Completion arrives as a notice.\n{tail}")))
    }

    /// Starts a shell command in the background; `notify`: tell the agent
    /// when it ends.
    pub async fn spawn(&self, command: &str, cwd: &std::path::Path, notify: bool, cancel: &CancellationToken) -> std::io::Result<String> {
        self.spawn_expected(command, cwd, notify, cancel, None, "").await
    }

    pub(crate) async fn spawn_expected(
        &self,
        command: &str,
        cwd: &std::path::Path,
        notify: bool,
        cancel: &CancellationToken,
        expected_seconds: Option<u64>,
        call_id: &str,
    ) -> std::io::Result<String> {
        if cancel.is_cancelled() {
            return Err(std::io::Error::other("Shell launch canceled"));
        }
        let held = self.held.lock().unwrap().clone();
        if let (Some(held), None) = (held, &self.ssh) {
            return self.spawn_held(&held, command, cwd, notify, cancel, expected_seconds, call_id).await;
        }
        let (stdout, stdout_writer) = std::io::pipe()?;
        let (stderr, stderr_writer) = std::io::pipe()?;
        let stdout = crate::bash::async_pipe(stdout)?;
        let stderr = crate::bash::async_pipe(stderr)?;
        let id = self.new_id();
        let inspection_marker = Self::inspection_marker(&id, None);
        let owner = self.shell_owner.lock().unwrap().clone();
        let reservation = match &owner {
            Some(owner) => Some(owner.reserve(&id).await?),
            None => None,
        };
        if cancel.is_cancelled() {
            if let (Some(owner), Some(reservation)) = (&owner, &reservation) {
                owner.not_launched(reservation).await?;
            }
            return Err(std::io::Error::other("Shell launch canceled"));
        }
        let spawned = match &self.ssh {
            // On the SSH target: the script records its process group so
            // stopping the task stops it there, not just the local ssh.
            Some(h) => {
                let pidfile = crate::remote::SshHost::pidfile();
                let script = crate::remote::SshHost::script(command, cwd, &self.secrets.env(), false, &pidfile);
                h.command(crate::remote::SshHost::script_runner())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::from(stdout_writer))
                    .stderr(Stdio::from(stderr_writer))
                    .process_group(0)
                    .spawn()
                    .map(|child| (child, Some((h.clone(), pidfile, script))))
            }
            None => {
                let shell = if std::path::Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };
                crate::process::shell(shell, self.command_env())
                    .arg("-c")
                    // Darwin can hide a restricted shell's environment in
                    // KERN_PROCARGS2. A non-executing comment also carries
                    // launch evidence there; inspection strips it for display.
                    .arg(format!("# C6_TASK_INSPECTION={inspection_marker}\n{command}"))
                    .current_dir(cwd)
                    .env("C6_TASK_INSPECTION", &inspection_marker)
                    .stdout(Stdio::from(stdout_writer))
                    .stderr(Stdio::from(stderr_writer))
                    .kill_on_drop(true)
                    .spawn()
                    .map(|child| (child, None))
            }
        };
        let (mut child, remote_launch) = match spawned {
            Ok(child) => child,
            Err(error) => {
                if let (Some(owner), Some(reservation)) = (&owner, &reservation) {
                    owner.not_launched(reservation).await?;
                }
                return Err(error);
            }
        };
        if let (Some(owner), Some(reservation)) = (&owner, &reservation) {
            // An SSH proxy's local group is not the remote writer's identity.
            let local_pgid = if remote_launch.is_none() { child.id().map(|id| id as i32) } else { None };
            owner.launched(reservation, local_pgid).await?;
        }
        let remote_pidfile = remote_launch.map(|(host, pidfile, script)| {
            let mut stdin = child.stdin.take().expect("piped");
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(script.as_bytes()).await;
            });
            (host, pidfile)
        });
        let mut proc = BackgroundProc::new(command, TaskKind::Shell, notify, child.id().map(|p| Pid::from_raw(p as i32)), None);
        proc.expected_seconds = expected_seconds;
        proc.cwd = Some(cwd.to_owned());
        proc.inspection_marker = Some(inspection_marker);
        proc.remote = remote_pidfile;
        let proc = Arc::new(proc);
        // Keep the combined incremental view in pipe-read order, while also
        // retaining each stream independently for non-destructive inspection.
        let exited = CancellationToken::new();
        self.procs.lock().unwrap().insert(id.clone(), proc.clone());
        emit(&self.sink, &self.secrets, &id, &proc, TaskState::Started);
        for (reader, is_stderr) in [(stdout, false), (stderr, true)] {
            tokio::spawn(capture_pipe(reader, proc.clone(), is_stderr, exited.clone()));
        }
        let (sink, secrets, task_id) = (self.sink.clone(), self.secrets.clone(), id.clone());
        tokio::spawn(async move {
            let code = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1);
            // Reaping the shell does not close descendants' pipe writers.
            // Stop the remaining group; escaped writers get an explicitly
            // incomplete result from the shared drain, never a silent cutoff.
            if let Some(pg) = proc.pgid {
                let _ = killpg(pg, Signal::SIGKILL);
            }
            exited.cancel();
            finish_shell(&proc, code, &sink, &secrets, &task_id, None).await;
        });
        Ok(id)
    }

    /// `spawn`, held: detached from the worker (its own process group, not
    /// killed when the worker goes), its output in files and its exit code
    /// written when it ends, so a restarted worker takes it up (`adopt`).
    #[allow(clippy::too_many_arguments)]
    async fn spawn_held(
        &self,
        held: &std::path::Path,
        command: &str,
        cwd: &std::path::Path,
        notify: bool,
        cancel: &CancellationToken,
        expected_seconds: Option<u64>,
        call_id: &str,
    ) -> std::io::Result<String> {
        let id = self.new_id();
        let dir = held.join(&id);
        let inspection_marker = Self::inspection_marker(&id, Some(held));
        std::fs::create_dir_all(&dir)?;
        let (out, err, code) = (dir.join("out"), dir.join("err"), dir.join("code"));
        // Finish fallible file setup before reserving. After the reservation,
        // only cancellation or a failed spawn may release writer ownership.
        let (stdout, stderr) = (std::fs::File::create(&out)?, std::fs::File::create(&err)?);
        let shell = if std::path::Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };
        let owner = self.shell_owner.lock().unwrap().clone();
        let reservation = match &owner {
            Some(owner) => Some(owner.reserve(&id).await?),
            None => None,
        };
        if cancel.is_cancelled() {
            if let (Some(owner), Some(reservation)) = (&owner, &reservation) {
                owner.not_launched(reservation).await?;
            }
            return Err(std::io::Error::other("Shell launch canceled"));
        }
        // Publish a complete exit marker atomically: adoption must not kill
        // this wrapper between creating an empty marker and writing its code.
        let (started, started_wall) = (Instant::now(), SystemTime::now());
        let spawned = crate::process::shell("/bin/sh", self.command_env())
            .arg("-c")
            .arg(format!(
                "# C6_TASK_INSPECTION={inspection_marker}\n{}",
                r#""$0" -c "$1"; result=$?; printf '%s\n' "$result" > "$2.tmp" && /bin/mv -f "$2.tmp" "$2""#
            ))
            .arg(shell)
            .arg(command)
            .arg(&code)
            .current_dir(cwd)
            .env("C6_TASK_INSPECTION", &inspection_marker)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                if let (Some(owner), Some(reservation)) = (&owner, &reservation) {
                    owner.not_launched(reservation).await?;
                }
                return Err(error);
            }
        };
        let pgid = child.id().map(|p| Pid::from_raw(p as i32));
        if let (Some(owner), Some(reservation)) = (&owner, &reservation) {
            // This detached wrapper owns the writers' group, not a proxy.
            // Keep its reservation even if registration fails or is dropped:
            // a possibly live writer must remain a durable Rewind barrier.
            owner.launched(reservation, pgid.map(|p| p.as_raw())).await?;
        }
        let meta = HeldMeta {
            call_id: call_id.to_owned(),
            expected_seconds,
            command: command.to_owned(),
            notify,
            pgid: pgid.map_or(0, |p| p.as_raw()),
            cwd: Some(cwd.to_owned()),
            inspection_marker: Some(inspection_marker.clone()),
            started_wall: Some(started_wall),
        };
        std::fs::write(dir.join("meta.json"), serde_json::to_vec(&meta).unwrap_or_default())?;
        let mut proc = BackgroundProc::new(command, TaskKind::Shell, notify, pgid, None);
        proc.expected_seconds = expected_seconds;
        proc.started = started;
        proc.cwd = Some(cwd.to_owned());
        proc.inspection_marker = Some(inspection_marker);
        let proc = Arc::new(proc);
        self.procs.lock().unwrap().insert(id.clone(), proc.clone());
        emit(&self.sink, &self.secrets, &id, &proc, TaskState::Started);
        follow(out, code.clone(), pgid, proc.clone(), false);
        follow(err, code.clone(), pgid, proc.clone(), true);
        let (sink, secrets, task_id) = (self.sink.clone(), self.secrets.clone(), id.clone());
        tokio::spawn(async move {
            // Its exit code is in the file; none: it was stopped.
            let _ = child.wait().await;
            proc.stop_held_descendants();
            let exit = held_exit(&code).unwrap_or(-1);
            finish_shell(&proc, exit, &sink, &secrets, &task_id, None).await;
            let _ = std::fs::remove_dir_all(dir);
        });
        Ok(id)
    }

    /// Registers a background subagent; returns its id and the token that
    /// stops it. Call `finish_agent` when it ends.
    pub fn start_agent(&self, description: &str, notify: bool) -> (String, CancellationToken) {
        let id = self.new_id();
        let cancel = CancellationToken::new();
        let proc = Arc::new(BackgroundProc::new(description, TaskKind::Agent, notify, None, Some(cancel.clone())));
        self.procs.lock().unwrap().insert(id.clone(), proc.clone());
        emit(&self.sink, &self.secrets, &id, &proc, TaskState::Started);
        (id, cancel)
    }

    /// Recreate the task and its observer without emitting a duplicate start.
    /// The worker's durable report route replaces the original tool future.
    pub fn restore_agent(&self, id: &str, description: &str, notify: bool) -> CancellationToken {
        let cancel = CancellationToken::new();
        let mut proc = BackgroundProc::new(description, TaskKind::Agent, notify, None, Some(cancel.clone()));
        proc.restored_agent = true;
        let proc = Arc::new(proc);
        self.procs.lock().unwrap().insert(id.to_owned(), proc.clone());
        self.sink.restore(proc_event(&self.secrets, id, &proc, TaskState::Started));
        cancel
    }

    pub fn needs_agent_report(&self, id: &str) -> bool {
        self.get(id).is_some_and(|p| p.restored_agent && p.status.lock().unwrap().is_none())
    }

    /// Whether `id` is a background shell command (not a subagent).
    pub fn is_command(&self, id: &str) -> bool {
        self.get(id).is_some_and(|p| p.kind == TaskKind::Shell)
    }

    /// Records a background subagent's report (or failure).
    pub fn finish_agent(&self, id: &str, result: Result<String, String>) {
        let Some(p) = self.get(id) else { return };
        let (code, text) = match result {
            Ok(report) => (0, report),
            Err(e) => (1, e),
        };
        p.push_output(text.as_bytes(), code != 0);
        *p.finished_elapsed.lock().unwrap() = Some(p.started.elapsed());
        *p.status.lock().unwrap() = Some(code);
        let state = p.stopped.lock().unwrap().unwrap_or(TaskState::Finished);
        // A report goes to the agent whole (up to the inline limit), not
        // just its end.
        self.sink.send(TaskEvent {
            settled_agent: None,
            id: id.to_owned(),
            kind: p.kind,
            description: self.secrets.redact(&p.command),
            state,
            notify: p.notify,
            exit_code: Some(code),
            elapsed: p.started.elapsed(),
            output: crate::util::truncate_middle(&self.secrets.redact(&text), crate::MAX_OUTPUT_CHARS).0,
            pgid: None,
            native_type: String::new(),
            foreground: false,
        });
    }

    fn get(&self, id: &str) -> Option<Arc<BackgroundProc>> {
        self.procs.lock().unwrap().get(id).cloned()
    }

    /// Inspect retained streams without consuming the model's `read_new` cursor.
    pub fn snapshot(&self, id: &str) -> Option<TaskSnapshot> {
        if let Some(snapshot) = self.native_snapshot(id) {
            return Some(snapshot);
        }
        let p = self.get(id)?;
        let status = *p.status.lock().unwrap();
        let out = p.out.lock().unwrap();
        let elapsed = p.finished_elapsed.lock().unwrap().unwrap_or_else(|| p.started.elapsed());
        let (stdin, stdout_note, stderr_note) = match p.kind {
            TaskKind::Shell => (
                if p.remote.is_some() {
                    "SSH stdin carries only the launch script, then closes; not interactive or writable.".to_owned()
                } else {
                    "stdin is closed; not interactive or writable.".to_owned()
                },
                "Captured stdout.",
                "Captured stderr (including SSH diagnostics on remote tasks).",
            ),
            TaskKind::Agent => (
                format!("Delegated task: {}. No process stdin.", self.secrets.redact(&p.command)),
                "Completed subagent report; not process stdout.",
                "Subagent errors; not process stderr.",
            ),
            TaskKind::ClaudeCode => unreachable!("observed tasks are stored separately"),
        };
        Some(TaskSnapshot {
            progress: self.sink.progress(id).1,
            task_id: id.to_owned(),
            kind: p.kind.as_str().to_owned(),
            command: self.secrets.redact(&p.command),
            running: status.is_none(),
            exit_code: status,
            elapsed_ms: elapsed.as_millis().min(u64::MAX as u128) as u64,
            stdin: TaskStream { note: stdin, ..Default::default() },
            stdout: out.stdout.snapshot(&self.secrets, stdout_note),
            stderr: out.stderr.snapshot(&self.secrets, stderr_note),
            combined: None,
            introspection: None,
        })
    }

    /// Introspection is deliberately separate from ordinary snapshots: no OS
    /// enumeration, script reads, or file stats occur without an explicit request.
    pub fn snapshot_with_options(&self, id: &str, options: &InspectOptions) -> std::io::Result<Option<TaskSnapshot>> {
        let Some(mut snapshot) = self.snapshot(id) else { return Ok(None) };
        if !options.processes && !options.files && options.tail.is_none() {
            return Ok(Some(snapshot));
        }
        let Some(proc) = self.get(id).filter(|p| p.kind == TaskKind::Shell && p.remote.is_none()) else {
            if options.tail.is_some() {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "file introspection is unavailable for this task"));
            }
            snapshot.introspection = Some(TaskIntrospection::default());
            return Ok(Some(snapshot));
        };
        snapshot.introspection = Some(introspection::inspect(
            snapshot.running.then_some(proc.pgid).flatten().map(|pid| pid.as_raw()),
            &proc.command,
            proc.cwd.as_deref(),
            &self.secrets,
            options,
            proc.inspection_marker.as_deref(),
        )?);
        Ok(Some(snapshot))
    }

    /// Output since the last read, and the exit status if finished.
    pub fn read_new(&self, id: &str) -> Option<(String, Option<i32>, bool)> {
        let p = self.get(id)?;
        let status = *p.status.lock().unwrap();
        let mut output = p.out.lock().unwrap();
        let out = &mut output.combined;
        let start = out.read.max(out.dropped);
        let skipped = start > out.read;
        let text = self.secrets.redact(&String::from_utf8_lossy(&out.data[start - out.dropped..]));
        out.read = out.dropped + out.data.len();
        Some((text, status, skipped))
    }

    pub fn command(&self, id: &str) -> Option<String> {
        self.get(id).map(|p| self.secrets.redact(&p.command))
    }

    /// Stops a task (its whole process group, or the subagent). `None`: no
    /// such task; `Some(false)`: it had already ended.
    pub fn kill(&self, id: &str) -> Option<bool> {
        self.stop(id, TaskState::Stopped)
    }

    /// Stops a task because the user asked to.
    pub fn kill_by_user(&self, id: &str) -> Option<bool> {
        self.stop(id, TaskState::StoppedByUser)
    }

    fn stop(&self, id: &str, by: TaskState) -> Option<bool> {
        let p = self.get(id)?;
        if p.status.lock().unwrap().is_some() {
            return Some(false);
        }
        *p.stopped.lock().unwrap() = Some(by);
        if let Some((h, pidfile)) = &p.remote {
            // Stop it on the target, then the local ssh carrying it.
            let (h, pidfile, local) = (h.clone(), pidfile.clone(), p.pgid);
            tokio::spawn(async move {
                h.kill(&pidfile).await;
                if let Some(pg) = local {
                    let _ = killpg(pg, Signal::SIGTERM);
                }
            });
        } else if let Some(pg) = p.pgid {
            let _ = killpg(pg, Signal::SIGTERM);
        }
        if let Some(c) = &p.cancel {
            c.cancel();
        }
        Some(true)
    }

    pub fn list(&self) -> Vec<TaskInfo> {
        let mut v: Vec<TaskInfo> = self
            .procs
            .lock()
            .unwrap()
            .iter()
            .map(|(id, p)| TaskInfo {
                id: id.clone(),
                kind: p.kind,
                description: self.secrets.redact(&p.command),
                running: p.status.lock().unwrap().is_none(),
                notify: p.notify,
            })
            .collect();
        v.sort_by_key(|t| t.id[2..].parse::<u64>().unwrap_or(0));
        v.extend(self.native.lock().unwrap().tasks.iter().map(|(id, t)| TaskInfo {
            id: id.clone(),
            kind: TaskKind::ClaudeCode,
            description: self.secrets.redact(&t.description),
            // One that holds the turn is counted as the turn.
            running: t.state == TaskState::Started && !t.foreground,
            notify: true,
        }));
        v
    }

    /// Counted local shells with launch identity. Remote carriers and opaque
    /// native tasks are not safe proxies for their actual process trees.
    pub fn process_targets(&self, owner: &str) -> Vec<progress::ProcessTarget> {
        let held = self.held.lock().unwrap().clone();
        self.procs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, p)| {
                let marker = p.counted_local_marker()?;
                if p.status.lock().unwrap().is_some() {
                    return None;
                }
                Some(progress::ProcessTarget {
                    progress_generation: self.sink.progress(id).0,
                    owner: owner.into(),
                    id: id.clone(),
                    command: self.secrets.redact(&p.command),
                    pgid: p.pgid?.as_raw(),
                    marker: marker.to_owned(),
                    output: held.as_ref().map(|d| d.join(id).join("out")),
                })
            })
            .collect()
    }

    /// Snapshot all local shell launches still known to this session,
    /// independently of whether the process table has ever sampled them.
    pub fn process_records(&self) -> Vec<ProcessRecord> {
        self.procs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, p)| {
                if p.kind != TaskKind::Shell || p.remote.is_some() {
                    return None;
                }
                let marker = p.inspection_marker.clone()?;
                let live = p.status.lock().unwrap().is_none();
                // Finish sets elapsed before publishing terminal status.
                let elapsed = if live { None } else { *p.finished_elapsed.lock().unwrap() };
                Some(ProcessRecord {
                    id: id.clone(),
                    marker,
                    command: self.secrets.redact(&p.command),
                    live,
                    completed_ms: elapsed.map(duration_ms),
                    completed_at: elapsed.and_then(|e| p.started.checked_add(e)),
                })
            })
            .collect()
    }

    /// Only explicit, active one-shot waits on live counted local shells.
    /// Status reads, implicit turn blocking and waits on other task kinds
    /// do not create a registration here.
    pub fn process_waits(&self) -> Vec<ProcessWaitRegistration> {
        let Some(wait) = self.sink.active_wait() else { return Vec::new() };
        let Some(p) = self.get(&wait.task_id) else { return Vec::new() };
        let Some(marker) = p.counted_local_marker() else { return Vec::new() };
        if p.status.lock().unwrap().is_some() {
            return Vec::new();
        }
        vec![ProcessWaitRegistration {
            expected_seconds: wait.expected_seconds.max(p.expected_seconds).map(|s| s.min(wait.max_expected_seconds)),
            id: wait.id,
            command_id: wait.command_id,
            task_id: wait.task_id,
            marker: marker.to_owned(),
            elapsed_ms: duration_ms(wait.elapsed),
            remaining_ms: duration_ms(wait.remaining),
        }]
    }

    pub fn is_process_target(&self, id: &str, marker: &str) -> bool {
        self.get(id).is_some_and(|p| p.counted_local_marker() == Some(marker) && p.status.lock().unwrap().is_none())
    }

    pub fn is_live_process_marker(&self, id: &str, marker: &str) -> bool {
        self.get(id).is_some_and(|p| p.inspection_marker.as_deref() == Some(marker) && p.status.lock().unwrap().is_none())
    }
}

pub struct BashOutput {
    name: &'static str,
    id_key: &'static str,
    /// Only carbon6's subagents (served to Claude Code, whose own tools
    /// read its own tasks).
    carbon6: bool,
}

impl BashOutput {
    pub fn generic() -> Self {
        Self { name: "bash_output", id_key: "id", carbon6: false }
    }

    pub fn claude() -> Self {
        Self { name: "BashOutput", id_key: "bash_id", carbon6: false }
    }

    /// For Claude Code, over MCP: `mcp__carbon6__TaskOutput`.
    pub fn carbon6() -> Self {
        Self { name: "TaskOutput", id_key: "task_id", carbon6: true }
    }
}

#[async_trait]
impl Tool for BashOutput {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: if self.carbon6 {
                "Omit task_id to list carbon6 subagent tasks, children, slots and live background work. With an id, shows what the subagent has done and whether it finished. Its report arrives as a notice; do not poll just to wait. Your own background tasks have their own tool."
            } else {
                "Omit id to list subagent tasks, children, slots and live background work. With an id, returns new output from a background task and whether it has finished. Optional processes/files/tail inspect a local shell task on demand without consuming output. Tail accepts only a discovered file, defaults to 200 lines and is bounded to 64 KiB. Completion is pushed automatically when notify is true (the default); do not poll just to wait."
            }
            .into(),
            parameters: json!({"type": "object", "properties": {self.id_key: {"type": "string", "description": if self.carbon6 { "The background task id (bg…) or the subagent's id" } else { "The background command's id" }},
                "processes": {"type": "boolean", "description": "Inspect the running local process tree on demand."},
                "files": {"type": "boolean", "description": "Discover files open for writing or named as log targets."},
                "tail": {"type": "object", "properties": {"path": {"type": "string"}, "lines": {"type": "integer", "minimum": 1, "default": 200}}, "required": ["path"], "additionalProperties": false}},
                "additionalProperties": false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Shared
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let id = input[self.id_key].as_str().unwrap_or_default();
        let options = match serde_json::from_value::<InspectOptions>(input.clone()) {
            Ok(options) => options,
            Err(error) => return ToolOutput::err(format!("invalid introspection options: {error}")),
        };
        if options.processes || options.files || options.tail.is_some() {
            return match ctx.session.background.snapshot_with_options(id, &options) {
                Ok(Some(snapshot)) => ToolOutput::limited(serde_json::to_string(&snapshot).unwrap_or_default(), false),
                Ok(None) => ToolOutput::err(format!("no background command {id:?}")),
                Err(error) => ToolOutput::err(format!("task inspection failed: {error}")),
            };
        }
        // A subagent (by its task id or session id): what it has done so far.
        if id.is_empty() {
            return match ctx.session.subagents() {
                Some(agents) => match agents.tasks().await {
                    Ok(tasks) => ToolOutput::limited(tasks, false),
                    Err(e) => ToolOutput::err(e),
                },
                None => ToolOutput::ok("[]"),
            };
        }
        if !ctx.session.background.is_command(id)
            && let Some(agents) = ctx.session.subagents()
            && let Ok(digest) = agents.peek(id).await
        {
            return ToolOutput::limited(digest, false);
        }
        let Some((text, status, skipped)) = ctx.session.background.read_new(id) else {
            return ToolOutput::err(format!("no background command {id:?}"));
        };
        let state = match status {
            None => "still running".to_owned(),
            Some(c) => format!("exited with code {c}"),
        };
        let mut out = String::new();
        if skipped {
            out.push_str("[older output was dropped]\n");
        }
        out.push_str(if text.is_empty() { "(no new output)" } else { &text });
        out.push_str(&format!("\n[{id}: {state}]"));
        ToolOutput::limited(out, false)
    }
}

pub struct KillShell {
    name: &'static str,
    id_key: &'static str,
    /// Only carbon6's subagents (see `BashOutput::carbon6`).
    carbon6: bool,
}

impl KillShell {
    pub fn generic() -> Self {
        Self { name: "kill_shell", id_key: "id", carbon6: false }
    }

    pub fn claude() -> Self {
        Self { name: "KillShell", id_key: "shell_id", carbon6: false }
    }

    /// For Claude Code, over MCP: `mcp__carbon6__TaskStop`.
    pub fn carbon6() -> Self {
        Self { name: "TaskStop", id_key: "task_id", carbon6: true }
    }
}

#[async_trait]
impl Tool for KillShell {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: if self.carbon6 {
                "Stop a carbon6 task. A bg id interrupts only the turn it started and its counted work; otherwise it detaches the wait, leaving the child's build running. Use the child session id to explicitly stop the child. Your own background tasks have their own tool."
            } else {
                "Stops a command and its child processes. A subagent bg id interrupts only the turn it started and its counted work; otherwise it detaches the wait, leaving the child's build running. Use the child session id to explicitly stop the child."
            }
            .into(),
            parameters: json!({"type": "object", "properties": {self.id_key: {"type": "string", "description": "Background task id or remote child session id"}},
                "required": [self.id_key], "additionalProperties": false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let id = input[self.id_key].as_str().unwrap_or_default();
        if ctx.session.background.native_snapshot(id).is_some() {
            return ToolOutput::err("Claude Code owns this task: stop it with Claude Code's own tool.");
        }
        // A live waiter already relays its own cancellation. An ended waiter
        // does not mean the child is idle: it may have been continued.
        let bg = &ctx.session.background;
        let local = bg.kill(id);
        if local == Some(true) {
            return ToolOutput::ok(format!("Stopped {id}"));
        }
        if !bg.is_command(id)
            && let Some(agents) = ctx.session.subagents()
        {
            match agents.interrupt_remote(id).await {
                Ok(true) => return ToolOutput::ok(format!("Stop requested for subagent {id}")),
                Err(e) => return ToolOutput::err(e),
                Ok(false) => {}
            }
        }
        if local.is_some() {
            ToolOutput::ok(format!("{id} had already exited"))
        } else {
            ToolOutput::err(format!("no background command {id:?}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn counted_wait_combines_launch_and_wait_declarations_under_the_configured_cap() {
        let ctx = ToolCtx {
            session: Arc::new(crate::SessionTools::new(".".into())),
            cancel: Default::default(),
            output: Arc::new(|_| {}),
            call_id: "wait".into(),
        };
        let bg = &ctx.session.background;
        let mut proc = BackgroundProc::new("bash watch.sh", TaskKind::Shell, true, None, None);
        proc.inspection_marker = Some("launch".into());
        proc.expected_seconds = Some(2400);
        let proc = Arc::new(proc);
        bg.procs.lock().unwrap().insert("bg1".into(), proc.clone());
        emit(&bg.sink, &bg.secrets, "bg1", &proc, TaskState::Started);
        for (until, expected, effective) in [("finished", 60, 2400), ("failure", 3000, 3000), ("finished", 90000, 21600)] {
            let input = json!({"task":"bg1", "until":until, "timeout":3600, "expected_seconds":expected});
            let result = crate::WaitFor::default().call(&ctx, input).await;
            assert!(!result.is_error, "{result:?}");
            assert_eq!(bg.process_waits()[0].expected_seconds, Some(effective));
        }
        bg.sink.configure(crate::subscriptions::ProgressSettings { max_expected_seconds: 5000, ..Default::default() });
        assert_eq!(bg.process_waits()[0].expected_seconds, Some(5000));
        bg.sink.configure(crate::subscriptions::ProgressSettings { max_expected_seconds: u64::MAX, ..Default::default() });
        assert_eq!(bg.process_waits()[0].expected_seconds, Some(21600), "configuration cannot widen the six-hour declaration cap");
        for invalid in [json!(0), json!(-1), json!(1.5), json!("2400"), json!(null)] {
            let wait = json!({"task":"bg1", "until":"finished", "timeout":3600, "expected_seconds":invalid});
            assert!(crate::WaitFor::default().call(&ctx, wait).await.is_error);
            let launch = json!({"command":"exit 99", "run_in_background":true, "expected_seconds":invalid});
            // Explicit null means no declaration for the optional launch field.
            if !invalid.is_null() {
                assert!(crate::bash::Bash.call(&ctx, launch).await.is_error);
            }
        }
    }

    #[test]
    fn ordinary_snapshots_never_invoke_introspection() {
        let bg = Background::default();
        let proc = Arc::new(BackgroundProc::new("synthetic wrapper > stage.log", TaskKind::Shell, false, None, None));
        bg.procs.lock().unwrap().insert("bg1".into(), proc);
        let before = introspection::inspection_calls();
        assert!(bg.snapshot("bg1").unwrap().introspection.is_none());
        assert!(bg.snapshot_with_options("bg1", &InspectOptions::default()).unwrap().unwrap().introspection.is_none());
        assert_eq!(introspection::inspection_calls(), before);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn requested_view_finds_wrapper_child_and_open_writer_without_sampling() {
        use std::io::Read as _;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        for name in ["ready", "gate"] {
            let path = std::ffi::CString::new(dir.path().join(name).as_os_str().as_bytes()).unwrap();
            // Synthetic readiness and release gates, not elapsed-time guesses.
            assert_eq!(unsafe { nix::libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }
        let ready =
            std::fs::OpenOptions::new().read(true).write(true).custom_flags(nix::libc::O_NONBLOCK).open(dir.path().join("ready")).unwrap();
        let ready = tokio::io::unix::AsyncFd::new(ready).unwrap();
        std::fs::write(dir.path().join("wrapper.sh"), "bash child.sh; :\n").unwrap();
        std::fs::write(
            dir.path().join("child.sh"),
            "exec 3>stage.log\nprintf 'synthetic stage\\n' >&3\nprintf ready >ready\nIFS= read -r release <gate\n",
        )
        .unwrap();
        let bg = Background::default();
        let id = bg.spawn("bash wrapper.sh; :", dir.path(), false, &CancellationToken::new()).await.unwrap();
        struct Stop<'a>(&'a Background, String);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                let _ = self.0.kill(&self.1);
            }
        }
        let _stop = Stop(&bg, id.clone());
        let readiness = async {
            let mut bytes = [0; 5];
            let mut filled = 0;
            while filled < bytes.len() {
                let mut guard = ready.readable().await?;
                match guard.try_io(|inner| (&mut inner.get_ref()).read(&mut bytes[filled..])) {
                    Ok(Ok(0)) => return Err(std::io::Error::other("readiness gate closed")),
                    Ok(Ok(count)) => filled += count,
                    Ok(Err(error)) => return Err(error),
                    Err(_) => {}
                }
            }
            Ok::<_, std::io::Error>(bytes)
        };
        assert_eq!(tokio::time::timeout(Duration::from_secs(10), readiness).await.unwrap().unwrap(), *b"ready");
        let snapshot = bg.snapshot_with_options(&id, &InspectOptions { processes: true, files: true, tail: None }).unwrap().unwrap();
        let view = snapshot.introspection.unwrap();
        fn commands(nodes: &[introspection::TaskProcess], out: &mut Vec<String>) {
            for node in nodes {
                out.push(node.command.clone());
                commands(&node.children, out);
            }
        }
        let mut processes = Vec::new();
        commands(&view.processes, &mut processes);
        assert!(processes.iter().any(|command| command.contains("wrapper.sh")), "{processes:?}");
        assert!(processes.iter().any(|command| command.contains("child.sh")), "{processes:?}");
        assert!(view.files.iter().any(|file| file.path.ends_with("stage.log") && file.source == "open_now"), "{:?}", view.files);
    }

    #[test]
    fn held_exit_requires_a_complete_published_marker() {
        let dir = tempfile::tempdir().unwrap();
        let code = dir.path().join("code");
        std::fs::write(&code, "").unwrap();
        assert_eq!(held_exit(&code), None);
        std::fs::write(&code, "12").unwrap();
        assert_eq!(held_exit(&code), None, "do not parse a partially written legacy status");
        let pending = dir.path().join("code.tmp");
        std::fs::write(&pending, "127\n").unwrap();
        assert_eq!(held_exit(&code), None, "a staged marker is not published");
        std::fs::rename(pending, &code).unwrap();
        assert_eq!(held_exit(&code), Some(127));
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_event_waits_for_both_gated_readers_without_a_grace_period() {
        let bg = Arc::new(Background::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bg.set_sink(Some(tx));
        let (stdout, stdout_writer) = std::io::pipe().unwrap();
        let (stderr, stderr_writer) = std::io::pipe().unwrap();
        let status = crate::process::session_command("/bin/sh")
            .args(["-c", "printf 'last stdout\\nno newline'; printf 'last stderr' >&2"])
            .stdout(Stdio::from(stdout_writer))
            .stderr(Stdio::from(stderr_writer))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let proc = Arc::new(BackgroundProc::new("synthetic gated output", TaskKind::Shell, true, None, None));
        bg.procs.lock().unwrap().insert("gated".into(), proc.clone());
        let exited = CancellationToken::new();
        exited.cancel();
        let stdout_gate = CancellationToken::new();
        let stderr_gate = CancellationToken::new();
        let mut readers = Vec::new();
        for (reader, is_stderr, gate) in [(stdout, false, stdout_gate.clone()), (stderr, true, stderr_gate.clone())] {
            let reader = crate::bash::async_pipe(reader).unwrap();
            let (proc, exited) = (proc.clone(), exited.clone());
            readers.push(tokio::spawn(async move {
                gate.cancelled().await;
                capture_pipe(reader, proc, is_stderr, exited).await;
            }));
        }
        let (finishing, p) = (bg.clone(), proc.clone());
        let entered = Arc::new(tokio::sync::Notify::new());
        let ready = entered.clone();
        let done = tokio::spawn(async move {
            ready.notify_one();
            finish_shell(&p, 0, &finishing.sink, &finishing.secrets, "gated", None).await;
        });
        entered.notified().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(rx.try_recv().is_err(), "exit alone must not publish final output");
        assert!(bg.snapshot("gated").unwrap().running);
        stdout_gate.cancel();
        // Observe the first reader's acknowledgement, not a timed guess.
        readers.remove(0).await.unwrap();
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(rx.try_recv().is_err(), "stderr must also reach EOF");
        stderr_gate.cancel();
        done.await.unwrap();
        readers.remove(0).await.unwrap();
        let event = rx.recv().await.unwrap();
        assert_eq!((event.state, event.exit_code), (TaskState::Finished, Some(0)));
        assert!(event.output.contains("last stdout\nno newline"));
        assert!(event.output.contains("last stderr"));
        assert!(!event.output.contains("incomplete"));
        let snapshot = bg.snapshot("gated").unwrap();
        assert!(!snapshot.running);
        assert_eq!(snapshot.stdout.text, "last stdout\nno newline");
        assert_eq!(snapshot.stderr.text, "last stderr");
    }

    #[tokio::test]
    async fn exited_parent_does_not_leave_a_grandchild_holding_stdout() {
        struct Cleanup(Pid);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = killpg(self.0, Signal::SIGKILL);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        // A FIFO handshake makes the grandchild hold stdout before the parent
        // exits. It then blocks indefinitely without any sleep or polling.
        for name in ["ready", "gate"] {
            let path = std::ffi::CString::new(dir.path().join(name).as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: path is a valid NUL-terminated fixture path.
            assert_eq!(unsafe { nix::libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }
        let bg = Background::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bg.set_sink(Some(tx));
        let id = bg
            .spawn(
                "(printf grandchild; printf 'ready\\n' > ready; read line < gate) & read line < ready; printf parent",
                dir.path(),
                true,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let _cleanup = Cleanup(bg.get(&id).unwrap().pgid.unwrap());
        assert_eq!(rx.recv().await.unwrap().state, TaskState::Started);
        let event = c6_testkit::within("terminate the leftover group and drain EOF", rx.recv()).await.unwrap();
        assert_eq!(event.state, TaskState::Finished);
        assert_eq!(event.exit_code, Some(0));
        assert_eq!(event.output, "grandchildparent");
        assert_eq!(bg.snapshot(&id).unwrap().stdout.text, "grandchildparent");
        assert!(!event.output.contains("incomplete"));
    }

    #[tokio::test(start_paused = true)]
    async fn detached_writer_warning_is_in_the_terminal_event_and_retained_output() {
        use std::io::Write as _;
        let bg = Background::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bg.set_sink(Some(tx));
        let proc = Arc::new(BackgroundProc::new("synthetic detached writer", TaskKind::Shell, true, None, None));
        bg.procs.lock().unwrap().insert("detached".into(), proc.clone());
        let exited = CancellationToken::new();
        exited.cancel();
        let (stdout, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"final unterminated output").unwrap();
        let (stderr, err_writer) = std::io::pipe().unwrap();
        drop(err_writer);
        for (reader, is_stderr) in [(stdout, false), (stderr, true)] {
            tokio::spawn(capture_pipe(crate::bash::async_pipe(reader).unwrap(), proc.clone(), is_stderr, exited.clone()));
        }
        // The retained writer represents a child that escaped the task group.
        finish_shell(&proc, 0, &bg.sink, &bg.secrets, "detached", None).await;
        let event = rx.recv().await.unwrap();
        assert!(event.output.contains("final unterminated output"));
        assert!(event.output.contains("output may be incomplete"));
        assert!(event.output.contains("output may continue from a detached child"));
        let (text, code, _) = bg.read_new("detached").unwrap();
        assert_eq!(code, Some(0));
        assert!(text.contains("output may be incomplete"));
        assert!(bg.snapshot("detached").unwrap().stderr.text.contains("output may be incomplete"));
        drop(writer);
    }

    #[test]
    fn native_runs_have_real_lifecycle_and_no_fake_io_or_exit_code() {
        let secrets = crate::Secrets::default();
        secrets.0.lock().unwrap().push(("TOKEN".into(), "private-value".into()));
        let bg = Background::with_secrets(secrets, None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bg.set_sink(Some(tx));
        let id = bg.start_native("conversation", "bg1", Some("001"), "check private-value", "local_bash", false);
        let started = rx.try_recv().unwrap();
        assert_eq!(
            (started.kind, started.state, started.notify, started.exit_code),
            (TaskKind::ClaudeCode, TaskState::Started, false, None)
        );
        assert_eq!(started.description, "check [secret:TOKEN]");
        assert_ne!(id, "bg1");
        assert!(bg.snapshot(&id).unwrap().running);
        assert_eq!(bg.kill_by_user(&id), None);
        bg.observe_native(
            "conversation",
            "bg1",
            Some("001"),
            None,
            Some("done private-value"),
            Some(Duration::from_millis(25)),
            TaskState::Failed,
        );
        let end = rx.try_recv().unwrap();
        assert_eq!((end.state, end.notify, end.exit_code), (TaskState::Failed, false, None));
        assert_eq!(end.output, "done [secret:TOKEN]");
        let snapshot = bg.snapshot(&id).unwrap();
        assert!(!snapshot.running);
        assert_eq!(snapshot.exit_code, None);
        assert_eq!(snapshot.elapsed_ms, 25);
        assert_eq!(snapshot.kind, "claude_code");
        assert!(snapshot.stdin.text.is_empty());
        assert!(snapshot.stdin.note.contains("unavailable"));
        assert!(snapshot.stdout.text.is_empty());
        assert_eq!(snapshot.combined.as_ref().unwrap().text, "done [secret:TOKEN]");
        assert!(snapshot.combined.as_ref().unwrap().note.contains("summary metadata only"));
        assert!(snapshot.stderr.text.is_empty());
        assert!(snapshot.stderr.note.contains("Failed"));
        assert_eq!(snapshot, bg.snapshot(&id).unwrap());
        assert_eq!(bg.list()[0].id, id);
        bg.observe_native("conversation", "bg1", Some("001"), None, None, None, TaskState::Failed);
        assert!(rx.try_recv().is_err(), "duplicate notifications must not emit duplicate completions");
    }

    #[test]
    fn native_ids_survive_turns_and_distinguish_runs_scopes_and_legacy_restarts() {
        let bg = Background::default();
        let old = bg.start_native("session", "task", Some("zzz"), "first", "local_bash", false);
        bg.observe_native("session", "task", Some("zzz"), None, None, None, TaskState::Finished);
        let current = bg.start_native("session", "task", Some("aaa"), "resumed", "local_bash", false);
        assert_ne!(old, current);
        // A delayed progress event from the old run does not revive it or
        // change the target of a run-id-less notification in a later turn.
        bg.observe_native("session", "task", Some("zzz"), None, Some("late"), None, TaskState::Started);
        assert!(!bg.snapshot(&old).unwrap().running);
        assert_eq!(bg.observe_native("session", "task", None, None, None, None, TaskState::Stopped), current);
        assert!(!bg.snapshot(&current).unwrap().running);
        assert_ne!(bg.start_native("other", "task", Some("002"), "other session", "local_bash", false), current);
        let legacy = bg.start_native("session", "legacy", None, "legacy", "local_bash", false);
        assert_eq!(bg.start_native("session", "legacy", None, "replayed", "local_bash", false), legacy);
        bg.close_native("session", TaskState::Lost);
        let lost = bg.snapshot(&legacy).unwrap();
        assert!(!lost.running);
        assert_eq!(lost.exit_code, None);
        assert!(lost.stderr.note.contains("Lost"));
        assert_ne!(bg.start_native("session", "legacy", None, "new legacy run", "local_bash", false), legacy);
        assert_ne!(
            bg.start_native("a:b", "c", Some("d"), "", "local_bash", false),
            bg.start_native("a", "b:c", Some("d"), "", "local_bash", false)
        );
    }

    #[test]
    fn native_metadata_is_bounded_redacted_before_trimming_and_closed_honestly() {
        let secrets = crate::Secrets::default();
        // Force the clipping boundary into the middle of a secret if raw
        // bytes were clipped first. Native complete summaries redact first.
        secrets.0.lock().unwrap().push(("TOKEN".into(), "private-value".into()));
        let bg = Background::with_secrets(secrets, None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bg.set_sink(Some(tx));
        let id = bg.start_native("s", "t", None, "native", "local_bash", false);
        let text = format!("private-value{}", "x".repeat(KEEP_BYTES - 5));
        bg.observe_native("s", "t", None, None, Some(&text), None, TaskState::Started);
        let snap = bg.snapshot(&id).unwrap();
        assert!(snap.stdout.text.is_empty());
        let summary = snap.combined.unwrap();
        assert_eq!(summary.text.len(), KEEP_BYTES);
        assert!(summary.dropped_bytes > 0);
        assert!(!summary.text.contains("value"));
        assert!(snap.stderr.text.is_empty());
        bg.close_native("s", TaskState::Stopped);
        assert_eq!(rx.try_recv().unwrap().state, TaskState::Started);
        let stopped = rx.try_recv().unwrap();
        assert_eq!((stopped.state, stopped.exit_code, stopped.notify), (TaskState::Stopped, None, false));
        bg.close_native("s", TaskState::Lost);
        assert!(rx.try_recv().is_err());
        assert!(!bg.snapshot(&id).unwrap().running);
    }

    #[test]
    fn native_output_files_are_combined_bounded_redacted_and_never_follow_links() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("private-root");
        let tasks = root.join("claude-501/session/tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let secrets = crate::Secrets::default();
        secrets.0.lock().unwrap().push(("TOKEN".into(), "private-value".into()));
        let bg = Background::with_secrets(secrets, None);
        let id = bg.start_native("s", "task", None, "command", "local_bash", false);
        let output = tasks.join("task.output");
        std::fs::write(&output, format!("{}private-value\nreal combined output", "x".repeat(KEEP_BYTES + 100))).unwrap();
        bg.capture_native_output(&id, &root, &output, "task");
        let snapshot = bg.snapshot(&id).unwrap();
        let stream = snapshot.combined.unwrap();
        assert!(stream.text.ends_with("[secret:TOKEN]\nreal combined output"));
        assert!(stream.note.contains("Combined CLI"));
        assert!(stream.text.len() <= KEEP_BYTES);
        assert!(stream.dropped_bytes > 0);
        assert!(!stream.text.contains("private-value"));
        assert!(snapshot.stdout.text.is_empty());
        assert!(snapshot.stderr.text.is_empty());

        let outside = dir.path().join("task.output");
        std::fs::write(&outside, "outside-secret").unwrap();
        let denied = |path: &std::path::Path| {
            bg.capture_native_output(&id, &root, path, "task");
            let stream = bg.snapshot(&id).unwrap().combined.unwrap();
            assert!(stream.text.is_empty(), "{path:?}");
            assert!(stream.note.contains("unavailable"), "{path:?}");
        };
        denied(&outside);
        denied(&tasks.join("../task.output"));
        std::fs::remove_file(&output).unwrap();
        symlink(&outside, &output).unwrap();
        denied(&output);
        std::fs::remove_file(&output).unwrap();
        std::fs::hard_link(&outside, &output).unwrap();
        denied(&output);
        std::fs::remove_file(&output).unwrap();
        std::fs::create_dir(&output).unwrap();
        denied(&output);
        std::fs::remove_dir(&output).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("task.output"), "outside-secret").unwrap();
        std::fs::remove_dir(&tasks).unwrap();
        symlink(&elsewhere, &tasks).unwrap();
        denied(&output);
    }

    #[tokio::test]
    async fn shell_writer_canceled_context_cannot_launch_after_reservation() {
        canceled_context_cannot_launch_after_reservation(false).await;
        canceled_context_cannot_launch_after_reservation(true).await;
    }

    async fn canceled_context_cannot_launch_after_reservation(held: bool) {
        struct Gate {
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
            abandoned: std::sync::atomic::AtomicBool,
        }
        #[async_trait]
        impl ShellOwner for Gate {
            async fn reserve(&self, _: &str) -> std::io::Result<String> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok("reserved".into())
            }
            async fn launched(&self, _: &str, _: Option<i32>) -> std::io::Result<()> {
                panic!("a canceled old callback must not launch")
            }
            async fn not_launched(&self, _: &str) -> std::io::Result<()> {
                self.abandoned.store(true, Ordering::SeqCst);
                Ok(())
            }
        }
        let gate = Arc::new(Gate { entered: Default::default(), release: Default::default(), abandoned: false.into() });
        let bg = Arc::new(Background::default());
        bg.set_shell_owner(gate.clone());
        let dir = tempfile::tempdir().unwrap();
        if held {
            bg.set_held_dir(dir.path().join("held"));
        }
        let cancel = CancellationToken::new();
        bg.shell_context(&cancel);
        let (launch, cwd, token) = (bg.clone(), dir.path().to_owned(), cancel.clone());
        let task = tokio::spawn(async move { launch.spawn("touch escaped", &cwd, false, &token).await });
        c6_testkit::within("shell reservation to wait", gate.entered.notified()).await;
        bg.cancel_shell_contexts();
        gate.release.notify_one();
        assert!(c6_testkit::within("old shell callback to refuse launch", task).await.unwrap().is_err());
        assert!(gate.abandoned.load(Ordering::SeqCst));
        assert!(!dir.path().join("escaped").exists());
        assert!(bg.spawn("touch escaped", dir.path(), false, &cancel).await.is_err(), "old token stays canceled after admission reopens");
    }

    #[derive(Default)]
    struct HeldOwner {
        reserved: Mutex<Vec<String>>,
        launched: Mutex<Vec<(String, Option<i32>)>>,
        abandoned: Mutex<Vec<String>>,
        cleanup: Mutex<Option<Pid>>,
        fail_registration: bool,
    }

    impl Drop for HeldOwner {
        fn drop(&mut self) {
            // Installed inside launched(), before spawn can return or fail:
            // even an early error/panic must not leave this test's writer.
            if let Some(group) = self.cleanup.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = killpg(group, Signal::SIGKILL);
            }
        }
    }

    #[async_trait]
    impl ShellOwner for HeldOwner {
        async fn reserve(&self, task_id: &str) -> std::io::Result<String> {
            self.reserved.lock().unwrap().push(task_id.to_owned());
            Ok(task_id.to_owned())
        }

        async fn launched(&self, reservation: &str, pgid: Option<i32>) -> std::io::Result<()> {
            *self.cleanup.lock().unwrap() = pgid.filter(|pgid| *pgid > 0).map(Pid::from_raw);
            self.launched.lock().unwrap().push((reservation.to_owned(), pgid));
            if self.fail_registration {
                return Err(std::io::Error::other("registration failed"));
            }
            Ok(())
        }

        async fn not_launched(&self, reservation: &str) -> std::io::Result<()> {
            self.abandoned.lock().unwrap().push(reservation.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn held_shell_writer_abandons_only_before_a_child_exists() {
        let dir = tempfile::tempdir().unwrap();
        let bg = Background::default();
        bg.set_held_dir(dir.path().join("held"));
        let owner = Arc::new(HeldOwner::default());
        bg.set_shell_owner(owner.clone());
        let cancel = CancellationToken::new();
        assert!(bg.spawn("true", &dir.path().join("missing-cwd"), false, &cancel).await.is_err());
        assert_eq!(*owner.reserved.lock().unwrap(), ["bg1"]);
        assert_eq!(*owner.abandoned.lock().unwrap(), ["bg1"]);
        assert!(owner.launched.lock().unwrap().is_empty());

        let mut owner = HeldOwner::default();
        owner.fail_registration = true;
        let owner = Arc::new(owner);
        bg.set_shell_owner(owner.clone());
        // Even a command whose leader exits immediately has been launched:
        // failure to persist its group must retain the unknown reservation.
        let error = bg.spawn("true", dir.path(), false, &cancel).await.unwrap_err();
        assert_eq!(error.to_string(), "registration failed");
        assert_eq!(*owner.reserved.lock().unwrap(), ["bg2"]);
        let launched = owner.launched.lock().unwrap();
        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].0, "bg2");
        assert!(launched[0].1.is_some_and(|pgid| pgid > 0));
        assert!(owner.abandoned.lock().unwrap().is_empty());
    }

    #[test]
    fn held_shell_registers_its_group_and_is_adopted_after_runtime_restart() {
        let dir = tempfile::tempdir().unwrap();
        let held = dir.path().join("held");
        let owner = Arc::new(HeldOwner::default());
        let runtime = || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let first = runtime();
        let id = first.block_on(async {
            let bg = Background::default();
            bg.set_held_dir(held.clone());
            bg.set_shell_owner(owner.clone());
            // Bound the gate too, in case a registration regression bypasses
            // the test owner's cleanup callback entirely.
            bg.spawn_expected(
                "printf before; n=0; while [ ! -e release ]; do n=$((n + 1)); [ \"$n\" -lt 1000 ] || exit 99; sleep 0.01; done; printf after; printf error >&2; exit 7",
                dir.path(),
                true,
                &CancellationToken::new(),
                Some(2400),
                "",
            )
            .await
            .unwrap()
        });
        let meta: HeldMeta = serde_json::from_slice(&std::fs::read(held.join(&id).join("meta.json")).unwrap()).unwrap();
        assert!(meta.pgid > 0);
        assert_eq!(meta.expected_seconds, Some(2400));
        let mut legacy = serde_json::to_value(&meta).unwrap();
        legacy.as_object_mut().unwrap().remove("expected_seconds");
        assert_eq!(serde_json::from_value::<HeldMeta>(legacy).unwrap().expected_seconds, None);
        assert_eq!(owner.reserved.lock().unwrap().as_slice(), std::slice::from_ref(&id));
        assert_eq!(*owner.launched.lock().unwrap(), [(id.clone(), Some(meta.pgid))]);
        assert!(owner.abandoned.lock().unwrap().is_empty());
        drop(first);
        assert!(nix::sys::signal::kill(Pid::from_raw(meta.pgid), None).is_ok(), "runtime shutdown must not kill a held command");

        let second = runtime();
        second.block_on(async {
            let bg = Background::default();
            bg.set_held_dir(held.clone());
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            bg.set_sink(Some(tx));
            assert!(bg.adopt(&id));
            assert_eq!(bg.get(&id).unwrap().expected_seconds, Some(2400), "restart retains the declared duration");
            assert_eq!(bg.subscription_target(&id).unwrap(), id, "adoption restores the observer without a duplicate lifecycle start");
            assert!(bg.snapshot(&id).unwrap().running);
            std::fs::write(dir.path().join("release"), "").unwrap();
            let done = next(&mut rx).await;
            assert_eq!((done.id, done.state, done.exit_code, done.notify), (id.clone(), TaskState::Finished, Some(7), true));
            // This command leaves no background children. Its completion is
            // observed: disarm cleanup rather than signal an old group later.
            owner.cleanup.lock().unwrap().take();
            let snapshot = bg.snapshot(&id).unwrap();
            assert_eq!(snapshot.stdout.text, "beforeafter");
            assert_eq!(snapshot.stderr.text, "error");
            assert!(!snapshot.running);
            assert_eq!(*owner.reserved.lock().unwrap(), [id]);
            assert_eq!(owner.launched.lock().unwrap().len(), 1, "adoption must not create a new ownership reservation");
        });
    }

    async fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<TaskEvent>) -> TaskEvent {
        tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn command_env_defaults_and_secret_overrides_reach_background_and_held_shells() {
        for held in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let session = crate::SessionTools::new(dir.path().to_owned());
            let bg = &session.background;
            if held {
                bg.set_held_dir(dir.path().join("held"));
            }
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            bg.set_sink(Some(tx));
            // Set these after constructing Background to verify live sharing.
            session.set_command_env(vec![
                ("SCCACHE_DIR".into(), "/tmp/visible-cache".into()),
                ("RUSTC_WRAPPER".into(), "default-wrapper".into()),
            ]);
            session.set_secrets(vec![("RUSTC_WRAPPER".into(), "user-wrapper".into())]);
            let id = bg
                .spawn(
                    "test \"$RUSTC_WRAPPER\" = user-wrapper && printf '%s:%s' \"$SCCACHE_DIR\" \"$RUSTC_WRAPPER\"",
                    dir.path(),
                    true,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            assert_eq!(next(&mut rx).await.state, TaskState::Started);
            let done = next(&mut rx).await;
            assert_eq!(done.exit_code, Some(0));
            assert_eq!(done.output, "/tmp/visible-cache:[secret:RUSTC_WRAPPER]");
            assert_eq!(bg.snapshot(&id).unwrap().stdout.text, done.output);
        }
    }

    #[tokio::test]
    async fn shell_streams_snapshots_and_completion_are_independent() {
        let secrets = crate::Secrets::default();
        secrets.0.lock().unwrap().push(("TOKEN".into(), "private-value".into()));
        let bg = Background::with_secrets(secrets, None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bg.set_sink(Some(tx));
        let dir = tempfile::tempdir().unwrap();
        let id = bg
            .spawn(
                "if read -r line; then exit 99; fi; printf 'out private-value'; printf 'err private-value' >&2; exit 7",
                dir.path(),
                true,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let started = next(&mut rx).await;
        assert_eq!(started.state, TaskState::Started);
        assert!(started.notify);
        assert!(!started.description.contains("private-value"));
        let done = next(&mut rx).await;
        assert_eq!((done.state, done.exit_code), (TaskState::Finished, Some(7)));
        assert!(done.notify);
        assert!(done.output.contains("out [secret:TOKEN]"));
        assert!(done.output.contains("err [secret:TOKEN]"));
        let snapshot = bg.snapshot(&id).unwrap();
        assert_eq!(snapshot.stdout.text, "out [secret:TOKEN]");
        assert_eq!(snapshot.stderr.text, "err [secret:TOKEN]");
        assert_eq!(snapshot.exit_code, Some(7));
        assert!(!snapshot.running);
        assert!(snapshot.stdin.text.is_empty());
        assert!(snapshot.stdin.note.contains("closed"));
        assert!(!serde_json::to_string(&snapshot).unwrap().contains("private-value"));
        assert_eq!(snapshot, bg.snapshot(&id).unwrap());
        let (text, code, skipped) = bg.read_new(&id).unwrap();
        assert!(text.contains(&snapshot.stdout.text));
        assert!(text.contains(&snapshot.stderr.text));
        assert_eq!((code, skipped), (Some(7), false));
        assert!(bg.read_new(&id).unwrap().0.is_empty());
        assert_eq!(snapshot, bg.snapshot(&id).unwrap());
        assert!(bg.snapshot("missing").is_none());
    }

    #[tokio::test]
    async fn ssh_streams_are_separate_and_stdin_is_only_a_launch_script() {
        let dir = tempfile::tempdir().unwrap();
        let program = crate::remote::tests::fake_ssh(dir.path());
        c6_testkit::runnable(&program, &[]).await;
        let host = Arc::new(crate::remote::SshHost::new("fake", "/tmp").with_program(&program));
        let bg = Background::with_secrets(Default::default(), Some(host));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bg.set_sink(Some(tx));
        let id = bg
            .spawn(
                "if read -r line; then echo unexpected-input; else echo closed; fi; echo remote-error >&2",
                dir.path(),
                true,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(next(&mut rx).await.state, TaskState::Started);
        assert_eq!(next(&mut rx).await.exit_code, Some(0));
        let snapshot = bg.snapshot(&id).unwrap();
        assert_eq!(snapshot.stdout.text, "closed\n");
        assert_eq!(snapshot.stderr.text, "remote-error\n");
        assert!(snapshot.stdin.text.is_empty());
        assert!(snapshot.stdin.note.contains("launch script"));
        assert!(snapshot.stdin.note.contains("not interactive or writable"));
        let combined = bg.read_new(&id).unwrap().0;
        assert!(combined.contains("closed\n"));
        assert!(combined.contains("remote-error\n"));
    }

    #[test]
    fn streams_are_bounded_and_snapshots_do_not_consume_new_output() {
        let bg = Background::default();
        let p = Arc::new(BackgroundProc::new("build", TaskKind::Shell, false, None, None));
        bg.procs.lock().unwrap().insert("bg1".into(), p.clone());
        p.push_output(&vec![b'a'; KEEP_BYTES + 10], false);
        p.push_output(b"error", true);
        let snapshot = bg.snapshot("bg1").unwrap();
        assert_eq!(snapshot.stdout.text.len(), KEEP_BYTES);
        assert_eq!(snapshot.stdout.dropped_bytes, 10);
        assert_eq!(snapshot.stderr.text, "error");
        assert_eq!(snapshot.stderr.dropped_bytes, 0);
        assert!(snapshot.running);
        let (text, status, skipped) = bg.read_new("bg1").unwrap();
        assert_eq!(text.len(), KEEP_BYTES);
        assert!(text.ends_with("error"));
        assert_eq!(status, None);
        assert!(skipped);
        p.push_output(b"next", false);
        let snapshot = bg.snapshot("bg1").unwrap();
        assert!(snapshot.stdout.text.ends_with("next"));
        assert_eq!(bg.read_new("bg1").unwrap().0, "next");
        assert_eq!(snapshot.stdout.dropped_bytes, 14);
    }

    #[test]
    fn truncated_streams_and_command_accessors_are_redacted() {
        let secrets = crate::Secrets::default();
        secrets.0.lock().unwrap().push(("TOKEN".into(), "private-value".into()));
        let bg = Background::with_secrets(secrets, None);
        let p = Arc::new(BackgroundProc::new("echo private-value", TaskKind::Shell, false, None, None));
        bg.procs.lock().unwrap().insert("bg1".into(), p.clone());
        p.push_output(&vec![b'a'; KEEP_BYTES + 1], false);
        p.push_output(b"private-value", false);
        p.push_output(b"private-value", true);
        let snapshot = bg.snapshot("bg1").unwrap();
        assert_eq!(snapshot.stdout.dropped_bytes, 14);
        assert!(snapshot.stdout.text.ends_with("[secret:TOKEN]"));
        assert_eq!(snapshot.stderr.text, "[secret:TOKEN]");
        assert!(!serde_json::to_string(&snapshot).unwrap().contains("private-value"));
        assert_eq!(bg.command("bg1").unwrap(), "echo [secret:TOKEN]");
        assert_eq!(bg.list()[0].description, "echo [secret:TOKEN]");
        let (text, _, skipped) = bg.read_new("bg1").unwrap();
        assert!(skipped);
        assert!(!text.contains("private-value"));
    }

    #[test]
    fn agent_snapshots_describe_delegation_not_process_io() {
        let secrets = crate::Secrets::default();
        secrets.0.lock().unwrap().push(("TOKEN".into(), "private-value".into()));
        let bg = Background::with_secrets(secrets, None);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bg.set_sink(Some(tx));
        let (id, _) = bg.start_agent("investigate private-value", true);
        assert_eq!(rx.try_recv().unwrap().description, "investigate [secret:TOKEN]");
        let running = bg.snapshot(&id).unwrap();
        assert!(running.running);
        assert_eq!(running.kind, "agent");
        assert!(running.stdin.note.contains("investigate [secret:TOKEN]"));
        assert!(running.stdin.text.is_empty());
        bg.finish_agent(&id, Ok("report private-value".into()));
        let done = rx.try_recv().unwrap();
        assert_eq!(done.description, "investigate [secret:TOKEN]");
        assert_eq!(done.output, "report [secret:TOKEN]");
        let report = bg.snapshot(&id).unwrap();
        assert_eq!(report.stdout.text, "report [secret:TOKEN]");
        assert!(report.stdout.note.contains("report"));
        assert!(report.stderr.text.is_empty());
        assert_eq!(bg.read_new(&id).unwrap().0, report.stdout.text);
        let (id, _) = bg.start_agent("try again", false);
        bg.finish_agent(&id, Err("failure private-value".into()));
        let failure = bg.snapshot(&id).unwrap();
        assert!(failure.stdout.text.is_empty());
        assert_eq!(failure.stderr.text, "failure [secret:TOKEN]");
        assert_eq!(failure.exit_code, Some(1));
        assert_eq!(bg.read_new(&id).unwrap().0, failure.stderr.text);
    }

    #[test]
    fn a_native_task_you_stop_reads_as_stopped_by_you() {
        let bg = Background::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        bg.set_sink(Some(tx));
        let id = bg.start_native("s", "t1", Some("r1"), "Build", "local_bash", false);
        assert_eq!(rx.try_recv().unwrap().state, TaskState::Started);
        assert_eq!(bg.native_stop(&id).as_deref(), Some("t1"), "the CLI's own id, to ask it");
        bg.observe_native("s", "t1", Some("r1"), None, Some("Stopped"), None, TaskState::Stopped);
        assert_eq!(rx.try_recv().unwrap().state, TaskState::StoppedByUser);
        assert_eq!(bg.native_stop(&id), None, "an ended task cannot be stopped");
        assert_eq!(bg.native_stop("bg1"), None, "not a native task");
    }
}
