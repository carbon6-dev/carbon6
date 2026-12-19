//! Compatibility evidence only. Never dispatch, cancel, or write exact receipts.
use anyhow::Result;
use sqlx::{SqliteConnection, SqlitePool};

// notice_holds.consumed is written by User, not NoticeQueued. A User can
// precede execution: for a report require an actual turn boundary as well.
pub(crate) async fn settle(tx: &mut SqliteConnection, session: Option<&str>, now: i64) -> Result<usize> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT o.id,o.kind,o.idempotency_key FROM obligations o
         JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch
         JOIN commands c ON c.id=o.idempotency_key AND c.session_id=s.id AND c.ownership_epoch=s.ownership_epoch
         JOIN notice_holds n ON n.session_id=s.id AND n.command_id=c.id AND n.consumed=1
         WHERE o.exact_capable=0 AND o.disposition IS NULL AND o.state NOT IN ('acknowledged','abandoned')
           AND o.kind='command' AND (?1 IS NULL OR s.id=?1) AND c.state!='held'
           AND ((c.state='done' AND s.status!='running') OR EXISTS(SELECT 1 FROM obligation_events e
             WHERE e.obligation_id=o.id AND e.source_event='legacy:turn_end'))
         UNION
         SELECT o.id,o.kind,coalesce(l.report_id,b.command_id,o.idempotency_key) FROM obligations o
         JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch
         JOIN sessions p ON p.id=o.waiter_id AND p.realm=o.realm AND s.parent_id=p.id
         LEFT JOIN obligation_delegation_keys k ON k.source_id=o.idempotency_key
         LEFT JOIN remote_delegations d ON d.command_id=coalesce(k.command_id,o.idempotency_key) AND d.child_id=s.id AND d.parent_id=p.id
         LEFT JOIN obligation_report_links l ON l.child_id=s.id AND l.source_id=o.idempotency_key AND l.parent_id=p.id
         LEFT JOIN obligation_outbox b ON b.obligation_id=o.id AND b.intent='report' AND b.audience=p.id
         LEFT JOIN commands c ON c.id=coalesce(l.report_id,b.command_id,o.idempotency_key) AND c.session_id=p.id
         WHERE o.exact_capable=0 AND o.disposition IS NULL AND o.state NOT IN ('acknowledged','abandoned')
           AND o.kind IN ('subagent','report') AND (?1 IS NULL OR p.id=?1 OR s.id=?1)
           AND ((o.kind='subagent' AND d.state='reported' AND l.report_id IS NULL AND b.id IS NULL)
             OR l.acknowledged_seq IS NOT NULL OR b.state='acknowledged'
             OR (b.id IS NULL AND c.ownership_epoch=p.ownership_epoch AND EXISTS(SELECT 1 FROM notice_holds n
               WHERE n.session_id=p.id AND n.command_id IN (c.id,'subagent:'||c.id) AND n.consumed=1
               AND (n.event_seq IS NOT NULL OR EXISTS(SELECT 1 FROM obligation_events e
                 WHERE e.obligation_id=o.id AND e.source_event='legacy:turn_end')))))",
    )
    .bind(session)
    .fetch_all(&mut *tx)
    .await?;
    for (id, kind, source) in &rows {
        for stage in ["started", "finished", "delivered", "acknowledged"] {
            if stage == "started" && kind != "command" {
                continue;
            }
            sqlx::query(
                "INSERT OR IGNORE INTO obligation_events SELECT ?1,'legacy:'||?2,?2,?3,?4
                WHERE NOT EXISTS(SELECT 1 FROM obligation_events WHERE obligation_id=?1 AND source_event='exact:'||?2)",
            )
            .bind(id)
            .bind(stage)
            .bind(now)
            .bind(source)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE obligations SET state='acknowledged',state_since=?1,revision=revision+1,
            started_at=CASE WHEN kind='command' THEN coalesce(started_at,?1) ELSE started_at END,
            finished_at=coalesce(finished_at,?1),delivered_at=coalesce(delivered_at,?1),acknowledged_at=?1,
            deadline_at=NULL,next_action_at=NULL,escalation_level=0 WHERE id=?2 AND state!='acknowledged'",
        )
        .bind(now)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE obligation_outbox SET state='acknowledged',deadline_at=NULL,next_action_at=NULL,lease_until=NULL
            WHERE obligation_id=? AND intent='report'",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    Ok(rows.len())
}

pub(crate) async fn turn_end(tx: &mut SqliteConnection, session: &str, now: i64, seq: u64) -> Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO obligation_events
        SELECT o.id,'legacy:turn_end','turn_end',?2,?3 FROM obligations o
        JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch
        LEFT JOIN obligation_report_links l ON l.child_id=s.id AND l.source_id=o.idempotency_key AND l.parent_id=?1
        JOIN notice_holds n ON n.session_id=?1 AND n.consumed=1 AND n.command_id IN
          (coalesce(l.report_id,o.idempotency_key),'subagent:'||coalesce(l.report_id,o.idempotency_key))
        WHERE o.waiter_id=?1 AND o.kind IN ('command','subagent','report') AND o.exact_capable=0
          AND o.disposition IS NULL AND o.state NOT IN ('acknowledged','abandoned')",
    )
    .bind(session)
    .bind(now)
    .bind(format!("journal:{session}:{seq}"))
    .execute(tx)
    .await?;
    Ok(())
}

