//! Report delivery authority for newly admitted exact-capable destinations.
//! Commands remain the transport queue. Only a proven pre-append rejection
//! permits requeue; expiry, a missing receipt and a broken connection do not.
use anyhow::Result;
use c6_core::WorkerId;
use c6_proto::{CommandRejected, session_command::Kind};
use sqlx::{Row, SqliteConnection};

use crate::{HeadState, store::SessionRow};

// UNION ALL lets each due-time arm use its range index; IN deduplicates
// identities. OR/UNION can instead scan the whole historical ID index.
const DUE_REPORTS: &str = "SELECT b.*,o.realm,o.owner_session_id,o.owner_epoch,c.state AS command_state,c.worker_id,c.ownership_epoch,\
    p.worker_id AS current_worker,p.ownership_epoch AS current_epoch,w.capable \
    FROM obligation_outbox b JOIN obligations o ON o.id=b.obligation_id \
    JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
    JOIN commands c ON c.id=b.command_id JOIN sessions p ON p.id=b.audience AND p.realm=o.realm \
    LEFT JOIN obligation_workers w ON w.worker_id=p.worker_id \
    WHERE b.intent='report' AND b.state!='acknowledged' AND o.state!='abandoned' AND o.disposition IS NULL \
    AND b.id IN (\
      SELECT id FROM obligation_outbox WHERE intent='report' AND state!='acknowledged' AND next_action_at<=? \
      UNION ALL SELECT id FROM obligation_outbox WHERE intent='report' AND state!='acknowledged' AND deadline_at<=? \
      UNION ALL SELECT id FROM obligation_outbox WHERE intent='report' AND state!='acknowledged' AND lease_until<=?) \
    ORDER BY coalesce(b.next_action_at,b.deadline_at,b.lease_until),b.id LIMIT 64";

/// Called under the source/command write lock, only for a newly inserted command.
/// Capture links for both legacy and capable destinations, but never backfill
/// dispatcher authority or retroactive alerts from historical report rows.
pub(crate) async fn register(tx: &mut SqliteConnection, report: &str, inputs: &[String], now: i64) -> Result<()> {
    for input in inputs {
        super::exact::report_intent(tx, report, input).await?;
    }
    let row = sqlx::query(
        "SELECT c.data,p.id AS parent,p.realm,p.worker_id FROM commands c JOIN sessions p ON p.id=c.session_id \
         JOIN obligation_workers w ON w.worker_id=p.worker_id AND w.capable=1 WHERE c.id=?",
    )
    .bind(report)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else { return Ok(()) };
    let Some(Kind::DelegationEnded(ended)) = c6_proto::decode_stored_command(&row.get::<Vec<u8>, _>("data"))?.kind else {
        return Ok(());
    };
    // Process/control notices are not task reports. They have their own driver.
    if ended.task_notice.as_ref().is_some_and(|n| matches!(n.kind.as_str(), "obligation" | "process")) {
        return Ok(());
    }
    let parent: String = row.get("parent");
    let realm: String = row.get("realm");
    let child = sqlx::query_as::<_, SessionRow>("SELECT * FROM sessions WHERE id=? AND realm=? AND parent_id=?")
        .bind(&ended.child_session_id)
        .bind(&realm)
        .bind(&parent)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(child) = child else { return Ok(()) };
    let grace = super::exact::setting(tx, &realm, "receipt_ms", 120000, 1000, 3600000).await?;
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT o.id FROM obligation_report_links l JOIN obligations o ON o.realm=? AND o.kind='subagent' \
         AND o.owner_session_id=l.child_id AND o.idempotency_key=l.source_id \
         WHERE l.report_id=? AND l.parent_id=? AND o.state!='abandoned' AND o.disposition IS NULL ORDER BY o.created_at,o.id LIMIT 1",
    )
    .bind(&realm)
    .bind(report)
    .bind(&parent)
    .fetch_optional(&mut *tx)
    .await?;
    let id = if let Some(id) = existing {
        id
    } else {
        // A call-less outcome still owes one report, not an invented task start.
        sqlx::query(
            "INSERT OR IGNORE INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,\
             subject_refs,created_at,state_since,budget_basis) VALUES(?,'report',?,?,?,?, 'session',?,json_object('report',?),?,?,'receipt')",
        )
        .bind(&realm)
        .bind(report)
        .bind(&child.id)
        .bind(&child.agent)
        .bind(child.ownership_epoch)
        .bind(&parent)
        .bind(report)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let id: String = sqlx::query_scalar("SELECT id FROM obligations WHERE realm=? AND kind='report' AND idempotency_key=?")
            .bind(&realm)
            .bind(report)
            .fetch_one(&mut *tx)
            .await?;
        super::exact::advance(tx, &id, "finished", now, &format!("command:{report}"), &format!("turn_end:{}", ended.reason)).await?;
        id
    };
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO obligation_outbox(obligation_id,episode,audience,intent,revision,command_id,deadline_at,grace_ms) \
         SELECT id,episode,?,'report',revision,?,?,? FROM obligations WHERE id=? AND state NOT IN ('acknowledged','abandoned')",
    )
    .bind(&parent)
    .bind(report)
    .bind(now + grace)
    .bind(grace)
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    if inserted.rows_affected() > 0 {
        sqlx::query(
            "UPDATE obligations SET budget_ms=?,budget_basis='receipt',deadline_at=?,next_action_at=?,revision=revision+1 WHERE id=?",
        )
        .bind(grace)
        .bind(now + grace)
        .bind(now + grace)
        .bind(id)
        .execute(tx)
        .await?;
    }
    Ok(())
}

