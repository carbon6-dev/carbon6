//! Exact raw-journal evidence. Legacy delivery continues independently; no
//! transport ACK, actor receipt, or unrelated turn is an execution start.
use std::sync::Arc;

use anyhow::Result;
use c6_core::{WorkerId, now_ms};
use c6_proto::{SessionEvent, session_event::Kind};
use sqlx::{Row, SqliteConnection, SqlitePool};

use crate::HeadState;

pub(crate) async fn worker_capability(pool: &SqlitePool, worker: WorkerId, capable: bool, now: i64) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let previous: Option<bool> = sqlx::query_scalar("SELECT capable FROM obligation_workers WHERE worker_id=?")
        .bind(worker.to_string())
        .fetch_optional(&mut *tx)
        .await?;
    if previous != Some(capable) {
        sqlx::query("INSERT INTO obligation_workers VALUES(?,?,?) ON CONFLICT(worker_id) DO UPDATE SET capable=excluded.capable,changed_at=excluded.changed_at")
            .bind(worker.to_string()).bind(capable).bind(now).execute(&mut *tx).await?;
    }
    eligible(&mut tx, now).await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn setting(tx: &mut SqliteConnection, realm: &str, key: &str, default: i64, floor: i64, ceiling: i64) -> Result<i64> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key=?").bind(format!("obligations.{key}@{realm}")).fetch_optional(tx).await?;
    Ok(value.and_then(|v| v.parse().ok()).unwrap_or(default).clamp(floor, ceiling))
}

/// Re-evaluate only start eligibility. Queueing behind an actual open turn or a
/// held command is not a missed-start episode. Offline capable workers remain
/// eligible: reconnect must not reset a bound or an escalation rung.
pub(crate) async fn eligible(tx: &mut SqliteConnection, now: i64) -> Result<()> {
    reconcile_inputs(tx).await?;
    let rows = sqlx::query(
        "SELECT o.id,o.realm,o.owner_role,o.budget_basis,o.deadline_at,o.escalation_level,c.state,\
         json_extract(o.subject_refs,'$.action') AS action,\
         o.exact_capable AND coalesce(w.capable,0) AND s.ownership_epoch=o.owner_epoch AND c.ownership_epoch=s.ownership_epoch \
         AND c.state!='held' AND t.hold_command IS NULL AND coalesce(o.import_grace_until,0)<=?1 \
         AND coalesce((json_extract(o.subject_refs,'$.action')='create' OR t.active=0 OR (t.active IS NULL AND s.status!='running') \
          OR EXISTS(SELECT 1 FROM json_each(t.pending_inputs) WHERE value=o.idempotency_key)),0) AS eligible \
         FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm \
         JOIN commands c ON c.id=o.idempotency_key LEFT JOIN obligation_workers w ON w.worker_id=s.worker_id \
         LEFT JOIN obligation_turns t ON t.session_id=s.id \
         WHERE o.kind='command' AND o.disposition IS NULL AND o.state='created' AND (o.exact_capable=1 OR o.deadline_at IS NOT NULL)",
    )
    .bind(now)
    .fetch_all(&mut *tx)
    .await?;
    for row in rows {
        let id: String = row.get("id");
        if !row.get::<bool, _>("eligible") {
            // Do not call this resolution; only proven phase advance closes an
            // episode. Keep its rung and durable notification identities.
            sqlx::query("UPDATE obligations SET deadline_at=NULL,next_action_at=NULL,budget_basis=CASE WHEN ? THEN 'held' ELSE 'exact_start_unavailable_or_queued' END WHERE id=? AND deadline_at IS NOT NULL")
                .bind(row.get::<String,_>("state")=="held").bind(&id).execute(&mut *tx).await?;
            continue;
        }
        if row.get::<Option<i64>, _>("deadline_at").is_some() {
            continue;
        }
        let realm: String = row.get("realm");
        let action: String = row.get("action");
        let role: Option<String> = row.get("owner_role");
        let samples: Vec<i64> = sqlx::query_scalar(
            "SELECT started_at-start_eligible_at FROM obligations WHERE realm=? AND kind='command' AND owner_role IS ? \
             AND json_extract(subject_refs,'$.action')=? AND started_at>=start_eligible_at AND escalation_level=0 \
             AND state='acknowledged' ORDER BY created_at DESC LIMIT 200",
        )
        .bind(&realm)
        .bind(role)
        .bind(action)
        .fetch_all(&mut *tx)
        .await?;
        let explicit: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key=?")
            .bind(format!("obligations.start_ms@{realm}"))
            .fetch_optional(&mut *tx)
            .await?;
        let (mut budget, mut basis) = if let Some(value) = explicit.and_then(|v| v.parse::<i64>().ok()) {
            (value.clamp(1000, 3600000), "configured_start")
        } else {
            (30000, "default_start")
        };
        if samples.len() >= 20 {
            let mut samples = samples;
            samples.sort_unstable();
            let p95 = samples[(samples.len() * 95).div_ceil(100) - 1].clamp(1000, 3600000);
            if p95 > budget {
                (budget, basis) = (p95, "history_p95_start");
            }
        }
        // start_grace_ms captures the separate delay between escalation rungs.
        let grace = setting(tx, &realm, "receipt_ms", 120000, 1000, 3600000).await?;
        sqlx::query("UPDATE obligations SET budget_ms=?,budget_basis=?,deadline_at=?,next_action_at=?,start_eligible_at=?,start_grace_ms=coalesce(start_grace_ms,?),revision=revision+1 WHERE id=? AND state='created' AND deadline_at IS NULL")
            .bind(budget).bind(basis).bind(now+budget).bind(now+budget).bind(now).bind(grace).bind(id).execute(&mut *tx).await?;
    }
    Ok(())
}

