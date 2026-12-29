//! The CLI owns a disposable inference cache. Only turn.rs owns decisions and effects.
use crate::{claude_code::OAUTH_ENV, session::Writer};
use anyhow::{Context, Result, bail, ensure};
use c6_agent::EventSink;
use c6_llm::{Block, LlmError, Message, ModelClient, ModelEvent, ModelRequest, Role, Usage};
use c6_proto::session_event;
use futures::StreamExt;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{UnixListener, UnixStream},
    process::{Child, ChildStdout, Command},
    sync::{Mutex, mpsc},
};

pub(crate) const PROFILE: &str = "claude-model";
const PREFIX: &str = "mcp__c6__";
mod qualify;
#[cfg(test)]
mod tests;
pub(crate) use qualify::qualified;

#[derive(Default, Clone)]
pub(crate) struct Cache(Arc<Mutex<Option<Process>>>);
impl Cache {
    pub(crate) async fn clear(&self) {
        self.0.lock().await.take();
    }
    pub(crate) async fn idle(&self, tools: &Arc<c6_tools::SessionTools>, cancelled: bool) {
        let mut guard = self.0.lock().await;
        let Some(p) = guard.as_mut() else { return };
        if cancelled || !p.held.is_empty() {
            guard.take();
            return;
        }
        let sid = p.cursor.sid.clone();
        let seq = p.cursor.seq;
        let weak = Arc::downgrade(&self.0);
        let tools = Arc::downgrade(tools);
        tokio::spawn(async move {
            let minutes = |key, default| std::env::var(key).ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(default).max(1);
            let normal = minutes("C6_CLAUDE_MODEL_IDLE_MINUTES", 60);
            let short = minutes("C6_CLAUDE_MODEL_PRESSURE_MINUTES", 15).min(normal);
            let mut elapsed = 0;
            loop {
                tokio::time::sleep(Duration::from_secs(short.saturating_mul(60).min((normal - elapsed).saturating_mul(60)))).await;
                elapsed = (elapsed + short).min(normal);
                let Some(cache) = weak.upgrade() else { return };
                let mut slot = cache.lock().await;
                if !slot.as_ref().is_some_and(|p| p.cursor.sid == sid && p.cursor.seq == seq) {
                    return;
                }
                if tools.upgrade().is_some_and(|s| s.background.list().iter().any(|t| t.running)) {
                    elapsed = 0;
                    continue;
                }
                if elapsed == normal || crate::resource_pressure::memory_tight() {
                    slot.take();
                    return;
                }
            }
        });
    }
}

pub(crate) struct ClaudeCli {
    pub(crate) resume: String,
    launch: Launch,
    writer: Arc<Writer>,
    connection: String,
}
impl ClaudeCli {
    pub(crate) fn new(root: &Path, writer: Arc<Writer>, connection: &str, grant: c6_proto::CredentialGrant) -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let cwd = root.join("claude-model").join(hash(writer.session_id.as_bytes()));
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&cwd)?;
        let cwd = cwd.canonicalize()?;
        let config = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".claude")))
            .context("no Claude configuration directory")?;
        let launch = Launch {
            binary: crate::claude_code::find_claude().context("Claude not installed")?,
            worker: std::env::current_exe()?,
            cache: cwd.join("cursor"),
            cwd,
            config,
            token: grant.claude_oauth_token,
            revision: format!("{connection}:{}", grant.claude_credential_revision),
            probe: None,
        };
        Ok(Self { launch, writer, connection: connection.into(), resume: String::new() })
    }
}