/// Destination journal evidence, never transport enqueue or actor receipt.
pub(crate) async fn receipt(tx: &mut SqliteConnection, session: &str, report: &str, seq: u64, now: i64, consumed: bool) -> Result<()> {
    let rows = sqlx::query(
        "SELECT b.id,b.obligation_id,b.receipt_ref,b.grace_ms,o.realm FROM obligation_outbox b JOIN obligations o ON o.id=b.obligation_id \
         JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
         JOIN sessions p ON p.id=b.audience AND p.realm=o.realm WHERE b.intent='report' AND b.audience=? \
         AND (b.command_id=? OR 'subagent:'||b.command_id=?) AND o.state!='abandoned' AND (b.state!='acknowledged' OR
            (? AND EXISTS(SELECT 1 FROM obligation_events e WHERE e.obligation_id=o.id AND e.source_event='legacy:acknowledged')
            AND NOT EXISTS(SELECT 1 FROM obligation_events e WHERE e.obligation_id=o.id AND e.source_event='exact:acknowledged')))",
    )
    .bind(session)
    .bind(report)
    .bind(report)
    .bind(consumed)
    .fetch_all(&mut *tx)
    .await?;
    for row in rows {
        let reference = format!("journal:{session}:{seq}");
        let id: String = row.get("obligation_id");
        super::exact::advance(tx, &id, "delivered", now, &reference, "").await?;
        if consumed {
            super::exact::advance(tx, &id, "acknowledged", now, &reference, "").await?;
        }
        if consumed || row.get::<Option<String>, _>("receipt_ref").is_none() {
            let deadline = if consumed {
                None
            } else {
                // A queued notice must have at least the realm's start window
                // to reach an execution boundary before the first nudge.
                let floor = super::exact::setting(tx, row.get("realm"), "start_ms", 30000, 1000, 3600000).await?;
                Some(now + row.get::<i64, _>("grace_ms").max(floor))
            };
            sqlx::query("UPDATE obligation_outbox SET state=?,receipt_ref=coalesce(receipt_ref,?),lease_until=NULL,next_action_at=NULL,error_class=NULL,rung=0,deadline_at=? WHERE id=?")
                .bind(if consumed { "acknowledged" } else { "delivered" }).bind(&reference)
                .bind(deadline).bind(row.get::<String,_>("id"))
                .execute(&mut *tx).await?;
            sqlx::query(
                "UPDATE obligations SET escalation_level=0,deadline_at=?,next_action_at=?,episode=episode+1,revision=revision+1 WHERE id=?",
            )
            .bind(deadline)
            .bind(deadline)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        }
    }
    Ok(())
}

