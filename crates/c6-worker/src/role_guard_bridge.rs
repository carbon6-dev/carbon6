//! Native Claude Code's deny-only check against the worker's topology roles.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;

use crate::role_guard::Manager;

pub const SOCKET_ENV: &str = "C6_ROLE_GUARD_SOCKET";
pub const SESSION_ENV: &str = "C6_ROLE_GUARD_SESSION";
const MAX_MESSAGE: u64 = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize, Serialize)]
struct Request {
    command: String,
    cwd: PathBuf,
    session: String,
}

pub(crate) struct Server(CancellationToken);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(crate) fn socket_path(directory: &Path) -> PathBuf {
    directory.join("role.sock")
}

pub(crate) fn start(manager: Arc<Manager>, path: &Path) -> anyhow::Result<Server> {
    // The worker holds the state-directory lock; any old socket is stale.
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
            let manager = manager.clone();
            tokio::spawn(async move {
                let _ = tokio::time::timeout(TIMEOUT, serve(stream, manager)).await;
            });
        }
    });
    Ok(Server(cancel))
}

async fn line(reader: impl tokio::io::AsyncBufRead + Unpin) -> anyhow::Result<String> {
    let mut text = String::new();
    reader.take(MAX_MESSAGE).read_line(&mut text).await?;
    anyhow::ensure!(text.ends_with('\n'), "incomplete or oversized topology role check");
    Ok(text)
}

async fn send(writer: &mut (impl tokio::io::AsyncWrite + Unpin), value: impl Serialize) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(&value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    Ok(())
}

async fn serve(stream: UnixStream, manager: Arc<Manager>) -> anyhow::Result<()> {
    let (read, mut write) = stream.into_split();
    let request: Request = serde_json::from_str(&line(BufReader::new(read)).await?)?;
    let refusal = manager.guard(&request.session).refusal(&request.command, &request.cwd);
    send(&mut write, refusal).await
}

/// An allowed tool call gets no output or rewritten input. Refusals and
/// transport errors stop the call via Claude Code's hook exit status 2.
pub async fn hook(socket: &Path, session: &str, input: &str) -> anyhow::Result<()> {
    let event: Value = serde_json::from_str(input).context("invalid topology role hook input")?;
    anyhow::ensure!(event["hook_event_name"] == "PreToolUse", "expected PreToolUse input");
    if event["tool_name"] != "Bash" {
        return Ok(());
    }
    let command = event["tool_input"]["command"].as_str().context("Bash command missing")?;
    let cwd = event["cwd"].as_str().context("Bash working directory missing")?;
    let request = Request { command: command.into(), cwd: cwd.into(), session: session.into() };
    tokio::time::timeout(TIMEOUT, async {
        let mut stream = UnixStream::connect(socket).await.context("worker topology role endpoint unavailable")?;
        send(&mut stream, request).await?;
        let refusal: Option<String> = serde_json::from_str(&line(BufReader::new(stream)).await?)?;
        if let Some(reason) = refusal {
            anyhow::bail!("{reason}");
        }
        Ok(())
    })
    .await
    .context("worker topology role check timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_api::topology::{Role, RoleCapabilities};

    #[tokio::test]
    async fn native_bash_checks_the_current_role_and_allows_unrestricted_commands() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::open(dir.path());
        let path = socket_path(dir.path());
        let _server = start(manager.clone(), &path).unwrap();
        let input = |command| {
            serde_json::json!({"hook_event_name":"PreToolUse", "tool_name":"Bash", "cwd":dir.path(), "tool_input":{"command":command}})
                .to_string()
        };
        // Success is only an exit status: no rewritten input or queue handle.
        let (): () = hook(&path, "session", &input("cargo build")).await.unwrap();
        manager.register_role(
            "session",
            Role {
                name: "reviewer".into(),
                count: 1,
                prompt: String::new(),
                capabilities: RoleCapabilities { read_only: true, ..Default::default() },
            },
        );
        for (command, reason) in [("cargo build", "classified build"), ("git push", "may not push"), ("touch output", "read-only")] {
            assert!(hook(&path, "session", &input(command)).await.unwrap_err().to_string().contains(reason));
        }
        hook(&path, "session", &input("git status")).await.unwrap();
        assert!(hook(&dir.path().join("unavailable"), "session", &input("git status")).await.is_err());
    }
}
