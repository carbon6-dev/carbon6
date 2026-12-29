//! Private, request-only overlays. The replayable config holds the latest
//! candidate; the pin and input offsets survive actor eviction independently.
use super::{Journal, check_ownership_in, inspect::hash};
use c6_llm::{Block, ModelRequest, Role};
use c6_proto::{CreateSession, SessionEvent, session_event::Kind};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqliteConnection;

#[derive(Default, Serialize, Deserialize)]
struct State {
    pin: String,
    seen: String,
    fold: String,
    wrapper: String,
    last: Option<i64>,
    notes: Vec<(usize, String)>,
    side: String,
    /// Which of the side chat's own messages carries its guidance: its
    /// question on the first request, kept there so later requests match.
    #[serde(default)]
    side_at: Option<usize>,
    first: bool,
}

fn expired(kind: &str, last: Option<i64>, now: i64) -> bool {
    let hours = match kind {
        "anthropic" | "claude" | "claude_code" | "claude-model" => 2,
        "openai" | "chatgpt" => 48,
        _ => return false,
    };
    last.is_some_and(|ms| now.saturating_sub(ms) >= hours * 3_600_000)
}

fn changed(old: &str, new: &str) -> String {
    let before: Vec<_> = old.split("\n\n").collect();
    let after: Vec<_> = new.split("\n\n").collect();
    let mut changes = Vec::new();
    for (i, section) in after.iter().enumerate() {
        if !before.contains(section) {
            changes.push(format!("[{}]\n{section}", i + 1));
        }
    }
    for (i, section) in before.iter().enumerate() {
        if !after.contains(section) {
            changes.push(format!("[-{}] {}", i + 1, section.lines().next().unwrap_or_default().chars().take(80).collect::<String>()));
        }
    }
    if changes.is_empty() && old != new {
        return new.to_owned();
    }
    changes.join("\n\n")
}

async fn store(tx: &mut SqliteConnection, body: &str) -> anyhow::Result<String> {
    let key = hash(body.as_bytes());
    sqlx::query("INSERT OR IGNORE INTO prompt_bytes(hash,body) VALUES (?,?)").bind(&key).bind(body).execute(tx).await?;
    Ok(key)
}

async fn bytes(tx: &mut SqliteConnection, key: &str) -> anyhow::Result<String> {
    Ok(sqlx::query_scalar("SELECT body FROM prompt_bytes WHERE hash=?").bind(key).fetch_one(tx).await?)
}

pub(super) async fn start(tx: &mut SqliteConnection, id: &str, spec: &CreateSession, event: &SessionEvent) -> anyhow::Result<()> {
    let Some(Kind::Started(start)) = &event.kind else { return Ok(()) };
    if start.tool_profile == "claude_code" {
        return Ok(());
    }
    let p: Value = serde_json::from_str(&spec.prompts_json).unwrap_or_default();
    let mut state = State { first: true, ..Default::default() };
    state.configure(&p);
    let mut borrowed = None;
    let mut pin = start.system_prompt.clone();
    if spec.delegation.is_none()
        && !spec.seed.is_empty()
        && let Some(parent) = p["_side_parent"].as_str()
    {
        let anchor = p["_side_anchor"].as_u64().unwrap_or_default();
        state.side = p["session.side_chat"].as_str().unwrap_or_default().to_owned();
        let receipt: Option<(String, i64)> =
            sqlx::query_as("SELECT receipt,receipt_seq FROM prompt_pin WHERE session_id=? AND receipt_seq IS NOT NULL AND receipt_seq<=?")
                .bind(parent)
                .bind(anchor as i64)
                .fetch_optional(&mut *tx)
                .await?;
        let mut prefix = ModelRequest {
            model: String::new(),
            system: pin.clone(),
            messages: c6_agent::history_from_events(&c6_agent::portable_events(&spec.seed)),
            tools: vec![],
            max_output_tokens: None,
            cache_key: None,
            effort: None,
            web_search: false,
            json: false,
        };
        if let Some((raw, seq)) = receipt
            && let Some(reply) = spec.seed.iter().rev().find(|e| matches!(e.kind, Some(Kind::Assistant(_))))
            && reply.seq == seq as u64
            && let Some(message) = c6_agent::history_from_events(std::slice::from_ref(reply)).into_iter().next()
            && !message.blocks.iter().any(|b| matches!(b, Block::ToolUse { .. }))
        {
            prefix = serde_json::from_str(&raw)?;
            prefix.messages.push(message);
            pin.clone_from(&prefix.system);
        }
        borrowed = Some(serde_json::to_string(&prefix)?);
    }
    state.pin = store(tx, &pin).await?;
    state.seen = store(tx, &start.system_prompt).await?;
    sqlx::query("INSERT OR REPLACE INTO prompt_pin(session_id,state,borrowed) VALUES(?,?,?)")
        .bind(id)
        .bind(serde_json::to_string(&state)?)
        .bind(borrowed)
        .execute(tx)
        .await?;
    Ok(())
}

