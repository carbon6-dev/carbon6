//! Local, same-user lease protocol used by exec wrappers and native tool hooks.
//! No provider transcript or undocumented runtime interface is involved.

use std::ffi::OsString;
use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;

use crate::build_leases::Manager;

pub const SOCKET_ENV: &str = "C6_LEASE_SOCKET";
pub const SESSION_ENV: &str = "C6_LEASE_SESSION";

#[derive(Serialize, Deserialize)]
struct Request {
    command: String,
    cwd: PathBuf,
    session: String,
    namespace: Option<PathBuf>,
    /// None only classifies; a positive process group asks for admission.
    pgid: Option<i32>,
}

pub(crate) struct Server {
    cancel: CancellationToken,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(crate) fn socket_path(directory: &Path) -> PathBuf {
    directory.join("lease.sock")
}

pub(crate) fn start(manager: Arc<Manager>, path: &Path) -> anyhow::Result<Server> {
    // The worker's state-directory lock excludes another live owner. A socket
    // left by an earlier incarnation is not a live server to adopt.
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = stop.cancelled() => return,
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, _)) = accepted else { return };
            let (manager, stop) = (manager.clone(), stop.clone());
            tokio::spawn(async move {
                tokio::select! {
                    _ = stop.cancelled() => {},
                    result = serve(stream, manager) => {
                        if let Err(error) = result { tracing::debug!(%error, "local lease connection ended"); }
                    }
                }
            });
        }
    });
    Ok(Server { cancel })
}

async fn line(reader: &mut (impl tokio::io::AsyncBufRead + Unpin)) -> anyhow::Result<String> {
    let mut text = String::new();
    reader.take(64 * 1024).read_line(&mut text).await?;
    anyhow::ensure!(text.ends_with('\n'), "incomplete or oversized local lease message");
    Ok(text)
}

async fn send(writer: &mut (impl tokio::io::AsyncWrite + Unpin), value: Value) -> anyhow::Result<()> {
    writer.write_all(format!("{value}\n").as_bytes()).await?;
    Ok(())
}

async fn serve(stream: UnixStream, manager: Arc<Manager>) -> anyhow::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let request: Request = serde_json::from_str(&line(&mut reader).await?)?;
    anyhow::ensure!(request.command.len() <= 8192 && request.session.len() <= 128, "invalid lease request");
    let scheduler = manager.scheduler(&request.session);
    if let Some(reason) = scheduler.refusal(&request.command, &request.cwd) {
        send(&mut write, json!({"denied": reason})).await?;
        return Ok(());
    }
    let classified = scheduler.namespace(&request.command, &request.cwd);
    let Some(pgid) = request.pgid else {
        send(&mut write, json!({"namespace": classified})).await?;
        return Ok(());
    };
    anyhow::ensure!(pgid > 0, "invalid process group");
    let namespace = request
        .namespace
        .map(|p| crate::build_leases::classify(&request.command, &request.cwd, &manager.config(), Some(&p)).unwrap_or_default())
        .or(classified)
        .unwrap_or_else(|| {
            crate::build_leases::classify(&request.command, &request.cwd, &manager.config(), Some(&request.cwd)).unwrap_or_default()
        });
    let ticket = scheduler.enqueue(&manager.redact(&request.session, &request.command), namespace);
    let cancel = CancellationToken::new();
    let wait = ticket.wait(&cancel);
    tokio::pin!(wait);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut eof = [0];
    loop {
        tokio::select! {
            biased;
            // Disconnect while queued cancels the ticket without launching.
            _ = reader.read(&mut eof) => return Ok(()),
            result = &mut wait => {
                let mut lease = result?;
                lease.launched(Some(pgid))?;
                send(&mut write, json!({"granted": true, "message": lease.notice()})).await?;
                // Ownership now belongs to the process group, not the socket.
                return Ok(());
            },
            _ = tick.tick() => send(&mut write, json!({"message": ticket.message()})).await?,
        }
    }
}

async fn connect(socket: &Path, request: &Request) -> anyhow::Result<BufReader<UnixStream>> {
    let mut stream = UnixStream::connect(socket).await.context("local worker lease endpoint unavailable; command was not started")?;
    send(&mut stream, serde_json::to_value(request)?).await?;
    Ok(BufReader::new(stream))
}

