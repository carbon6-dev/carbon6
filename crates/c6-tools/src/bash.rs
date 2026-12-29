//! bash: run a shell command in the session's working directory.

use std::io::Read as _;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use c6_llm::ToolSpec;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::unix::AsyncFd;

use crate::{Concurrency, Tool, ToolCtx, ToolOutput, parse_input};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
/// Hard cap on captured bytes; inline output is further limited.
const MAX_CAPTURE: usize = 8 * 1024 * 1024;

pub struct Bash;

mod waits;

#[derive(Deserialize)]
struct BashInput {
    command: String,
    timeout_ms: Option<u64>,
    #[serde(default)]
    run_in_background: bool,
    #[serde(default)]
    server: bool,
    expected_seconds: Option<std::num::NonZeroU64>,
    /// With run_in_background: tell the agent when it ends.
    #[serde(default = "yes")]
    notify: bool,
}

fn yes() -> bool {
    true
}

#[async_trait]
impl Tool for Bash {
    fn effect(&self, input: &serde_json::Value) -> crate::Effect {
        crate::effect::shell(input)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Run a bash command and return its combined stdout and stderr. The working directory persists \
                          between calls (a `cd` carries over); environment changes do not. Commands are non-interactive: \
                          stdin is closed. Long commands continue in the background. \
                          Prefer the read, grep and glob tools over cat, grep and find."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The command to run"},
                    "timeout_ms": {"type": "integer", "minimum": 1, "description": "Earlier deadline to continue in the background, not a kill timeout"},
                    "server": {"type":"boolean", "description":"Start a persistent background server without notices"},
                    "run_in_background": {"type": "boolean", "description": "Start the command in the background (servers, watchers, long builds) and return an id for bash_output / kill_shell. You are told when it finishes, so you need not poll."},
                    "expected_seconds": {"type":"integer", "minimum":1, "description":"With run_in_background: expected seconds for a CI watch or long build. Raises the local wait budget, not the timeout."},
                    "notify": {"type": "boolean", "description": "With run_in_background: be told when it finishes (default true). Set false for servers and watchers meant to keep running."}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let input: BashInput = match parse_input(input) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let (threshold, limit) = ctx.session.background.subscriptions().shell_limits();
        if input.run_in_background || input.server {
            let notify = input.notify && !input.server;
            let expected = input.expected_seconds.map(std::num::NonZeroU64::get);
            return match ctx
                .session
                .background
                .spawn_expected(&input.command, &ctx.session.cwd(), notify, &ctx.cancel, expected, &ctx.call_id)
                .await
            {
                Ok(id) => ToolOutput::ok(if notify {
                    format!(
                        "Started in the background as {id}. Progress and completion arrive as notices; continue independent work, or use wait_for to end this turn until a condition holds. Do not poll just to wait. Stop it with the kill tool."
                    )
                } else {
                    format!("Started in the background as {id}. Read its output with the output tool and stop it with the kill tool.")
                }),
                Err(e) => ToolOutput::err(format!("failed to start: {e}")),
            };
        }
        if waits::refuse(&input.command, limit) {
            return ToolOutput::err(ctx.session.wait_refusal.lock().unwrap().clone());
        }
        if ctx.session.polling.lock().unwrap().check(&input.command) {
            return ToolOutput::err(ctx.session.polling_note());
        }
        let timeout = threshold.min(Duration::from_millis(input.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(MAX_TIMEOUT_MS)));
        match run(ctx, &input.command, timeout, input.expected_seconds.map(|n| n.get())).await {
            Ok(out) => out,
            Err(e) => ToolOutput::err(format!("failed to run command: {e}")),
        }
    }
}

