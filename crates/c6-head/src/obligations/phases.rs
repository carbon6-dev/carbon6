//! Missing-evidence escalation for typed waits. This never settles an outcome,
//! expires a worker observer, retries work, or drives a decision default.
use anyhow::Result;
use sqlx::{Row, SqliteConnection};

use crate::HeadState;

pub(super) async fn arm(tx: &mut SqliteConnection, id: &str, stage: &str, now: i64) -> Result<()> {
    let row = sqlx::query("SELECT realm,kind,state,subject_refs FROM obligations WHERE id=?").bind(id).fetch_one(&mut *tx).await?;
    if row.get::<String, _>("state") != stage {
        return Ok(());
    }
    let kind: String = row.get("kind");
    if !matches!(kind.as_str(), "subscription" | "handoff" | "status_tick") {
        return Ok(());
    }
    let realm: String = row.get("realm");
    let receipt = super::exact::setting(tx, &realm, "receipt_ms", 120000, 1000, 3600000).await?;
    let (budget, due, next, basis) = match (kind.as_str(), stage) {
        ("subscription", "started") => {
            let refs: serde_json::Value = serde_json::from_str(row.get("subject_refs"))?;
            let expiry = refs["expires_at_ms"].as_i64().unwrap_or(now);
            (receipt, expiry, expiry.max(now).saturating_add(receipt), "observer_expiry")
        }
        ("status_tick", "started") => {
            let work = super::exact::setting(tx, &realm, "work_ms", 1800000, 1000, 86400000).await?;
            (work, now + work, now + work, "status_report")
        }
        ("subscription" | "status_tick" | "handoff", "finished" | "delivered") => (receipt, now + receipt, now + receipt, "receipt"),
        _ => return Ok(()),
    };
    sqlx::query(
        "UPDATE obligations SET budget_ms=?,budget_basis=?,deadline_at=?,next_action_at=?,start_grace_ms=?,episode=episode+1,escalation_level=0 WHERE id=?",
    )
    .bind(budget)
    .bind(basis)
    .bind(due)
    .bind(next)
    .bind(receipt)
    .bind(id)
    .execute(tx)
    .await?;
    Ok(())
}

const DUE: &str = "SELECT o.*,s.parent_id FROM obligations o INDEXED BY obligations_due \
    LEFT JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
    WHERE o.next_action_at IS NOT NULL AND o.next_action_at<=? \
    AND o.kind IN ('subscription','handoff','status_tick') AND o.state NOT IN ('acknowledged','abandoned') \
    AND (o.owner_session_id IS NULL OR s.id IS NOT NULL) ORDER BY o.next_action_at LIMIT 64";

