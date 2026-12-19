//! A Claude Code process outlives its worker's restart (docs/restarts.md
//! §3): the worker holds it apart from itself (its input a named pipe, its
//! output a file), so a turn under way when the worker goes on goes on, and
//! the next worker takes the process up and shows what it wrote, without
//! starting Claude Code again.
//! A binary of its own: it sets C6_CLAUDE_BIN.

use std::path::Path;
use std::sync::{Arc, Mutex};

use c6_api::{Event, EventKind};
use c6_head::HeadConfig;
use c6_testkit::eventually;
use c6_worker::enroll;
use serde_json::{Value, json};

#[path = "support/held_worker.rs"]
mod held_worker;

/// A `claude` that stays up between turns and records each start. A message
/// "LONG <file>" says "Working.", waits for that file, then says "Done.".
fn fake_claude(dir: &Path) -> std::path::PathBuf {
    let script = format!(
        r#"#!/bin/sh
[ "$1" = --version ] && exit 0
echo start >> {spawns}
if [ -f check-schema ]; then
  while [ $# -gt 0 ]; do
    case "$1" in
      --mcp-config) url=$(printf '%s' "$2" | sed 's/.*"url":"\([^"]*\)".*/\1/');;
      --resume) echo "$2" > resumed;;
    esac
    shift
  done
  curl -fsS -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' \
    --data '{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}' "$url" > schema.tmp && mv schema.tmp schema.json || exit 4
fi
uuid_of() {{ printf '%s' "$1" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p'; }}
say() {{ printf '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"%s"}}],"stop_reason":"end_turn"}},"parent_tool_use_id":null}}\n' "$1"; }}
while read -r line; do
  case "$line" in *'"control_request"'*) continue;; esac
  printf '%s\n' '{{"type":"system","subtype":"init"}}'
  printf '{{"type":"user","isReplay":true,"uuid":"%s","message":{{"role":"user","content":"echo"}},"parent_tool_use_id":null}}\n' "$(uuid_of "$line")"
  if [ -n "$CLAUDE_CODE_OAUTH_TOKEN" ]; then
    [ "$CLAUDE_CODE_SUBPROCESS_ENV_SCRUB" = 1 ] || exit 3
    say "credential:$CLAUDE_CODE_OAUTH_TOKEN"
    printf 'diagnostic:%s\n' "$CLAUDE_CODE_OAUTH_TOKEN" >&2
  fi
  gate=$(printf '%s' "$line" | sed -n 's/.*LONG \([^"\\]*\).*/\1/p')
  if [ -n "$gate" ]; then
    say "Working."
    while [ ! -f "$gate" ]; do sleep 0.05; done
    say "Done."
  else
    say "Reply."
  fi
  printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"usage":{{"input_tokens":1,"output_tokens":1}}}}'
done
"#,
        spawns = dir.join("spawns.txt").display()
    );
    let path = dir.join("claude");
    std::fs::write(&path, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn says(events: &[Event], text: &str) -> bool {
    events.iter().any(|e| matches!(&e.kind, EventKind::Assistant { blocks, .. } if format!("{blocks:?}").contains(text)))
}

#[tokio::test]
async fn a_claude_code_turn_goes_on_through_a_worker_restart() {
    let logs = Arc::new(Mutex::new(Vec::new()));
    let writer = logs.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || LogWriter(writer.clone()))
            .finish(),
    )
    .unwrap();
    for token in [None, Some("sk-ant-oat01-fixture_restart_not_a_real_credential")] {
        restart_turn(token, false).await;
        if let Some(token) = token {
            assert_no_token(&logs.lock().unwrap(), token);
        }
    }
    if c6_testkit::have("curl") {
        restart_turn(None, true).await;
    }
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn assert_no_token(bytes: &[u8], token: &str) {
    assert!(!bytes.windows(token.len()).any(|part| part == token.as_bytes()), "a synthetic credential escaped redaction");
}

fn assert_state_has_no_token(dir: &Path, token: &str) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            assert_state_has_no_token(&entry.path(), token);
        } else if kind.is_file() {
            match std::fs::read(entry.path()) {
                Ok(bytes) => assert_no_token(&bytes, token),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("could not inspect fixture state: {error}"),
            }
        }
    }
}