async fn run(ctx: &ToolCtx, command: &str, timeout: Duration, expected: Option<u64>) -> std::io::Result<ToolOutput> {
    if let Some(host) = ctx.session.ssh() {
        return run_remote(ctx, host, command, timeout, expected).await;
    }
    let cwd = ctx.session.cwd();
    let call = unique();
    let pid = std::process::id();
    let temp = ctx.session.incognito_dir().map(std::path::Path::to_owned).unwrap_or_else(std::env::temp_dir);
    let cwd_file = temp.join(format!("c6-cwd-{pid}-{call}"));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let marker = format!("fg-{pid}-{now}-{call}");
    // The EXIT trap records the final directory even if the command calls `exit`.
    let script = format!("# C6_TASK_INSPECTION={marker}\ntrap 'pwd -P > \"$__C6_CWD_FILE\" 2>/dev/null' EXIT\n{command}\n");
    let shell = if std::path::Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };

    // One pipe for both streams keeps stdout and stderr interleaved in order.
    let (reader, writer) = std::io::pipe()?;
    let mut reader = async_pipe(reader)?;
    let mut child = crate::process::shell(shell, ctx.session.command_env())
        .arg("-c")
        .arg(&script)
        .current_dir(&cwd)
        .env("__C6_CWD_FILE", &cwd_file)
        .env("C6_TASK_INSPECTION", &marker)
        .stdout(Stdio::from(writer.try_clone()?))
        .stderr(Stdio::from(writer))
        .kill_on_drop(true)
        .spawn()?;
    let pgid = child.id().map(|id| Pid::from_raw(id as i32));
    // Dropped mid-run (the worker shuts down, or the call is abandoned): the
    // whole command goes, not just its shell (docs/restarts.md).
    let mut group = KillGroup(pgid);
    let started = std::time::Instant::now();

    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut captured = Vec::new();
    let on_chunk = |chunk: &[u8], captured: &mut Vec<u8>| {
        (ctx.output)(&ctx.session.secrets().redact(&String::from_utf8_lossy(chunk)));
        let room = MAX_CAPTURE.saturating_sub(captured.len());
        captured.extend_from_slice(&chunk[..chunk.len().min(room)]);
    };

    enum End {
        Exited(std::process::ExitStatus),
        Cancelled,
    }
    let mut buf = [0u8; 16 * 1024];
    let mut eof = false;
    let end = loop {
        tokio::select! {
            biased;
            status = child.wait() => break End::Exited(status?),
            _ = ctx.cancel.cancelled() => break End::Cancelled,
            _ = &mut deadline => {
                let output = ctx.session.background.promote(command, cwd, started, child, reader, &captured,
                    Some(marker), Some(cwd_file), None, expected).await?;
                group.0 = None;
                return Ok(output);
            },
            chunk = read_pipe(&mut reader, &mut buf), if !eof => match chunk? {
                0 => eof = true,
                n => on_chunk(&buf[..n], &mut captured),
            },
        }
    };
    if !matches!(end, End::Exited(_))
        && let Some(pgid) = pgid
    {
        let _ = killpg(pgid, Signal::SIGKILL);
        let _ = child.wait().await;
    }
    // A surviving descendant must not keep a completed tool's pipes open.
    let stopped = pgid.and_then(|pgid| {
        // Skip the process-table scan when the group is already gone. Capture
        // names before SIGKILL makes them unavailable, not after pipe drain.
        let survivors = (matches!(end, End::Exited(_)) && killpg(pgid, None).is_ok())
            .then(|| crate::background::introspection::surviving_group(pgid.as_raw(), ctx.session.secrets()));
        let killed = killpg(pgid, Signal::SIGKILL).is_ok();
        survivors.filter(|(count, _)| killed && *count > 0)
    });
    group.0 = None;
    let complete = drain_pipe(&mut reader, |chunk| on_chunk(chunk, &mut captured)).await?;
    if !complete {
        (ctx.output)(INCOMPLETE_OUTPUT);
    }

    if let Ok(dir) = std::fs::read_to_string(&cwd_file) {
        let dir = PathBuf::from(dir.trim());
        if dir.is_dir() {
            ctx.session.set_cwd(dir);
        }
    }
    let _ = std::fs::remove_file(&cwd_file);

    let mut text = ctx.session.secrets().redact(&String::from_utf8_lossy(&captured));
    if captured.len() >= MAX_CAPTURE {
        text.push_str("\n[output capture limit reached]");
    }
    if !complete {
        text.push_str(INCOMPLETE_OUTPUT);
    }
    if let Some((count, examples)) = stopped {
        let processes = examples.iter().map(|(pid, command)| format!("{pid} {command}")).collect::<Vec<_>>().join("; ");
        let noun = if count == 1 { "process" } else { "processes" };
        let more = if count > examples.len() { "; …" } else { "" };
        let note = format!("\n[carbon6 stopped {count} {noun} {STOPPED_DESCENDANTS}: {processes}{more}. {BACKGROUND_REMINDER}]\n");
        (ctx.output)(&note);
        text.push_str(&note);
    }
    if matches!(end, End::Exited(_))
        && let Some(pgid) = pgid
    {
        // Check even with a clean pipe EOF: a detached process can close or
        // redirect both streams and still outlive this call.
        let (count, examples) = crate::background::introspection::escaped_foreground(pgid.as_raw(), &marker, ctx.session.secrets());
        if count > 0 {
            let processes = examples.iter().map(|(pid, command)| format!("{pid} {command}")).collect::<Vec<_>>().join("; ");
            let subject = if count == 1 { "process is" } else { "processes are" };
            let more = if count > examples.len() { "; …" } else { "" };
            let note = format!("\n[{count} {subject} still running outside carbon6's control: {processes}{more}. {BACKGROUND_REMINDER}]\n");
            (ctx.output)(&note);
            text.push_str(&note);
        }
    }
    let exit_code = match &end {
        End::Exited(s) => s.code(),
        _ => None,
    };
    let (suffix, is_error) = match end {
        End::Exited(s) => match s.code() {
            Some(0) => (String::new(), false),
            Some(c) => (format!("[exit code {c}]"), false),
            None => ("[terminated by signal]".to_owned(), false),
        },
        End::Cancelled => ("[interrupted; process group killed]".to_owned(), true),
    };
    if !suffix.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&suffix);
    }
    if text.is_empty() {
        text = "(no output)".into();
    }
    let saved = (text.chars().count() > crate::SHELL_INLINE_CHARS)
        .then(|| match ctx.session.incognito_dir() {
            Some(dir) => crate::util::save_output_in(&dir.join("output"), &text),
            None => crate::util::save_output(&text),
        })
        .flatten();
    let mut output = ToolOutput::shell(text, is_error, saved.as_deref());
    output.exit_code = exit_code;
    Ok(output)
}

