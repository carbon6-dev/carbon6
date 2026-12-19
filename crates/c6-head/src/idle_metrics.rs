//! Passive measurements only. A message is classified against the same
//! database snapshot in which it is queued, not against a prior sweep.

use c6_core::now_ms;
use c6_proto::{SessionEvent, session_event::Kind};
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};

use crate::HeadState;
use crate::store::{NewCommand, SessionRow};

fn eligible(s: &SessionRow) -> bool {
    !s.incognito && s.parent_call_id.is_none() && !s.observed && s.archived == 0 && !crate::watchers::is_watcher(s)
}

const BLOCKERS_SQL: &str = "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT s.id FROM sessions s JOIN tree t ON s.parent_id = t.id \
         WHERE s.parent_call_id IS NOT NULL AND +s.realm = (SELECT realm FROM sessions WHERE id = ?1)) \
         SELECT EXISTS(SELECT 1 FROM sessions s JOIN tree t ON t.id = s.id WHERE s.archived = 0 AND \
           (s.notices_proceeding OR (s.id != ?1 AND s.status IN ('running', 'waiting', 'starting')))) \
         OR EXISTS(SELECT 1 FROM running_tasks WHERE counted = 1 AND session_id IN tree) \
         OR EXISTS(SELECT 1 FROM obligations o JOIN sessions p ON p.id=o.owner_session_id AND p.ownership_epoch=o.owner_epoch \
           WHERE p.id IN tree AND o.kind='subscription' AND o.state IN ('created','started')) \
         OR EXISTS(SELECT 1 FROM obligation_waits WHERE parent_id IN tree) \
         OR EXISTS(SELECT 1 FROM commands WHERE session_id IN tree AND state IN ('pending', 'held') AND text IS NOT NULL), \
         EXISTS(SELECT 1 FROM decisions d WHERE d.realm = (SELECT realm FROM sessions WHERE id = ?1) \
           AND d.state IN ('open', 'snoozed') AND d.ref NOT LIKE 'watch:%' AND d.kind != 'task' \
           AND (json_extract(d.context, '$.session') IN tree OR EXISTS(SELECT 1 FROM json_each(d.sessions) WHERE value IN tree)))";

async fn blockers(db: &mut SqliteConnection, id: &str) -> anyhow::Result<(bool, bool)> {
    Ok(sqlx::query_as(BLOCKERS_SQL).bind(id).fetch_one(db).await?)
}

fn subscribed(events: &[SessionEvent]) -> bool {
    use c6_tools::subscriptions::{WAIT_ACCEPTED, WAIT_ALREADY};
    let Some((i, result)) = events.iter().enumerate().rev().find_map(|(i, event)| match &event.kind {
        Some(Kind::ToolResult(r))
            if matches!(r.tool.as_str(), "wait_for" | "mcp__carbon6__wait_for")
                && !r.is_error
                && r.output.contains(WAIT_ACCEPTED)
                && !r.output.contains(WAIT_ALREADY) =>
        {
            Some((i, r))
        }
        _ => None,
    }) else {
        return false;
    };
    let id = format!("subscription:{}", result.call_id);
    !events[i + 1..].iter().any(|event| match &event.kind {
        Some(Kind::NoticeQueued(n)) => n.command_id == id || n.task_notice.as_ref().is_some_and(|notice| notice.wait_command_id == id),
        Some(Kind::User(u)) => u.command_id == id,
        _ => false,
    })
}