async fn restart_turn(token: Option<&str>, schema_change: bool) {
    let bins = tempfile::tempdir().unwrap();
    let claude = fake_claude(bins.path());
    let old_path = std::env::var_os("PATH").unwrap();
    std::os::unix::fs::symlink("/usr/bin/true", bins.path().join("bwrap")).unwrap();
    std::os::unix::fs::symlink("/usr/bin/true", bins.path().join("socat")).unwrap();
    let path = std::env::join_paths(std::iter::once(bins.path().to_owned()).chain(std::env::split_paths(&old_path))).unwrap();
    // SAFETY: this binary runs only this fixture.
    unsafe { std::env::set_var("PATH", path) };
    // SAFETY: this binary has one test; nothing else reads the variable.
    unsafe { std::env::set_var("C6_CLAUDE_BIN", &claude) };
    c6_testkit::runnable(&claude, &["--version"]).await;
    let (head_dir, state, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let head = c6_head::start(HeadConfig {
        data_dir: head_dir.path().to_owned(),
        bind: vec!["127.0.0.1".parse().unwrap()],
        ui_port: 0,
        worker_port: 0,
        auth: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
    let http = reqwest::Client::new();
    let e = c6_head::api::new_enrollment(&head.state, None).await.unwrap();
    enroll::enroll(&e.token).await.unwrap().save(state.path()).unwrap();
    let first = held_worker::HeldWorker::start(state.path()).await;
    let cc: Value = http
        .post(format!("{api}/connections"))
        .json(&json!({"kind": "claude_code", "name": "cc", "base_url": "", "oauth_token": token}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    if let Some(token) = token {
        assert_no_token(&serde_json::to_vec(&cc).unwrap(), token);
        let listed = http.get(format!("{api}/connections")).send().await.unwrap().bytes().await.unwrap();
        assert_no_token(&listed, token);
    }
    let gate = project.path().join("gate");
    if schema_change {
        std::fs::write(project.path().join("check-schema"), "").unwrap();
    }
    let s: Value = http
        .post(format!("{api}/sessions"))
        .json(&json!({"worker_id": first.id, "cwd": project.path().display().to_string(),
                       "connection_id": cc["id"], "model": "default", "prompt": format!("LONG {}", gate.display())}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = s["id"].as_str().unwrap().to_owned();
    let events = async || -> Vec<Event> { http.get(format!("{api}/sessions/{id}/events")).send().await.unwrap().json().await.unwrap() };
    eventually("Claude Code at work", async || says(&events().await, "Working.").then_some(())).await;
    if let Some(token) = token {
        assert_state_has_no_token(state.path(), token);
        assert_no_token(&serde_json::to_vec(&events().await).unwrap(), token);
        assert!(says(&events().await, "credential:[redacted]"));
    }

    let schema = project.path().join("schema.json");
    let mut conversation = String::new();
    if schema_change {
        // Simulate a previous worker's wire schema, with exactly the same
        // names, derived spec and build. Only the launch digest differs.
        let mut list: Value = serde_json::from_slice(&std::fs::read(&schema).unwrap()).unwrap();
        let tools = &mut list["result"]["tools"];
        let digest = |v: &Value| c6_core::sha256_hex(&serde_json::to_vec(v).unwrap());
        let held = std::fs::read_dir(state.path().join("claude/held")).unwrap().next().unwrap().unwrap().path();
        let meta_path = held.join("meta.json");
        let mut meta: Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        conversation = meta["launch"]["conversation"].as_str().unwrap().into();
        assert_eq!(meta["launch"]["tools_fingerprint"], digest(tools));
        let remember = tools.as_array_mut().unwrap().iter_mut().find(|t| t["name"] == "Remember").unwrap();
        assert!(remember["inputSchema"]["properties"].as_object_mut().unwrap().remove("version").is_some());
        meta["launch"]["tools_fingerprint"] = json!(digest(tools));
        std::fs::write(meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();
        std::fs::remove_file(&schema).unwrap();
    }
    // The worker goes mid-turn; Claude Code doesn't.
    let second = first.restart().await;
    if let Some(token) = token {
        assert_state_has_no_token(state.path(), token);
    }

    // Its turn finishes under the new worker, which shows what it said.
    std::fs::write(&gate, "").unwrap();
    eventually("the rest of its turn, shown", async || says(&events().await, "Done.").then_some(())).await;
    if schema_change {
        eventually("quiet schema refresh without another input", async || {
            (schema.exists()
                && events()
                    .await
                    .iter()
                    .any(|e| matches!(&e.kind, EventKind::Notice { message, .. } if message == "tools updated; resumed")))
            .then_some(())
        })
        .await;
        assert_eq!(std::fs::read_to_string(project.path().join("resumed")).unwrap().trim(), conversation);
        let list: Value = serde_json::from_slice(&std::fs::read(&schema).unwrap()).unwrap();
        let remember = list["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "Remember").unwrap();
        assert_eq!(remember["inputSchema"]["properties"]["version"]["type"], "integer");
    }
    let expected = if schema_change { 2 } else { 1 };
    let starts = std::fs::read_to_string(bins.path().join("spawns.txt")).unwrap();
    assert_eq!(starts.lines().count(), expected, "only a schema change should restart: {starts}");

    // And it carries on talking to the new worker.
    http.post(format!("{api}/sessions/{id}/messages")).json(&json!({"text": "and now?"})).send().await.unwrap();
    eventually("a reply through the new worker", async || {
        let ev = events().await;
        (ev.iter().filter(|e| matches!(&e.kind, EventKind::Assistant { blocks, .. } if format!("{blocks:?}").contains("Reply."))).count()
            >= 1)
            .then_some(())
    })
    .await;
    let starts = std::fs::read_to_string(bins.path().join("spawns.txt")).unwrap();
    assert_eq!(starts.lines().count(), expected, "still the same process: {starts}");
    if let Some(token) = token {
        assert_no_token(&serde_json::to_vec(&events().await).unwrap(), token);
        assert_state_has_no_token(state.path(), token);
    }
    second.stop();
    head.shutdown().await.unwrap();
}