/// `run` on the session's SSH target: the same streaming, limits and
/// exit-status reporting; the directory carries over between commands.
async fn run_remote(
    ctx: &ToolCtx,
    host: std::sync::Arc<crate::remote::SshHost>,
    command: &str,
    timeout: Duration,
    expected: Option<u64>,
) -> std::io::Result<ToolOutput> {
    use crate::remote::{CWD_MARK, SshHost};
    use tokio::io::AsyncWriteExt;
    let pidfile = SshHost::pidfile();
    let script = SshHost::script(command, &ctx.session.cwd(), &ctx.session.secrets().env(), true, &pidfile);
    let (reader, writer) = std::io::pipe()?;
    let mut reader = async_pipe(reader)?;
    let mut child = host
        .command(SshHost::script_runner())
        .stdin(Stdio::piped())
        .stdout(Stdio::from(writer.try_clone()?))
        .stderr(Stdio::from(writer))
        .process_group(0)
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(script.as_bytes()).await?;
    }
    let pgid = child.id().map(|id| Pid::from_raw(id as i32));
    let started = std::time::Instant::now();
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut captured = Vec::new();
    let on_chunk = |chunk: &[u8], captured: &mut Vec<u8>| {
        let text = String::from_utf8_lossy(chunk);
        // The directory report is ours, not the command's.
        let shown: String = text.lines().filter(|l| !l.starts_with(CWD_MARK)).collect::<Vec<_>>().join("\n");
        if !shown.trim().is_empty() {
            (ctx.output)(&ctx.session.secrets().redact(&shown));
        }
        let room = (MAX_CAPTURE + 4096).saturating_sub(captured.len());
        captured.extend_from_slice(&chunk[..chunk.len().min(room)]);
    };
    enum End {
        Exited(std::process::ExitStatus),
        Cancelled,
    }
    let mut buf = [0u8; 16 * 1024];
    let mut eof = false;
    let end = loop {
        tokio::select! {
            biased;
            status = child.wait() => break End::Exited(status?),
            _ = ctx.cancel.cancelled() => break End::Cancelled,
            _ = &mut deadline => return ctx.session.background.promote(command, ctx.session.cwd(), started, child, reader,
                &captured, None, None, Some((host, pidfile)), expected).await,
            chunk = read_pipe(&mut reader, &mut buf), if !eof => match chunk? {
                0 => eof = true,
                n => on_chunk(&buf[..n], &mut captured),
            },
        }
    };
    if !matches!(end, End::Exited(_)) {
        // Stop it on the target too, not just the local ssh.
        host.kill(&pidfile).await;
        if let Some(pgid) = pgid {
            let _ = killpg(pgid, Signal::SIGKILL);
        }
        let _ = child.wait().await;
    }
    if let Some(pgid) = pgid {
        let _ = killpg(pgid, Signal::SIGKILL);
    }
    let complete = drain_pipe(&mut reader, |chunk| on_chunk(chunk, &mut captured)).await?;
    if !complete {
        (ctx.output)(INCOMPLETE_OUTPUT);
    }

    let raw = String::from_utf8_lossy(&captured).into_owned();
    let mut text = String::new();
    for line in raw.split_inclusive('\n') {
        match line.trim_end().strip_prefix(CWD_MARK) {
            Some(dir) if !dir.is_empty() => ctx.session.set_cwd(PathBuf::from(dir)),
            _ => text.push_str(line),
        }
    }
    // The report starts on a line of its own.
    if text.ends_with("\n\n") {
        text.pop();
    }
    let mut text = ctx.session.secrets().redact(&text);
    if captured.len() >= MAX_CAPTURE {
        text.push_str("\n[output capture limit reached]");
    }
    if !complete {
        text.push_str(INCOMPLETE_OUTPUT);
    }
    let exit_code = match &end {
        End::Exited(s) => s.code().filter(|code| *code != 255),
        _ => None,
    };
    let (suffix, is_error) = match end {
        End::Exited(s) => match s.code() {
            Some(0) => (String::new(), false),
            Some(255) => (format!("[ssh to {} failed: exit code 255]", host.target), true),
            Some(c) => (format!("[exit code {c}]"), false),
            None => ("[terminated by signal]".to_owned(), false),
        },
        End::Cancelled => (format!("[interrupted; stopped on {}]", host.target), true),
    };
    if !suffix.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&suffix);
    }
    if text.is_empty() {
        text = "(no output)".into();
    }
    // Its files are on the other machine, so nothing is kept here.
    let mut output = ToolOutput::shell(text, is_error, None);
    output.exit_code = exit_code;
    Ok(output)
}

