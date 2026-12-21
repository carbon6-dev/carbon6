//! carbon6's subagents for Claude Code sessions (docs/subagents.md §14).
//! Claude Code runs its own tools, so it never sees carbon6's `Task`. During
//! each of its turns the worker serves `Task` and `SendMessage` to it as a
//! local MCP server (streamable HTTP, JSON responses, one secret path per
//! turn), backed by the same subagent runner as native sessions: the
//! subagents run in carbon6's own loop, on the connection and model asked
//! for.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use c6_proto::{content_block, session_event};
use c6_tools::{SessionTools, Tool, ToolCtx};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::journal::Journal;

/// The name Claude Code knows the server by: its tools are
/// `mcp__carbon6__Task` and `mcp__carbon6__SendMessage`.
pub const SERVER: &str = "carbon6";

/// What one Claude Code process may call.
pub(crate) struct Entry {
    pub session_id: String,
    /// The session's tool state, with its subagent runner set for the turn.
    pub session: Arc<SessionTools>,
    pub tools: Vec<Arc<dyn Tool>>,
    /// The running turn's: stopping it stops the subagents it started.
    pub cancel: Mutex<CancellationToken>,
    /// Where the session's log is read, to match an MCP call to Claude
    /// Code's tool call: the worker's journal, or the head's store for a
    /// conversation the head runs (docs/ask.md §3).
    pub journal: Arc<dyn EventLog>,
    /// Tool calls of the session already matched to an MCP call.
    pub matched: Mutex<HashSet<String>>,
    /// The session's policies: Claude Code doesn't know them, so its calls
    /// of carbon6's tools are held or denied here, as in carbon6's own loop.
    pub policies: Option<Arc<crate::policy::Policies>>,
    /// What Claude Code is told about these tools (MCP `instructions`); its
    /// system prompt carries carbon6's guidance for them.
    pub instructions: String,
    /// Those loaded into Claude Code's prompt up front (any profile's
    /// naming); the rest wait behind its tool search.
    pub core: Vec<String>,
}

/// A session's log, as the bridge reads it.
#[async_trait::async_trait]
pub trait EventLog: Send + Sync {
    async fn events(&self, session_id: &str) -> Vec<c6_proto::SessionEvent>;
}

#[async_trait::async_trait]
impl EventLog for Journal {
    async fn events(&self, session_id: &str) -> Vec<c6_proto::SessionEvent> {
        self.events_after(session_id, 0, u32::MAX).await.unwrap_or_default()
    }
}

type Entries = Arc<Mutex<HashMap<String, Arc<Entry>>>>;

/// The worker's MCP server for Claude Code turns (one, started on first use).
pub(crate) struct Bridge {
    port: u16,
    entries: Entries,
}

/// A process's registration; dropping it ends the process's access.
pub(crate) struct Registration {
    pub url: String,
    token: String,
    entries: Entries,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.entries.lock().unwrap().remove(&self.token);
    }
}

impl Bridge {
    pub async fn start() -> anyhow::Result<Self> {
        Self::start_at(None).await
    }

    /// `start`, on `port` if it is free (the port a previous worker served
    /// on, which the Claude Code processes it held still call; docs/restarts.md
    /// §3), else on any.
    pub async fn start_at(port: Option<u16>) -> anyhow::Result<Self> {
        let entries: Entries = Arc::default();
        let listener = match port {
            Some(p) => match tokio::net::TcpListener::bind(("127.0.0.1", p)).await {
                Ok(l) => l,
                Err(_) => tokio::net::TcpListener::bind("127.0.0.1:0").await?,
            },
            None => tokio::net::TcpListener::bind("127.0.0.1:0").await?,
        };
        let port = listener.local_addr()?.port();
        let state = entries.clone();
        let app =
            axum::Router::new().route("/mcp/{token}", axum::routing::post(handle).get(no_stream).delete(end_session)).with_state(state);
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                warn!("the MCP bridge for Claude Code stopped: {e}");
            }
        });
        info!(port, "MCP bridge for Claude Code listening");
        Ok(Self { port, entries })
    }

    pub fn register(&self, entry: Entry) -> Registration {
        self.register_as(format!("{:032x}", rand::random::<u128>()), entry)
    }

    /// The port it serves on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// `register` under `token`: a held Claude Code process's, from before
    /// a restart, so its calls reach this worker's tools.
    pub fn register_as(&self, token: String, entry: Entry) -> Registration {
        self.entries.lock().unwrap().insert(token.clone(), Arc::new(entry));
        Registration { url: format!("http://127.0.0.1:{}/mcp/{token}", self.port), token, entries: self.entries.clone() }
    }
}

