//! An actual scheduled wake is one occurrence. Schedule configuration is not
//! an obligation, and a completed model turn without public output is not a
//! status report. New ticks publish a deterministic head snapshot; optional
//! model narrative is not an evidence source for that native publication.

use anyhow::Result;
use c6_proto::{SessionEvent, content_block::Block, session_event::Kind};
use sqlx::SqliteConnection;

use super::exact::advance;

pub(crate) async fn register(tx: &mut SqliteConnection, session: &str, command: &str, now: i64) -> Result<()> {
    sqlx::query(
        "INSERT INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,\
         subject_refs,created_at,state_since,budget_basis,exact_capable) \
         SELECT realm,'status_tick',?2,id,agent,ownership_epoch,'user','user',json_object('command',?2),?3,?3,\
         CASE WHEN coalesce((SELECT capable FROM obligation_workers w WHERE w.worker_id=s.worker_id),0) THEN 'scheduled_occurrence' ELSE 'legacy_status_tick' END,\
         coalesce((SELECT capable FROM obligation_workers w WHERE w.worker_id=s.worker_id),0) \
         FROM sessions s WHERE id=?1 ON CONFLICT(realm,kind,idempotency_key) DO NOTHING",
    )
    .bind(session)
    .bind(command)
    .bind(now)
    .execute(tx)
    .await?;
    Ok(())
}

pub(crate) async fn publish(tx: &mut SqliteConnection, session: &str, command: &str, snapshot: &str, scope: &str, now: i64) -> Result<()> {
    let id: Option<String> = sqlx::query_scalar("UPDATE obligations SET subject_refs=json_set(subject_refs,'$.snapshot',?,'$.snapshot_scope',json(?)) WHERE owner_session_id=? AND kind='status_tick' AND idempotency_key=? AND state NOT IN ('acknowledged','abandoned') AND json_type(subject_refs,'$.snapshot') IS NULL RETURNING id")
        .bind(snapshot).bind(scope).bind(session).bind(command).fetch_optional(&mut *tx).await?;
    let Some(id) = id else { return Ok(()) };
    let reference = format!("head:snapshot:{command}");
    // The native effect is the committed publication on the head, available
    // through the status read even without a worker/model. No execution start
    // or model-consumption receipt is fabricated.
    advance(tx, &id, "finished", now, &reference, "snapshot_published").await?;
    advance(tx, &id, "delivered", now, &reference, "").await?;
    advance(tx, &id, "acknowledged", now, &reference, "").await
}

pub(super) async fn start(tx: &mut SqliteConnection, session: &str, command: &str, now: i64, reference: &str) -> Result<()> {
    let id: Option<String> = sqlx::query_scalar(
        "SELECT id FROM obligations WHERE owner_session_id=? AND kind='status_tick' AND idempotency_key=? AND state NOT IN ('acknowledged','abandoned')",
    )
    .bind(session)
    .bind(command)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = id {
        advance(tx, &id, "started", now, reference, "").await?;
    }
    Ok(())
}

pub(super) async fn record(tx: &mut SqliteConnection, session: &str, event: &SessionEvent, now: i64) -> Result<()> {
    let (turn, reported, outcome) = match &event.kind {
        Some(Kind::Assistant(message))
            if message
                .blocks
                .iter()
                .any(|block| matches!(&block.block, Some(Block::Text(text) | Block::Narration(text)) if !text.trim().is_empty())) =>
        {
            let turn: Option<i64> = sqlx::query_scalar("SELECT turn FROM obligation_turns WHERE session_id=? AND active=1")
                .bind(session)
                .fetch_optional(&mut *tx)
                .await?;
            let Some(turn) = turn else {
                return Ok(());
            };
            (turn, true, "reported")
        }
        Some(Kind::TurnEnded(end)) => (end.turn as i64, false, "ended_without_public_report"),
        _ => return Ok(()),
    };
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT o.id FROM obligations o JOIN obligation_work_inputs w ON w.session_id=o.owner_session_id AND w.command_id=o.idempotency_key \
         WHERE o.owner_session_id=? AND o.kind='status_tick' AND w.turn=? AND o.state IN ('created','started')",
    ).bind(session).bind(turn).fetch_all(&mut *tx).await?;
    let reference = format!("journal:{session}:{}", event.seq);
    for id in ids {
        advance(tx, &id, "finished", now, &reference, outcome).await?;
        if reported {
            // Publication on the head is the native effect for a user-facing
            // report. Private thinking and mere turn completion never count.
            advance(tx, &id, "delivered", now, &reference, "").await?;
            advance(tx, &id, "acknowledged", now, &reference, "").await?;
        } else {
            sqlx::query("UPDATE obligations SET last_error='status_update_no_public_report' WHERE id=?").bind(id).execute(&mut *tx).await?;
        }
    }
    Ok(())
}
