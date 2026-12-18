//! Head-owned periodic status requests. A tick and its durable worker command
//! commit together; neither task subscriptions nor worker clocks set the cadence.

use c6_api::SessionUpdates;
use c6_proto::{DelegationEnded, SessionCommand, SessionEvent, TaskNotice, content_block, session_command, session_event};
use prost::Message;
use sqlx::{Row, SqliteConnection, sqlite::SqliteRow};
use std::collections::HashMap;

use crate::store::{NewCommand, SessionRow};
use crate::{HeadState, bad_request, not_found};

fn interval(minutes: u32) -> anyhow::Result<i64> {
    if !(5..=720).contains(&minutes) {
        return Err(bad_request("periodic updates must be 5–720 minutes apart"));
    }
    Ok(i64::from(minutes) * 60_000)
}

pub(crate) fn top_level(s: &SessionRow) -> anyhow::Result<()> {
    if s.incognito {
        return Err(bad_request("periodic updates are unavailable in incognito sessions"));
    }
    if s.parent_id.is_some() || s.parent_call_id.is_some() || s.fork_seq.is_some() || s.observed || crate::watchers::is_watcher(s) {
        return Err(bad_request("periodic updates are only for top-level sessions"));
    }
    Ok(())
}

fn schedule(row: &SqliteRow) -> SessionUpdates {
    SessionUpdates {
        every_minutes: row.get::<i64, _>("every_minutes") as u32,
        next_due_at: row.get("next_due_at"),
        last_update_at: row.get("last_update_at"),
    }
}

pub(crate) async fn get(st: &HeadState, id: &str) -> anyhow::Result<Option<SessionUpdates>> {
    let row = sqlx::query("SELECT * FROM session_updates WHERE session_id = ?").bind(id).fetch_optional(st.store.pool()).await?;
    Ok(row.as_ref().map(schedule))
}

pub(crate) async fn all(st: &HeadState) -> anyhow::Result<HashMap<String, SessionUpdates>> {
    let rows = sqlx::query("SELECT * FROM session_updates").fetch_all(st.store.pool()).await?;
    Ok(rows.iter().map(|row| (row.get("session_id"), schedule(row))).collect())
}

pub(crate) async fn set(st: &HeadState, id: &str, every_minutes: u32) -> anyhow::Result<SessionUpdates> {
    let step = interval(every_minutes)?;
    top_level(&st.store.session(id).await?.ok_or_else(|| not_found("no such session"))?)?;
    let next = c6_core::now_ms() + step;
    let row = sqlx::query(
        "INSERT INTO session_updates (session_id, every_minutes, next_due_at) VALUES (?, ?, ?) \
         ON CONFLICT(session_id) DO UPDATE SET every_minutes = excluded.every_minutes, next_due_at = excluded.next_due_at RETURNING *",
    )
    .bind(id)
    .bind(i64::from(every_minutes))
    .bind(next)
    .fetch_one(st.store.pool())
    .await?;
    st.registry.bump();
    Ok(schedule(&row))
}

pub(crate) async fn clear(st: &HeadState, id: &str) -> anyhow::Result<()> {
    top_level(&st.store.session(id).await?.ok_or_else(|| not_found("no such session"))?)?;
    sqlx::query("DELETE FROM session_updates WHERE session_id = ?").bind(id).execute(st.store.pool()).await?;
    st.registry.bump();
    Ok(())
}

fn next_tick(now: i64, step: i64, last_message: Option<i64>) -> (i64, bool) {
    let skip = last_message.is_some_and(|ts| ts > now.saturating_sub(step / 2) && ts <= now);
    (now.saturating_add(step), !skip)
}

fn command_id(id: &str, now: i64) -> String {
    format!("status-update:{id}:{now}")
}

async fn last_message(tx: &mut SqliteConnection, id: &str, now: i64, step: i64) -> anyhow::Result<Option<i64>> {
    let rows = sqlx::query("SELECT data, ts FROM events WHERE session_id = ? AND ts > ? AND ts <= ? ORDER BY seq DESC")
        .bind(id)
        .bind(now.saturating_sub(step / 2))
        .bind(now)
        .fetch_all(tx)
        .await?;
    for row in rows {
        let event = SessionEvent::decode(row.get::<Vec<u8>, _>("data").as_slice())?;
        if let Some(session_event::Kind::Assistant(a)) = event.kind
            && a.blocks.iter().any(
                |b| matches!(&b.block, Some(content_block::Block::Text(t) | content_block::Block::Narration(t)) if !t.trim().is_empty()),
            )
        {
            return Ok(Some(row.get("ts")));
        }
    }
    Ok(None)
}