/// Returns true only when this outbox owns the refusal. All other traffic keeps
/// the journal watchdog / legacy queue behavior. No worker error prose is saved
/// in the obligation or notification: the existing command retains diagnostics.
pub(crate) async fn rejected(st: &HeadState, worker: WorkerId, r: &CommandRejected, now: i64) -> Result<bool> {
    let Ok(epoch) = i64::try_from(r.ownership_epoch) else { return Ok(false) };
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let row = sqlx::query(
        "SELECT b.id,b.attempts,b.obligation_id,b.receipt_ref FROM obligation_outbox b JOIN commands c ON c.id=b.command_id \
         JOIN sessions p ON p.id=c.session_id JOIN obligations o ON o.id=b.obligation_id AND o.realm=p.realm \
         JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
         WHERE b.intent='report' AND c.id=? AND c.session_id=? AND c.worker_id=? AND c.ownership_epoch=? \
         AND p.worker_id=c.worker_id AND p.ownership_epoch=c.ownership_epoch AND c.state='pending' \
         AND b.state NOT IN ('acknowledged','blocked','retry') AND o.state!='abandoned' \
         AND NOT EXISTS(SELECT 1 FROM session_moves WHERE session_id=p.id AND state NOT IN ('done','failed'))",
    )
    .bind(&r.command_id)
    .bind(&r.session_id)
    .bind(worker.to_string())
    .bind(epoch)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else { return Ok(false) };
    let retry = row.get::<Option<String>, _>("receipt_ref").is_none() && crate::journal_watchdog::recoverable(&r.reason);
    let class = if retry { "pre_append_transient" } else { "blocked_reconcile_or_repair" };
    let delay = backoff(row.get("attempts"));
    sqlx::query("UPDATE commands SET state='rejected',error=?,text=NULL WHERE id=?")
        .bind(&r.reason)
        .bind(&r.command_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE obligation_outbox SET state=?,error_class=?,rejected_at=?,lease_until=NULL,next_action_at=? WHERE id=?")
        .bind(if retry { "retry" } else { "blocked" })
        .bind(class)
        .bind(now)
        .bind(if retry { Some(now + delay) } else { None })
        .bind(row.get::<String, _>("id"))
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE obligations SET last_error=?,revision=revision+1 WHERE id=?")
        .bind(class)
        .bind(row.get::<String, _>("obligation_id"))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    st.attention.changed();
    st.registry.bump();
    Ok(true)
}

fn backoff(attempts: i64) -> i64 {
    (1000_i64 << attempts.clamp(0, 6)).min(60000)
}

/// The single transport lane calls this immediately before its channel send.
/// A committed claim is one attempted dispatch, not proof of delivery. Stable
/// command identity and worker journal dedupe still govern reconnect replay.
pub(crate) async fn dispatch(st: &HeadState, worker: WorkerId, command: &str, epoch: i64, capable: bool, now: i64) -> Result<bool> {
    if !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM obligation_outbox WHERE command_id=? AND intent='report')")
        .bind(command)
        .fetch_one(st.store.pool())
        .await?
    {
        return Ok(true);
    }
    if !capable {
        let session: String =
            sqlx::query_scalar("SELECT session_id FROM commands WHERE id=?").bind(command).fetch_one(st.store.pool()).await?;
        rejected(
            st,
            worker,
            &CommandRejected {
                command_id: command.into(),
                session_id: session,
                ownership_epoch: epoch as u64,
                reason: "destination no longer supports exact report receipts; repair or reassign before retry".into(),
            },
            now,
        )
        .await?;
        return Ok(false);
    }
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let state: Option<String> = sqlx::query_scalar("SELECT state FROM obligation_outbox WHERE command_id=? AND intent='report'")
        .bind(command)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(state) = state else { return Ok(true) };
    if !matches!(state.as_str(), "pending" | "sending" | "awaiting") {
        return Ok(false);
    }
    let changed = sqlx::query(
        "UPDATE obligation_outbox SET state='sending',attempts=attempts+1,lease_until=? WHERE command_id=? AND intent='report' \
         AND EXISTS(SELECT 1 FROM commands c JOIN sessions s ON s.id=c.session_id WHERE c.id=? AND c.state='pending' \
         AND c.worker_id=? AND c.ownership_epoch=? AND s.worker_id=c.worker_id AND s.ownership_epoch=c.ownership_epoch) \
         AND EXISTS(SELECT 1 FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm \
         AND s.ownership_epoch=o.owner_epoch JOIN sessions p ON p.id=audience AND p.realm=o.realm WHERE o.id=obligation_id AND o.state!='abandoned')",
    )
    .bind(now + 30000)
    .bind(command)
    .bind(command)
    .bind(worker.to_string())
    .bind(epoch)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() > 0 {
        sqlx::query("UPDATE obligations SET delivery_attempts=delivery_attempts+1,last_attempt_at=?,revision=revision+1 WHERE id=(SELECT obligation_id FROM obligation_outbox WHERE command_id=? AND intent='report')")
            .bind(now).bind(command).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(changed.rows_affected() > 0)
}

/// No send is done here. Requeue only no-effect failures after fresh healthy
/// journal evidence; the transport lane will dispatch and count the attempt.
pub(crate) async fn sweep(st: &HeadState, now: i64) -> Result<()> {
    sweep_with_health(st, now, |worker, rejected_at| {
        st.registry.get(worker).is_some_and(|live| {
            st.registry
                .journal_health(worker, Some(live.conn_id))
                .is_some_and(|h| h.degraded_since_ms.is_none() && h.observed_at_ms > rejected_at)
        })
    })
    .await
}

async fn sweep_with_health(st: &HeadState, now: i64, healthy: impl Fn(WorkerId, i64) -> bool) -> Result<()> {
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let rows = sqlx::query(DUE_REPORTS).bind(now).bind(now).bind(now).fetch_all(&mut *tx).await?;
    let mut wakes = Vec::new();
    let mut notes = Vec::new();
    let mut changed = false;
    for row in rows {
        let id: String = row.get("id");
        let obligation: String = row.get("obligation_id");
        let command: String = row.get("command_id");
        let audience: String = row.get("audience");
        let owner: String = row.get("owner_session_id");
        let realm: String = row.get("realm");
        let state: String = row.get("state");
        let worker: WorkerId = row.get::<String, _>("current_worker").parse()?;
        let routable = row.get::<String, _>("worker_id") == row.get::<String, _>("current_worker")
            && row.get::<i64, _>("ownership_epoch") == row.get::<i64, _>("current_epoch")
            && row.get::<Option<bool>, _>("capable") == Some(true)
            && !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM session_moves WHERE session_id=? AND state NOT IN ('done','failed'))",
            )
            .bind(&audience)
            .fetch_one(&mut *tx)
            .await?;
        if state == "sending" && row.get::<Option<i64>, _>("lease_until").is_some_and(|t| t <= now) {
            // Orphan claim: reconcile committed receipts first. Do not issue a
            // second operation merely because the lease elapsed.
            sqlx::query("UPDATE obligation_outbox SET state='awaiting',lease_until=NULL,error_class='awaiting_receipt' WHERE id=?")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            changed = true;
        }
        if state == "retry" && row.get::<Option<i64>, _>("next_action_at").is_some_and(|t| t <= now) {
            let healthy = healthy(worker, row.get::<Option<i64>, _>("rejected_at").unwrap_or(now));
            let receipt: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM obligation_report_links WHERE report_id=? AND receipt_seq IS NOT NULL)")
                    .bind(&command)
                    .fetch_one(&mut *tx)
                    .await?;
            if routable && healthy && !receipt && row.get::<String, _>("command_state") == "rejected" {
                // Moving only the queue sequence preserves the immutable report
                // identity/payload and makes the existing live lane see it.
                sqlx::query(
                    "UPDATE commands SET seq=max(coalesce((SELECT seq FROM sqlite_sequence WHERE name='commands'),0),\
                     coalesce((SELECT max(seq) FROM commands),0))+1,state='pending',error=NULL WHERE id=? AND state='rejected'",
                )
                .bind(&command)
                .execute(&mut *tx)
                .await?;
                sqlx::query("UPDATE sqlite_sequence SET seq=(SELECT max(seq) FROM commands) WHERE name='commands' AND seq<(SELECT max(seq) FROM commands)")
                    .execute(&mut *tx).await?;
                sqlx::query("UPDATE obligation_outbox SET state='pending',next_action_at=NULL,error_class=NULL WHERE id=?")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                wakes.push(worker);
                changed = true;
            } else {
                sqlx::query("UPDATE obligation_outbox SET next_action_at=? WHERE id=?")
                    .bind(now + 5000)
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        if row.get::<Option<i64>, _>("deadline_at").is_none_or(|t| t > now) {
            continue;
        }
        let rung = row.get::<i64, _>("rung") + 1;
        if rung > 3 {
            continue;
        }
        let phase = if row.get::<Option<String>, _>("receipt_ref").is_some() { "ack" } else { "delivery" };
        let key = format!("obligation:{id}:{phase}:{rung}");
        let detail = match row.get::<Option<String>, _>("error_class").as_deref() {
            Some("blocked_reconcile_or_repair") => {
                "Delivery is blocked; reconcile or repair the destination. No automatic mutation retry is permitted."
            }
            Some("pre_append_transient") => "A known pre-append failure is waiting for backoff and fresh healthy journal evidence.",
            _ if phase == "ack" => "Delivery is recorded, but a bound consumption receipt is still missing.",
            _ => "A durable destination receipt is still missing; a queued command is not delivery proof.",
        };
        let text = format!(
            "Report {command}, obligation {obligation}, owner {owner}, destination {audience}. {detail} Elapsed time does not abandon this promise."
        );
        // The parent is also the destination. Never queue a second notice
        // there asking it to consume its own already delivered notice.
        let recipient = match rung {
            1 if phase != "ack" || owner != audience => Some(&owner),
            2 if phase != "ack" && audience != owner => Some(&audience),
            _ => None,
        };
        if let Some(recipient) = recipient
            && let Some(s) = sqlx::query_as::<_, SessionRow>("SELECT * FROM sessions WHERE id=? AND realm=?")
                .bind(recipient)
                .bind(&realm)
                .fetch_optional(&mut *tx)
                .await?
        {
            wakes.push(crate::remote::queue_obligation_notice(&mut tx, &s, &key, &obligation, text.clone()).await?);
        }
        let next_deadline = if rung == 3 { None } else { Some(now + row.get::<i64, _>("grace_ms")) };
        sqlx::query("UPDATE obligation_outbox SET rung=?,deadline_at=? WHERE id=?")
            .bind(rung)
            .bind(next_deadline)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE obligations SET escalation_level=?,last_error=coalesce(last_error,?),deadline_at=?,next_action_at=?,revision=revision+1 WHERE id=?")
            .bind(rung)
            .bind(if phase == "ack" { "missing_consumption_receipt" } else { "missing_delivery_receipt" })
            .bind(next_deadline).bind(next_deadline)
            .bind(&obligation)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT OR IGNORE INTO obligation_events VALUES(?,?, 'report_stalled',?,?)")
            .bind(&obligation)
            .bind(&key)
            .bind(now)
            .bind(format!("command:{command}"))
            .execute(&mut *tx)
            .await?;
        if rung == 3 {
            let s = sqlx::query_as::<_, SessionRow>("SELECT * FROM sessions WHERE id=? AND realm=?")
                .bind(&owner)
                .bind(&realm)
                .fetch_one(&mut *tx)
                .await?;
            // Mark the rung before this non-deduplicating channel sees it.
            notes.push(crate::notify::Note {
                event: "failed",
                title: "Subagent report needs attention".into(),
                message: text,
                priority: "high",
                session_id: Some(owner),
                labels: s.all_labels(),
                ..Default::default()
            });
        }
        changed = true;
    }
    tx.commit().await?;
    for worker in wakes {
        st.registry.deliver(worker);
    }
    for note in notes {
        st.notifier.send(note);
    }
    if changed {
        st.attention.changed();
        st.registry.bump();
    }
    Ok(())
}

