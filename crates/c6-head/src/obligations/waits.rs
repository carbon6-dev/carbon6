//! Projection of worker-owned one-shot observers. The head never polls the
//! target or runs a second expiry driver; only durable journal evidence settles
//! a registration. All writes share the authenticated journal ingest transaction.

use anyhow::Result;
use c6_proto::{SessionEvent, SubscriptionWait, TaskNotice, session_event::Kind};
use sqlx::Row;
use sqlx::SqliteConnection;

use super::exact::advance;

fn valid(wait: &SubscriptionWait) -> bool {
    !wait.registration_id.is_empty()
        && !wait.command_id.is_empty()
        && !wait.target.is_empty()
        && (matches!(wait.condition.as_str(), "finished" | "failure" | "progress")
            || wait.condition.strip_prefix("phase:").is_some_and(|phase| !phase.is_empty()))
        && wait.expires_at_ms > 0
}

pub(crate) async fn hydrate(st: &crate::HeadState, sessions: &mut [c6_api::Session]) -> Result<()> {
    let ids = serde_json::to_string(&sessions.iter().map(|s| &s.id).collect::<Vec<_>>())?;
    let rows = sqlx::query(
        "WITH ranked AS (SELECT o.*,count(*) OVER(PARTITION BY o.owner_session_id) AS n,\
         row_number() OVER(PARTITION BY o.owner_session_id ORDER BY o.last_error IS NULL,o.state='started',o.created_at,o.id) AS rank \
         FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
         WHERE o.kind='subscription' AND o.state NOT IN ('acknowledged','abandoned') \
         AND s.id IN (SELECT value FROM json_each(?))) SELECT * FROM ranked WHERE rank=1",
    )
    .bind(ids)
    .fetch_all(st.store.pool())
    .await?;
    for session in sessions.iter_mut() {
        session.pending_observer = None;
        if let Some(row) =
            rows.iter().find(|row| row.get::<String, _>("owner_session_id") == session.id && row.get::<String, _>("realm") == session.realm)
        {
            let refs: serde_json::Value = serde_json::from_str(row.get("subject_refs"))?;
            session.pending_observer = Some(c6_api::PendingObserver {
                count: row.get("n"),
                registration_id: refs["registration"].as_str().unwrap_or_default().into(),
                target: refs["target"].as_str().unwrap_or_default().into(),
                condition: refs["condition"].as_str().unwrap_or_default().into(),
                state: row.get("state"),
                outcome: row.get("outcome"),
                expires_at: refs["expires_at_ms"].as_i64().unwrap_or_default(),
            });
        }
    }
    Ok(())
}