pub(crate) fn async_pipe(reader: std::io::PipeReader) -> std::io::Result<AsyncFd<std::io::PipeReader>> {
    let fd = reader.as_raw_fd();
    // SAFETY: reader owns this live descriptor. Only its read end becomes
    // nonblocking; the child's stdout/stderr writers retain blocking writes.
    let flags = unsafe { nix::libc::fcntl(fd, nix::libc::F_GETFL) };
    if flags < 0 || unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFL, flags | nix::libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    AsyncFd::new(reader)
}

pub(crate) async fn read_pipe(reader: &mut AsyncFd<std::io::PipeReader>, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        let mut ready = reader.readable_mut().await?;
        if let Ok(result) = ready.try_io(|reader| reader.get_mut().read(buf)) {
            if result.as_ref().is_err_and(|error| error.kind() == std::io::ErrorKind::Interrupted) {
                continue;
            }
            return result;
        }
    }
}

pub(crate) const INCOMPLETE_OUTPUT: &str = "\n[output may be incomplete: output may continue from a detached child]\n";
const STOPPED_DESCENDANTS: &str = "this command left running when it finished";
const BACKGROUND_REMINDER: &str = "Start long-running work with run_in_background so carbon6 can track it.";

fn pipe_closed(reader: &AsyncFd<std::io::PipeReader>) -> std::io::Result<bool> {
    loop {
        let mut fd = nix::libc::pollfd { fd: reader.get_ref().as_raw_fd(), events: nix::libc::POLLIN, revents: 0 };
        // SAFETY: fd describes the owned pipe; poll only inspects it.
        if unsafe { nix::libc::poll(&mut fd, 1, 0) } >= 0 {
            return Ok(fd.revents & nix::libc::POLLHUP != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Call after reaping the command and killing its remaining process group.
/// EOF, not a scheduling grace period or queued-byte snapshot, proves output
/// complete. POLLHUP means all writers closed even with unread bytes: once
/// observed, there is no deadline on draining those bytes. Only a surviving
/// writer (e.g. a descendant that escaped the group) may hit the deadline;
/// callers must then label their terminal output as possibly incomplete.
pub(crate) async fn drain_pipe(reader: &mut AsyncFd<std::io::PipeReader>, mut on_chunk: impl FnMut(&[u8])) -> std::io::Result<bool> {
    let deadline = tokio::time::sleep(Duration::from_secs(1));
    tokio::pin!(deadline);
    let mut closed = false;
    let mut buf = [0u8; 16 * 1024];
    loop {
        closed |= pipe_closed(reader)?;
        if !closed && tokio::time::Instant::now() >= deadline.deadline() {
            // The reader may have been descheduled between poll and the
            // deadline check. Never cut off using that stale writer state.
            if pipe_closed(reader)? {
                closed = true;
            } else {
                return Ok(false);
            }
        }
        match reader.get_mut().read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => on_chunk(&buf[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::select! {
                    result = read_pipe(reader, &mut buf) => match result? {
                        0 => return Ok(true),
                        n => on_chunk(&buf[..n]),
                    },
                    _ = &mut deadline, if !closed => continue,
                }
            }
            Err(error) => return Err(error),
        }
        // A detached writer can produce continuously. Yield so it cannot
        // starve the timer (or the other stream) on a current-thread runtime.
        tokio::task::yield_now().await;
    }
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

/// Kills a foreground command's process group when dropped, unless it
/// ended (then `.0` is cleared).
struct KillGroup(Option<Pid>);

impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(pg) = self.0 {
            let _ = killpg(pg, Signal::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::SessionTools;

    fn ctx(dir: &std::path::Path, streamed: Arc<Mutex<String>>) -> ToolCtx {
        ToolCtx {
            session: Arc::new(SessionTools::new(dir.to_owned())),
            cancel: Default::default(),
            output: Arc::new(move |s: &str| streamed.lock().unwrap().push_str(s)),
            call_id: String::new(),
        }
    }

    #[tokio::test]
    async fn completed_output_is_drained_before_the_reader_is_polled() {
        let (reader, writer) = std::io::pipe().unwrap();
        let status = crate::process::session_command("/bin/sh")
            .args(["-c", "printf retry; printf diagnostic >&2"])
            .stdout(Stdio::from(writer.try_clone().unwrap()))
            .stderr(Stdio::from(writer.try_clone().unwrap()))
            .status()
            .await
            .unwrap();
        assert!(status.success());
        // Register only after exit, and don't yield to the reactor or poll a
        // streaming read. EOF must include the bytes without a final newline.
        drop(writer);
        let mut reader = async_pipe(reader).unwrap();
        let mut captured = Vec::new();
        assert!(drain_pipe(&mut reader, |chunk| captured.extend_from_slice(chunk)).await.unwrap());
        assert_eq!(captured, b"retrydiagnostic");
    }

    #[tokio::test(start_paused = true)]
    async fn detached_writer_gets_an_explicit_incomplete_result() {
        use std::io::Write as _;
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"retry").unwrap();
        let mut reader = async_pipe(reader).unwrap();
        let mut captured = Vec::new();
        // A retained writer models a descendant outside the killed group.
        // Tokio advances its virtual clock; there is no wall-clock sleep.
        assert!(!drain_pipe(&mut reader, |chunk| captured.extend_from_slice(chunk)).await.unwrap());
        assert_eq!(captured, b"retry");
        drop(writer);
    }

    #[tokio::test(start_paused = true)]
    async fn a_continuously_writing_detached_child_cannot_starve_the_drain_deadline() {
        use std::io::Write as _;
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"chunk").unwrap();
        let mut reader = async_pipe(reader).unwrap();
        let first_chunk = Arc::new(tokio::sync::Notify::new());
        let ready = first_chunk.clone();
        let drain = tokio::spawn(async move {
            drain_pipe(&mut reader, |chunk| {
                assert_eq!(chunk, b"chunk");
                writer.write_all(b"chunk").unwrap();
                ready.notify_one();
            })
            .await
            .unwrap()
        });
        first_chunk.notified().await;
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!drain.await.unwrap());
    }

    #[tokio::test]
    async fn output_exit_code_and_cwd_persistence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let streamed = Arc::new(Mutex::new(String::new()));
        let ctx = ctx(dir.path(), streamed.clone());

        let r = Bash.call(&ctx, json!({"command": "echo out; echo err >&2; exit 3"})).await;
        assert_eq!(r.content, "out\nerr\n[exit code 3]");
        assert_eq!(r.exit_code, Some(3));
        assert_eq!(*streamed.lock().unwrap(), "out\nerr\n");

        Bash.call(&ctx, json!({"command": "cd sub"})).await;
        let r = Bash.call(&ctx, json!({"command": "pwd -P"})).await;
        assert!(r.content.trim().ends_with("/sub"), "{r:?}");
    }

    #[tokio::test]
    async fn a_build_command_runs_directly_and_can_still_emit_background_notices() {
        use std::os::unix::fs::PermissionsExt;

        for held in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let cargo = dir.path().join("cargo");
            std::fs::write(&cargo, "#!/bin/sh\n[ \"$1\" = build ] || exit 1\nprintf done\n").unwrap();
            std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o700)).unwrap();
            let ctx = ctx(dir.path(), Default::default());
            if held {
                ctx.session.background.set_held_dir(dir.path().join("held"));
            }
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            ctx.session.background.set_sink(Some(tx));
            let result = Bash.call(&ctx, json!({"command":"./cargo build"})).await;
            assert!(!result.is_error, "{result:?}");
            assert_eq!(result.content, "done");
            assert!(ctx.session.background.list().is_empty());
            assert!(rx.try_recv().is_err(), "foreground builds must not emit a queued task");

            let result = Bash.call(&ctx, json!({"command":"./cargo build", "run_in_background":true})).await;
            assert!(!result.is_error);
            assert!(result.content.contains("Started in the background as bg1"));
            let started = c6_testkit::within("the real shell start notice", rx.recv()).await.unwrap();
            assert_eq!(started.state, crate::TaskState::Started);
            assert_eq!(started.kind, crate::TaskKind::Shell);
            assert!(started.pgid.is_some());
            c6_testkit::within("the background shell to finish", async {
                loop {
                    let event = rx.recv().await.unwrap();
                    if event.state == crate::TaskState::Finished {
                        break;
                    }
                }
            })
            .await;
            let output = ctx.session.background.snapshot("bg1").unwrap();
            assert_eq!(output.stdout.text, "done");
        }
    }

    #[tokio::test]
    async fn long_output_keeps_its_end_inline_and_all_of_it_in_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Default::default());
        let r = Bash.call(&ctx, json!({"command": "echo FIRST; for i in $(seq 1 4000); do echo line $i; done; echo LAST"})).await;
        assert!(r.truncated);
        assert!(r.content.chars().count() < crate::SHELL_INLINE_CHARS + 400, "{}", r.content.len());
        assert!(r.content.starts_with("FIRST") && r.content.trim_end().ends_with("LAST"));
        let path = r.content.split(" is in ").nth(1).and_then(|s| s.split(':').next()).unwrap();
        let all = std::fs::read_to_string(path).unwrap();
        assert!(all.contains("line 2000\n") && all.trim_end().ends_with("LAST"));
        let _ = std::fs::remove_file(path);
        // Short output is untouched.
        assert_eq!(Bash.call(&ctx, json!({"command": "echo hi"})).await.content, "hi\n");
    }

    #[tokio::test]
    async fn a_dropped_call_kills_its_whole_command() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Default::default());
        let marker = dir.path().join("started");
        // The shell starts a child and waits on it: dropping the call must
        // stop the child too, not only the shell.
        let cmd = format!("sleep 300 & echo $! > {}; wait", marker.display());
        let call = run(&ctx, &cmd, Duration::from_secs(300), None);
        let pid = tokio::select! {
            _ = call => panic!("it ran to the end"),
            pid = c6_testkit::eventually("its child started", async || {
                std::fs::read_to_string(&marker).ok().and_then(|s| s.trim().parse::<i32>().ok())
            }) => pid,
        };
        let child = Pid::from_raw(pid);
        c6_testkit::eventually("the child gone", async || nix::sys::signal::kill(child, None).is_err().then_some(())).await;
    }

    #[tokio::test]
    async fn long_wait_is_always_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Default::default());
        ctx.session.set_wait_refusal("custom".into());
        for _ in 0..2 {
            let r = Bash.call(&ctx, json!({"command":"exit 0; sleep 60"})).await;
            assert!(r.is_error && r.content == "custom");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_transfers_the_same_pipe_and_child() {
        for (timeout, seconds) in [(None, 10), (Some(1000), 1)] {
            let dir = tempfile::tempdir().unwrap();
            let stream = Arc::new(Mutex::new(String::new()));
            let ctx = ctx(dir.path(), stream.clone());
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            ctx.session.background.set_sink(Some(tx));
            ctx.session.background.set_held_dir(dir.path().to_owned());
            let call = Bash.call(&ctx, json!({"command":"mkfifo gate; echo before-$$; read x <gate; echo after-$$", "timeout_ms":timeout}));
            tokio::pin!(call);
            while !stream.lock().unwrap().contains('\n') {
                tokio::select! { r = &mut call => panic!("early: {r:?}"), _ = tokio::task::yield_now() => {} }
            }
            tokio::time::advance(Duration::from_secs(seconds) - Duration::from_millis(1)).await;
            assert!(futures_util::poll!(&mut call).is_pending());
            tokio::time::advance(Duration::from_millis(1)).await;
            let r = call.await;
            assert!(!r.is_error && r.content.contains("bg1") && r.content.contains("before-"));
            assert_eq!(rx.recv().await.unwrap().state, crate::TaskState::Started);
            std::fs::write(dir.path().join("gate"), "go\n").unwrap();
            let done = loop {
                if let Ok(ev) = rx.try_recv() {
                    break ev;
                }
                tokio::task::yield_now().await;
            };
            assert_eq!(done.state, crate::TaskState::Finished);
            let before = stream.lock().unwrap().clone();
            let expected = format!("{before}{}", before.replace("before", "after"));
            assert_eq!(done.output, expected.trim_end());
            assert_eq!(std::fs::read_to_string(dir.path().join("bg1/out")).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn run_in_background_then_read_and_kill() {
        use crate::{BashOutput, KillShell, TaskState};
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Default::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.session.background.set_sink(Some(tx));
        // Keep the shell alive until killed, without a deadline that can beat
        // the test. Tempdir cleanup also releases the gate if an assertion fails.
        std::fs::write(dir.path().join("keep-running"), "").unwrap();
        let command = "echo first; while [ -f keep-running ]; do sleep 1; done";
        let r = Bash.call(&ctx, json!({"command": command, "run_in_background": true})).await;
        assert!(r.content.contains("bg1"), "{r:?}");
        let started = c6_testkit::within("the background shell to start", rx.recv()).await.unwrap();
        assert_eq!((started.id.as_str(), started.state), ("bg1", TaskState::Started));
        // Started is independent of the stdout reader. Inspect the snapshot
        // without consuming the cursor that BashOutput is about to test.
        c6_testkit::eventually("the first line in the background shell snapshot", async || {
            ctx.session.background.snapshot("bg1").filter(|task| task.stdout.text.starts_with("first\n"))
        })
        .await;
        let r = BashOutput::generic().call(&ctx, json!({"id": "bg1"})).await;
        assert!(r.content.starts_with("first\n") && r.content.contains("still running"), "{r:?}");
        let r = BashOutput::generic().call(&ctx, json!({"id": "bg1"})).await;
        assert!(r.content.starts_with("(no new output)"), "{r:?}");
        let r = KillShell::generic().call(&ctx, json!({"id": "bg1"})).await;
        assert_eq!(r.content, "Stopped bg1");
        let stopped = c6_testkit::within("the background shell to stop", rx.recv()).await.unwrap();
        assert_eq!((stopped.id.as_str(), stopped.state), ("bg1", TaskState::Stopped));
        let r = BashOutput::generic().call(&ctx, json!({"id": "bg1"})).await;
        assert!(r.content.contains("exited"), "{r:?}");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn foreground_exit_reports_the_background_child_it_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Default::default());
        // Wait for exec, not just fork: otherwise the cleanup can correctly
        // observe a Bash child that hasn't yet become sleep.
        let r = Bash
            .call(
                &ctx,
                json!({"command": r#"
            /bin/sleep 30 &
            child=$!
            until name=$(ps -p "$child" -o comm=) && [ "${name##*/}" = "sleep" ]; do
                kill -0 "$child" 2>/dev/null || exit 1
            done
            echo "$child"
        "#}),
            )
            .await;
        assert!(!r.is_error, "{r:?}");
        let pid = r.content.lines().next().unwrap().parse::<i32>().unwrap();
        assert!(r.content.contains("carbon6 stopped 1 process this command left running"), "{r:?}");
        let command = r.content.split_once(&format!(": {pid} ")).and_then(|(_, rest)| rest.split_whitespace().next());
        assert!(command.is_some_and(|name| std::path::Path::new(name).file_name().is_some_and(|base| base == "sleep")), "{r:?}");
        assert!(r.content.contains("run_in_background"), "{r:?}");
    }

    #[tokio::test]
    async fn local_foreground_launch_assigns_a_fresh_marker_over_command_env() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Default::default());
        ctx.session.set_command_env(vec![("C6_TASK_INSPECTION".into(), "wrong-marker".into())]);
        let command = "printf '%s\\n' \"$C6_TASK_INSPECTION\"";
        let first = run(&ctx, command, Duration::from_secs(10), None).await.unwrap();
        let second = run(&ctx, command, Duration::from_secs(10), None).await.unwrap();
        for output in [&first, &second] {
            assert!(!output.is_error && output.content.starts_with("fg-"), "{output:?}");
            assert!(!output.content.contains("wrong-marker"), "{output:?}");
            assert!(!output.content.contains("still running outside carbon6's control"), "{output:?}");
        }
        assert_ne!(first.content.lines().next(), second.content.lines().next());
    }

    #[tokio::test]
    async fn background_tasks_report_when_they_end() {
        use crate::{KillShell, TaskKind, TaskState};
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Default::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.session.background.set_sink(Some(tx));
        let next = async |rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::TaskEvent>| {
            tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.unwrap().unwrap()
        };

        Bash.call(&ctx, json!({"command": "for i in 1 2 3; do echo line $i; done; exit 3", "run_in_background": true})).await;
        let started = next(&mut rx).await;
        assert_eq!((started.id.as_str(), started.kind, started.state, started.notify), ("bg1", TaskKind::Shell, TaskState::Started, true));
        let done = next(&mut rx).await;
        assert_eq!((done.state, done.exit_code), (TaskState::Finished, Some(3)));
        assert_eq!(done.output, "line 1\nline 2\nline 3", "the end of its output");

        // Stopped by the agent, or by the user; a quiet one says so.
        Bash.call(&ctx, json!({"command": "sleep 30", "run_in_background": true, "notify": false})).await;
        assert!(!next(&mut rx).await.notify);
        KillShell::generic().call(&ctx, json!({"id": "bg2"})).await;
        assert_eq!(next(&mut rx).await.state, TaskState::Stopped);
        Bash.call(&ctx, json!({"command": "sleep 30", "run_in_background": true})).await;
        next(&mut rx).await;
        assert_eq!(ctx.session.background.kill_by_user("bg3"), Some(true));
        assert_eq!(next(&mut rx).await.state, TaskState::StoppedByUser);
        assert!(ctx.session.background.list().iter().all(|t| !t.running));

        // A background subagent's report.
        let (id, _cancel) = ctx.session.background.start_agent("look around", true);
        assert_eq!(next(&mut rx).await.kind, TaskKind::Agent);
        ctx.session.background.finish_agent(&id, Ok("found it".into()));
        let done = next(&mut rx).await;
        assert_eq!((done.state, done.exit_code, done.output.as_str()), (TaskState::Finished, Some(0), "found it"));
    }

    #[tokio::test]
    async fn command_env_defaults_and_secret_overrides_reach_bash_and_shell() {
        let dir = tempfile::tempdir().unwrap();
        let streamed = Arc::new(Mutex::new(String::new()));
        let ctx = ctx(dir.path(), streamed.clone());
        ctx.session
            .set_command_env(vec![("SCCACHE_DIR".into(), "/tmp/visible-cache".into()), ("RUSTC_WRAPPER".into(), "default-wrapper".into())]);
        ctx.session.set_secrets(vec![("RUSTC_WRAPPER".into(), "user-wrapper".into())]);
        assert_eq!(
            ctx.session.command_env(),
            vec![("SCCACHE_DIR".into(), "/tmp/visible-cache".into()), ("RUSTC_WRAPPER".into(), "user-wrapper".into())]
        );
        let command = "test \"$RUSTC_WRAPPER\" = user-wrapper && printf '%s:%s' \"$SCCACHE_DIR\" \"$RUSTC_WRAPPER\"";
        for out in [
            Bash.call(&ctx, json!({"command": command})).await,
            crate::profiles::Shell.call(&ctx, json!({"command": ["bash", "-lc", command]})).await,
        ] {
            assert!(!out.is_error, "{out:?}");
            assert_eq!(out.content, "/tmp/visible-cache:[secret:RUSTC_WRAPPER]");
        }
        assert!(!streamed.lock().unwrap().contains("user-wrapper"));

        ctx.session.set_command_env(vec![("CC".into(), "cache-cc".into())]);
        ctx.session.set_secrets(vec![("CXX".into(), "private-cxx".into())]);
        assert_eq!(ctx.session.command_env(), vec![("CC".into(), "cache-cc".into()), ("CXX".into(), "private-cxx".into())]);
        let other = SessionTools::new(dir.path().to_owned());
        assert!(other.command_env().is_empty(), "defaults must be per-session");
    }

    #[tokio::test]
    async fn command_env_local_defaults_are_not_forwarded_to_ssh() {
        let dir = tempfile::tempdir().unwrap();
        let program = crate::remote::tests::fake_ssh(dir.path());
        c6_testkit::runnable(&program, &[]).await;
        let host = Arc::new(crate::remote::SshHost::new("fake", "/tmp").with_program(&program));
        let mut ctx = ctx(dir.path(), Default::default());
        ctx.session = Arc::new(SessionTools::with_ssh(dir.path().to_owned(), Some(host)));
        ctx.session.set_command_env(vec![("C6_LOCAL_CACHE_DEFAULT".into(), "/tmp/local-only-cache".into())]);
        ctx.session.set_secrets(vec![("C6_REMOTE_SECRET".into(), "private-remote-value".into())]);
        let command = "test -z \"${C6_LOCAL_CACHE_DEFAULT+x}\" && printf '%s' \"$C6_REMOTE_SECRET\"";
        let out = Bash.call(&ctx, json!({"command": command})).await;
        assert!(!out.is_error, "{out:?}");
        assert_eq!(out.content, "[secret:C6_REMOTE_SECRET]\n");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.session.background.set_sink(Some(tx));
        ctx.session.background.spawn(command, dir.path(), true, &ctx.cancel).await.unwrap();
        c6_testkit::within("remote shell start", rx.recv()).await.unwrap();
        let done = c6_testkit::within("remote shell completion", rx.recv()).await.unwrap();
        assert_eq!(done.exit_code, Some(0));
        assert_eq!(done.output, "[secret:C6_REMOTE_SECRET]");
    }

    #[tokio::test]
    async fn secrets_are_usable_but_never_shown() {
        use crate::{BashOutput, TaskState};
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path(), Default::default());
        ctx.session.set_secrets(vec![("API_TOKEN".into(), "s3cr3t-value-123".into())]);
        let r = Bash.call(&ctx, json!({"command": "test \"$API_TOKEN\" = s3cr3t-value-123 && echo ok; echo token=$API_TOKEN"})).await;
        assert_eq!(r.content, "ok\ntoken=[secret:API_TOKEN]\n", "{r:?}");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ctx.session.background.set_sink(Some(tx));
        let r = Bash.call(&ctx, json!({"command": "echo bg=$API_TOKEN", "run_in_background": true})).await;
        assert!(!r.is_error && r.content.contains("bg1"), "{r:?}");
        let started = c6_testkit::within("the background secret fixture to start", rx.recv()).await.unwrap();
        assert_eq!((started.id.as_str(), started.state), ("bg1", TaskState::Started));
        let done = c6_testkit::within("the background secret fixture to finish", rx.recv()).await.unwrap();
        assert_eq!((done.id.as_str(), done.state, done.exit_code), ("bg1", TaskState::Finished, Some(0)));
        // Reaping the shell can publish completion before the pipe reader
        // catches up. Wait for the line, regardless of how it was redacted.
        c6_testkit::eventually("the secret fixture's stdout line to be captured", async || {
            ctx.session.background.snapshot("bg1").filter(|task| task.stdout.text.ends_with('\n'))
        })
        .await;
        let r = BashOutput::generic().call(&ctx, json!({"id": "bg1"})).await;
        assert!(r.content.starts_with("bg=[secret:API_TOKEN]") && !r.content.contains("s3cr3t"), "{r:?}");
    }
}