pub(crate) async fn sweep(st: &HeadState, now: i64) -> Result<()> {
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let rows = sqlx::query(DUE).bind(now).fetch_all(&mut *tx).await?;
    let changed = !rows.is_empty();
    let mut wakes = Vec::new();
    let mut notes = Vec::new();
    for row in rows {
        let id: String = row.get("id");
        let realm: String = row.get("realm");
        let kind: String = row.get("kind");
        let state: String = row.get("state");
        let owner: Option<String> = row.get("owner_session_id");
        let refs: serde_json::Value = serde_json::from_str(row.get("subject_refs"))?;
        let issuer = refs["issuer"].as_str().map(str::to_owned);
        let lead = refs["topology"].as_str().map(str::to_owned).or(issuer.clone());
        let first = if kind == "handoff" && matches!(state.as_str(), "finished" | "delivered") {
            issuer.clone()
        } else {
            owner.clone().or(lead.clone())
        };
        let second = if kind == "handoff" { lead.or(issuer) } else { row.get("parent_id") };
        let rung = row.get::<i64, _>("escalation_level") + 1;
        if rung > 3 {
            continue;
        }
        let episode: i64 = row.get("episode");
        let key = format!("obligation:{id}:phase:{episode}:{rung}");
        let text = format!(
            "Obligation {id} ({kind}) remains {state} without its next exact receipt. This is missing evidence, not proof of failure or permission to retry, cancel or abandon work. A worker observer still owns its expiry; no head timeout result has been invented."
        );
        let recipient = match rung {
            1 => first.clone(),
            2 => second.filter(|s| Some(s) != first.as_ref()),
            _ => None,
        };
        if let Some(recipient) = recipient {
            let session: Option<crate::store::SessionRow> =
                sqlx::query_as("SELECT * FROM sessions WHERE id=? AND realm=? AND archived=0 AND observed=0")
                    .bind(recipient)
                    .bind(&realm)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(session) = session.filter(|s| !st.store.is_incognito(&s.id) && s.worker_id.parse::<c6_core::WorkerId>().is_ok()) {
                wakes.push(crate::remote::queue_obligation_notice(&mut tx, &session, &key, &id, text.clone()).await?);
            }
        }
        let grace = row.get::<Option<i64>, _>("start_grace_ms").unwrap_or(120000).clamp(1000, 3600000);
        sqlx::query("INSERT OR IGNORE INTO obligation_events VALUES(?,?,?,?,?)")
            .bind(&id)
            .bind(&key)
            .bind("phase_stalled")
            .bind(now)
            .bind(&state)
            .execute(&mut *tx)
            .await?;
        // Commit the last rung before handing off to a non-deduplicating push
        // channel. Ambiguous push results are never replayed.
        sqlx::query(
            "UPDATE obligations SET escalation_level=?,next_action_at=?,last_error='phase_evidence_missing',revision=revision+1 WHERE id=?",
        )
        .bind(rung)
        .bind(if rung == 3 { None } else { Some(now + grace) })
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        if rung == 3 {
            let labels = if let Some(session) = &first {
                sqlx::query_as::<_, crate::store::SessionRow>("SELECT * FROM sessions WHERE id=? AND realm=?")
                    .bind(session)
                    .bind(&realm)
                    .fetch_optional(&mut *tx)
                    .await?
                    .map(|s| s.all_labels())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            notes.push(crate::notify::Note {
                event: "failed",
                title: "Obligation needs attention".into(),
                message: text,
                session_id: first,
                labels,
                priority: "high",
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
        st.registry.bump();
        st.attention.changed();
    }
    Ok(())
}

pub(crate) async fn attention_count(st: &HeadState, realm: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM obligations o \
        LEFT JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
        WHERE o.kind IN ('subscription','handoff','status_tick') AND o.state NOT IN ('acknowledged','abandoned') \
        AND o.escalation_level=3 AND (o.owner_session_id IS NULL OR s.id IS NOT NULL) AND o.realm=?",
    )
    .bind(realm)
    .fetch_one(st.store.pool())
    .await?)
}

pub(crate) async fn attention(st: &HeadState, realm: Option<&str>) -> Result<Vec<c6_api::AttentionItem>> {
    let rows = sqlx::query(
        "SELECT o.id,o.realm,o.kind,o.state,o.state_since,coalesce(o.owner_session_id,json_extract(o.subject_refs,'$.issuer')) AS session \
        FROM obligations o LEFT JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
        WHERE o.kind IN ('subscription','handoff','status_tick') AND o.state NOT IN ('acknowledged','abandoned') AND o.escalation_level=3 \
        AND (o.owner_session_id IS NULL OR s.id IS NOT NULL) AND (?1 IS NULL OR o.realm=?1) ORDER BY o.state_since,o.id LIMIT 500",
    )
    .bind(realm)
    .fetch_all(st.store.pool())
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| c6_api::AttentionItem {
            key: format!("obligation:phase:{}", row.get::<String, _>("id")),
            kind: "notice".into(),
            title: "Obligation needs attention".into(),
            detail: format!("{}: {} — next exact receipt missing", row.get::<String, _>("kind"), row.get::<String, _>("state")),
            at: row.get("state_since"),
            session_id: row.get("session"),
            realm: Some(row.get("realm")),
            ..Default::default()
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn phase_escalation_is_indexed_bounded_replay_safe_and_does_not_expire_observers() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        sqlx::query("UPDATE sessions SET worker_id=? WHERE id='session'")
            .bind(c6_core::WorkerId::new().to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        let now = c6_core::now_ms();
        let mut tx = st.store.pool().begin().await.unwrap();
        let id: String = sqlx::query_scalar("INSERT INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_epoch,waiter_type,waiter_id,subject_refs,created_at,state_since,state,started_at,budget_basis) SELECT realm,'subscription','typed','session',ownership_epoch,'session','session',json_object('expires_at_ms',?1),?1,?1,'started',?1,'observer_expiry' FROM sessions WHERE id='session' RETURNING id")
            .bind(now).fetch_one(&mut *tx).await.unwrap();
        arm(&mut tx, &id, "started", now).await.unwrap();
        tx.commit().await.unwrap();
        // DUE is a source constant; there is no caller-supplied SQL here.
        let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {DUE}")))
            .bind(now)
            .fetch_all(st.store.pool())
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get("detail"))
            .collect();
        assert!(plan.iter().any(|p| p.contains("obligations_due")), "{plan:?}");
        let sent = st.notifier.sent_title_count("failed", "Obligation needs attention");
        sweep(st, now + 119999).await.unwrap();
        assert!(attention(st, Some("home")).await.unwrap().is_empty());
        for at in [now + 120000, now + 120000, now + 240000, now + 240000, now + 360000, now + 360000] {
            sweep(st, at).await.unwrap();
        }
        let evidence: (String, bool, i64) = sqlx::query_as("SELECT state,outcome IS NULL,escalation_level FROM obligations WHERE id=?")
            .bind(&id)
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(evidence, ("started".into(), true, 3));
        assert_eq!(st.notifier.sent_title_count("failed", "Obligation needs attention"), sent + 1);
        assert_eq!(attention(st, Some("home")).await.unwrap().len(), 1);
        assert!(attention(st, Some("other")).await.unwrap().is_empty());
        let mut tx = st.store.pool().begin().await.unwrap();
        super::super::exact::advance(&mut tx, &id, "finished", now + 360001, "fixture:result", "expired").await.unwrap();
        tx.commit().await.unwrap();
        assert!(attention(st, Some("home")).await.unwrap().is_empty());
    }
}