pub(crate) async fn hydrate(st: &HeadState, sessions: &mut [c6_api::Session]) -> Result<()> {
    let ids = serde_json::to_string(&sessions.iter().map(|s| &s.id).collect::<Vec<_>>())?;
    let rows=sqlx::query(
        "WITH visible AS (SELECT j.value AS session_id,b.*,row_number() OVER(PARTITION BY j.value ORDER BY b.rung>0 DESC,b.state='blocked' DESC,o.created_at,b.id) AS rank,\
         count(*) OVER(PARTITION BY j.value) AS n FROM obligation_outbox b JOIN obligations o ON o.id=b.obligation_id \
         JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
         JOIN sessions p ON p.id=b.audience AND p.realm=o.realm JOIN json_each(?) j ON j.value=s.id OR j.value=p.id \
         WHERE b.intent='report' AND b.state!='acknowledged' AND o.state!='abandoned' AND o.disposition IS NULL) SELECT * FROM visible WHERE rank=1",
    ).bind(ids).fetch_all(st.store.pool()).await?;
    for session in sessions {
        session.pending_report =
            rows.iter().find(|r| r.get::<String, _>("session_id") == session.id).map(|r| c6_api::PendingReportDelivery {
                count: r.get("n"),
                report_id: r.get("command_id"),
                state: r.get("state"),
                attempts: r.get("attempts"),
                due: r.get("deadline_at"),
                stuck: r.get::<i64, _>("rung") > 0,
                blocker: r.get("error_class"),
            });
    }
    Ok(())
}

