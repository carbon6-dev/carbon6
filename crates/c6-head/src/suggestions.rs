//! Suggested next messages (docs/suggestions.md): after a turn finishes,
//! what you'd likely type next, made by a cheap model while you look at
//! the session, at most once per turn.

use c6_api as api;
use c6_core::now_ms;
use c6_llm::{Accumulator, Block, Message, ModelRequest, Role};
use c6_proto::{TurnEndReason, content_block, session_event};
use futures::StreamExt;
use sqlx::Row;
use tracing::warn;

use crate::HeadState;
use crate::realms::Caller;

/// The setting (per realm, else root's): `{"enabled": bool}`, on by default.
pub const KEY: &str = "session_suggestions";
/// The routing label a rule names to pick the model for suggestions.
pub const ROUTE_LABEL: &str = "task:suggest";
/// What the model is given at most (about 4,000 tokens).
const MAX_INPUT_CHARS: usize = 16_000;

pub async fn enabled(st: &HeadState, realm: &str) -> bool {
    st.store
        .setting_for(KEY, realm)
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok())
        .and_then(|v| v["enabled"].as_bool())
        .unwrap_or(true)
}

/// The suggestion for the session as it is now: made (or cached) when its
/// last turn finished and nothing waits on you; None otherwise.
pub async fn get(st: &HeadState, session_id: &str, caller: &Caller) -> anyhow::Result<Option<api::Suggestion>> {
    let Some(row) = st.store.session(session_id).await? else { return Ok(None) };
    if row.incognito || !caller.sees(&row.realm) || !enabled(st, &row.realm).await {
        return Ok(None);
    }
    let for_seq = row.last_seq;
    if let Some(r) = sqlx::query("SELECT text FROM suggestions WHERE session_id = ? AND for_seq = ?")
        .bind(session_id)
        .bind(for_seq)
        .fetch_optional(&st.store.pool)
        .await?
    {
        let text: String = r.get("text");
        return Ok((!text.is_empty()).then_some(api::Suggestion { text, for_seq }));
    }
    // Only for a finished turn, with nothing queued or asked.
    if row.status != "idle" || row.awaiting > 0 || row.connection_id.is_empty() || !st.store.queued_inputs(session_id).await?.is_empty() {
        return Ok(None);
    }
    let turn = st.store.turn_events(session_id, for_seq as u64).await?;
    let completed = turn
        .last()
        .is_some_and(|e| matches!(&e.kind, Some(session_event::Kind::TurnEnded(t)) if t.reason == TurnEndReason::Completed as i32));
    // Something asked of you there takes the answer; a task card asks nothing.
    let asked = crate::decisions::of_session(st, session_id, caller).await?.iter().any(|d| d.kind != "task");
    if !completed || asked {
        return Ok(None);
    }
    if crate::usage::blocked(st, &row.all_labels(), &row.realm).await?.is_some() {
        return Ok(None);
    }
    let text = match make(st, &row, for_seq).await {
        Ok(t) => t,
        Err(e) => {
            warn!(session = %session_id, "suggesting a next message: {e:#}");
            return Ok(None);
        }
    };
    sqlx::query(
        "INSERT INTO suggestions (session_id, for_seq, text, made_at) VALUES (?, ?, ?, ?) \
         ON CONFLICT (session_id) DO UPDATE SET for_seq = excluded.for_seq, text = excluded.text, made_at = excluded.made_at",
    )
    .bind(session_id)
    .bind(for_seq)
    .bind(&text)
    .bind(now_ms())
    .execute(&st.store.pool)
    .await?;
    Ok((!text.is_empty()).then_some(api::Suggestion { text, for_seq }))
}

/// You saw it, or (`accepted`) took it: for the leverage measurement.
pub async fn seen(st: &HeadState, session_id: &str, for_seq: i64, accepted: bool) -> anyhow::Result<()> {
    sqlx::query("UPDATE suggestions SET shown = shown + ?, accepted = accepted + ? WHERE session_id = ? AND for_seq = ? AND text != ''")
        .bind(!accepted as i64)
        .bind(accepted as i64)
        .bind(session_id)
        .bind(for_seq)
        .execute(&st.store.pool)
        .await?;
    Ok(())
}