impl Launch {
    fn prepare(&self, req: &ModelRequest, seq: u64, warm: Option<Process>) -> Result<(Process, bool)> {
        let (user, prior) = req.messages.split_last().context("missing Claude input")?;
        ensure!(user.role == Role::User, "expected user input");
        let key = hash(&serde_json::to_vec(&(&self.revision, &req.system, &req.tools, &req.model, &req.effort))?);
        let prefix = fingerprint(prior)?;
        if let Some(mut p) = warm
            && p.cursor.matches(seq, &key, &prefix)
            && p.child.try_wait()?.is_none()
        {
            p.cursor.seq = seq;
            return Ok((p, false));
        }
        // A cold process cannot release a socket belonging to an old child.
        // Include the completed pair in the projection; never transmit an
        // orphan result to a newly started CLI.
        let cold_results = user.blocks.iter().any(|b| matches!(b, Block::ToolResult { .. }));
        let project = self.project_dir();
        fs::create_dir_all(&project)?;
        let cached = fs::read(&self.cache).ok().and_then(|v| serde_json::from_slice::<Cursor>(&v).ok()).filter(|c| {
            !cold_results
                && c.matches(seq, &key, &prefix)
                && uuid::Uuid::parse_str(&c.sid).is_ok()
                && fs::read(project.join(format!("{}.jsonl", c.sid))).is_ok_and(|data| !data.is_empty() && hash(&data) == c.file)
        });
        let rebuild = !prior.is_empty() && cached.is_none();
        let sid = cached.map(|c| c.sid).unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        if rebuild {
            project_file(&project, &self.cwd, &sid, &req.model, if cold_results { &req.messages } else { prior })?;
        }
        let dir = tempfile::Builder::new().prefix("c6-cli-").tempdir_in("/tmp")?;
        let listener = UnixListener::bind(dir.path().join("relay"))?;
        let mut child = self.command(dir.path(), req, &sid, !prior.is_empty())?.spawn()?;
        let lines = BufReader::new(child.stdout.take().context("Claude stdout missing")?).lines();
        Ok((
            Process {
                child,
                lines,
                listener,
                _dir: dir,
                held: Default::default(),
                cursor: Cursor { seq, key, prefix, sid, file: String::new() },
            },
            rebuild,
        ))
    }
    fn save(&self, cursor: &mut Cursor) -> Result<()> {
        cursor.file = hash(&fs::read(self.project_dir().join(format!("{}.jsonl", cursor.sid)))?);
        let mut file = tempfile::NamedTempFile::new_in(&self.cwd)?;
        serde_json::to_writer(&mut file, cursor)?;
        file.persist(&self.cache)?;
        Ok(())
    }
}

fn project_file(dir: &Path, cwd: &Path, sid: &str, model: &str, prior: &[Message]) -> Result<()> {
    project(&dir.join(format!("{sid}.jsonl")), cwd, sid, model, prior).context("Claude transcript rebuild failed")
}

#[async_trait::async_trait]
impl ModelClient for ClaudeCli {
    async fn stream(&self, req: &ModelRequest) -> Result<c6_llm::EventStream, LlmError> {
        let mut slot = self.writer.cli_cache.0.clone().lock_owned().await;
        let seq = self.writer.next_seq.lock().await.saturating_sub(1);
        let (mut p, rebuilt) =
            self.launch.prepare(req, seq, slot.take()).map_err(|e| LlmError::Unavailable(format!("Claude setup: {e:#}")))?;
        if rebuilt {
            self.writer
                .append(session_event::Kind::Notice(c6_proto::Notice {
                    title: "Claude rebuilt from transcript".into(),
                    quiet: true,
                    ..Default::default()
                }))
                .await
                .map_err(|e| LlmError::Unavailable(e.to_string()))?;
        }
        let body = json!({"model":req.model,"adapter":"claude-model","system":req.system,"tools":req.tools,"messages":native(&req.messages),"rebuilt":rebuilt});
        let w = &self.writer;
        let manifest =
            w.journal.save_request(&w.session_id, w.now_ms(), seq, &self.connection, req.effort.as_deref(), body).await.unwrap_or_default();
        *w.request_manifest.lock().unwrap() = manifest;
        let user = req.messages.last().unwrap();
        if rebuilt && user.blocks.iter().any(|b| matches!(b, Block::ToolResult { .. })) {
            // The corresponding assistant call and all its results are on
            // disk. A new stdin message triggers inference without reusing IDs.
            p.send(&Message::user_text(&self.resume)).await
        } else {
            p.send(user).await
        }
        .map_err(|e| LlmError::Protocol(e.to_string()))?;
        let mut history = req.messages.clone();
        let launch = self.launch.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        let (finish, done) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = tokio::select! {biased; _=tx.closed()=>return, result=p.read(&tx)=>result};
            match result {
                Ok(message) => {
                    history.push(message);
                    if let Ok(prefix) = fingerprint(&history) {
                        p.cursor.prefix = prefix;
                        if p.held.is_empty() {
                            let _ = launch.save(&mut p.cursor);
                        }
                        *slot = Some(p);
                    }
                    let _ = finish.send(Ok(()));
                }
                Err(e) => {
                    let _ = finish.send(Err(LlmError::Protocol(format!("Claude stream: {e:#}"))));
                }
            }
        });
        let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).map(Ok);
        Ok(Box::pin(
            stream.chain(
                futures::stream::once(async move {
                    done.await.unwrap_or_else(|_| Err(LlmError::Protocol("Claude stream ended".into()))).err().map(Err)
                })
                .filter_map(futures::future::ready),
            ),
        ))
    }
}