async fn acquire(socket: &Path, request: &Request) -> anyhow::Result<()> {
    let mut reader = connect(socket, request).await?;
    loop {
        let reply: Value = serde_json::from_str(&line(&mut reader).await?)?;
        if let Some(reason) = reply["denied"].as_str() {
            anyhow::bail!("{reason}");
        }
        if let Some(message) = reply["message"].as_str() {
            eprintln!("{message}");
        }
        if reply["granted"] == true {
            return Ok(());
        }
    }
}

pub(crate) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn description(command: &[OsString]) -> String {
    // The hook executes this exact Bash interface. Preserve its original
    // script as the shared classifier/estimate key, not the wrapper spelling.
    if command.len() == 3 && command[0] == "/bin/bash" && command[1] == "-c" {
        return command[2].to_string_lossy().into_owned();
    }
    command
        .iter()
        .map(|word| {
            let word = word.to_string_lossy();
            if !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+=:,@".contains(&b)) {
                word.into_owned()
            } else {
                quote(&word)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Wait for admission, then replace this wrapper with the requested executable.
/// This process's separate group retains ownership even if its leader exits
/// while descendants still write output. Only the worker's liveness sampler
/// releases it; losing the client socket never releases a launched lease.
pub async fn run(socket: &Path, session: &str, namespace: Option<PathBuf>, command: &[OsString]) -> anyhow::Result<()> {
    anyhow::ensure!(!command.is_empty(), "lease run requires a command after --");
    let pid = nix::unistd::getpid();
    if nix::unistd::getpgrp() != pid {
        nix::unistd::setpgid(pid, pid)?;
    }
    let mut command = admitted(socket, session, namespace, command, pid.as_raw()).await?;
    // No shell re-parsing of argv. Hook rewrites explicitly use /bin/bash -c.
    Err(command.exec().into())
}

async fn admitted(
    socket: &Path,
    session: &str,
    namespace: Option<PathBuf>,
    command: &[OsString],
    pgid: i32,
) -> anyhow::Result<std::process::Command> {
    let request =
        Request { command: description(command), cwd: std::env::current_dir()?, session: session.into(), namespace, pgid: Some(pgid) };
    acquire(socket, &request).await?;
    let mut launch = std::process::Command::new(&command[0]);
    launch.args(&command[1..]);
    Ok(launch)
}

/// Conservative capability floor: this installed/documented CLI version is
/// known to support PreToolUse.updatedInput. Older or unknown CLIs are denied,
/// never allowed to silently ignore an input rewrite.
async fn supports_update(cli: &Path) -> bool {
    let mut command = tokio::process::Command::new(cli);
    command.arg("--version").stdin(std::process::Stdio::null()).kill_on_drop(true);
    let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(2), command.output()).await else { return false };
    if !output.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let parts = text.split_whitespace().next().unwrap_or_default().split('.').map(str::parse::<u64>).collect::<Result<Vec<_>, _>>();
    matches!(parts, Ok(v) if v.len() == 3 && (v[0], v[1], v[2]) >= (2, 1, 314))
}

/// Documented command-hook JSON in/out. Errors must become exit 2 so the CLI
/// blocks, including when the worker endpoint or CLI capabilities are unknown.
pub async fn hook(socket: &Path, session: &str, cli: &Path, executable: &Path, input: &str) -> anyhow::Result<Value> {
    let event: Value = serde_json::from_str(input)?;
    anyhow::ensure!(event["hook_event_name"] == "PreToolUse", "expected PreToolUse input");
    if event["tool_name"] != "Bash" {
        return Ok(json!({}));
    }
    let command = event["tool_input"]["command"].as_str().context("Bash command missing")?;
    // The exact canonical fallback is already admitted by its own wrapper.
    // Recognize only this single invocation, not prefixes followed by shell
    // operators: a broad classifier must not recursively wrap the fallback.
    let wrapper = regex::Regex::new(&format!(
        r"^exec {} lease run --namespace '(?:[^']|'\\'')*' -- /bin/bash -c '(?:[^']|'\\'')*'$",
        regex::escape(&quote(&executable.to_string_lossy()))
    ))?;
    if wrapper.is_match(command) {
        return Ok(json!({}));
    }
    let cwd = event["cwd"].as_str().map(PathBuf::from).context("hook cwd missing")?;
    let request = Request { command: command.into(), cwd, session: session.into(), namespace: None, pgid: None };
    let mut reader = connect(socket, &request).await?;
    let response: Value = serde_json::from_str(&line(&mut reader).await?)?;
    if let Some(reason) = response["denied"].as_str() {
        anyhow::bail!("{reason}");
    }
    let Some(namespace) = response["namespace"].as_str() else {
        return Ok(json!({}));
    };
    let wrapped = format!(
        "exec {} lease run --namespace {} -- /bin/bash -c {}",
        quote(&executable.to_string_lossy()),
        quote(namespace),
        quote(command)
    );
    if !supports_update(cli).await {
        anyhow::bail!(
            "This CLI version cannot safely rewrite classified Bash input. Retry this exact native Bash command through the worker lease wrapper (not through carbon6's already-scheduled shell tool): {wrapped}"
        );
    }
    let mut updated = event["tool_input"].clone();
    updated["command"] = json!(wrapped);
    // Omit permissionDecision: admission must not grant unrelated permissions.
    Ok(json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": updated}}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_leases::{Config, Pattern};
    use c6_api::machines::{MachineDisk, MachineSample};

    fn sample() -> MachineSample {
        MachineSample {
            cpu_count: 8,
            memory_total: 1000,
            memory_available: 1000,
            disks: vec![MachineDisk { mount: "/".into(), total: 10_000, available: 10_000, ..Default::default() }],
            ..Default::default()
        }
    }

    fn fixture() -> (tempfile::TempDir, Arc<Manager>, Server, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::open(dir.path());
        manager
            .configure(Config {
                patterns: vec![Pattern { command: "^compile-widget$".into(), namespace: None }],
                cores_per_slot: 8,
                memory_per_slot: 100,
                disk_per_slot: 100,
                memory_reserve: 0,
                disk_reserve: 0,
                warning_bytes: 0,
                ..Default::default()
            })
            .unwrap();
        manager.observe(&mut sample()).unwrap();
        let socket = socket_path(dir.path());
        let server = start(manager.clone(), &socket).unwrap();
        (dir, manager, server, socket)
    }

    fn stand_in(dir: &Path, version: &str) -> PathBuf {
        let path = dir.join("claude");
        std::fs::write(&path, format!("#!/bin/sh\n[ \"$1\" = --version ] || exit 1\nprintf '%s\\n' '{version} (Claude Code)'\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[test]
    fn wrapper_preserves_the_original_classifier_and_estimate_identity() {
        let argv = [OsString::from("compile-widget")];
        assert_eq!(description(&argv), "compile-widget");
        let argv = [OsString::from("/bin/bash"), OsString::from("-c"), OsString::from("compile-widget --all")];
        assert_eq!(description(&argv), "compile-widget --all");
        let argv = [OsString::from("compile-widget"), OsString::from("one two")];
        assert_eq!(description(&argv), "compile-widget 'one two'");
    }

    #[tokio::test]
    async fn wrapper_waits_for_a_slot_before_launching_and_runs_after_release() {
        let (dir, manager, _server, socket) = fixture();
        let namespace = dir.path().canonicalize().unwrap();
        let scheduler = manager.scheduler("first");
        let ticket = scheduler.enqueue("compile-widget", namespace.to_string_lossy().into_owned());
        let holder = ticket.wait(&CancellationToken::new()).await.unwrap();
        let marker = dir.path().join("ran");
        let argv = vec![
            OsString::from("/bin/sh"),
            OsString::from("-c"),
            OsString::from(format!("printf ran > {}", quote(&marker.to_string_lossy()))),
        ];
        let waiting = tokio::spawn(async move {
            let mut command = admitted(&socket, "second", Some(namespace), &argv, nix::unistd::getpgrp().as_raw()).await?;
            command.status().context("starting the admitted stand-in")
        });
        c6_testkit::within("the wrapper to appear in the same manager's queue", async {
            loop {
                let mut observed = sample();
                manager.observe(&mut observed).unwrap();
                if observed.build_leases.iter().any(|l| l.session_id == "second" && l.queued && l.position == 1) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(!waiting.is_finished());
        assert!(!marker.exists(), "the command cannot run while queued");
        drop(holder);
        let status = c6_testkit::within("the wrapper command after slot release", waiting).await.unwrap().unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "ran");
    }

    #[tokio::test]
    async fn hook_rewrites_classified_bash_and_leaves_other_commands_alone() {
        let (dir, manager, _server, socket) = fixture();
        let cli = stand_in(dir.path(), "2.1.314");
        let executable = Path::new("/worker/c6w");
        let event = |command: &str| {
            json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": dir.path(), "tool_input": {"command": command, "timeout": 1234}}).to_string()
        };
        let rewritten = hook(&socket, "owner", &cli, executable, &event("compile-widget")).await.unwrap();
        let output = &rewritten["hookSpecificOutput"];
        assert_eq!(output["hookEventName"], "PreToolUse");
        assert_eq!(output["updatedInput"]["timeout"], 1234);
        let command = output["updatedInput"]["command"].as_str().unwrap();
        assert!(command.starts_with("exec '/worker/c6w' lease run --namespace "));
        assert!(command.ends_with(" -- /bin/bash -c 'compile-widget'"));
        assert!(output.get("permissionDecision").is_none());
        assert_eq!(hook(&socket, "owner", &cli, executable, &event("inspect-widget")).await.unwrap(), json!({}));
        // Broad classifiers and older-CLI fallback cannot recursively lease.
        let mut config = manager.config();
        config.patterns[0].command = ".*".into();
        manager.configure(config).unwrap();
        assert_eq!(hook(&socket, "owner", &cli, executable, &event(command)).await.unwrap(), json!({}));
        let quoted =
            format!("exec '/worker/c6w' lease run --namespace {} -- /bin/bash -c {}", quote("/output/it's"), quote("printf 'quoted'"));
        assert_eq!(hook(&socket, "owner", &cli, executable, &event(&quoted)).await.unwrap(), json!({}));
        let appended = format!("{command}; inspect-widget");
        let output = hook(&socket, "owner", &cli, executable, &event(&appended)).await.unwrap();
        assert!(output["hookSpecificOutput"]["updatedInput"].is_object(), "a wrapper prefix cannot exempt later shell commands");
    }

    #[tokio::test]
    async fn matching_capability_denial_lease_polling_and_successful_wait_remain_independent() {
        use crate::claude_capability::{Policy, Triggers, handle};

        let (dir, manager, _server, socket) = fixture();
        let cli = stand_in(dir.path(), "2.1.314");
        manager
            .configure(Config { patterns: vec![Pattern { command: "compile-widget".into(), namespace: None }], ..Default::default() })
            .unwrap();
        std::fs::write(dir.path().join("polling-note"), "Subscribe instead of polling.").unwrap();
        let state = dir.path().join("capability-state.json");
        let policy = Policy {
            capabilities: vec![Triggers {
                name: "compile widget".into(),
                trigger_phrases: vec![],
                command_patterns: vec!["compile-widget".into()],
            }],
            reminder: "Use the {{capabilities}} capability first".into(),
        };
        let input = json!({"hook_event_name":"PreToolUse", "session_id":"owner", "tool_name":"Bash",
            "cwd":dir.path(), "tool_input":{"command":"until compile-widget status; do sleep 30; done", "timeout":1234}})
        .to_string();
        let denial = handle(&policy, &state, &input).unwrap().unwrap();
        assert_eq!(denial["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(denial["hookSpecificOutput"].get("updatedInput").is_none());
        assert_eq!(crate::claude_code::polling_guard(dir.path(), &input).unwrap_err(), "Subscribe instead of polling.");
        // Independent hooks may run in either order. A lease rewrite never
        // grants permission and therefore cannot override the capability denial.
        let rewrite = hook(&socket, "owner", &cli, Path::new("/worker/c6w"), &input).await.unwrap();
        assert!(rewrite["hookSpecificOutput"].get("permissionDecision").is_none());
        assert!(rewrite["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap().contains(" lease run --namespace "));
        assert!(handle(&policy, &state, &input).unwrap().is_none(), "the reminder is once per turn, not an approval");
        assert!(crate::claude_code::polling_guard(dir.path(), &input).is_ok(), "polling feedback is independently once per turn");
        assert_eq!(hook(&socket, "owner", &cli, Path::new("/worker/c6w"), &input).await.unwrap(), rewrite);
        let response = json!({"hook_event_name":"PostToolUse", "tool_name":"mcp__carbon6__wait_for",
            "tool_response":{"isError":false,"content":[{"type":"text","text":c6_tools::subscriptions::WAIT_ACCEPTED}]}});
        assert_eq!(crate::claude_code::wait_hook(&response.to_string())["continue"], false);
        let mut failed = response;
        failed["tool_response"]["isError"] = json!(true);
        assert!(crate::claude_code::wait_hook(&failed.to_string()).get("continue").is_none());
        let mut observed = sample();
        manager.observe(&mut observed).unwrap();
        assert!(observed.build_leases.is_empty(), "preflight classification must not acquire a lease");
    }

    #[tokio::test]
    async fn an_unmeasured_partition_grant_carries_a_visible_admission_caveat() {
        let (dir, manager, _server, socket) = fixture();
        let mut unknown = sample();
        unknown.disks.clear();
        manager.observe(&mut unknown).unwrap();
        let request = Request {
            command: "compile-widget".into(),
            cwd: dir.path().into(),
            session: "owner".into(),
            namespace: Some(dir.path().canonicalize().unwrap()),
            pgid: Some(nix::unistd::getpgrp().as_raw()),
        };
        let mut reader = connect(&socket, &request).await.unwrap();
        let grant = c6_testkit::within("admission without disk telemetry", async {
            loop {
                let reply: Value = serde_json::from_str(&line(&mut reader).await.unwrap()).unwrap();
                if reply["granted"] == true {
                    break reply;
                }
            }
        })
        .await;
        assert!(grant["message"].as_str().unwrap().contains("disk headroom unknown"));
    }

    #[tokio::test]
    async fn claude_hook_refuses_classified_build_for_role_before_admission() {
        let (dir, manager, _server, socket) = fixture();
        manager.register_role(
            "owner",
            c6_api::topology::Role { name: "writer".into(), count: 1, prompt: "Write widgets".into(), capabilities: Default::default() },
        );
        let input = json!({"hook_event_name":"PreToolUse", "tool_name":"Bash", "cwd":dir.path(),
                           "tool_input":{"command":"compile-widget"}});
        let error = hook(&socket, "owner", Path::new("/unused/claude"), Path::new("/worker/c6w"), &input.to_string()).await.unwrap_err();
        assert!(error.to_string().contains("role \"writer\" may not run classified build commands"), "{error:#}");
        let mut input = input;
        input["tool_input"]["command"] = json!("inspect-widget");
        assert_eq!(
            hook(&socket, "owner", Path::new("/unused/claude"), Path::new("/worker/c6w"), &input.to_string()).await.unwrap(),
            json!({})
        );
    }

    #[tokio::test]
    async fn unknown_cli_capabilities_block_with_an_explicit_wrapper_fallback() {
        let (dir, _manager, _server, socket) = fixture();
        let cli = stand_in(dir.path(), "1.0.0");
        let input =
            json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": dir.path(), "tool_input": {"command": "compile-widget"}});
        let error = hook(&socket, "owner", &cli, Path::new("/worker/c6w"), &input.to_string()).await.unwrap_err();
        assert!(error.to_string().contains("lease run --namespace"));
        assert!(error.to_string().contains("cannot safely rewrite"));
    }

    #[tokio::test]
    async fn queued_socket_reports_position_and_disconnect_removes_the_ticket() {
        let (dir, manager, _server, socket) = fixture();
        assert_eq!(std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o600);
        let scheduler = manager.scheduler("first");
        let ticket = scheduler.enqueue("compile-widget", dir.path().canonicalize().unwrap().to_string_lossy().into_owned());
        let _holder = ticket.wait(&CancellationToken::new()).await.unwrap();
        let request = Request {
            command: "compile-widget".into(),
            cwd: dir.path().into(),
            session: "second".into(),
            namespace: None,
            pgid: Some(nix::unistd::getpgrp().as_raw()),
        };
        let mut client = connect(&socket, &request).await.unwrap();
        let message = c6_testkit::within("a visible socket queue position", line(&mut client)).await.unwrap();
        let reply: Value = serde_json::from_str(&message).unwrap();
        let text = reply["message"].as_str().unwrap();
        assert!(text.contains("position 1"));
        assert!(text.contains("estimate unavailable"));
        drop(client);
        c6_testkit::within("disconnected wrapper ticket removal", async {
            loop {
                let mut observed = sample();
                manager.observe(&mut observed).unwrap();
                if observed.build_leases.iter().all(|l| l.session_id != "second") {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
    }
}