async fn ids(tx: &mut SqliteConnection, session: &str, input: &str) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM obligations o WHERE owner_session_id=?1 AND kind IN ('command','subagent') \
         AND (idempotency_key=?2 OR idempotency_key='subagent:local-wait:'||?3 OR EXISTS(SELECT 1 FROM obligation_delegation_keys k WHERE k.source_id=o.idempotency_key AND (k.command_id=?2 OR k.command_id='subagent:local-wait:'||?3))) AND state!='abandoned'",
    )
    .bind(session)
    .bind(input)
    .bind(input)
    .fetch_all(tx)
    .await?)
}

async fn reconcile_inputs(tx: &mut SqliteConnection) -> Result<()> {
    let rows=sqlx::query("SELECT o.id,w.session_id,w.started_seq,w.started_at FROM obligations o JOIN obligation_work_inputs w ON w.session_id=o.owner_session_id AND (o.idempotency_key=w.command_id OR o.idempotency_key='subagent:local-wait:'||w.command_id OR EXISTS(SELECT 1 FROM obligation_delegation_keys k WHERE k.source_id=o.idempotency_key AND (k.command_id=w.command_id OR k.command_id='subagent:local-wait:'||w.command_id))) WHERE o.kind IN ('command','subagent') AND o.started_at IS NULL AND o.state!='abandoned'")
        .fetch_all(&mut *tx).await?;
    for row in rows {
        let reference = format!("journal:{}:{}", row.get::<String, _>("session_id"), row.get::<i64, _>("started_seq"));
        advance(tx, &row.get::<String, _>("id"), "started", row.get("started_at"), &reference, "").await?;
    }
    Ok(())
}

pub(super) async fn advance(tx: &mut SqliteConnection, id: &str, stage: &str, at: i64, reference: &str, outcome: &str) -> Result<()> {
    let source = format!("exact:{stage}");
    let n = sqlx::query("INSERT OR IGNORE INTO obligation_events VALUES(?,?,?,?,?)")
        .bind(id)
        .bind(source)
        .bind(stage)
        .bind(at)
        .bind(reference)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        return Ok(());
    }
    // A late start or duplicate report cannot roll a later receipt backward.
    sqlx::query(
        "UPDATE obligations SET started_at=CASE WHEN ?2='started' THEN ?3 ELSE started_at END,\
         finished_at=CASE WHEN ?2='finished' THEN ?3 ELSE finished_at END,\
         delivered_at=CASE WHEN ?2='delivered' THEN ?3 ELSE delivered_at END,\
         acknowledged_at=CASE WHEN ?2='acknowledged' THEN ?3 ELSE acknowledged_at END,\
         disposition=CASE WHEN ?2='acknowledged' THEN NULL ELSE disposition END,\
         outcome=CASE WHEN ?5!='' THEN ?5 ELSE outcome END,\
         state=CASE WHEN CASE state WHEN 'created' THEN 0 WHEN 'started' THEN 1 WHEN 'finished' THEN 2 WHEN 'delivered' THEN 3 WHEN 'acknowledged' THEN 4 ELSE 5 END \
          < CASE ?2 WHEN 'started' THEN 1 WHEN 'finished' THEN 2 WHEN 'delivered' THEN 3 ELSE 4 END THEN ?2 ELSE state END,\
         state_since=max(state_since,?3),deadline_at=NULL,next_action_at=NULL,revision=revision+1 \
         WHERE id=?1 AND state!='abandoned'",
    ).bind(id).bind(stage).bind(at).bind(reference).bind(outcome).execute(&mut *tx).await?;
    super::phases::arm(tx, id, stage, at).await
}