// A session may already be running another turn during the upgrade. Match
// each User to a later boundary in journal order, not wall-clock order.
async fn recover_boundaries(tx: &mut SqliteConnection, now: i64) -> Result<()> {
    use c6_proto::{SessionEvent, session_event::Kind};
    use futures::TryStreamExt;
    use prost::Message;
    let candidates: Vec<(String,String,String)> = sqlx::query_as("SELECT o.waiter_id,o.id,coalesce(l.report_id,o.idempotency_key)
        FROM obligations o LEFT JOIN obligation_report_links l ON l.child_id=o.owner_session_id AND l.source_id=o.idempotency_key AND l.parent_id=o.waiter_id
        WHERE o.disposition IS NULL AND o.exact_capable=0 AND o.state NOT IN ('acknowledged','abandoned')
        AND o.kind IN ('command','report','subagent') AND o.waiter_type='session' AND (o.kind!='subagent' OR l.report_id IS NOT NULL)")
        .fetch_all(&mut *tx).await?;
    let mut sessions = std::collections::BTreeMap::new();
    for (session, id, input) in candidates {
        let inputs = sessions.entry(session).or_insert_with(std::collections::HashMap::new);
        inputs.entry(input).or_insert_with(Vec::new).push(id);
    }
    for (session, mut inputs) in sessions {
        let mut found = Vec::new();
        let mut end = None;
        let mut events =
            sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM events WHERE session_id=? ORDER BY seq DESC").bind(&session).fetch(&mut *tx);
        while let Some(bytes) = events.try_next().await? {
            let Ok(event) = SessionEvent::decode(bytes.as_slice()) else { continue };
            match event.kind {
                Some(Kind::TurnEnded(t)) if t.reason != c6_proto::TurnEndReason::WorkerRestarted as i32 => end = Some(event.seq),
                Some(Kind::User(u)) if u.blocked.is_empty() => {
                    if let Some(ids) = inputs.remove(&u.command_id).or_else(|| inputs.remove(u.command_id.strip_prefix("subagent:")?))
                        && let Some(seq) = end
                    {
                        found.extend(ids.into_iter().map(|id| (id, seq)));
                    }
                    if inputs.is_empty() {
                        break;
                    }
                }
                _ => {}
            }
        }
        drop(events);
        for (id, seq) in found {
            sqlx::query("INSERT OR IGNORE INTO obligation_events VALUES(?,'legacy:turn_end','turn_end',?,?)")
                .bind(id)
                .bind(now)
                .bind(format!("journal:{session}:{seq}"))
                .execute(&mut *tx)
                .await?;
        }
    }
    Ok(())
}

pub(crate) async fn cleanup(pool: &SqlitePool, now: i64) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if sqlx::query("INSERT OR IGNORE INTO obligation_cleanup VALUES(1,?)").bind(now).execute(&mut *tx).await?.rows_affected() == 0 {
        tx.commit().await?;
        return Ok(());
    }
    recover_boundaries(&mut tx, now).await?;
    let settled = settle(&mut tx, None, now).await?;
    let superseded = sqlx::query("WITH covered AS (
        SELECT o.id,row_number() OVER (PARTITION BY l.child_id,l.parent_id,l.report_id ORDER BY o.created_at DESC,o.rowid DESC) AS position
        FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch
        JOIN obligation_report_links l ON l.child_id=s.id AND l.parent_id=s.parent_id AND l.parent_id=o.waiter_id AND l.source_id=o.idempotency_key
        WHERE o.kind='subagent' AND o.disposition IS NULL AND o.state NOT IN ('acknowledged','abandoned'))
        UPDATE obligations SET disposition='superseded',state_since=?,deadline_at=NULL,next_action_at=NULL,revision=revision+1
        WHERE id IN (SELECT id FROM covered WHERE position>1) AND NOT EXISTS
          (SELECT 1 FROM obligation_outbox b WHERE b.obligation_id=obligations.id AND b.intent='report')")
        .bind(now).execute(&mut *tx).await?.rows_affected();
    let unknown = sqlx::query("UPDATE obligations AS o SET disposition='unknown',revision=revision+1,state_since=?1,
        deadline_at=NULL,next_action_at=NULL,escalation_level=0 WHERE disposition IS NULL AND state NOT IN ('acknowledged','abandoned')
        AND kind IN ('command','subagent','report','status_tick') AND EXISTS(SELECT 1 FROM sessions s
          WHERE s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch AND
          (s.archived!=0 OR (s.status IN ('failed','ended') AND s.updated_at<=?1-86400000)
           OR (o.kind='subagent' AND NOT EXISTS(SELECT 1 FROM remote_delegations d LEFT JOIN obligation_delegation_keys k ON k.command_id=d.command_id
             WHERE d.child_id=s.id AND d.parent_id=o.waiter_id AND coalesce(k.source_id,d.command_id)=o.idempotency_key)
             AND NOT EXISTS(SELECT 1 FROM obligation_report_links l WHERE l.child_id=s.id AND l.source_id=o.idempotency_key))))")
        .bind(now).execute(&mut *tx).await?.rows_affected();
    tx.commit().await?;
    tracing::info!(settled, superseded, unknown, "reconciled legacy obligations");
    Ok(())
}