pub(crate) async fn record(tx: &mut SqliteConnection, session: &str, ev: &SessionEvent, now: i64) -> Result<()> {
    let reference = format!("journal:{session}:{}", ev.seq);
    match &ev.kind {
        Some(Kind::SubscriptionWait(wait)) if valid(wait) && wait.outcome.is_empty() => {
            sqlx::query(
                "INSERT INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,\
                 subject_refs,created_at,state_since,budget_basis,exact_capable) \
                 SELECT realm,'subscription',json_array(id,?2),id,agent,ownership_epoch,'session',id,?3,?4,?4,'observer_expiry',1 \
                 FROM sessions WHERE id=?1 ON CONFLICT(realm,kind,idempotency_key) DO NOTHING",
            )
            .bind(session)
            .bind(&wait.registration_id)
            .bind(
                serde_json::json!({"registration":wait.registration_id,"command":wait.command_id,
                "target":wait.target,"condition":wait.condition,"expires_at_ms":wait.expires_at_ms,"registration_seq":ev.seq})
                .to_string(),
            )
            .bind(now)
            .execute(&mut *tx)
            .await?;
            let id: String = sqlx::query_scalar(
                "SELECT id FROM obligations WHERE kind='subscription' AND owner_session_id=? AND idempotency_key=json_array(?,?)",
            )
            .bind(session)
            .bind(session)
            .bind(&wait.registration_id)
            .fetch_one(&mut *tx)
            .await?;
            advance(tx, &id, "started", now, &reference, "").await?;
            // This deadline is display evidence only: the worker's observer owns
            // expiry and its result. Never enqueue a head-side timeout or retry.
            sqlx::query("UPDATE obligations SET deadline_at=? WHERE id=? AND state='started' AND deadline_at IS NULL")
                .bind(wait.expires_at_ms)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        Some(Kind::NoticeQueued(notice)) => {
            if let Some(task) = &notice.task_notice {
                result(tx, session, &notice.command_id, task, now, &reference).await?;
            }
        }
        Some(Kind::InputDelivered(input)) => {
            receipt(tx, session, &input.command_id, false, now, &reference).await?;
        }
        Some(Kind::User(input)) if input.blocked.is_empty() => {
            receipt(tx, session, &input.command_id, false, now, &reference).await?;
        }
        _ => {}
    }
    Ok(())
}

async fn result(tx: &mut SqliteConnection, session: &str, command: &str, task: &TaskNotice, now: i64, reference: &str) -> Result<()> {
    let (registration, outcome) = match &task.subscription {
        Some(wait)
            if valid(wait)
                && matches!(
                    wait.outcome.as_str(),
                    "matched" | "task_ended" | "expired" | "interrupted" | "superseded" | "observer_unavailable"
                ) =>
        {
            (Some(wait), wait.outcome.as_str())
        }
        _ if !task.wait_command_id.is_empty() => (None, "interrupted"),
        _ => return Ok(()),
    };
    let ids: Vec<String> = if let Some(wait) = registration {
        sqlx::query_scalar(
            "SELECT id FROM obligations WHERE kind='subscription' AND owner_session_id=?1 AND state!='abandoned' \
             AND idempotency_key=json_array(?1,?2) AND json_extract(subject_refs,'$.command')=?3 \
             AND json_extract(subject_refs,'$.target')=?4 AND json_extract(subject_refs,'$.condition')=?5 \
             AND json_extract(subject_refs,'$.expires_at_ms')=?6",
        )
        .bind(session)
        .bind(&wait.registration_id)
        .bind(&wait.command_id)
        .bind(&wait.target)
        .bind(&wait.condition)
        .bind(wait.expires_at_ms)
        .fetch_all(&mut *tx)
        .await?
    } else {
        sqlx::query_scalar("SELECT id FROM obligations WHERE kind='subscription' AND owner_session_id=? AND state='started' AND json_extract(subject_refs,'$.command')=?")
            .bind(session).bind(&task.wait_command_id).fetch_all(&mut *tx).await?
    };
    for id in ids {
        advance(tx, &id, "finished", now, reference, outcome).await?;
        sqlx::query("UPDATE obligations SET subject_refs=json_set(subject_refs,'$.result_command',?) WHERE id=? AND json_extract(subject_refs,'$.result_command') IS NULL")
            .bind(command).bind(id).execute(&mut *tx).await?;
    }
    Ok(())
}

pub(super) async fn receipt(
    tx: &mut SqliteConnection,
    session: &str,
    command: &str,
    consumed: bool,
    now: i64,
    reference: &str,
) -> Result<()> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM obligations WHERE owner_session_id=? AND kind='subscription' AND state NOT IN ('acknowledged','abandoned') \
         AND json_extract(subject_refs,'$.result_command')=?",
    )
    .bind(session)
    .bind(command)
    .fetch_all(&mut *tx)
    .await?;
    for id in ids {
        advance(tx, &id, "delivered", now, reference, "").await?;
        if consumed {
            advance(tx, &id, "acknowledged", now, reference, "").await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn observer_hydration_is_exact_owner_realm_and_epoch_scoped() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        let owner = st.store.session("session").await.unwrap().unwrap();
        let mut child = owner.clone();
        child.id = "hidden-child".into();
        child.parent_id = Some(owner.id.clone());
        child.parent_call_id = Some("delegation".into());
        st.store.create_session(&child, &[], false).await.unwrap();
        let mut tx = st.store.pool().begin().await.unwrap();
        for (id, registration) in [("session", "visible"), ("hidden-child", "hidden")] {
            record(
                &mut tx,
                id,
                &SessionEvent {
                    seq: 1,
                    ts_ms: 1,
                    kind: Some(Kind::SubscriptionWait(SubscriptionWait {
                        registration_id: registration.into(),
                        command_id: format!("subscription:{registration}"),
                        target: "task:fixture".into(),
                        condition: "finished".into(),
                        expires_at_ms: 900000,
                        ..Default::default()
                    })),
                },
                1,
            )
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
        let mut sessions = vec![crate::convert::session(&owner, None)];
        hydrate(st, &mut sessions).await.unwrap();
        let evidence = sessions[0].pending_observer.as_ref().unwrap();
        assert_eq!(evidence.count, 1);
        assert_eq!(evidence.registration_id, "visible");
        sessions[0].realm = "another-realm".into();
        hydrate(st, &mut sessions).await.unwrap();
        assert!(sessions[0].pending_observer.is_none());
        sessions[0].realm = owner.realm;
        sqlx::query("UPDATE sessions SET ownership_epoch=ownership_epoch+1 WHERE id='session'").execute(st.store.pool()).await.unwrap();
        hydrate(st, &mut sessions).await.unwrap();
        assert!(sessions[0].pending_observer.is_some(), "authorized placement rebind preserves an unsettled promise");
        sqlx::query("UPDATE obligations SET owner_epoch=owner_epoch-1 WHERE kind='subscription' AND owner_session_id='session'")
            .execute(st.store.pool())
            .await
            .unwrap();
        hydrate(st, &mut sessions).await.unwrap();
        assert!(sessions[0].pending_observer.is_none());
    }
}