async fn start(tx: &mut SqliteConnection, session: &str, input: &str, turn: u64, ev: &SessionEvent) -> Result<()> {
    if input.is_empty() {
        return Ok(());
    }
    sqlx::query("INSERT OR IGNORE INTO obligation_work_inputs(session_id,command_id,turn,started_seq,started_at) VALUES(?,?,?,?,?)")
        .bind(session)
        .bind(input)
        .bind(turn as i64)
        .bind(ev.seq as i64)
        .bind(ev.ts_ms)
        .execute(&mut *tx)
        .await?;
    let reference = format!("journal:{session}:{}", ev.seq);
    for id in ids(tx, session, input).await? {
        advance(tx, &id, "started", ev.ts_ms, &reference, "").await?;
    }
    report_receipt(tx, session, input, ev, true).await?;
    // remote_report queues one loss notice per incident, not one per
    // waiter. Only a confirmed input consumes the represented commands.
    // Match the entire incident and child (child IDs can contain colons).
    if let Some(loss) = input.strip_prefix("subagent:liveness:lost:")
        && let Some((child, incident)) = loss.rsplit_once(':')
        && !incident.is_empty()
    {
        let reports: Vec<String> = sqlx::query_scalar(
            "SELECT b.command_id FROM obligation_outbox b JOIN obligations o ON o.id=b.obligation_id \
             JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
             WHERE b.intent='report' AND b.state!='acknowledged' AND b.audience=? AND s.id=? \
             AND b.command_id>=? AND b.command_id<?",
        )
        .bind(session)
        .bind(child)
        .bind(format!("liveness:lost:{loss}:"))
        .bind(format!("liveness:lost:{loss};"))
        .fetch_all(&mut *tx)
        .await?;
        for report in reports {
            report_receipt(tx, session, &report, ev, true).await?;
        }
    }
    super::waits::receipt(tx, session, input, true, ev.ts_ms, &reference).await?;
    super::cards::receipt(tx, session, input, true, ev.ts_ms, &reference).await?;
    super::ticks::start(tx, session, input, ev.ts_ms, &reference).await?;
    Ok(())
}

async fn terminal(
    tx: &mut SqliteConnection,
    session: &str,
    input: &str,
    ev: &SessionEvent,
    outcome: &str,
    command_only: bool,
) -> Result<()> {
    let reference = format!("journal:{session}:{}", ev.seq);
    for id in ids(tx, session, input).await? {
        if command_only
            && !sqlx::query_scalar::<_, bool>("SELECT kind='command' FROM obligations WHERE id=?").bind(&id).fetch_one(&mut *tx).await?
        {
            continue;
        }
        for stage in ["finished", "delivered", "acknowledged"] {
            advance(tx, &id, stage, ev.ts_ms, &reference, outcome).await?;
        }
    }
    Ok(())
}