pub(crate) async fn attention_count(st: &HeadState, realm: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM obligation_outbox b JOIN obligations o ON o.id=b.obligation_id \
         JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
         JOIN sessions p ON p.id=b.audience AND p.realm=o.realm \
         WHERE b.intent='report' AND b.state!='acknowledged' AND b.rung=3 AND o.state!='abandoned' AND o.disposition IS NULL AND o.realm=?",
    )
    .bind(realm)
    .fetch_one(st.store.pool())
    .await?)
}

pub(crate) async fn attention(st: &HeadState, realm: Option<&str>) -> Result<Vec<c6_api::AttentionItem>> {
    let rows = sqlx::query(
        "SELECT b.id,b.command_id,b.audience,o.realm,o.state_since FROM obligation_outbox b JOIN obligations o ON o.id=b.obligation_id \
         JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
         JOIN sessions p ON p.id=b.audience AND p.realm=o.realm \
         WHERE b.intent='report' AND b.state!='acknowledged' AND b.rung=3 AND o.state!='abandoned' AND o.disposition IS NULL AND (? IS NULL OR o.realm=?) \
         ORDER BY o.state_since,b.id LIMIT 500",
    )
    .bind(realm)
    .bind(realm)
    .fetch_all(st.store.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| c6_api::AttentionItem {
            key: format!("obligation:report:{}", r.get::<String, _>("id")),
            kind: "notice".into(),
            title: "Subagent report needs attention".into(),
            detail: r.get("command_id"),
            at: r.get("state_since"),
            session_id: Some(r.get("audience")),
            realm: Some(r.get("realm")),
            ..Default::default()
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_proto::{SessionCommand, SessionEvent, session_event};
    use prost::Message;

    async fn prepare(st: &HeadState, capable: bool) -> WorkerId {
        st.shutdown.cancel();
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id=? WHERE id='session'").bind(worker.to_string()).execute(st.store.pool()).await.unwrap();
        let mut child = st.store.session("session").await.unwrap().unwrap();
        child.id = "child".into();
        child.parent_id = Some("session".into());
        child.remote_template = "fixture".into();
        st.store.create_session(&child, &[], false).await.unwrap();
        super::super::exact::worker_capability(st.store.pool(), worker, capable, 0).await.unwrap();
        worker
    }

    async fn queue(st: &HeadState, worker: WorkerId, report: &str, input: &str) {
        st.store.add_remote_delegation(input, "child", "session", input).await.unwrap();
        let command = SessionCommand {
            command_id: report.into(),
            session_id: "session".into(),
            kind: Some(Kind::DelegationEnded(c6_proto::DelegationEnded {
                child_session_id: "child".into(),
                call_id: input.into(),
                report: "synthetic result".into(),
                reason: 1,
                ..Default::default()
            })),
            ..Default::default()
        };
        st.store
            .enqueue_subagent_report(
                &crate::store::NewCommand {
                    id: report,
                    session_id: "session",
                    worker_id: worker,
                    data: command.encode_to_vec(),
                    text: None,
                },
                &[input.into()],
            )
            .await
            .unwrap();
    }

    async fn row(st: &HeadState, report: &str) -> sqlx::sqlite::SqliteRow {
        sqlx::query("SELECT * FROM obligation_outbox WHERE command_id=? AND intent='report'")
            .bind(report)
            .fetch_one(st.store.pool())
            .await
            .unwrap_or_else(|error| panic!("report outbox row {report}: {error}"))
    }

    fn refusal(report: &str, reason: &str) -> CommandRejected {
        CommandRejected { command_id: report.into(), session_id: "session".into(), reason: reason.into(), ownership_epoch: 0 }
    }

    #[tokio::test]
    async fn report_retry_requires_proven_no_effect_backoff_and_fresh_health_with_stable_identity() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = prepare(st, false).await;
        queue(st, worker, "legacy-report", "legacy-input").await;
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM obligation_outbox").fetch_one(st.store.pool()).await.unwrap(), 0);
        super::super::exact::worker_capability(st.store.pool(), worker, true, 0).await.unwrap();
        let old_data: Vec<u8> =
            sqlx::query_scalar("SELECT data FROM commands WHERE id='legacy-report'").fetch_one(st.store.pool()).await.unwrap();
        st.store
            .enqueue_subagent_report(
                &crate::store::NewCommand { id: "legacy-report", session_id: "session", worker_id: worker, data: old_data, text: None },
                &["legacy-input".into()],
            )
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM obligation_outbox").fetch_one(st.store.pool()).await.unwrap(),
            0,
            "upgrading and replaying a historical report cannot acquire new dispatcher authority"
        );
        queue(st, worker, "report", "message-input").await;
        let initial: (i64, Vec<u8>) =
            sqlx::query_as("SELECT seq,data FROM commands WHERE id='report'").fetch_one(st.store.pool()).await.unwrap();
        // A retired queue tail must not make the live lane miss a retry.
        sqlx::query("INSERT INTO commands(seq,id,session_id,worker_id,data,created_at,state) SELECT 100000,'retired-tail',session_id,worker_id,data,created_at,'done' FROM commands WHERE id='report'")
            .execute(st.store.pool()).await.unwrap();
        sqlx::query("DELETE FROM commands WHERE id='retired-tail'").execute(st.store.pool()).await.unwrap();
        assert!(dispatch(st, worker, "report", 0, true, 10).await.unwrap());
        let rejection = refusal("report", "could not record subagent report: worker journal unavailable: acquiring connection");
        assert!(rejected(st, worker, &rejection, 20).await.unwrap());
        assert!(!rejected(st, worker, &rejection, 21).await.unwrap(), "a duplicate refusal cannot reset backoff");
        let due: i64 = row(st, "report").await.get("next_action_at");
        sweep_with_health(st, due, |_, rejected_at| 19 > rejected_at).await.unwrap();
        assert_eq!(row(st, "report").await.get::<String, _>("state"), "retry", "old healthy evidence does not permit replay");
        sweep_with_health(st, due + 5000, |w, rejected_at| w == worker && due + 1 > rejected_at).await.unwrap();
        let after: (i64, Vec<u8>, String) =
            sqlx::query_as("SELECT seq,data,state FROM commands WHERE id='report'").fetch_one(st.store.pool()).await.unwrap();
        assert!(after.0 > initial.0);
        assert!(after.0 > 100000, "requeue must advance beyond a retired AUTOINCREMENT tail");
        assert_eq!(after.1, initial.1, "same command/report payload, not a new effect identity");
        assert_eq!(after.2, "pending");
        assert_eq!(row(st, "report").await.get::<i64, _>("attempts"), 1, "sweeps do not count as dispatch attempts");
        assert!(dispatch(st, worker, "report", 0, true, due + 5001).await.unwrap());
        assert_eq!(row(st, "report").await.get::<i64, _>("attempts"), 2);
        assert!(!st.store.queued_inputs("session").await.unwrap().iter().any(|c| c.id == "report"), "no duplicate legacy failure card");
        let starts: Option<i64> =
            sqlx::query_scalar("SELECT started_at FROM obligations WHERE idempotency_key='message-input' AND kind='subagent'")
                .fetch_one(st.store.pool())
                .await
                .unwrap();
        assert_eq!(starts, None);
        assert_eq!(backoff(1000), 60000);
    }

    #[tokio::test]
    async fn orphan_claim_and_ambiguous_or_terminal_refusal_never_blindly_requeue() {
        let (dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = prepare(st, true).await;
        // The full head fixture may independently notify about its startup or
        // work state. Prove those notes cannot masquerade as report alerts.
        st.notifier.send(crate::notify::Note { event: "work", title: "Unrelated fixture nudge".into(), ..Default::default() });
        queue(st, worker, "report", "input").await;
        assert!(dispatch(st, worker, "report", 0, true, 10).await.unwrap());
        let seq: i64 = sqlx::query_scalar("SELECT seq FROM commands WHERE id='report'").fetch_one(st.store.pool()).await.unwrap();
        // Reopening the durable store does not regenerate a report or reset a lease.
        let reopened = crate::store::Store::open(&dir.path().join("c6h.db")).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT attempts FROM obligation_outbox WHERE command_id='report'")
                .fetch_one(reopened.pool())
                .await
                .unwrap(),
            1
        );
        sweep(st, 30010).await.unwrap();
        assert_eq!(row(st, "report").await.get::<String, _>("state"), "awaiting");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT seq FROM commands WHERE id='report'").fetch_one(st.store.pool()).await.unwrap(),
            seq
        );
        let refusal = refusal("report", "side effect uncertain: worker journal unavailable: acquiring connection");
        assert!(rejected(st, worker, &refusal, 30011).await.unwrap());
        for t in [40000, 50000, 60000] {
            sweep(st, t).await.unwrap();
        }
        assert_eq!(row(st, "report").await.get::<String, _>("state"), "blocked");
        assert!(row(st, "report").await.get::<Option<i64>, _>("next_action_at").is_none());
        assert!(!dispatch(st, worker, "report", 0, true, 60001).await.unwrap());
        assert_eq!(row(st, "report").await.get::<i64, _>("attempts"), 1);
        assert!(st.notifier.sent_count() > 0, "unrelated notification is a negative control");
        assert_eq!(
            st.notifier.sent_title_count("failed", "Subagent report delivery failed"),
            0,
            "legacy immediate report failure push is not used"
        );
        assert_eq!(st.notifier.sent_title_count("failed", "Subagent report needs attention"), 0, "no report alert is due before its bound");
        assert_ne!(st.store.session("session").await.unwrap().unwrap().status, "failed");
    }

    #[tokio::test]
    async fn report_cutover_fences_epoch_realm_and_capability_downgrade() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = prepare(st, true).await;
        queue(st, worker, "report", "input").await;
        // Both SQL fragments are compile-time constants; no dynamic input.
        let plan = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {DUE_REPORTS}")))
            .bind(0_i64)
            .bind(0_i64)
            .bind(0_i64)
            .fetch_all(st.store.pool())
            .await
            .unwrap();
        for index in ["obligation_report_retry_due", "obligation_report_deadline_due", "obligation_report_lease_due"] {
            assert!(
                plan.iter().any(|r| {
                    let detail = r.get::<String, _>("detail");
                    detail.contains("SEARCH") && detail.contains(index)
                }),
                "the sweep must range-search {index}"
            );
        }
        let mut stale = refusal("report", "unknown session");
        stale.ownership_epoch = 1;
        assert!(!rejected(st, worker, &stale, 10).await.unwrap());
        assert_eq!(row(st, "report").await.get::<String, _>("state"), "pending");
        let mut tx = st.store.pool().begin().await.unwrap();
        receipt(&mut tx, "another-realm-session", "report", 1, 11, true).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(row(st, "report").await.get::<String, _>("state"), "pending");
        assert!(!dispatch(st, worker, "report", 0, false, 12).await.unwrap());
        assert_eq!(row(st, "report").await.get::<String, _>("state"), "blocked");
        assert_eq!(row(st, "report").await.get::<i64, _>("attempts"), 0);
        assert!(
            !dispatch(st, worker, "report", 0, true, 13).await.unwrap(),
            "a later upgrade alone cannot authorize an ambiguous mutation retry"
        );
        let mut sessions = vec![crate::convert::session(&st.store.session("session").await.unwrap().unwrap(), None)];
        hydrate(st, &mut sessions).await.unwrap();
        assert_eq!(sessions[0].pending_report.as_ref().unwrap().state, "blocked");
        sqlx::query("UPDATE sessions SET realm='other' WHERE id='child'").execute(st.store.pool()).await.unwrap();
        hydrate(st, &mut sessions).await.unwrap();
        assert!(sessions[0].pending_report.is_none(), "no cross-realm report summary");
    }

    #[tokio::test]
    async fn cli_report_confirmation_consumes_only_the_echoed_window_once() {
        use session_event::Kind as Event;
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = prepare(st, true).await;
        let normal = "subagent:child:7:call";
        let loss = "liveness:lost:child:incident:call";
        queue(st, worker, normal, "first-message").await;
        // The durable queue rejects stale/unknown loss incidents. Preserve
        // that fence rather than bypassing it to construct the report window.
        sqlx::query("INSERT INTO liveness_incidents(id,session_id,kind,cause,observed_at,last_seq) SELECT 'incident',id,'lost','fixture',0,last_seq FROM sessions WHERE id='child'")
            .execute(st.store.pool()).await.unwrap();
        queue(st, worker, loss, "second-message").await;
        let ev = |seq, kind| SessionEvent { seq, ts_ms: 1, kind: Some(kind) };
        let delivered = |id: &str, started_turn| Event::InputDelivered(c6_proto::InputDelivered { command_id: id.into(), started_turn });
        let input = format!("subagent:{normal}");
        let incident = "subagent:liveness:lost:child:incident";
        let admission = [
            ev(1, Event::NoticeQueued(c6_proto::NoticeQueued { command_id: input.clone(), ..Default::default() })),
            ev(2, Event::User(c6_proto::UserMessage { command_id: input.clone(), ..Default::default() })),
            ev(3, Event::TurnStarted(c6_proto::TurnStarted { turn: 1, pending_command_ids: vec![input.clone()], ..Default::default() })),
            ev(
                4,
                Event::SubagentReported(c6_proto::SubagentReported {
                    command_id: loss.into(),
                    status: "lost".into(),
                    ..Default::default()
                }),
            ),
            ev(5, delivered(incident, None)),
        ];
        st.store.ingest(worker, "session", &admission).await.unwrap();
        for report in [normal, loss] {
            assert_eq!(row(st, report).await.get::<String, _>("state"), "delivered");
        }
        let due: i64 = row(st, loss).await.get("deadline_at");
        st.store.ingest(worker, "session", &[ev(6, delivered(&input, Some(1)))]).await.unwrap();
        assert_eq!(row(st, normal).await.get::<String, _>("state"), "acknowledged");
        assert_eq!(row(st, loss).await.get::<String, _>("state"), "delivered");
        let echo = [ev(7, delivered(incident, Some(1)))];
        assert!(st.store.ingest_at_epoch(worker, "session", 1, &echo).await.unwrap().is_none());
        assert_eq!(row(st, loss).await.get::<String, _>("state"), "delivered");
        st.store.ingest(worker, "session", &echo).await.unwrap();
        st.store.ingest(worker, "session", &echo).await.unwrap();
        st.store.ingest(worker, "session", &[ev(8, delivered(incident, Some(1)))]).await.unwrap();
        assert_eq!(row(st, loss).await.get::<String, _>("state"), "acknowledged");
        let seq: i64 = sqlx::query_scalar("SELECT acknowledged_seq FROM obligation_report_links WHERE report_id=?")
            .bind(loss)
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(seq, 7);
        sweep(st, due + 1000000).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM obligation_events WHERE stage='report_stalled'")
                .fetch_one(st.store.pool())
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn missing_consumption_waits_for_start_floor_and_only_nudges_owner_once() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = prepare(st, true).await;
        sqlx::query("INSERT OR REPLACE INTO settings (key,value) VALUES ('obligations.start_ms@home','300000')")
            .execute(st.store.pool())
            .await
            .unwrap();
        queue(st, worker, "report", "message").await;
        let mut tx = st.store.pool().begin().await.unwrap();
        receipt(&mut tx, "session", "report", 1, 1000, false).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(row(st, "report").await.get::<i64, _>("deadline_at"), 301000);
        for now in [301000, 301000, 421000, 421000] {
            sweep(st, now).await.unwrap();
        }
        assert_eq!(row(st, "report").await.get::<i64, _>("rung"), 2);
        let recipients: Vec<String> = sqlx::query_scalar("SELECT session_id FROM commands WHERE id LIKE 'obligation:%:ack:%'")
            .fetch_all(st.store.pool())
            .await
            .unwrap();
        assert_eq!(recipients, ["child"]);
    }

    #[tokio::test]
    async fn exact_report_receipts_close_only_their_window_and_escalate_once_per_phase() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = prepare(st, true).await;
        queue(st, worker, "first-report", "first-message").await;
        queue(st, worker, "next-report", "next-message").await;
        let due: i64 = row(st, "first-report").await.get("deadline_at");
        // Keep the independent continuation out of this first escalation episode.
        sqlx::query("UPDATE obligation_outbox SET deadline_at=? WHERE command_id='next-report'")
            .bind(due + 10000000)
            .execute(st.store.pool())
            .await
            .unwrap();
        let sent = st.notifier.sent_title_count("failed", "Subagent report needs attention");
        for t in [due, due, due + 120000, due + 120000, due + 240000, due + 240000] {
            sweep(st, t).await.unwrap();
        }
        assert_eq!(st.notifier.sent_title_count("failed", "Subagent report needs attention"), sent + 1);
        assert_eq!(attention_count(st, "home").await.unwrap(), 1);
        assert_eq!(attention_count(st, "another-realm").await.unwrap(), 0);
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM obligation_events WHERE stage='report_stalled'")
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(events, 3);
        let ev = |seq, kind| SessionEvent { seq, ts_ms: 1, kind: Some(kind) };
        st.store
            .ingest(
                worker,
                "session",
                &[ev(
                    1,
                    session_event::Kind::NoticeQueued(c6_proto::NoticeQueued {
                        command_id: "subagent:first-report".into(),
                        ..Default::default()
                    }),
                )],
            )
            .await
            .unwrap();
        assert_eq!(row(st, "first-report").await.get::<String, _>("state"), "delivered");
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT escalation_level FROM obligations WHERE kind='subagent' AND idempotency_key='first-message'"
            )
            .fetch_one(st.store.pool())
            .await
            .unwrap(),
            0,
            "the generic obligation also closes the previous escalation episode"
        );
        assert_eq!(attention_count(st, "home").await.unwrap(), 0, "delivery closes only the delivery episode");
        let next_due: i64 = row(st, "first-report").await.get("deadline_at");
        sweep(st, next_due).await.unwrap();
        assert_eq!(row(st, "first-report").await.get::<i64, _>("rung"), 1, "consumption has its own episode");
        st.store
            .ingest(
                worker,
                "session",
                &[ev(
                    2,
                    session_event::Kind::SubagentReported(c6_proto::SubagentReported {
                        command_id: "first-report".into(),
                        child_session_id: "child".into(),
                        consumed: true,
                        status: "completed".into(),
                        ..Default::default()
                    }),
                )],
            )
            .await
            .unwrap();
        assert_eq!(row(st, "first-report").await.get::<String, _>("state"), "acknowledged");
        assert_eq!(row(st, "next-report").await.get::<String, _>("state"), "pending");
        assert!(!dispatch(st, worker, "first-report", 0, true, next_due + 1).await.unwrap());
        let states: Vec<(String, String)> =
            sqlx::query_as("SELECT idempotency_key,state FROM obligations WHERE kind='subagent' ORDER BY idempotency_key")
                .fetch_all(st.store.pool())
                .await
                .unwrap();
        assert_eq!(states, vec![("first-message".into(), "acknowledged".into()), ("next-message".into(), "finished".into())]);
        // Privacy erasure cascades through obligations, payload refs and leases.
        sqlx::query("DELETE FROM sessions WHERE id='child'").execute(st.store.pool()).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM obligation_outbox").fetch_one(st.store.pool()).await.unwrap(), 0);
    }
}