/// Typed registrations own the wait once journaled, even across rewind. The
/// legacy reader remains a compatibility adapter for old-worker admissions,
/// including a later admission following a capability downgrade.
pub(crate) async fn subscription_wait(db: &mut SqliteConnection, id: &str, events: &[SessionEvent]) -> anyhow::Result<bool> {
    let typed: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT json_extract(o.subject_refs,'$.registration_seq'),json_extract(o.subject_refs,'$.command'),o.state \
         FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm AND s.ownership_epoch=o.owner_epoch \
         WHERE o.kind='subscription' AND s.id=? ORDER BY json_extract(o.subject_refs,'$.registration_seq') DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    if let Some((seq, command, state)) = typed {
        let legacy_after = events.iter().any(|event| {
            event.seq as i64 > seq
                && matches!(&event.kind,
            Some(Kind::ToolResult(r)) if matches!(r.tool.as_str(), "wait_for" | "mcp__carbon6__wait_for")
                && !r.is_error && r.output.contains(c6_tools::subscriptions::WAIT_ACCEPTED)
                && !r.output.contains(c6_tools::subscriptions::WAIT_ALREADY)
                && format!("subscription:{}", r.call_id) != command)
        });
        if !legacy_after {
            return Ok(matches!(state.as_str(), "created" | "started"));
        }
    }
    Ok(subscribed(events))
}

async fn interval(db: &mut SqliteConnection, id: &str, reason: Option<&str>, now: i64) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE liveness_intervals SET ended_at = MAX(started_at, ?2) WHERE session_id = ?1 AND ended_at IS NULL AND reason IS NOT ?3",
    )
    .bind(id)
    .bind(now)
    .bind(reason)
    .execute(&mut *db)
    .await?;
    if let Some(reason) = reason {
        sqlx::query("INSERT OR IGNORE INTO liveness_intervals (session_id, started_at, reason) VALUES (?, ?, ?)")
            .bind(id)
            .bind(now)
            .bind(reason)
            .execute(db)
            .await?;
    }
    Ok(())
}

async fn reason(db: &mut SqliteConnection, s: &SessionRow, events: &[SessionEvent]) -> anyhow::Result<Option<&'static str>> {
    let idle: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sessions s WHERE s.id = ? AND s.last_seq = ? AND s.status = 'idle' \
         AND s.end_reason = 'completed' AND s.archived = 0 AND EXISTS (SELECT 1 FROM records r \
         WHERE r.realm = s.realm AND r.collection = 'work' AND json_extract(r.fields, '$.status') = 'open' \
         AND EXISTS (SELECT 1 FROM json_each(r.fields, '$.attached') a WHERE json_extract(a.value, '$.ref') = 'session:' || s.id)))",
    )
    .bind(&s.id)
    .bind(s.last_seq)
    .fetch_one(&mut *db)
    .await?;
    if !idle {
        return Ok(None);
    }
    let (work, decision) = blockers(db, &s.id).await?;
    Ok(Some(if work || subscription_wait(db, &s.id, events).await? {
        "waiting_work"
    } else if decision {
        "waiting_person"
    } else {
        "no_work_in_flight"
    }))
}

async fn snapshot(st: &HeadState, id: &str) -> anyhow::Result<Option<(SessionRow, Vec<SessionEvent>)>> {
    let Some(s) = st.store.session(id).await?.filter(eligible) else { return Ok(None) };
    if s.status != "idle" || s.end_reason != "completed" || crate::work::holding(st, &format!("session:{id}")).await?.is_empty() {
        return Ok(None);
    }
    // Legacy workers only recorded subscription admission in the journal.
    let events = st.store.effective_events(id).await?;
    Ok(Some((s, events)))
}

async fn register(db: &mut SqliteConnection, id: &str) -> anyhow::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO liveness_misses(session_id) VALUES (?)").bind(id).execute(db).await?;
    Ok(())
}

pub(crate) async fn enqueue_user(st: &HeadState, c: &NewCommand<'_>) -> anyhow::Result<()> {
    let sample = snapshot(st, c.session_id).await?;
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    crate::agent_ops::cancel_placement(&mut tx, c.session_id, "Superseded by new user input.").await?;
    if let Some((s, events)) = sample {
        if reason(&mut tx, &s, &events).await? == Some("no_work_in_flight") {
            register(&mut tx, &s.id).await?;
            sqlx::query("UPDATE liveness_misses SET misses = misses + 1 WHERE session_id = ?").bind(&s.id).execute(&mut *tx).await?;
        }
        interval(&mut tx, &s.id, None, now_ms()).await?;
    }
    crate::store::insert_command(&mut tx, c, false).await?;
    tx.commit().await?;
    Ok(())
}