/// The connection and model for a session's small task (`label`:
/// `task:suggest`, `task:catchup`, `task:timeline`): a routing rule for it
/// that applies to the session (its realm's rules first, then root's),
/// else the session's own. A rule whose connection the session's realm may
/// not use is passed over.
pub(crate) async fn model_for(st: &HeadState, row: &crate::store::SessionRow, label: &str) -> anyhow::Result<(String, String)> {
    Ok(rule_for(st, row, label).await?.unwrap_or_else(|| (row.connection_id.clone(), row.model.clone())))
}

/// The connection and model a routing rule for `label` gives this session,
/// if one does.
pub(crate) async fn rule_for(st: &HeadState, row: &crate::store::SessionRow, label: &str) -> anyhow::Result<Option<(String, String)>> {
    let mut labels = row.all_labels();
    labels.push(label.into());
    let connections = st.store.effective_connections().await?;
    // The realm's rules, then root's (setting_for merges them).
    let routes: Vec<api::Route> =
        serde_json::from_str(&st.store.setting_for(crate::sessions::ROUTES, &row.realm).await?.unwrap_or_default()).unwrap_or_default();
    for r in routes.iter().filter(|r| r.enabled && r.applies_to.iter().any(|l| l.trim() == label)) {
        // Its task: labels are the tasks it serves, any of them (a rule for
        // task:suggest and task:name serves both); the rest must all match
        // the session.
        let rest: Vec<String> = r.applies_to.iter().filter(|l| !l.trim().starts_with("task:")).cloned().collect();
        if !api::labels::applies(&rest, &labels) {
            continue;
        }
        let want = r.connection.trim();
        let connection = if want.is_empty() {
            Some(row.connection_id.clone())
        } else {
            connections
                .iter()
                .find(|c| (c.id == want || c.name == want) && crate::realms::available(&c.realms, &row.realm))
                .map(|c| c.id.clone())
        };
        // Not Claude Code: these calls come after every turn, and would
        // spend the Claude plan's limits. The next rule, or the fallback, does.
        let one_off = |id: &str| connections.iter().find(|c| c.id == id).is_none_or(|c| c.kind != "claude_code");
        if let Some(c) = connection.filter(|c| one_off(c)) {
            return Ok(Some((c, r.model.trim().to_owned())));
        }
    }
    Ok(None)
}