/// Hidden c6w command. No tool implementations or credentials in this protocol.
pub fn registry() -> Result<()> {
    let dir = PathBuf::from(std::env::args_os().nth(2).context("missing registry directory")?);
    serve_registry(dir)
}

fn serve_registry(dir: PathBuf) -> Result<()> {
    ensure!(std::env::var_os(OAUTH_ENV).is_none(), "unexpected registry credential");
    let tools: Value = serde_json::from_slice(&fs::read(dir.join("tools"))?)?;
    for line in std::io::stdin().lock().lines() {
        let frame: Value = serde_json::from_str(&line?)?;
        let Some(id) = frame.get("id").cloned() else { continue };
        let params = &frame["params"];
        let result = match frame["method"].as_str() {
            Some("initialize") => {
                json!({"protocolVersion":params["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"c6","version":"1"}})
            }
            Some("ping") => json!({}),
            Some("tools/list") => json!({"tools":tools}),
            Some("tools/call") => {
                let mut socket = std::os::unix::net::UnixStream::connect(dir.join("relay"))?;
                writeln!(
                    socket,
                    "{}",
                    json!({"id":params["_meta"]["claudecode/toolUseId"],"name":params["name"],"input":params["arguments"]})
                )?;
                // A second call may arrive before the first can be released.
                std::thread::spawn(move || {
                    if let Ok(result) = serde_json::from_reader::<_, Value>(socket) {
                        println!("{}", json!({"jsonrpc":"2.0","id":id,"result":result}));
                    }
                });
                continue;
            }
            _ => {
                println!("{}", json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unknown method"}}));
                continue;
            }
        };
        println!("{}", json!({"jsonrpc":"2.0","id":id,"result":result}));
    }
    Ok(())
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}
fn fingerprint(messages: &[Message]) -> Result<String> {
    Ok(hash(&serde_json::to_vec(messages)?))
}
fn native(messages: &[Message]) -> Vec<Value> {
    let mut rows = c6_llm::anthropic::messages(messages);
    for row in &mut rows {
        for b in row["content"].as_array_mut().unwrap() {
            if b["type"] == "tool_use" {
                b["name"] = json!(format!("{PREFIX}{}", b["name"].as_str().unwrap_or_default()));
            }
        }
    }
    rows
}

fn project(path: &Path, cwd: &Path, sid: &str, model: &str, messages: &[Message]) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    let mut parent = Value::Null;
    for mut m in native(messages) {
        let id = uuid::Uuid::now_v7().to_string();
        if m["role"] == "assistant" {
            let stop = if m["content"].as_array().unwrap().iter().any(|b| b["type"] == "tool_use") { "tool_use" } else { "end_turn" };
            m = json!({"role":"assistant","type":"message","content":m["content"],"id":format!("msg_{id}"),"model":model,"stop_reason":stop,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}});
        }
        writeln!(
            file,
            "{}",
            json!({"type":m["role"],"message":m,"uuid":id,"parentUuid":parent,"cwd":cwd,"sessionId":sid,"isSidechain":false,"userType":"external","entrypoint":"cli","timestamp":chrono::Utc::now().to_rfc3339()})
        )?;
        parent = json!(id);
    }
    file.persist(path)?;
    Ok(())
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Cursor {
    seq: u64,
    key: String,
    prefix: String,
    sid: String,
    file: String,
}
impl Cursor {
    fn matches(&self, seq: u64, key: &str, prefix: &str) -> bool {
        self.seq <= seq && self.key == key && self.prefix == prefix
    }
}

#[derive(Clone)]
struct Launch {
    binary: PathBuf,
    worker: PathBuf,
    cwd: PathBuf,
    config: PathBuf,
    cache: PathBuf,
    token: String,
    revision: String,
    probe: Option<String>,
}
impl Launch {
    fn project_dir(&self) -> PathBuf {
        let slug: String = self.cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        self.config.join("projects").join(slug)
    }
    fn command(&self, dir: &Path, req: &ModelRequest, sid: &str, resume: bool) -> Result<Command> {
        let schemas: Vec<_> =
            req.tools.iter().map(|t| json!({"name":t.name,"description":t.description,"inputSchema":t.parameters})).collect();
        fs::write(dir.join("tools"), serde_json::to_vec(&schemas)?)?;
        fs::write(dir.join("system"), &req.system)?;
        // env -i runs before the worker image loads, even on CLI versions
        // which pass their entire login environment to stdio MCP servers.
        let mcp = json!({"mcpServers":{"c6":{"type":"stdio","command":"/usr/bin/env","args":["-i",self.worker,"claude-registry",dir]}}});
        fs::write(dir.join("registry"), serde_json::to_vec(&mcp)?)?;
        let mut cmd = Command::new(&self.binary);
        cmd.current_dir(&self.cwd).env_clear();
        for key in ["PATH", "HOME", "USER", "LANG", "TMPDIR"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        cmd.env("CLAUDE_CONFIG_DIR", &self.config);
        if let Some(url) = &self.probe {
            cmd.env("HOME", &self.cwd).env("ANTHROPIC_BASE_URL", url).env("ANTHROPIC_API_KEY", "offline-test");
        } else if !self.token.is_empty() {
            cmd.env(OAUTH_ENV, &self.token);
        }
        for key in [
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
            "DISABLE_AUTO_COMPACT",
            "DISABLE_COMPACT",
            "DISABLE_AUTOUPDATER",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB",
        ] {
            cmd.env(key, "1");
        }
        cmd.env("ENABLE_TOOL_SEARCH", "false")
            .args([
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--tools",
                "",
                "--strict-mcp-config",
                "--setting-sources",
                "",
                "--disable-slash-commands",
                "--permission-mode",
                "dontAsk",
                "--system-prompt-file",
            ])
            .arg(dir.join("system"))
            .arg("--mcp-config")
            .arg(dir.join("registry"));
        if !req.tools.is_empty() {
            cmd.arg("--allowedTools").args(req.tools.iter().map(|t| format!("{PREFIX}{}", t.name)));
        }
        cmd.arg("--model").arg(&req.model);
        if let Some(e) = req.effort.as_deref().filter(|e| !e.is_empty()) {
            cmd.args(["--effort", e]);
        }
        cmd.args([if resume { "--resume" } else { "--session-id" }, sid])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        Ok(cmd)
    }
}

struct Process {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    listener: UnixListener,
    _dir: tempfile::TempDir,
    held: HashMap<String, UnixStream>,
    cursor: Cursor,
}
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL);
        }
    }
}