pub(crate) async fn record(tx: &mut SqliteConnection, session: &str, raw: &SessionEvent) -> Result<()> {
    // Deadlines and phase timestamps use the head's clock. Worker clock skew
    // cannot create negative history samples or advance a deadline.
    let evidence = SessionEvent { seq: raw.seq, ts_ms: now_ms(), kind: None };
    super::waits::record(tx, session, raw, evidence.ts_ms).await?;
    super::ticks::record(tx, session, raw, evidence.ts_ms).await?;
    let ev = &evidence;
    match &raw.kind {
        Some(Kind::Started(s)) if !s.command_id.is_empty() => {
            // Create promises an actor, not an invented first model turn.
            let reference = format!("journal:{session}:{}", ev.seq);
            for id in ids(tx, session, &s.command_id).await? {
                advance(tx, &id, "started", ev.ts_ms, &reference, "").await?;
            }
            terminal(tx, session, &s.command_id, ev, "actor_started", true).await?;
        }
        Some(Kind::InputDelivered(input)) => {
            super::handoffs::receipt(tx, session, &input.command_id, ev.ts_ms, &format!("journal:{session}:{}", ev.seq)).await?;
            super::cards::receipt(tx, session, &input.command_id, false, ev.ts_ms, &format!("journal:{session}:{}", ev.seq)).await?;
            if let Some(turn) = input.started_turn {
                let open: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM obligation_turns WHERE session_id=? AND turn=? AND active=1)")
                        .bind(session)
                        .bind(turn as i64)
                        .fetch_one(&mut *tx)
                        .await?;
                if open {
                    start(tx, session, &input.command_id, turn, ev).await?;
                }
            }
        }
        Some(Kind::User(u)) if !u.blocked.is_empty() => terminal(tx, session, &u.command_id, ev, "blocked", true).await?,
        Some(Kind::User(u)) => {
            super::handoffs::receipt(tx, session, &u.command_id, ev.ts_ms, &format!("journal:{session}:{}", ev.seq)).await?;
            super::cards::receipt(tx, session, &u.command_id, false, ev.ts_ms, &format!("journal:{session}:{}", ev.seq)).await?;
            if let Some(turn) = u.started_turn {
                let open: bool =
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM obligation_turns WHERE session_id=? AND turn=? AND active=1)")
                        .bind(session)
                        .bind(turn as i64)
                        .fetch_one(&mut *tx)
                        .await?;
                if open {
                    start(tx, session, &u.command_id, turn, ev).await?;
                }
            }
            report_receipt(tx, session, &u.command_id, ev, false).await?;
        }
        Some(Kind::TurnStarted(t)) => {
            sqlx::query("INSERT INTO obligation_turns(session_id,turn,active,pending_inputs) VALUES(?,?,1,?) ON CONFLICT(session_id) DO UPDATE SET turn=excluded.turn,active=1,pending_inputs=excluded.pending_inputs")
                .bind(session)
                .bind(t.turn as i64)
                .bind(serde_json::to_string(&t.pending_command_ids)?)
                .execute(&mut *tx)
                .await?;
            for id in &t.command_ids {
                start(tx, session, id, t.turn, ev).await?;
            }
        }
        Some(Kind::TurnEnded(t)) => {
            if t.reason != c6_proto::TurnEndReason::WorkerRestarted as i32 {
                super::legacy::turn_end(tx, session, ev.ts_ms, ev.seq).await?;
            }
            if t.reason != c6_proto::TurnEndReason::Completed as i32 {
                let pending:Vec<String>=sqlx::query_scalar("SELECT j.value FROM obligation_turns t,json_each(t.pending_inputs) j WHERE t.session_id=? AND t.turn=? AND t.active=1 AND NOT EXISTS(SELECT 1 FROM obligation_work_inputs w WHERE w.session_id=t.session_id AND w.command_id=j.value)")
                    .bind(session).bind(t.turn as i64).fetch_all(&mut *tx).await?;
                for input in pending {
                    terminal(tx, session, &input, ev, &format!("before_start:{}", t.reason), true).await?;
                }
            }
            sqlx::query("INSERT INTO obligation_turns(session_id,turn,active,pending_inputs) VALUES(?,?,0,'[]') ON CONFLICT(session_id) DO UPDATE SET turn=excluded.turn,active=0,pending_inputs='[]'")
                .bind(session)
                .bind(t.turn as i64)
                .execute(&mut *tx)
                .await?;
            let inputs: Vec<String> = sqlx::query_scalar(
                "SELECT command_id FROM obligation_work_inputs WHERE session_id=? AND turn=? AND started_seq<? AND finished_seq IS NULL",
            )
            .bind(session)
            .bind(t.turn as i64)
            .bind(ev.seq as i64)
            .fetch_all(&mut *tx)
            .await?;
            sqlx::query("UPDATE obligation_work_inputs SET finished_seq=?,finished_at=?,outcome=? WHERE session_id=? AND turn=? AND started_seq<? AND finished_seq IS NULL")
                .bind(ev.seq as i64).bind(ev.ts_ms).bind(t.reason.to_string()).bind(session).bind(t.turn as i64).bind(ev.seq as i64).execute(&mut *tx).await?;
            for input in inputs {
                // A task can continue through counted background work. Its
                // finish comes from the exact report, not this turn end.
                let command: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM commands WHERE id=? AND session_id=?)")
                    .bind(&input)
                    .bind(session)
                    .fetch_one(&mut *tx)
                    .await?;
                if command {
                    terminal(tx, session, &input, ev, &format!("turn_end:{}", t.reason), true).await?;
                }
            }
        }
        Some(Kind::SubagentReported(r)) if r.status != "waiting" => report_receipt(tx, session, &r.command_id, ev, r.consumed).await?,
        Some(Kind::NoticeQueued(n)) => report_receipt(tx, session, &n.command_id, ev, false).await?,
        Some(Kind::WorkStartGate(gate)) if !gate.command_id.is_empty() => {
            if gate.held {
                sqlx::query("INSERT INTO obligation_turns(session_id,turn,active,hold_command) VALUES(?,0,0,?) ON CONFLICT(session_id) DO UPDATE SET hold_command=excluded.hold_command")
                    .bind(session).bind(&gate.command_id).execute(tx).await?;
            } else {
                sqlx::query("UPDATE obligation_turns SET hold_command=NULL WHERE session_id=? AND hold_command=?")
                    .bind(session)
                    .bind(&gate.command_id)
                    .execute(tx)
                    .await?;
            }
        }
        Some(Kind::Rewound(_)) => {
            // Rewind closes eligibility's open-turn projection, not the raw
            // receipts already committed for prior work.
            sqlx::query("UPDATE obligation_turns SET active=0,pending_inputs='[]',hold_command=NULL WHERE session_id=?")
                .bind(session)
                .execute(tx)
                .await?;
        }
        _ => {}
    }
    Ok(())
}

