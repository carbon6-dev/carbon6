//! Durable head evidence. Writers take the source transaction's connection;
//! callers must roll back on error. No network operations in these paths.

use anyhow::{Result, ensure};
use sqlx::{FromRow, SqliteConnection, SqlitePool};

pub(crate) mod cards;
pub(crate) mod exact;
pub(crate) mod handoffs;
pub(crate) mod legacy;
pub(crate) mod outbox;
pub(crate) mod phases;
pub(crate) mod reads;
pub(crate) mod ticks;
pub(crate) mod waits;

/// Internal parity reader, not an authorization boundary. Only exact owner
/// and waiter matches; never traverses hidden children or resolves refs.
#[derive(Debug, FromRow)]
pub struct OpenObligation {
    pub id: String,
    pub kind: String,
    pub state: String,
    pub state_since: i64,
    pub deadline_at: Option<i64>,
    pub budget_basis: String,
    pub episode: i64,
    pub escalation_level: i64,
    pub revision: i64,
    pub legacy_reported: bool,
}

pub async fn open_for_session(pool: &SqlitePool, realm: &str, session: &str) -> Result<Vec<OpenObligation>> {
    Ok(sqlx::query_as(
        "SELECT id,kind,state,state_since,deadline_at,budget_basis,episode,escalation_level,revision,\
         EXISTS(SELECT 1 FROM obligation_events e WHERE e.obligation_id=o.id AND source_event='legacy:reported') AS legacy_reported \
         FROM obligations o WHERE realm=?1 AND disposition IS NULL AND state NOT IN ('acknowledged','abandoned') AND \
         (owner_session_id=?2 OR (waiter_type='session' AND waiter_id=?2)) \
         ORDER BY escalation_level>0 DESC,deadline_at IS NULL,deadline_at,state_since,id",
    )
    .bind(realm)
    .bind(session)
    .fetch_all(pool)
    .await?)
}

#[derive(Debug, FromRow)]
pub struct PrincipleRecall {
    pub id: String,
    pub owner_session_id: String,
    pub owner_epoch: i64,
    pub waiter_id: String,
    pub state: String,
    pub delivered_at: Option<i64>,
    pub acknowledged_at: Option<i64>,
    pub delivery_ref: Option<String>,
    pub receipt_ref: Option<String>,
}

/// Version is the immutable, fully qualified principle-version ID, not
/// the ordinal alone. A rerun observes the original waiter and receipt.
pub async fn create_principle_recall(
    tx: &mut SqliteConnection,
    realm: &str,
    version: &str,
    session: &str,
    run: &str,
    now: i64,
) -> Result<PrincipleRecall> {
    ensure!(!version.is_empty() && !run.is_empty(), "missing recall identity");
    sqlx::query(
        "WITH policy(ms) AS (SELECT coalesce((SELECT CAST(value AS INTEGER) FROM settings \
         WHERE key = 'obligations.receipt_ms@' || ?1 AND CAST(value AS INTEGER) > 0),120000)) \
         INSERT INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,\
         subject_refs,created_at,state_since,budget_basis,budget_ms,deadline_at) \
         SELECT realm,'principle_recall',json_array(?2,id),id,agent,ownership_epoch,'recall_run',?4,\
         json_object('principle_version',?2),?5,?5,'receipt',ms,?5+ms FROM sessions,policy WHERE realm=?1 AND id=?3 \
         ON CONFLICT(realm,kind,idempotency_key) DO NOTHING",
    )
    .bind(realm)
    .bind(version)
    .bind(session)
    .bind(run)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    principle_recall(tx, realm, version, session).await?.ok_or_else(|| anyhow::anyhow!("no durable recall destination"))
}

pub async fn principle_recall(tx: &mut SqliteConnection, realm: &str, version: &str, session: &str) -> Result<Option<PrincipleRecall>> {
    Ok(sqlx::query_as(
        "SELECT o.id,owner_session_id,owner_epoch,waiter_id,state,delivered_at,acknowledged_at,\
         d.evidence_ref AS delivery_ref,a.evidence_ref AS receipt_ref FROM obligations o \
         LEFT JOIN obligation_events d ON d.obligation_id=o.id AND d.source_event='recall:delivered' \
         LEFT JOIN obligation_events a ON a.obligation_id=o.id AND a.source_event='recall:acknowledged' \
         WHERE realm=? AND kind='principle_recall' AND idempotency_key=json_array(?,?)",
    )
    .bind(realm)
    .bind(version)
    .bind(session)
    .fetch_optional(tx)
    .await?)
}