async fn observe(st: &HeadState, id: &str, now: i64) -> anyhow::Result<()> {
    let sample = snapshot(st, id).await?;
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let state = if let Some((s, events)) = sample { reason(&mut tx, &s, &events).await? } else { None };
    if state.is_some() {
        register(&mut tx, id).await?;
    }
    interval(&mut tx, id, state, now).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn on_activity(st: &HeadState, id: &str, events: &[SessionEvent]) {
    if !st.store.is_incognito(id)
        && events.iter().any(|e| {
            matches!(
                e.kind,
                Some(
                    Kind::TurnStarted(_) | Kind::TurnEnded(_) | Kind::BackgroundTask(_) | Kind::SubagentReported(_) | Kind::NoticeQueued(_)
                )
            )
        })
        && let Ok(Some(s)) = st.store.session(id).await
    {
        let owner = s.root_id.as_deref().filter(|_| s.parent_call_id.is_some()).unwrap_or(id);
        if let Err(error) = observe(st, owner, now_ms()).await {
            tracing::warn!(session = owner, %error, "recording idle interval");
        }
    }
}

pub(crate) async fn sweep_at(st: &HeadState, now: i64) -> anyhow::Result<()> {
    // Closing work or archiving a session need not produce a journal event.
    sqlx::query(
        "UPDATE liveness_intervals SET ended_at = MAX(started_at, ?) WHERE ended_at IS NULL AND NOT EXISTS (\
        SELECT 1 FROM sessions s JOIN records r ON r.realm = s.realm AND r.collection = 'work' \
        WHERE s.id = liveness_intervals.session_id AND s.archived = 0 AND s.status = 'idle' \
        AND json_extract(r.fields, '$.status') = 'open' AND EXISTS (SELECT 1 FROM json_each(r.fields, '$.attached') a \
        WHERE json_extract(a.value, '$.ref') = 'session:' || s.id))",
    )
    .bind(now)
    .execute(st.store.pool())
    .await?;
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT session_id FROM liveness_intervals WHERE ended_at IS NULL AND reason != 'no_work_in_flight'")
            .fetch_all(st.store.pool())
            .await?;
    for id in ids {
        observe(st, &id, now).await?;
    }
    Ok(())
}

pub(crate) async fn metrics(st: &HeadState, session: Option<&str>) -> anyhow::Result<Vec<Value>> {
    let rows = sqlx::query(
        "SELECT session_id, misses, (SELECT json_group_array(json_object('started_at', started_at, 'ended_at', ended_at, 'reason', reason)) \
          FROM (SELECT started_at, ended_at, reason FROM liveness_intervals WHERE session_id = i.session_id ORDER BY id DESC LIMIT 50)) AS intervals \
         FROM liveness_misses i WHERE (?1 IS NULL OR i.session_id = ?1) ORDER BY (SELECT MAX(id) FROM liveness_intervals WHERE session_id = i.session_id) DESC LIMIT 200",
    ).bind(session).fetch_all(st.store.pool()).await?;
    Ok(rows
        .iter()
        .map(|r| {
            json!({
                "session_id": r.get::<String, _>("session_id"), "misses": r.get::<i64, _>("misses"),
                "intervals": serde_json::from_str::<Value>(&r.get::<String, _>("intervals")).unwrap_or_default(),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn compatibility_wait_reader_keeps_legacy_queue_semantics_without_replacing_activity_checks() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        let mut conn = st.store.pool().acquire().await.unwrap();
        assert_eq!(blockers(&mut conn, "session").await.unwrap(), (false, false));
        sqlx::query("INSERT INTO remote_delegations(command_id,child_id,parent_id,call_id,state,created_at) VALUES('legacy-wait','not-yet-uploaded','session','call','waiting',1)")
            .execute(&mut *conn).await.unwrap();
        assert_eq!(blockers(&mut conn, "session").await.unwrap(), (true, false));
        sqlx::query("UPDATE remote_delegations SET state='reported' WHERE command_id='legacy-wait'").execute(&mut *conn).await.unwrap();
        assert_eq!(blockers(&mut conn, "session").await.unwrap(), (false, false), "legacy queue completion is not a consumption claim");
        let unresolved: i64 = sqlx::query_scalar("SELECT count(*) FROM obligations WHERE kind='subagent' AND state!='acknowledged'")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(unresolved, 1, "a generic open obligation must not replace this compatibility predicate");
        sqlx::query("INSERT INTO running_tasks(session_id,task_id,counted) VALUES('session','actual-task',1)")
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(blockers(&mut conn, "session").await.unwrap(), (true, false), "real activity remains an independent blocker");
    }

    #[tokio::test]
    async fn blocker_walk_uses_parent_index() {
        crate::store::tests::assert_parent_walk_plan(BLOCKERS_SQL, &[Some("fixture")]).await;
    }

    #[test]
    fn process_receipt_settles_only_its_own_subscription() {
        let mut events = vec![SessionEvent {
            kind: Some(Kind::ToolResult(c6_proto::ToolResult {
                tool: "wait_for".into(),
                call_id: "fixture-wait".into(),
                output: c6_tools::subscriptions::WAIT_ACCEPTED.into(),
                ..Default::default()
            })),
            ..Default::default()
        }];
        assert!(subscribed(&events));
        events.push(SessionEvent {
            kind: Some(Kind::NoticeQueued(c6_proto::NoticeQueued {
                command_id: "liveness:fixture".into(),
                task_notice: Some(c6_proto::TaskNotice { wait_command_id: "subscription:other".into(), ..Default::default() }),
                ..Default::default()
            })),
            ..Default::default()
        });
        assert!(subscribed(&events));
        let Some(Kind::NoticeQueued(notice)) = events.last_mut().unwrap().kind.as_mut() else { unreachable!() };
        notice.task_notice.as_mut().unwrap().wait_command_id = "subscription:fixture-wait".into();
        assert!(!subscribed(&events));
    }

    #[tokio::test]
    async fn upgrade_preserves_nonempty_misses_and_intervals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true))
            .await
            .unwrap();
        let old = sqlx::migrate::Migrator {
            migrations: crate::store::MIGRATOR.iter().filter(|m| m.version <= 124).cloned().collect(),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        old.run(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at) VALUES('fixture','worker','Fixture','','connection','mock','idle',1,2)")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO session_idle(session_id,misses,state,left_to_do) VALUES('fixture',7,'checking','retired continuation')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO session_idle_intervals(id,session_id,started_at,ended_at,reason) VALUES(3,'fixture',11,22,'waiting_work'),(9,'fixture',33,NULL,'no_work_in_flight')")
            .execute(&pool).await.unwrap();
        pool.close().await;
        let store = crate::store::Store::open(&path).await.unwrap();
        let misses: i64 =
            sqlx::query_scalar("SELECT misses FROM liveness_misses WHERE session_id='fixture'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(misses, 7);
        let intervals: Vec<(i64, String, i64, Option<i64>, String)> =
            sqlx::query_as("SELECT id,session_id,started_at,ended_at,reason FROM liveness_intervals ORDER BY id")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(
            intervals,
            vec![(3, "fixture".into(), 11, Some(22), "waiting_work".into()), (9, "fixture".into(), 33, None, "no_work_in_flight".into()),]
        );
        store.pool().close().await;
    }

    #[tokio::test]
    async fn migration_removes_continuation_state() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name IN ('session_idle','session_idle_intervals')")
            .fetch_one(head.state.store.pool())
            .await
            .unwrap();
        assert_eq!(tables, 0);
    }
}
