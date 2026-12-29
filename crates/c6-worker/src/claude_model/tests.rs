use super::*;
use c6_agent::{Conversation, TurnConfig};
use std::os::unix::fs::PermissionsExt;

fn launch(dir: &Path) -> Launch {
    Launch {
        binary: dir.join("claude"),
        worker: dir.join("worker"),
        cwd: dir.into(),
        config: dir.join("config"),
        cache: dir.join("cursor"),
        token: "fixture".into(),
        revision: "one".into(),
        probe: None,
    }
}

#[test]
fn flags_and_scrubbing() -> Result<()> {
    let d = tempfile::tempdir()?;
    let req = ModelRequest {
        model: "sonnet".into(),
        system: "test".into(),
        tools: vec![c6_llm::ToolSpec { name: "read".into(), description: String::new(), parameters: json!({}) }],
        messages: vec![],
        effort: Some("high".into()),
        max_output_tokens: None,
        cache_key: None,
        web_search: false,
        json: false,
    };
    let cmd = launch(d.path()).command(d.path(), &req, "id", true)?;
    let args: Vec<_> = cmd.as_std().get_args().map(|x| x.to_str().unwrap()).collect();
    for pair in [
        ["--tools", ""],
        ["--resume", "id"],
        ["--effort", "high"],
        ["--allowedTools", "mcp__c6__read"],
        ["--permission-mode", "dontAsk"],
        ["--setting-sources", ""],
    ] {
        assert!(args.windows(2).any(|w| w == pair));
    }
    assert!(!args.contains(&"fixture"));
    let config: Value = serde_json::from_slice(&fs::read(d.path().join("registry"))?)?;
    assert_eq!(config["mcpServers"]["c6"]["args"][0], "-i");
    assert!(!config.to_string().contains("fixture"));
    Ok(())
}

#[test]
fn parallel_identity_and_cursor() -> Result<()> {
    let blocks: Vec<_> =
        ["one", "two"].into_iter().map(|id| Block::ToolUse { id: id.into(), name: "read".into(), input_json: "{}".into() }).collect();
    for id in ["two", "one"] {
        assert_eq!(matching_id(&blocks, &json!({"id":id,"name":"read","input":{}}))?, id);
    }
    assert!(matching_id(&blocks, &json!({"id":"one","name":"read","input":{"unexpected":true}})).is_err());
    assert!(matching_id(&[], &json!({"id":"one","name":"read","input":{}})).is_err());
    let history = [Message::user_text("hello"), Message { role: Role::Assistant, blocks }];
    let c = Cursor { seq: 5, key: "prompt".into(), prefix: fingerprint(&history)?, sid: "id".into(), file: String::new() };
    assert!(c.matches(6, "prompt", &fingerprint(&history)?));
    assert!(!c.matches(4, "prompt", &c.prefix));
    assert!(!c.matches(6, "other", &c.prefix));
    assert!(!c.matches(6, "prompt", &fingerprint(&history[..1])?));
    let d = tempfile::tempdir()?;
    let path = d.path().join("cache.jsonl");
    project(&path, d.path(), "id", "sonnet", &history)?;
    let rows: Vec<Value> = fs::read_to_string(path)?.lines().map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(rows[1]["parentUuid"], rows[0]["uuid"]);
    assert_eq!(rows[1]["message"]["content"], native(&history)[1]["content"]);
    assert_eq!(rows[1]["message"]["content"][1]["id"], "two");
    Ok(())
}

// The library test runner has no c6w binary. Re-enter this one test in
// place of main's subcommand, with precisely the same registry implementation.
#[test]
fn registry_child() {
    if let Some(dir) = std::env::var_os("C6_TEST_REGISTRY") {
        serve_registry(dir.into()).unwrap();
    }
}

#[derive(Default)]
struct Log(std::sync::Mutex<Vec<session_event::Kind>>);
#[async_trait::async_trait]
impl EventSink for Log {
    async fn append(&self, k: session_event::Kind) -> Result<u64> {
        let mut log = self.0.lock().unwrap();
        log.push(k);
        Ok(log.len() as u64)
    }
    fn ephemeral(&self, _: c6_proto::ephemeral_event::Kind) {}
}

#[tokio::test]
async fn worker_registry_round_trip_through_turn() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let launch = launch(dir.path());
    fs::write(&launch.binary, include_bytes!("../../tests/fixtures/claude-model.py"))?;
    fs::write(
        &launch.worker,
        format!(
            "#!/bin/sh\nexport C6_TEST_REGISTRY=\"$2\"\nexec '{}' --nocapture --exact claude_model::tests::registry_child\n",
            std::env::current_exe()?.display()
        ),
    )?;
    for exe in [&launch.binary, &launch.worker] {
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700))?;
    }
    fs::write(dir.path().join("sample"), "fixture output")?;
    let journal = Arc::new(crate::journal::Journal::open(&dir.path().join("journal.db")).await?);
    let writer = Arc::new(Writer::new("test".into(), journal, Arc::new(crate::link::HeadLink::default()), 1));
    let client = ClaudeCli { launch, writer, connection: "local".into(), resume: String::new() };
    let cfg = TurnConfig {
        allow_empty_reply: false,
        model: "sonnet".into(),
        system_prompt: "test".into(),
        max_output_tokens: None,
        cache_key: "test".into(),
        effort: None,
        context_window: 128000,
        web_search: false,
        compact: Default::default(),
        compact_at: 0,
        trim_at: 0,
    };
    let mut conv = Conversation { history: vec![Message::user_text("start")], context_tokens: 0 };
    let tools = Arc::new(c6_tools::SessionTools::new(dir.path().into()));
    let log = Arc::new(Log::default());
    let sink: Arc<dyn EventSink> = log.clone();
    c6_agent::run_turn(
        1,
        &cfg,
        &client,
        &[Arc::new(c6_tools::Read)],
        &tools,
        &sink,
        &mut conv,
        &mut Vec::new,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?;
    let events = log.0.lock().unwrap();
    let dispatched = events.iter().position(|k| matches!(k, session_event::Kind::ToolDispatched(_))).unwrap();
    let result = events.iter().position(|k| matches!(k, session_event::Kind::ToolResult(_))).unwrap();
    assert!(dispatched < result);
    assert_eq!(conv.history.last().unwrap().blocks[0].text(), Some("received"));
    Ok(())
}
