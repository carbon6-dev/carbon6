//! Exercise the installed image, not a version-number allowlist. Probe state
//! and login environment are completely separate from a user's conversation.
use super::*;
use axum::{Json, Router, routing::post};

static LOCK: Mutex<()> = Mutex::const_new(());

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Manifest {
    passing: Vec<String>,
    rejected: Option<(String, String)>,
}

pub(crate) async fn qualified(root: &Path) -> Result<()> {
    let _lock = LOCK.lock().await;
    let binary = crate::claude_code::find_claude().context("Claude executable unavailable")?.canonicalize()?;
    let digest = digest(&binary).await?;
    let path = root.join("claude-model-v1.json");
    let mut manifest = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Manifest>(&b).ok()).unwrap_or_default();
    if manifest.passing.contains(&digest) {
        return Ok(());
    }
    if let Some((id, reason)) = &manifest.rejected
        && *id == digest
    {
        bail!("{reason}")
    }
    let outcome =
        tokio::time::timeout(Duration::from_secs(90), probe(&binary)).await.context("Claude qualification timed out").and_then(|r| r);
    match &outcome {
        Ok(()) => {
            manifest.passing.insert(0, digest);
            manifest.passing.truncate(2);
            manifest.rejected = None;
        }
        Err(e) => manifest.rejected = Some((digest, format!("{e:#}"))),
    }
    let mut out = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut out, &manifest)?;
    out.as_file().sync_all()?;
    out.persist(path)?;
    outcome
}

async fn digest(binary: &Path) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(binary).await?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(hex::encode(ctx.finish().as_ref()))
}

async fn fake(Json(body): Json<Value>) -> ([(&'static str, &'static str); 1], String) {
    let history = body["messages"].to_string();
    let last = body["messages"].as_array().and_then(|m| m.last()).map(Value::to_string).unwrap_or_default();
    let count = if last.contains("probe-parallel") {
        2
    } else if last.contains("probe-call") || last.contains("probe-cancel") {
        1
    } else {
        0
    };
    let mut s = String::new();
    let mut emit = |v: Value| s.push_str(&format!("event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap()));
    emit(
        json!({"type":"message_start","message":{"id":format!("msg_{}",uuid::Uuid::now_v7().simple()),"type":"message","role":"assistant","model":body["model"],"content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":32,"output_tokens":1}}}),
    );
    if count == 0 {
        let text = if last.contains("probe-resume") && history.contains("probe-call") {
            "resumed"
        } else if last.contains("probe-rebuild") && history.contains("foreign-prefix") {
            "rebuilt"
        } else if last.contains("result-0") && (!history.contains("probe-parallel") || last.contains("result-1")) {
            "received"
        } else {
            "missing"
        };
        emit(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}));
        emit(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}));
        emit(json!({"type":"content_block_stop","index":0}));
    } else {
        for i in 0..count {
            emit(
                json!({"type":"content_block_start","index":i,"content_block":{"type":"tool_use","name":"mcp__c6__probe","id":format!("toolu_{}",uuid::Uuid::now_v7().simple()),"input":{}}}),
            );
            emit(
                json!({"type":"content_block_delta","index":i,"delta":{"type":"input_json_delta","partial_json":json!({"index":i}).to_string()}}),
            );
            emit(json!({"type":"content_block_stop","index":i}));
        }
    }
    let stop = if count == 0 { "end_turn" } else { "tool_use" };
    emit(json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":12}}));
    emit(json!({"type":"message_stop"}));
    ([("content-type", "text/event-stream")], s)
}

async fn probe(binary: &Path) -> Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = axum::serve(listener, Router::new().route("/v1/messages", post(fake)));
    tokio::select! {r=std::future::IntoFuture::into_future(server)=>{r?;bail!("probe server stopped")},r=exercise(binary,url)=>r}
}

async fn exercise(binary: &Path, url: String) -> Result<()> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let cwd = dir.path().canonicalize()?;
    let launch = Launch {
        binary: binary.into(),
        worker: std::env::current_exe()?,
        config: cwd.join(".claude"),
        cache: cwd.join("cursor"),
        cwd,
        token: String::new(),
        revision: String::new(),
        probe: Some(url),
    };
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut req = ModelRequest {
        model: "sonnet".into(),
        system: "probe".into(),
        messages: vec![],
        tools: vec![c6_llm::ToolSpec {
            name: "probe".into(),
            description: "probe".into(),
            parameters: json!({"type":"object","properties":{"index":{"type":"integer"}}}),
        }],
        max_output_tokens: None,
        cache_key: None,
        effort: None,
        web_search: false,
        json: false,
    };
    for (prompt, count, expected) in [
        ("probe-call", 1, "received"),
        ("probe-resume", 0, "resumed"),
        ("probe-rebuild", 0, "rebuilt"),
        ("probe-parallel", 2, "received"),
        ("probe-cancel", 1, ""),
    ] {
        if prompt == "probe-rebuild" {
            req.messages.push(Message::user_text("foreign-prefix"));
            req.messages.push(Message { role: Role::Assistant, blocks: vec![Block::Text("foreign-answer".into())] });
        }
        req.messages.push(Message::user_text(prompt));
        let (mut p, rebuilt) = launch.prepare(&req, 1, None)?;
        ensure!(rebuilt == (prompt == "probe-rebuild"), "unexpected cache state during {prompt}");
        p.send(req.messages.last().unwrap()).await?;
        let mut reply = p.read(&tx).await.context(prompt)?;
        ensure!(p.held.len() == count, "wrong call count during {prompt}");
        if prompt == "probe-cancel" {
            drop(p);
            break;
        }
        if count != 0 {
            let blocks = reply
                .tool_uses()
                .enumerate()
                .map(|(i, (id, _, _))| Block::ToolResult { id: id.into(), content: format!("result-{i}"), is_error: false })
                .collect();
            req.messages.push(reply);
            req.messages.push(Message { role: Role::User, blocks });
            p.send(req.messages.last().unwrap()).await?;
            reply = p.read(&tx).await?;
        }
        ensure!(reply.blocks.iter().any(|b| b.text() == Some(expected)), "wrong reply during {prompt}");
        req.messages.push(reply);
        p.cursor.prefix = fingerprint(&req.messages)?;
        launch.save(&mut p.cursor)?;
    }
    Ok(())
}