/// Only for trusted, committed destination evidence. The caller authenticates
/// live connection and worker; here we fence session, realm and placement.
/// Acknowledgment proves delivery too, but not an earlier execution start.
#[allow(clippy::too_many_arguments)]
pub async fn record_principle_recall(
    tx: &mut SqliteConnection,
    realm: &str,
    id: &str,
    session: &str,
    epoch: i64,
    receipt_ref: &str,
    acknowledged: bool,
    now: i64,
) -> Result<()> {
    ensure!(!receipt_ref.trim().is_empty(), "missing recall receipt");
    let (state, revision): (String, i64) = sqlx::query_as(
        "SELECT o.state,o.revision FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm \
         WHERE o.realm=? AND o.id=? AND o.kind='principle_recall' AND s.id=? AND o.owner_epoch=? \
         AND s.ownership_epoch=o.owner_epoch AND o.state!='abandoned'",
    )
    .bind(realm)
    .bind(id)
    .bind(session)
    .bind(epoch)
    .fetch_one(&mut *tx)
    .await?;
    if state == "acknowledged" || (!acknowledged && state == "delivered") {
        let prior: String = sqlx::query_scalar("SELECT evidence_ref FROM obligation_events WHERE obligation_id=? AND source_event=?")
            .bind(id)
            .bind(if acknowledged { "recall:acknowledged" } else { "recall:delivered" })
            .fetch_one(tx)
            .await?;
        ensure!(prior == receipt_ref, "conflicting recall receipt");
        return Ok(());
    }
    let changed = sqlx::query(
        "UPDATE obligations SET state=CASE WHEN ?1 THEN 'acknowledged' ELSE 'delivered' END, \
         finished_at=coalesce(finished_at,?2),outcome='notice',delivered_at=coalesce(delivered_at,?2),\
         acknowledged_at=CASE WHEN ?1 THEN ?2 END,state_since=?2,deadline_at=CASE WHEN NOT ?1 THEN ?2+budget_ms END,\
         revision=revision+1,escalation_level=0,next_action_at=NULL WHERE id=?3 AND revision=?4",
    )
    .bind(acknowledged)
    .bind(now)
    .bind(id)
    .bind(revision)
    .execute(&mut *tx)
    .await?;
    ensure!(changed.rows_affected() == 1, "stale recall revision");
    for stage in ["finished", "delivered", "acknowledged"] {
        if (stage == "acknowledged" && !acknowledged) || (stage != "acknowledged" && state == "delivered") {
            continue;
        }
        sqlx::query("INSERT INTO obligation_events VALUES(?, 'recall:' || ?, ?, ?, ?)")
            .bind(id)
            .bind(stage)
            .bind(stage)
            .bind(now)
            .bind(receipt_ref)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

pub(crate) async fn command(tx: &mut SqliteConnection, id: &str, data: &[u8], imported: Option<i64>) -> Result<()> {
    use c6_proto::session_command::Kind;
    let Ok(cmd) = c6_proto::decode_stored_command(data) else { return Ok(()) };
    let (action, executable) = match cmd.kind {
        Some(Kind::Create(_)) => ("create", true),
        // A delegated input already owes its caller a report. Notices are
        // not user requests and may never have an execution receipt.
        Some(Kind::Input(input)) if input.delegated_by.is_empty() && input.from_session_id.is_empty() => {
            ("input", !input.text.trim_start().starts_with('/'))
        }
        _ => return Ok(()),
    };
    sqlx::query(
        "INSERT INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,\
         subject_refs,created_at,state_since,budget_basis,import_grace_until,exact_capable) \
         SELECT s.realm,'command',c.id,s.id,s.agent,s.ownership_epoch,'session',s.id,json_object('command',c.id,'action',?),\
         c.created_at,c.created_at,CASE WHEN c.state='held' THEN 'held' ELSE 'exact_start_unavailable' END,?,\
         ? AND coalesce((SELECT capable FROM obligation_workers WHERE worker_id=s.worker_id),0) \
         FROM commands c JOIN sessions s ON s.id=c.session_id WHERE c.id=? AND c.state IN ('pending','held') \
         ON CONFLICT(realm,kind,idempotency_key) DO NOTHING",
    )
    .bind(action)
    .bind(imported)
    .bind(executable && imported.is_none())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    exact::eligible(tx, c6_core::now_ms()).await?;
    Ok(())
}

/// A cursor and its inserts commit together. Only pre-migration rows need
/// scanning; a completed source has no cursor on subsequent head starts.
pub(crate) async fn backfill(pool: &SqlitePool, now: i64) -> Result<()> {
    loop {
        let mut tx = pool.begin().await?;
        let Some((source, cursor)) = sqlx::query_as::<_, (String, i64)>("SELECT source,cursor_id FROM obligations_backfill LIMIT 1")
            .fetch_optional(&mut *tx)
            .await?
        else {
            return Ok(());
        };
        let grace: i64 = sqlx::query_scalar("SELECT coalesce((SELECT CAST(value AS INTEGER) FROM settings WHERE key='obligations.import_grace_ms' AND CAST(value AS INTEGER)>0),1800000)")
            .fetch_one(&mut *tx).await?;
        let until = now.saturating_add(grace);
        let next = match source.as_str() {
            "commands" => {
                let rows: Vec<(i64, String, Vec<u8>)> =
                    sqlx::query_as("SELECT seq,id,data FROM commands WHERE seq>? AND state IN ('pending','held') ORDER BY seq LIMIT 64")
                        .bind(cursor)
                        .fetch_all(&mut *tx)
                        .await?;
                for (_, id, data) in &rows {
                    command(&mut tx, id, data, Some(until)).await?;
                }
                rows.last().map(|r| r.0)
            }
            "delegations" => {
                let end: Option<i64> = sqlx::query_scalar(
                    "SELECT max(cursor_id) FROM (SELECT cursor_id FROM obligation_waits WHERE cursor_id>? ORDER BY cursor_id LIMIT 64)",
                )
                .bind(cursor)
                .fetch_one(&mut *tx)
                .await?;
                sqlx::query("INSERT OR IGNORE INTO obligation_delegation_keys SELECT command_id,source_id FROM obligation_waits WHERE cursor_id>? AND cursor_id<=?")
                    .bind(cursor).bind(end).execute(&mut *tx).await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,\
                     subject_refs,created_at,state_since,budget_basis,import_grace_until) \
                     SELECT realm,'subagent',source_id,child_id,role,epoch,'session',parent_id,json_object('input',source_id,'call',call_id),\
                     created_at,created_at,'legacy_report',? FROM obligation_waits WHERE cursor_id>? AND cursor_id<=?",
                ).bind(until).bind(cursor).bind(end).execute(&mut *tx).await?;
                end
            }
            "decisions" => {
                let end: Option<i64> = sqlx::query_scalar(
                    "SELECT max(id) FROM (SELECT id FROM decisions WHERE id>? AND state IN ('open','snoozed') ORDER BY id LIMIT 64)",
                )
                .bind(cursor)
                .fetch_one(&mut *tx)
                .await?;
                sqlx::query(
                    "INSERT OR IGNORE INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,\
                     subject_refs,created_at,state_since,budget_basis,deadline_at,state,started_at,import_grace_until) \
                     SELECT d.realm,'decision',CAST(d.id AS TEXT),s.id,s.agent,s.ownership_epoch,\
                     CASE WHEN s.id IS NULL THEN 'user' ELSE 'session' END,coalesce(s.id,'user'),json_object('decision',d.id),\
                     d.created_at,d.created_at,'card',d.deadline,'started',d.created_at,? FROM decisions d \
                     LEFT JOIN sessions s ON s.realm=d.realm AND s.id=json_extract(d.context,'$.session') \
                     WHERE d.state IN ('open','snoozed') AND d.id>? AND d.id<=?",
                ).bind(until).bind(cursor).bind(end).execute(&mut *tx).await?;
                end
            }
            _ => anyhow::bail!("unknown obligation backfill source"),
        };
        if let Some(next) = next {
            sqlx::query("UPDATE obligations_backfill SET cursor_id=? WHERE source=?").bind(next).bind(source).execute(&mut *tx).await?;
        } else {
            sqlx::query("DELETE FROM obligations_backfill WHERE source=?").bind(source).execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }
}