/// The production sweep and deterministic tests supply their own observation time.
pub async fn sweep(st: &HeadState, now: i64) -> anyhow::Result<()> {
    if st.shutdown.is_cancelled() {
        return Ok(());
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT u.session_id FROM session_updates u JOIN sessions s ON s.id = u.session_id \
         WHERE u.next_due_at <= ? AND s.archived = 0 AND s.observed = 0 AND s.parent_call_id IS NULL \
         AND s.status IN ('idle', 'waiting', 'running')",
    )
    .bind(now)
    .fetch_all(st.store.pool())
    .await?;
    for id in ids {
        if let Err(error) = tick(st, &id, now).await {
            tracing::warn!(session = %id, "queueing a periodic status update: {error:#}");
        }
    }
    Ok(())
}

async fn tick(st: &HeadState, id: &str, now: i64) -> anyhow::Result<()> {
    let Some(s) = st.store.session(id).await? else { return Ok(()) };
    top_level(&s)?;
    let worker = s.worker_id.parse()?;
    let text = crate::prompts::get(st, "session.status_update", &s.realm).await;
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let Some(row) = sqlx::query(
        "SELECT u.* FROM session_updates u JOIN sessions s ON s.id = u.session_id \
         WHERE u.session_id = ? AND u.next_due_at <= ? AND s.archived = 0 AND s.worker_id = ? \
         AND s.status IN ('idle', 'waiting', 'running')",
    )
    .bind(id)
    .bind(now)
    .bind(&s.worker_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    let before = schedule(&row);
    // Don't stack tick commands when the worker can't take one already sent.
    if let Some(last) = before.last_update_at
        && sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM commands WHERE id = ? AND state IN ('pending', 'held'))")
            .bind(command_id(id, last))
            .fetch_one(&mut *tx)
            .await?
    {
        return Ok(());
    }
    let step = interval(before.every_minutes)?;
    let (next, fire) = next_tick(now, step, last_message(&mut tx, id, now, step).await?);
    if fire {
        let cmd_id = command_id(id, now);
        // Capture before registering this occurrence so the tick cannot count
        // itself. The persisted snapshot is the status authority; a model may
        // add narrative, but cannot settle anything by claiming progress.
        let (snapshot, snapshot_scope) = crate::obligations::reads::snapshot(st, &mut tx, &s.realm, id, now).await?;
        // Use the durable report transport, but not a child completion or
        // ordinary user message (either can settle existing waits).
        let cmd = SessionCommand {
            command_id: cmd_id.clone(),
            session_id: id.to_owned(),
            ownership_epoch: 0,
            kind: Some(session_command::Kind::DelegationEnded(DelegationEnded {
                child_session_id: cmd_id.clone(),
                task_notice: Some(TaskNotice {
                    kind: "status_update".into(),
                    title: "Periodic status update".into(),
                    ..Default::default()
                }),
                report: format!("{snapshot}\n\nOptional narrative guidance (not status evidence):\n{text}"),
                wake: true,
                ..Default::default()
            })),
        };
        let command = NewCommand { id: &cmd_id, session_id: id, worker_id: worker, data: cmd.encode_to_vec(), text: None };
        crate::store::insert_command(&mut tx, &command, false).await?;
        crate::obligations::ticks::register(&mut tx, id, &cmd_id, now).await?;
        crate::obligations::ticks::publish(&mut tx, id, &cmd_id, &snapshot, &snapshot_scope, now).await?;
    }
    sqlx::query("UPDATE session_updates SET next_due_at = ?, last_update_at = ? WHERE session_id = ?")
        .bind(next)
        .bind(if fire { Some(now) } else { before.last_update_at })
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if fire {
        st.registry.deliver(worker);
    }
    st.registry.bump();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{interval, last_message, next_tick};
    use c6_proto::{AssistantMessage, ContentBlock, SessionEvent, content_block, session_event};
    use prost::Message;
    use sqlx::{Connection, SqliteConnection};

    #[tokio::test]
    async fn only_a_fired_tick_admits_one_occurrence_and_pending_tick_does_not_stack() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        let worker = c6_core::WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id=? WHERE id='session'").bind(worker.to_string()).execute(st.store.pool()).await.unwrap();
        let schedule = super::set(st, "session", 5).await.unwrap();
        let count = || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM obligations WHERE kind='status_tick'");
        assert_eq!(count().fetch_one(st.store.pool()).await.unwrap(), 0, "a schedule is not an occurrence");
        let now = schedule.next_due_at;
        super::tick(st, "session", now).await.unwrap();
        super::tick(st, "session", now).await.unwrap();
        super::tick(st, "session", now + 300000).await.unwrap();
        assert_eq!(count().fetch_one(st.store.pool()).await.unwrap(), 1);
        let command = super::command_id("session", now);
        let evidence: (String, bool, bool) = sqlx::query_as(
            "SELECT state,started_at IS NULL,finished_at IS NULL FROM obligations WHERE kind='status_tick' AND idempotency_key=?",
        )
        .bind(&command)
        .fetch_one(st.store.pool())
        .await
        .unwrap();
        assert_eq!(evidence, ("acknowledged".into(), true, false));
        let snapshot: String =
            sqlx::query_scalar("SELECT json_extract(subject_refs,'$.snapshot') FROM obligations WHERE idempotency_key=?")
                .bind(&command)
                .fetch_one(st.store.pool())
                .await
                .unwrap();
        assert!(snapshot.contains("head evidence"));
        assert!(!snapshot.contains(&command), "the occurrence cannot include itself");
        // After transport acceptance a recent public reply suppresses the next
        // due occurrence. No speculative future promise is left behind.
        sqlx::query("UPDATE commands SET state='done' WHERE id=?").bind(command).execute(st.store.pool()).await.unwrap();
        let event = SessionEvent {
            seq: 1,
            ts_ms: now + 299999,
            kind: Some(session_event::Kind::Assistant(AssistantMessage {
                blocks: vec![ContentBlock { block: Some(content_block::Block::Text("A current update".into())), ..Default::default() }],
                ..Default::default()
            })),
        };
        st.store.ingest(worker, "session", &[event]).await.unwrap();
        super::tick(st, "session", now + 300000).await.unwrap();
        assert_eq!(count().fetch_one(st.store.pool()).await.unwrap(), 1);
        let after = super::get(st, "session").await.unwrap().unwrap();
        assert_eq!(after.next_due_at, now + 600000);
        assert_eq!(after.last_update_at, Some(now));
    }

    #[tokio::test]
    async fn recent_reply_text_or_narration_skips_a_tick_but_private_thinking_does_not() {
        // Only the persisted event projection this read consumes; no worker or
        // alternate skip algorithm. Check protobuf decoding and the SQL window.
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE events (session_id TEXT, seq INTEGER, ts INTEGER, data BLOB)").execute(&mut db).await.unwrap();
        let now = 900_000;
        let step = interval(5).unwrap();
        for (i, block, ts, expected) in [
            (0, content_block::Block::Text("A reply".into()), 800_000, Some(800_000)),
            (1, content_block::Block::Narration("A narration-only reply".into()), 800_000, Some(800_000)),
            (2, content_block::Block::Thinking("Private reasoning".into()), 800_000, None),
            (3, content_block::Block::Text(" \n".into()), 800_000, None),
            (4, content_block::Block::Narration(" \n".into()), 800_000, None),
            (5, content_block::Block::Text("An old reply".into()), 750_000, None),
        ] {
            let id = format!("synthetic-{i}");
            let event = SessionEvent {
                kind: Some(session_event::Kind::Assistant(AssistantMessage {
                    blocks: vec![ContentBlock { block: Some(block), ..Default::default() }],
                    ..Default::default()
                })),
                ..Default::default()
            };
            sqlx::query("INSERT INTO events (session_id, seq, ts, data) VALUES (?, 1, ?, ?)")
                .bind(&id)
                .bind(ts)
                .bind(event.encode_to_vec())
                .execute(&mut db)
                .await
                .unwrap();
            let recent = last_message(&mut db, &id, now, step).await.unwrap();
            assert_eq!(recent, expected);
            assert_eq!(next_tick(now, step, recent).1, expected.is_none());
        }
    }

    #[test]
    fn interval_bounds() {
        assert!(interval(4).is_err());
        assert_eq!(interval(5).unwrap(), 300_000);
        assert_eq!(interval(720).unwrap(), 43_200_000);
        assert!(interval(721).is_err());
    }

    #[test]
    fn skips_only_recent_messages_and_restarts_the_clock_at_the_tick() {
        let step = interval(5).unwrap();
        let fired = 900_030;
        assert_eq!(next_tick(fired, step, None), (1_200_030, true));
        assert_eq!(next_tick(fired, step, Some(fired - step / 2 + 1)), (1_200_030, false));
        assert_eq!(next_tick(fired, step, Some(fired - step / 2)), (1_200_030, true));
        assert_eq!(next_tick(fired, step, Some(fired + 1)), (1_200_030, true));
    }
}