impl Registration {
    /// Its secret path, kept with a held process (`register_as`).
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Calls from now on belong to the turn `cancel` stops.
    pub fn set_cancel(&self, cancel: &CancellationToken) {
        if let Some(e) = self.entries.lock().unwrap().get(&self.token) {
            *e.cancel.lock().unwrap() = cancel.clone();
        }
    }

    /// Claude Code's `--mcp-config` for it.
    pub fn mcp_config(&self) -> String {
        json!({"mcpServers": {SERVER: {"type": "http", "url": self.url}}}).to_string()
    }
}

// Fingerprint the actual wire description, including alwaysLoad. The head's
// derived spec alone doesn't describe tools compiled into the worker.
pub(crate) fn tool_list(tools: &[Arc<dyn Tool>], core: &[String]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            let s = t.spec();
            let mut tool = json!({"name": s.name, "description": s.description, "inputSchema": s.parameters});
            if core.iter().any(|c| c6_tools::tool_allowed(std::slice::from_ref(c), &s.name)) {
                tool["_meta"] = json!({"anthropic/alwaysLoad": true});
            }
            tool
        })
        .collect()
}

pub(crate) fn fingerprint(tools: &[Arc<dyn Tool>], core: &[String]) -> String {
    c6_core::sha256_hex(&serde_json::to_vec(&tool_list(tools, core)).expect("JSON tool list"))
}

async fn no_stream() -> axum::http::StatusCode {
    axum::http::StatusCode::METHOD_NOT_ALLOWED
}

async fn end_session() -> axum::http::StatusCode {
    axum::http::StatusCode::OK
}