fn matching_id<'a>(blocks: &'a [Block], call: &Value) -> Result<&'a str> {
    for b in blocks {
        if let Block::ToolUse { id, name, input_json } = b
            && call["id"] == id.as_str()
            && call["name"] == name.as_str()
            && call["input"] == serde_json::from_str::<Value>(input_json)?
        {
            return Ok(id);
        }
    }
    bail!("Claude registry call did not match assistant decision")
}

impl Process {
    async fn hold(&mut self, blocks: &[Block]) -> Result<()> {
        let count = blocks.iter().filter(|b| matches!(b, Block::ToolUse { .. })).count();
        while self.held.len() < count {
            let (mut socket, _) = self.listener.accept().await?;
            let mut line = String::new();
            BufReader::new(&mut socket).read_line(&mut line).await?;
            let id = matching_id(blocks, &serde_json::from_str(&line)?)?;
            ensure!(self.held.insert(id.into(), socket).is_none(), "duplicate registry call");
        }
        Ok(())
    }
    async fn send(&mut self, user: &Message) -> Result<()> {
        let mut extra = Vec::new();
        let releasing = !self.held.is_empty();
        for b in &user.blocks {
            if let Block::ToolResult { id, content, is_error } = b {
                let mut socket = self.held.remove(id).context("stale Claude result")?;
                let answer = json!({"content":[{"type":"text","text":content}],"isError":is_error});
                socket.write_all(&serde_json::to_vec(&answer)?).await?;
                socket.shutdown().await?;
            } else {
                extra.push(b.clone())
            }
        }
        ensure!(self.held.is_empty(), "missing Claude tool result");
        if !releasing || !extra.is_empty() {
            let message = native(&[Message { role: Role::User, blocks: extra }]).pop().context("empty Claude input")?;
            let frame = json!({"type":"user","message":message,"session_id":self.cursor.sid,"parent_tool_use_id":null});
            self.child.stdin.as_mut().context("Claude stdin closed")?.write_all(format!("{frame}\n").as_bytes()).await?;
        }
        Ok(())
    }