/// Called only after the authoritative queue operation has confirmed removal,
/// under the same write lock. Cancellation is an outcome, not elapsed-time
/// abandonment or invented execution.
pub(crate) async fn command_cancelled(tx: &mut SqliteConnection, session: &str, command: &str) -> Result<()> {
    let now = now_ms();
    let reference = format!("command:{command}:cancelled");
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM obligations WHERE kind='command' AND owner_session_id=? AND idempotency_key=? AND state='created'",
    )
    .bind(session)
    .bind(command)
    .fetch_all(&mut *tx)
    .await?;
    for id in ids {
        for stage in ["finished", "delivered", "acknowledged"] {
            advance(tx, &id, stage, now, &reference, "cancelled_before_start").await?;
        }
    }
    Ok(())
}

/// Intent is captured atomically with the durable report command. It proves
/// outcome readiness, not that a channel accepted it or the parent consumed it.
pub(crate) async fn report_intent(tx: &mut SqliteConnection, report: &str, source: &str) -> Result<()> {
    let row: Option<(String, String, String)> = sqlx::query_as("SELECT d.child_id,d.parent_id,coalesce(k.source_id,d.command_id) FROM remote_delegations d JOIN sessions c ON c.id=d.child_id JOIN sessions p ON p.id=d.parent_id AND p.realm=c.realm AND c.parent_id=p.id LEFT JOIN obligation_delegation_keys k ON k.command_id=d.command_id WHERE d.command_id=?")
        .bind(source)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((child, parent, source)) = row else {
        return Ok(());
    };
    let now = now_ms();
    let data: Vec<u8> = sqlx::query_scalar("SELECT data FROM commands WHERE id=?").bind(report).fetch_one(&mut *tx).await?;
    let outcome = match c6_proto::decode_stored_command(&data)?.kind {
        Some(c6_proto::session_command::Kind::DelegationEnded(ended)) => {
            ended.task_notice.filter(|n| !n.status.is_empty()).map(|n| n.status).unwrap_or_else(|| format!("turn_end:{}", ended.reason))
        }
        _ => return Err(anyhow::anyhow!("report intent requires a typed delegation result")),
    };
    sqlx::query("INSERT OR IGNORE INTO obligation_report_links(report_id,source_id,child_id,parent_id,finished_at) VALUES(?,?,?,?,?)")
        .bind(report)
        .bind(&source)
        .bind(&child)
        .bind(parent)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    for id in ids(tx, &child, &source).await? {
        advance(tx, &id, "finished", now, &format!("command:{report}"), &outcome).await?;
    }
    Ok(())
}