async fn handle(
    axum::extract::State(entries): axum::extract::State<Entries>,
    axum::extract::Path(token): axum::extract::Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(entry) = entries.lock().unwrap().get(&token).cloned() else {
        return (axum::http::StatusCode::NOT_FOUND, "no such turn").into_response();
    };
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return axum::Json(rpc_error(Value::Null, -32700, &format!("parse error: {e}"))).into_response(),
    };
    // Notifications and responses get no answer.
    let Some(id) = msg.get("id").cloned().filter(|_| msg.get("method").is_some()) else {
        return axum::http::StatusCode::ACCEPTED.into_response();
    };
    let method = msg["method"].as_str().unwrap_or_default();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let reply = match method {
        "initialize" => {
            let version = params["protocolVersion"].as_str().unwrap_or("2025-06-18");
            rpc_result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")},
                    "instructions": entry.instructions
                }),
            )
        }
        "ping" => rpc_result(id, json!({})),
        "tools/list" => rpc_result(id, json!({"tools": tool_list(&entry.tools, &entry.core)})),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default().to_owned();
            let input = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match entry.tools.iter().find(|t| t.spec().name == name).cloned() {
                None => rpc_error(id, -32602, &format!("no tool {name:?}")),
                Some(tool) => {
                    let call_id = call_id_for(&entry, &name, &input).await;
                    let cancel = entry.cancel.lock().unwrap().child_token();
                    // A policy may deny the call or hold it for your approval
                    // (an interrupt ends the wait), as in carbon6's own loop.
                    let blocked = match &entry.policies {
                        Some(p) => {
                            let full = format!("mcp__{SERVER}__{name}");
                            let names = [name.as_str(), full.as_str()];
                            tokio::select! {
                                r = p.check(&call_id, &names, &input) => r,
                                _ = cancel.cancelled() => Some("not run: the turn was interrupted".into()),
                            }
                        }
                        None => None,
                    };
                    let out = match blocked {
                        Some(reason) => c6_tools::ToolOutput::err(format!("Blocked: {reason}")),
                        None => {
                            let ctx = ToolCtx { session: entry.session.clone(), cancel, output: Arc::new(|_: &str| {}), call_id };
                            tool.call(&ctx, input).await
                        }
                    };
                    let mut content = vec![json!({"type": "text", "text": out.content})];
                    for (mime, bytes) in out.images {
                        content.push(json!({"type":"image", "mimeType":mime, "data":STANDARD.encode(bytes)}));
                    }
                    rpc_result(id, json!({"content":content, "isError": out.is_error}))
                }
            }
        }
        _ => rpc_error(id, -32601, &format!("method {method:?} not found")),
    };
    axum::Json(reply).into_response()
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// The id of Claude Code's tool call this MCP call answers, from the
/// session's log (so the subagent shows under that call): the earliest
/// unmatched call of `mcp__carbon6__<tool>` with these arguments. Claude
/// Code streams the call before it runs it, but the worker may not have
/// logged it yet, so it waits a little; else a fresh id.
async fn call_id_for(entry: &Entry, tool: &str, input: &Value) -> String {
    let full = format!("mcp__{SERVER}__{tool}");
    for _ in 0..20 {
        let events = entry.journal.events(&entry.session_id).await;
        let found = events.iter().find_map(|e| match &e.kind {
            Some(session_event::Kind::Assistant(a)) => a.blocks.iter().find_map(|b| match &b.block {
                Some(content_block::Block::ToolUse(u))
                    if u.name == full
                        && serde_json::from_str::<Value>(&u.input_json).ok().as_ref() == Some(input)
                        && !entry.matched.lock().unwrap().contains(&u.id) =>
                {
                    Some(u.id.clone())
                }
                _ => None,
            }),
            _ => None,
        });
        if let Some(id) = found {
            entry.matched.lock().unwrap().insert(id.clone());
            return id;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    format!("mcp-{}", uuid::Uuid::now_v7())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BrowserHead;

    #[async_trait::async_trait]
    impl c6_tools::HeadCaller for BrowserHead {
        async fn call(&self, method: &str, _: Value) -> Result<Value, String> {
            assert_eq!(method, "session.browser.policy");
            Ok(json!({"policy":{"deny":[],"readOnly":[],"eval":false}}))
        }
    }

    #[tokio::test]
    async fn claude_browser_mcp_is_local_to_the_connected_worker() {
        use tokio::io::AsyncWriteExt;
        c6_llm::install_crypto_provider();
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let local = (crate::browser_bridge::Bridge::start(dir.path()), "desktop".to_owned());
        let other_dir = tempfile::tempdir_in("/tmp").unwrap();
        let other = (crate::browser_bridge::Bridge::start(other_dir.path()), "other".to_owned());
        let mut connected = local.0.subscribe();
        let mut peer = tokio::net::UnixStream::connect(dir.path().join("browser-bridge/worker.sock")).await.unwrap();
        let hello = br#"{"profile":"local","version":"136"}"#;
        peer.write_u32_le(hello.len() as u32).await.unwrap();
        peer.write_all(hello).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), connected.changed()).await.unwrap().unwrap();
        let bridge = Bridge::start().await.unwrap();
        let session = Arc::new(SessionTools::new(dir.path().to_owned()));
        session.set_head(Some(Arc::new(BrowserHead)));
        let client = reqwest::Client::new();
        for (worker, incognito, expected) in [(&local, false, true), (&other, false, false), (&local, true, false)] {
            let spec = c6_proto::CreateSession {
                claude_code: Some(c6_proto::ClaudeCodeToolChoice { automatic: true, ..Default::default() }),
                incognito,
                ..Default::default()
            };
            let mut tools = Vec::new();
            crate::browser_tools::extend(&mut tools, Some(worker), &spec, "s", &session, true).await;
            let registration = bridge.register(Entry {
                session_id: "s".into(),
                session: session.clone(),
                tools,
                cancel: Default::default(),
                journal: Arc::new(MemoryCalls(vec![])),
                matched: Default::default(),
                policies: None,
                instructions: String::new(),
                core: vec![],
            });
            let list: Value = client
                .post(&registration.url)
                .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            let offered = list["result"]["tools"].as_array().unwrap();
            assert_eq!(offered.iter().any(|t| t["name"] == "browser_tabs"), expected);
            assert!(!offered.iter().any(|t| t["name"] == "browser_eval"));
            if !expected {
                let refused: Value = client
                    .post(&registration.url)
                    .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                    "params":{"name":"browser_tabs","arguments":{"action":"list"}}}))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                assert_eq!(refused["error"]["code"], -32602);
            }
        }
    }

    struct MemoryHead {
        state: Arc<c6_head::HeadState>,
        worker: c6_core::WorkerId,
    }

    #[async_trait::async_trait]
    impl c6_tools::HeadCaller for MemoryHead {
        async fn call(&self, method: &str, mut params: Value) -> Result<Value, String> {
            params["session_id"] = json!("memory-mcp");
            c6_head::fabric::handle(&self.state, self.worker, method, params).await.map_err(|e| e.to_string())
        }
    }

    struct MemoryCalls(Vec<c6_proto::SessionEvent>);

    #[async_trait::async_trait]
    impl EventLog for MemoryCalls {
        async fn events(&self, _: &str) -> Vec<c6_proto::SessionEvent> {
            self.0.clone()
        }
    }

    /// Read tools remain usable through Claude Code's actual MCP transport even
    /// when remember/forget and the legacy write sink are not installed.
    #[tokio::test]
    async fn memory_reads_cross_the_mcp_bridge_without_write_tools() {
        let dir = tempfile::tempdir().unwrap();
        let head = c6_head::start(c6_head::HeadConfig {
            data_dir: dir.path().join("head"),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            claude_bin: Some(dir.path().join("no-claude-here")),
            ..Default::default()
        })
        .await
        .unwrap();
        let st = &head.state;
        let worker = c6_core::WorkerId(uuid::Uuid::new_v4());
        sqlx::query("INSERT INTO sessions(id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm,labels) VALUES('memory-mcp',?,'Memory read','','','m','idle',1,1,'home','[\"repo:notes\"]')")
            .bind(worker.to_string()).execute(st.store.pool()).await.unwrap();
        let note = c6_head::memory::put(
            st,
            c6_api::Memory { text: "Synthetic database listens on port 5433.".into(), scope: "repo:notes".into(), ..Default::default() },
            "home",
        )
        .await
        .unwrap();
        let hidden = c6_head::memory::put(
            st,
            c6_api::Memory { text: "Hidden synthetic reference".into(), scope: "repo:other".into(), ..Default::default() },
            "home",
        )
        .await
        .unwrap();
        let foreign = c6_head::memory::put(st, c6_api::Memory { text: "Foreign synthetic reference".into(), ..Default::default() }, "root")
            .await
            .unwrap();
        let calls = [
            ("memory_read", json!({"id":note.id})),
            ("memory_search", json!({"q":"5433"})),
            ("memory_read", json!({"id":hidden.id})),
            ("memory_read", json!({"id":foreign.id})),
        ];
        let events = calls
            .iter()
            .enumerate()
            .map(|(i, (name, input))| c6_proto::SessionEvent {
                kind: Some(session_event::Kind::Assistant(c6_proto::AssistantMessage {
                    blocks: vec![c6_proto::ContentBlock {
                        block: Some(content_block::Block::ToolUse(c6_proto::ToolUse {
                            id: format!("memory-call-{i}"),
                            name: format!("mcp__carbon6__{name}"),
                            input_json: input.to_string(),
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                })),
                ..Default::default()
            })
            .collect();
        let session = Arc::new(SessionTools::new(dir.path().to_owned()));
        session.set_head(Some(Arc::new(MemoryHead { state: st.clone(), worker })));
        let bridge = Bridge::start().await.unwrap();
        let registration = bridge.register(Entry {
            session_id: "memory-mcp".into(),
            session,
            tools: vec![Arc::new(c6_tools::memory::Retrieve(false)), Arc::new(c6_tools::memory::Retrieve(true))],
            cancel: Default::default(),
            journal: Arc::new(MemoryCalls(events)),
            matched: Default::default(),
            policies: None,
            instructions: "Read eligible memory notes.".into(),
            core: vec![],
        });
        let http = reqwest::Client::new();
        let list: Value = http
            .post(&registration.url)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert!(tools.iter().all(|t| matches!(t["name"].as_str(), Some("memory_read" | "memory_search"))));
        for (i, (name, input)) in calls.iter().enumerate() {
            let result: Value = http
                .post(&registration.url)
                .json(&json!({"jsonrpc":"2.0","id":i+2,"method":"tools/call","params":{"name":name,"arguments":input}}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(result["result"]["isError"], i >= 2, "{result}");
            if i < 2 {
                let content = result["result"]["content"][0]["text"].as_str().unwrap();
                assert!(content.contains(note.id.as_str()));
                if i == 0 {
                    assert!(content.contains("5433"));
                }
            }
        }
        let notes = c6_head::memory::list(st, &c6_head::realms::Caller::in_realm("home")).await.unwrap();
        assert_eq!(notes.len(), 2);
        assert!(notes.iter().all(|n| n.details.version == 1 && n.details.archived_at.is_none()));
        head.shutdown().await.unwrap();
    }

    /// The tools chosen as core are marked to load up front in Claude Code's
    /// prompt; the others wait behind its tool search.
    #[tokio::test]
    async fn core_tools_are_marked_to_load_up_front() {
        c6_llm::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let bridge = Bridge::start().await.unwrap();
        let registration = bridge.register(Entry {
            session_id: "s".into(),
            session: Arc::new(SessionTools::new(dir.path().to_owned())),
            tools: vec![
                Arc::new(c6_tools::records::Doc::new(false)),
                Arc::new(c6_tools::Glob),
                Arc::new(c6_tools::Task::claude()),
                Arc::new(c6_tools::SendMessage::claude()),
            ],
            cancel: Default::default(),
            journal: Arc::new(Journal::open(&dir.path().join("journal.db")).await.unwrap()),
            matched: Default::default(),
            policies: None,
            instructions: "carbon6's tools.".into(),
            core: vec!["doc".into()],
        });
        let list: Value = reqwest::Client::new()
            .post(&registration.url)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        let meta = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap_or_else(|| panic!("{name} in {tools:?}"))["_meta"].clone();
        assert_eq!(meta("doc"), json!({"anthropic/alwaysLoad": true}));
        let other = tools.iter().find(|t| t["name"] != "doc").unwrap();
        assert_eq!(other["_meta"], Value::Null, "not core: found with tool search");
        let task = tools.iter().find(|t| t["name"] == "Task").unwrap();
        for option in ["group", "wake"] {
            assert_eq!(task["inputSchema"]["properties"][option]["type"], "string");
        }
        assert_eq!(task["inputSchema"]["required"], json!(["description", "prompt"]));
        let send = tools.iter().find(|t| t["name"] == "SendMessage").unwrap();
        assert!(send["description"].as_str().unwrap().contains("wait_for"));
        assert!(send["inputSchema"]["properties"].get("run_in_background").is_none());
    }
}