impl State {
    fn configure(&mut self, p: &Value) {
        self.wrapper = p["session.instructions_changed"].as_str().unwrap_or_default().to_owned();
        let token = p["_fold"].as_str().unwrap_or_default();
        if !token.is_empty() && token != self.fold {
            self.fold = token.to_owned();
            self.reset();
        }
    }
    fn reset(&mut self) {
        self.pin.clear();
        self.seen.clear();
        self.notes.clear();
    }

    fn overlay(&mut self, req: &mut ModelRequest, borrowed: Option<ModelRequest>) {
        for (i, text) in &self.notes {
            if let Some(m) = req.messages.get_mut(*i).filter(|m| m.role == Role::User) {
                m.blocks.insert(0, Block::Text(text.clone()));
            }
        }
        if let Some(mut prefix) = borrowed {
            if !self.side.is_empty() {
                if self.side_at.is_none() {
                    self.side_at = req.messages.iter().rposition(|m| m.role == Role::User);
                }
                if let Some(m) = self.side_at.and_then(|i| req.messages.get_mut(i)) {
                    m.blocks.insert(0, Block::Text(self.side.clone()));
                }
            }
            if prefix.cache_key.is_some() {
                req.cache_key = prefix.cache_key;
                if self.first {
                    req.tools = prefix.tools;
                    req.web_search = prefix.web_search;
                }
            }
            prefix.messages.append(&mut req.messages);
            req.messages = prefix.messages;
        }
        self.first = false;
    }
}

pub(super) async fn event(tx: &mut SqliteConnection, id: &str, event: &SessionEvent) -> anyhow::Result<()> {
    match &event.kind {
        Some(Kind::Assistant(_)) => {
            sqlx::query("UPDATE prompt_pin SET receipt_seq=? WHERE session_id=? AND receipt IS NOT NULL AND receipt_seq IS NULL")
                .bind(event.seq as i64)
                .bind(id)
                .execute(tx)
                .await?;
            return Ok(());
        }
        Some(Kind::SpecRefreshed(_) | Kind::Compaction(_) | Kind::Rewound(_) | Kind::PlaceChanged(_) | Kind::ModelSwitched(_)) => {}
        _ => return Ok(()),
    }
    let Some(raw) =
        sqlx::query_scalar::<_, String>("SELECT state FROM prompt_pin WHERE session_id=?").bind(id).fetch_optional(&mut *tx).await?
    else {
        return Ok(());
    };
    let mut state: State = serde_json::from_str(&raw)?;
    if let Some(Kind::SpecRefreshed(refresh)) = &event.kind {
        if let Some(spec) = &refresh.spec {
            state.configure(&serde_json::from_str(&spec.prompts_json).unwrap_or_default());
        }
    } else {
        state.reset();
        sqlx::query("UPDATE prompt_pin SET receipt=NULL,receipt_seq=NULL WHERE session_id=?").bind(id).execute(&mut *tx).await?;
    }
    sqlx::query("UPDATE prompt_pin SET state=? WHERE session_id=?").bind(serde_json::to_string(&state)?).bind(id).execute(tx).await?;
    Ok(())
}