/// The last exchanges, as the model reads them: your messages, the agent's
/// final words, and which tools it used (never their output).
pub(crate) async fn exchanges(st: &HeadState, session_id: &str, last_seq: u64) -> anyhow::Result<String> {
    // A rewind after last_seq can withdraw text within it. Project the
    // complete log before selecting recent turns or their preceding input.
    let events = st.store.effective_events(session_id).await?;
    let mut turns: Vec<String> = Vec::new();
    let mut end = events.partition_point(|e| e.seq <= last_seq);
    let mut size = 0;
    while end > 0 && turns.len() < 3 {
        let turn = events[..end].iter().rposition(|e| matches!(e.kind, Some(session_event::Kind::TurnStarted(_))));
        // Inputs can precede TurnStarted. Keep them with that turn rather
        // than borrowing a raw event before it (or counting it twice).
        let start = turn.map_or(0, |turn| {
            events[..turn]
                .iter()
                .rposition(|e| matches!(e.kind, Some(session_event::Kind::TurnStarted(_) | session_event::Kind::TurnEnded(_))))
                .map_or(0, |i| i + 1)
        });
        let mut you = Vec::new();
        let mut said = String::new();
        let mut tools: Vec<String> = Vec::new();
        for e in &events[start..end] {
            match &e.kind {
                // Yours, not another session's agent's.
                Some(session_event::Kind::User(u)) if u.from_session_id.is_empty() => you.push(u.text.trim().to_owned()),
                Some(session_event::Kind::Assistant(a)) => {
                    let text: String = a
                        .blocks
                        .iter()
                        .filter_map(|b| match &b.block {
                            Some(content_block::Block::Text(t)) => Some(t.as_str()),
                            _ => None,
                        })
                        .collect();
                    if !text.trim().is_empty() {
                        said = text.trim().to_owned();
                    }
                }
                Some(session_event::Kind::ToolResult(t)) => {
                    tools.push(if t.is_error { format!("{} (failed)", t.tool) } else { t.tool.clone() })
                }
                _ => {}
            }
        }
        let mut t = String::new();
        for y in you.iter().filter(|y| !y.is_empty()) {
            t.push_str(&format!("User: {y}\n"));
        }
        if !tools.is_empty() {
            t.push_str(&format!("(The agent used: {})\n", tools.join(", ")));
        }
        if !said.is_empty() {
            t.push_str(&format!("Agent: {said}\n"));
        }
        size += t.len();
        if size > MAX_INPUT_CHARS && !turns.is_empty() {
            break;
        }
        turns.push(t);
        end = start;
    }
    turns.reverse();
    let all = turns.join("\n");
    // The newest is kept whole; older text gives way.
    Ok(if all.len() > MAX_INPUT_CHARS { all[all.len() - MAX_INPUT_CHARS..].to_owned() } else { all })
}