async fn report_receipt(tx: &mut SqliteConnection, session: &str, report: &str, ev: &SessionEvent, consumed: bool) -> Result<()> {
    super::outbox::receipt(tx, session, report, ev.seq, ev.ts_ms, consumed).await?;
    let rows: Vec<(String,String,String)>=sqlx::query_as("SELECT child_id,source_id,report_id FROM obligation_report_links WHERE parent_id=? AND (report_id=? OR 'subagent:'||report_id=? ) AND acknowledged_seq IS NULL")
        .bind(session).bind(report).bind(report).fetch_all(&mut *tx).await?;
    for (child, source, report) in rows {
        sqlx::query("UPDATE obligation_report_links SET receipt_seq=?,receipt_at=? WHERE parent_id=? AND report_id=? AND source_id=? AND receipt_seq IS NULL")
            .bind(ev.seq as i64).bind(ev.ts_ms).bind(session).bind(&report).bind(&source).execute(&mut *tx).await?;
        let reference = format!("journal:{session}:{}", ev.seq);
        for id in ids(tx, &child, &source).await? {
            // Existing DelegationEnded emits a durable report receipt only
            // after matching its tool result or notice. User/NoticeQueued
            // receipt alone is delivery, not the acknowledgment.
            advance(tx, &id, "delivered", ev.ts_ms, &reference, "").await?;
            if consumed {
                advance(tx, &id, "acknowledged", ev.ts_ms, &reference, "").await?;
            }
        }
        if consumed {
            sqlx::query("UPDATE obligation_report_links SET acknowledged_seq=?,acknowledged_at=? WHERE parent_id=? AND report_id=? AND source_id=? AND acknowledged_seq IS NULL")
                .bind(ev.seq as i64).bind(ev.ts_ms).bind(session).bind(&report).bind(source).execute(&mut *tx).await?;
        }
    }
    Ok(())
}

pub(crate) async fn local_receipt(tx: &mut SqliteConnection, child: &str, source: &str, receipt: &SessionEvent) -> Result<()> {
    let evidence = SessionEvent { seq: receipt.seq, ts_ms: now_ms(), kind: None };
    let outcome = match &receipt.kind {
        Some(Kind::SubagentReported(r)) => r.status.as_str(),
        _ => "local_report_received",
    };
    terminal(tx, child, source, &evidence, outcome, false).await
}

pub(crate) async fn hydrate(st: &HeadState, sessions: &mut [c6_api::Session]) -> Result<()> {
    let ids = serde_json::to_string(&sessions.iter().map(|s| &s.id).collect::<Vec<_>>())?;
    let rows=sqlx::query("SELECT o.owner_session_id,count(*) AS n,min(o.created_at) AS since,min(o.deadline_at) AS due,max(CASE WHEN o.deadline_at IS NOT NULL THEN o.escalation_level ELSE 0 END) AS rung,(SELECT x.idempotency_key FROM obligations x WHERE x.owner_session_id=o.owner_session_id AND x.owner_epoch=s.ownership_epoch AND x.kind='command' AND x.state='created' AND x.disposition IS NULL AND x.exact_capable=1 ORDER BY x.created_at,x.id LIMIT 1) AS command_id FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch WHERE o.kind='command' AND o.state='created' AND o.disposition IS NULL AND o.exact_capable=1 AND s.id IN (SELECT value FROM json_each(?)) GROUP BY o.owner_session_id")
        .bind(ids).fetch_all(st.store.pool()).await?;
    for session in sessions.iter_mut() {
        session.pending_start = None;
        if let Some(r) = rows.iter().find(|r| r.get::<String, _>("owner_session_id") == session.id) {
            session.pending_start = Some(c6_api::PendingCommandStart {
                count: r.get("n"),
                command_id: r.get("command_id"),
                since: r.get("since"),
                due: r.get("due"),
                stuck: r.get::<i64, _>("rung") > 0,
            });
        }
    }
    super::outbox::hydrate(st, sessions).await?;
    super::waits::hydrate(st, sessions).await
}

pub(crate) async fn attention_count(st: &HeadState, realm: &str) -> Result<i64> {
    let starts: i64 = sqlx::query_scalar("SELECT count(*) FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch WHERE o.kind='command' AND o.state='created' AND o.escalation_level=3 AND o.deadline_at IS NOT NULL AND o.realm=?")
        .bind(realm).fetch_one(st.store.pool()).await?;
    Ok(starts + super::outbox::attention_count(st, realm).await? + super::phases::attention_count(st, realm).await?)
}

pub(crate) async fn attention(st: &HeadState, realm: Option<&str>) -> Result<Vec<c6_api::AttentionItem>> {
    let rows=sqlx::query("SELECT o.id,o.realm,o.owner_session_id,o.deadline_at,o.idempotency_key FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch WHERE o.kind='command' AND o.state='created' AND o.escalation_level=3 AND o.deadline_at IS NOT NULL AND (?1 IS NULL OR o.realm=?1) ORDER BY o.deadline_at,o.id LIMIT 500")
        .bind(realm).fetch_all(st.store.pool()).await?;
    let mut items: Vec<_> = rows
        .into_iter()
        .map(|r| c6_api::AttentionItem {
            key: format!("obligation:{}", r.get::<String, _>("id")),
            kind: "notice".into(),
            title: "Accepted work has not started".into(),
            detail: r.get("idempotency_key"),
            at: r.get("deadline_at"),
            session_id: Some(r.get("owner_session_id")),
            realm: Some(r.get("realm")),
            ..Default::default()
        })
        .collect();
    items.extend(super::outbox::attention(st, realm).await?);
    items.extend(super::phases::attention(st, realm).await?);
    Ok(items)
}