impl Journal {
    pub(crate) async fn pinned_request(
        &self,
        id: &str,
        epoch: u64,
        request: &ModelRequest,
        kind: &str,
        now: i64,
    ) -> anyhow::Result<ModelRequest> {
        let mut tx = self.begin_session_write(id, "pinned_request").await?;
        check_ownership_in(&mut tx, id, epoch).await?;
        let row: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT state,borrowed FROM prompt_pin WHERE session_id=?").bind(id).fetch_optional(&mut *tx).await?;
        let (mut state, borrowed) = match row {
            Some((raw, b)) => (serde_json::from_str::<State>(&raw)?, b),
            None => (State::default(), None),
        };
        let mut req = request.clone();
        let key = hash(req.system.as_bytes());
        if state.pin.is_empty() || expired(kind, state.last, now) || state.wrapper.is_empty() && state.seen != key {
            state.reset();
            state.pin = store(&mut tx, &req.system).await?;
            state.seen.clone_from(&state.pin);
        } else if key != state.seen
            && let Some(i) = req.messages.iter().rposition(|m| m.role == Role::User)
        {
            let old = bytes(&mut tx, &state.seen).await?;
            state.notes.push((i, state.wrapper.replace("{{sections}}", &changed(&old, &req.system))));
            state.seen = store(&mut tx, &req.system).await?;
        }
        if key != state.pin {
            req.system = bytes(&mut tx, &state.pin).await?;
        }
        state.last = Some(now);
        state.overlay(&mut req, borrowed.as_deref().map(serde_json::from_str).transpose()?);
        sqlx::query("INSERT INTO prompt_pin(session_id,state,receipt) VALUES(?,?,?) ON CONFLICT(session_id) DO UPDATE SET state=excluded.state,receipt=excluded.receipt,receipt_seq=NULL")
            .bind(id).bind(serde_json::to_string(&state)?).bind(serde_json::to_string(&req)?).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_llm::Message;
    use c6_proto::{AssistantMessage, ContentBlock, SessionStarted, SpecRefreshed, content_block};
    use serde_json::json;

    fn request(system: &str) -> ModelRequest {
        ModelRequest {
            model: "m".into(),
            system: system.into(),
            messages: vec![Message::user_text("question")],
            tools: vec![],
            max_output_tokens: None,
            cache_key: Some("parent".into()),
            effort: None,
            web_search: false,
            json: false,
        }
    }
    fn ev(seq: u64, kind: Kind) -> SessionEvent {
        SessionEvent { seq, ts_ms: 0, kind: Some(kind) }
    }
    fn started() -> SessionEvent {
        ev(1, Kind::Started(SessionStarted { system_prompt: "old\n\nstable".into(), ..Default::default() }))
    }
    fn spec(token: &str) -> CreateSession {
        CreateSession {
            prompts_json:
                json!({"_fold":token,"session.instructions_changed":"<c6-instructions-changed>{{sections}}</c6-instructions-changed>"})
                    .to_string(),
            ..Default::default()
        }
    }
    fn refresh(seq: u64, token: &str) -> SessionEvent {
        ev(seq, Kind::SpecRefreshed(SpecRefreshed { spec: Some(spec(token)), system_prompt: "new\n\nstable".into(), tools: vec![] }))
    }

    #[test]
    fn retention_is_conservative() {
        for (provider, hours) in [("anthropic", 2), ("claude", 2), ("claude_code", 2), ("openai", 48), ("chatgpt", 48)] {
            let limit = 17 + hours * 3_600_000;
            assert!(!expired(provider, Some(17), limit - 1));
            assert!(expired(provider, Some(17), limit));
            assert!(!expired(provider, None, limit));
        }
        assert!(!expired("openai_compat", Some(0), i64::MAX));
    }

    #[tokio::test]
    async fn refresh_keeps_prefix_and_folds_on_each_boundary() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let j = Journal::open(&dir.path().join("journal.db")).await?;
        for id in ["manual", "compact", "expiry"] {
            j.create_session(id, &spec(""), &started()).await?;
            let before = j.pinned_request(id, 0, &request("old\n\nstable"), "anthropic", 1).await?;
            j.append(id, &refresh(2, "")).await?;
            let mut next = request("new\n\nstable");
            next.tools.push(c6_llm::ToolSpec { name: "new_tool".into(), description: String::new(), parameters: json!({}) });
            let edited = j.pinned_request(id, 0, &next, "anthropic", 2).await?;
            assert_eq!(edited.system, before.system);
            assert_eq!(edited.tools[0].name, "new_tool");
            let Block::Text(note) = &edited.messages[0].blocks[0] else { panic!() };
            assert!(note.contains("new") && !note.contains("stable"));
            next.messages.push(Message { role: Role::Assistant, blocks: vec![Block::Text("ok".into())] });
            next.messages.push(Message::user_text("again"));
            let again = j.pinned_request(id, 0, &next, "anthropic", 3).await?;
            assert_eq!(again.messages[0], edited.messages[0]);
            assert_eq!(again.messages[2], next.messages[2]);
            let now = match id {
                "manual" => {
                    j.append(id, &refresh(3, "apply")).await?;
                    4
                }
                "compact" => {
                    j.append(id, &ev(3, Kind::Compaction(Default::default()))).await?;
                    4
                }
                _ => 3 + 7_200_000,
            };
            let folded = j.pinned_request(id, 0, &next, "anthropic", now).await?;
            assert_eq!(folded.system, next.system);
            assert_eq!(folded.messages, next.messages);
        }
        Ok(())
    }