async fn make(st: &HeadState, row: &crate::store::SessionRow, for_seq: i64) -> anyhow::Result<String> {
    let template = crate::prompts::get(st, "session.suggest", &row.realm).await;
    let labels = row.all_labels().join(", ");
    let prompt = api::prompts::fill(
        &template,
        &[("title", &row.title), ("labels", &labels), ("exchanges", &exchanges(st, &row.id, for_seq as u64).await?)],
    );
    let (connection, model) = model_for(st, row, ROUTE_LABEL).await?;
    let kind = st.store.effective_connection(&connection).await?.map(|c| c.kind);
    anyhow::ensure!(
        kind.as_deref() != Some("claude_code"),
        "a Claude Code session needs a {ROUTE_LABEL} rule with an API connection (Settings → Model routing)"
    );
    let origin = c6_llm::activity::Origin {
        what: "suggestion".into(),
        about: row.title.clone(),
        connection: connection.clone(),
        realm: row.realm.clone(),
        via: String::new(),
    };
    let client = crate::pools::client(st, &connection, &row.realm, origin).await?;
    let req = ModelRequest {
        model: model.clone(),
        system: String::new(),
        messages: vec![Message { role: Role::User, blocks: vec![Block::Text(prompt)] }],
        tools: Vec::new(),
        // Room for a thinking model's reasoning; the answer is cut to a line.
        max_output_tokens: Some(1024),
        cache_key: None,
        effort: Some("low".into()),
        web_search: false,
        json: false,
    };
    let mut stream = client.stream(&req).await?;
    let mut acc = Accumulator::default();
    while let Some(ev) = stream.next().await {
        acc.push(&ev?);
    }
    let usage = acc.usage;
    let connection = acc.account.take().map(|a| a.resolved_connection_id).filter(|id| !id.is_empty()).unwrap_or(connection);
    let msg = acc.finish(true);
    // Its tokens count toward the session (a row of its own, below zero).
    sqlx::query(
        "INSERT OR REPLACE INTO usage (session_id, seq, ts, connection_id, model, input, output, cache_read, cache_write, realm) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&row.id)
    .bind(-for_seq.max(1))
    .bind(now_ms())
    .bind(&connection)
    .bind(&model)
    .bind(usage.input_tokens as i64)
    .bind(usage.output_tokens as i64)
    .bind(usage.cache_read_tokens as i64)
    .bind(usage.cache_write_tokens as i64)
    .bind(&row.realm)
    .execute(&st.store.pool)
    .await?;
    let text: String = msg.blocks.iter().filter_map(Block::text).collect();
    // No text at all (it spent its tokens thinking) is a failure, tried
    // again next time; "-" is an answer: no clear next step.
    anyhow::ensure!(!text.trim().is_empty(), "{model} gave no answer");
    Ok(clean(&text))
}

/// One line, as you'd type it; empty when the model saw no clear next step.
fn clean(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let line = line.trim_start_matches("User:").trim_start_matches("You:").trim();
    let line = line.trim_matches(|c| matches!(c, '"' | '“' | '”' | '\'' | '`')).trim();
    if line.is_empty() || line == "-" || line == "—" {
        return String::new();
    }
    line.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn head_tasks_record_usage_for_the_account_behind_an_alias() {
        use serde_json::json;

        let (_dir, head, mock, _id) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let target = st.store.connection("api").await.unwrap().unwrap();
        let alias = crate::store::ConnectionRow { id: "alias".into(), name: "stable".into(), kind: "alias".into(), ..target };
        crate::aliases::create(&st.store, &alias, "api", "test").await.unwrap();
        let routes = json!([{"name": "alias", "connection": "stable", "applies_to": [ROUTE_LABEL], "model": "test", "enabled": true}]);
        st.store.set_setting(crate::sessions::ROUTES, &routes.to_string()).await.unwrap();
        let row = st.store.session("session").await.unwrap().unwrap();

        mock.push(c6_testkit::Reply::Text("Follow up".into()));
        assert_eq!(make(st, &row, 1).await.unwrap(), "Follow up");
        mock.push(c6_testkit::Reply::Text("Catch up".into()));
        assert_eq!(crate::catchup::ask(st, &row, ROUTE_LABEL, "catchup", "Context".into(), 1024).await.unwrap(), "Catch up");
        mock.push(c6_testkit::Reply::Text(r#"{"note":"Done"}"#.into()));
        assert_eq!(
            crate::work::ask_as(st, &row.realm, ("alias".into(), "test".into()), "work", "note", "Work", "Summarize".into()).await.unwrap(),
            json!({"note": "Done"})
        );

        let accounted: Vec<String> =
            sqlx::query_scalar("SELECT connection_id FROM usage WHERE session_id IN ('session', 'work:note') AND seq < 0")
                .fetch_all(&st.store.pool)
                .await
                .unwrap();
        assert_eq!(accounted, ["api", "api", "api"]);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn exchanges_project_rewinds_before_selecting_turns_or_a_cutoff() {
        let (_dir, head, _mock, _id) = crate::work::tests::routing_fixture().await;
        let events = crate::store::tests::rewind_history();
        crate::store::tests::insert_events(&head.state.store, "session", &events).await;
        let text = exchanges(&head.state, "session", 19).await.unwrap();
        assert!(text.contains("KEEP_ANSWER"), "{text}");
        assert!(text.contains("KEEP_REPLACEMENT_ANSWER"), "{text}");
        assert_eq!(text.matches("User: KEEP original user question").count(), 1, "{text}");
        assert_eq!(text.matches("User: KEEP replacement user question").count(), 1, "{text}");
        assert!(!text.contains("PRIVATE"), "{text}");
        assert!(!text.contains("DROP"), "{text}");
        // The withdrawing marker lies after the requested historical cutoff.
        let earlier = exchanges(&head.state, "session", 11).await.unwrap();
        assert!(earlier.contains("KEEP_ANSWER"), "{earlier}");
        assert!(!earlier.contains("PRIVATE"), "{earlier}");
        assert!(!earlier.contains("replacement"), "{earlier}");
        head.shutdown().await.unwrap();
    }

    #[test]
    fn cleans_the_answer() {
        assert_eq!(clean("\n\"Run the tests again\"\nbecause…"), "Run the tests again");
        assert_eq!(clean("User: commit this"), "commit this");
        assert_eq!(clean(" - "), "");
        assert_eq!(clean(""), "");
        assert_eq!(clean(&"x".repeat(500)).len(), 200);
    }
}