pub(crate) fn spawn(st: Arc<HeadState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            tokio::select! { _=st.shutdown.cancelled()=>return, _=tick.tick()=>{} }
            if let Err(error) = sweep(&st, now_ms()).await {
                tracing::warn!(%error,"obligation start sweep failed");
            }
            if let Err(error) = super::outbox::sweep(&st, now_ms()).await {
                tracing::warn!(%error,"obligation report sweep failed");
            }
            if let Err(error) = super::phases::sweep(&st, now_ms()).await {
                tracing::warn!(%error,"obligation phase sweep failed");
            }
        }
    });
}

pub(crate) async fn sweep(st: &HeadState, now: i64) -> Result<()> {
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    super::legacy::settle(&mut tx, None, now).await?;
    eligible(&mut tx, now).await?;
    let rows=sqlx::query("SELECT o.id,o.realm,o.owner_session_id,o.owner_epoch,o.idempotency_key,o.escalation_level,o.start_grace_ms,s.parent_id,
        o.waiter_type='session' AND o.waiter_id=o.owner_session_id AS self_owned
        FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch WHERE o.kind='command' AND o.state='created' AND o.deadline_at<=? AND o.next_action_at<=? ORDER BY o.next_action_at,o.id LIMIT 64")
        .bind(now).bind(now).fetch_all(&mut *tx).await?;
    let mut wakes = Vec::new();
    let mut notes = Vec::new();
    let mut changed = false;
    for row in rows {
        let id: String = row.get("id");
        let owner: String = row.get("owner_session_id");
        let realm: String = row.get("realm");
        let mut level = row.get::<i64, _>("escalation_level") + 1;
        let parent = row.get::<Option<String>, _>("parent_id").filter(|p| p != &owner);
        if level == 1 && row.get::<bool, _>("self_owned") {
            level = 2;
        }
        if level == 2 && parent.is_none() {
            level = 3;
        }
        if level > 3 {
            continue;
        }
        changed = true;
        let grace: i64 = row.get("start_grace_ms");
        let key = format!("obligation:{id}:start:{level}");
        let text = format!(
            "Accepted command {} has no command-correlated execution start. Obligation {id}, owner {owner}. This is not evidence that the work failed or may be abandoned.",
            row.get::<String, _>("idempotency_key")
        );
        let recipient = if level == 1 {
            Some(owner.clone())
        } else if level == 2 {
            parent
        } else {
            None
        };
        if let Some(recipient) = recipient {
            // The ownership/realm check is repeated under this write lock.
            if let Some(session) = sqlx::query_as::<_, crate::store::SessionRow>("SELECT * FROM sessions WHERE id=?")
                .bind(&recipient)
                .fetch_optional(&mut *tx)
                .await?
                .filter(|s| s.realm == realm && !s.incognito)
            {
                let worker = crate::remote::queue_obligation_notice(&mut tx, &session, &key, &id, text.clone()).await?;
                wakes.push(worker);
            }
        }
        sqlx::query("UPDATE obligations SET escalation_level=?,next_action_at=?,revision=revision+1 WHERE id=? AND state='created'")
            .bind(level)
            .bind(if level == 3 { None } else { Some(now + grace) })
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT OR IGNORE INTO obligation_events VALUES(?,?,?,?,?)")
            .bind(&id)
            .bind(key)
            .bind("start_stalled")
            .bind(now)
            .bind(format!("session:{owner}"))
            .execute(&mut *tx)
            .await?;
        if level == 3 {
            // Persist the attempt before a channel without dedupe sees it.
            // Ambiguous push outcomes are not retried; the row stays visible.
            let owner = sqlx::query_as::<_, crate::store::SessionRow>("SELECT * FROM sessions WHERE id=? AND realm=?")
                .bind(&owner)
                .bind(&realm)
                .fetch_one(&mut *tx)
                .await?;
            notes.push(crate::notify::Note {
                event: "failed",
                title: "Accepted work has not started".into(),
                message: text,
                priority: "high",
                labels: owner.all_labels(),
                session_id: Some(owner.id),
                ..Default::default()
            });
        }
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
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[tokio::test]
    async fn exact_start_episode_escalates_once_per_rung_without_transport_or_idle_inference() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        // Inject time below; no background scheduler races the fixture.
        st.shutdown.cancel();
        let worker = WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id=? WHERE id='session'").bind(worker.to_string()).execute(st.store.pool()).await.unwrap();
        worker_capability(st.store.pool(), worker, true, 0).await.unwrap();
        sqlx::query("INSERT INTO obligations(realm,kind,idempotency_key,owner_role,waiter_type,waiter_id,subject_refs,state,created_at,state_since,budget_basis,start_eligible_at,started_at)
            SELECT 'home','command','sample-'||value,'','session','session',json_object('action','input'),'acknowledged',0,0,'default_start',0,3700
            FROM json_each('[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20]')").execute(st.store.pool()).await.unwrap();
        let command = c6_proto::SessionCommand {
            command_id: "accepted".into(),
            session_id: "session".into(),
            kind: Some(c6_proto::session_command::Kind::Input(c6_proto::UserInput { text: "work".into(), ..Default::default() })),
            ..Default::default()
        };
        st.store
            .enqueue_command(&crate::store::NewCommand {
                id: "accepted",
                session_id: "session",
                worker_id: worker,
                data: command.encode_to_vec(),
                text: Some("work"),
            })
            .await
            .unwrap();
        let (due, eligible): (i64, i64) =
            sqlx::query_as("SELECT deadline_at,start_eligible_at FROM obligations WHERE idempotency_key='accepted'")
                .fetch_one(st.store.pool())
                .await
                .unwrap();
        assert_eq!(due - eligible, 30_000);
        let sent = st.notifier.sent_count();
        sweep(st, eligible + 14_000).await.unwrap();
        assert_eq!(st.notifier.sent_count(), sent);
        let ev = |seq, kind| SessionEvent { seq, ts_ms: due - 100, kind: Some(kind) };
        // CLI ownership/actor receipts do not disarm its deadline or start it.
        st.store
            .ingest(
                worker,
                "session",
                &[
                    ev(1, Kind::User(c6_proto::UserMessage { command_id: "accepted".into(), ..Default::default() })),
                    ev(
                        2,
                        Kind::TurnStarted(c6_proto::TurnStarted {
                            turn: 1,
                            pending_command_ids: vec!["accepted".into()],
                            ..Default::default()
                        }),
                    ),
                    ev(3, Kind::InputDelivered(c6_proto::InputDelivered { command_id: "accepted".into(), ..Default::default() })),
                ],
            )
            .await
            .unwrap();
        sweep(st, due - 1).await.unwrap();
        let level: i64 = sqlx::query_scalar("SELECT escalation_level FROM obligations WHERE idempotency_key='accepted'")
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(level, 0);
        sweep(st, due).await.unwrap();
        assert_eq!(st.notifier.sent_count(), sent + 1);
        for now in [due, due + 120000, due + 120000, due + 240000, due + 240000] {
            sweep(st, now).await.unwrap();
        }
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM obligation_events WHERE stage='start_stalled'")
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(events, 1);
        let notices: i64 =
            sqlx::query_scalar("SELECT count(*) FROM commands WHERE session_id='session' AND id LIKE 'obligation:%:start:%'")
                .fetch_one(st.store.pool())
                .await
                .unwrap();
        assert_eq!(notices, 0);
        assert_eq!(st.notifier.sent_count(), sent + 1);
        assert_eq!(attention(st, Some("home")).await.unwrap().len(), 1);
        assert_eq!(attention_count(st, "home").await.unwrap(), 1);
        assert!(attention(st, Some("another-realm")).await.unwrap().is_empty());
        let before: Option<i64> = sqlx::query_scalar("SELECT started_at FROM obligations WHERE idempotency_key='accepted'")
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(before, None);
        st.store
            .ingest(
                worker,
                "session",
                &[ev(4, Kind::InputDelivered(c6_proto::InputDelivered { command_id: "accepted".into(), started_turn: Some(1) }))],
            )
            .await
            .unwrap();
        assert!(attention(st, Some("home")).await.unwrap().is_empty());
        let started: Option<i64> = sqlx::query_scalar("SELECT started_at FROM obligations WHERE idempotency_key='accepted'")
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert!(started.is_some());
        sweep(st, due + 999999).await.unwrap();
        assert_eq!(st.notifier.sent_count(), sent + 1);
    }
}