    async fn read(&mut self, tx: &mpsc::UnboundedSender<ModelEvent>) -> Result<Message> {
        let mut blocks = Vec::new();
        let mut usage = Usage::default();
        let mut stop = String::new();
        let mut ended = false;
        loop {
            let line = self.lines.next_line().await?.context("Claude process exited mid-response")?;
            let frame: Value = serde_json::from_str(&line)?;
            if frame["parent_tool_use_id"].is_string() {
                continue;
            }
            match frame["type"].as_str() {
                Some("stream_event") => {
                    let event = &frame["event"];
                    match event["type"].as_str() {
                        Some("message_stop") => ended = true,
                        Some("message_delta") => stop = event["delta"]["stop_reason"].as_str().unwrap_or_default().into(),
                        Some("content_block_delta") => {
                            if let Some(text) = event["delta"]["text"].as_str() {
                                tx.send(ModelEvent::TextDelta(text.into()))?;
                            }
                        }
                        _ => {}
                    }
                }
                Some("assistant") => {
                    ensure!(frame["error"].is_null(), "Claude assistant reported an error");
                    let m = &frame["message"];
                    let u = &m["usage"];
                    usage = Usage {
                        input_tokens: u["input_tokens"].as_u64().unwrap_or_default(),
                        output_tokens: u["output_tokens"].as_u64().unwrap_or_default(),
                        cache_read_tokens: u["cache_read_input_tokens"].as_u64().unwrap_or_default(),
                        cache_write_tokens: u["cache_creation_input_tokens"].as_u64().unwrap_or_default(),
                        ..Default::default()
                    };
                    for b in m["content"].as_array().context("missing Claude blocks")? {
                        let field = |key: &str| b[key].as_str().map(str::to_owned).context("missing Claude block field");
                        blocks.push(match b["type"].as_str() {
                            Some("text") => Block::Text(field("text")?),
                            Some("thinking") => Block::SignedThinking { text: field("thinking")?, signature: field("signature")? },
                            Some("redacted_thinking") => Block::RedactedThinking(field("data")?),
                            Some("tool_use") => Block::ToolUse {
                                id: field("id")?,
                                name: field("name")?.strip_prefix(PREFIX).context("unexpected native tool")?.into(),
                                input_json: b["input"].to_string(),
                            },
                            _ => bail!("unsupported Claude block"),
                        });
                    }
                }
                Some("result") => {
                    ensure!(frame["is_error"] != true, "Claude request failed");
                    break;
                }
                _ => {}
            }
            if ended && blocks.iter().any(|b| matches!(b, Block::ToolUse { .. })) {
                tokio::time::timeout(Duration::from_secs(30), self.hold(&blocks)).await.context("Claude registry did not rendezvous")??;
                stop = "tool_use".into();
                break;
            }
        }
        ensure!(!blocks.is_empty(), "Claude returned no assistant blocks");
        for (i, b) in blocks.iter().enumerate() {
            tx.send(ModelEvent::Block { index: i as u32, block: b.clone() })?;
        }
        tx.send(ModelEvent::Usage(usage))?;
        tx.send(ModelEvent::Done { stop_reason: stop })?;
        Ok(Message { role: Role::Assistant, blocks })
    }
}