    #[tokio::test]
    async fn side_uses_measured_prefix_and_separate_question() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let j = Journal::open(&dir.path().join("journal.db")).await?;
        j.create_session("parent", &spec(""), &started()).await?;
        let mut input = request("old\n\nstable");
        input.tools.push(c6_llm::ToolSpec { name: "t".into(), description: "measured".into(), parameters: json!({}) });
        let parent = j.pinned_request("parent", 0, &input, "openai", 10).await?;
        let reply = ev(
            2,
            Kind::Assistant(AssistantMessage {
                blocks: vec![ContentBlock { block: Some(content_block::Block::Text("answer".into())), ..Default::default() }],
                ..Default::default()
            }),
        );
        j.append("parent", &reply).await?;
        let side=CreateSession{seed:vec![started(),reply],prompts_json:json!({"_side_parent":"parent","_side_anchor":2,"session.side_chat":"guidance","session.instructions_changed":"{{sections}}"}).to_string(),..Default::default()};
        j.create_session("side", &side, &started()).await?;
        let mut question = request("old\n\nstable");
        question.cache_key = Some("side".into());
        question.messages = vec![Message::user_text("why?")];
        let built = j.pinned_request("side", 0, &question, "openai", 11).await?;
        assert_eq!(parent.system, built.system);
        assert_eq!(parent.cache_key, built.cache_key);
        assert_eq!(serde_json::to_value(&parent.tools)?, serde_json::to_value(&built.tools)?);
        assert_eq!(&built.messages[..parent.messages.len()], parent.messages.as_slice());
        assert_eq!(built.messages[1].blocks, vec![Block::Text("answer".into())]);
        assert_eq!(built.messages[2].blocks, vec![Block::Text("guidance".into()), Block::Text("why?".into())]);
        assert_eq!(j.events_after("side", 0, 100).await?.len(), 1);
        Ok(())
    }
}
