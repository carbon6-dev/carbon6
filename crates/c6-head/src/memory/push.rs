//! Hand off current, scoped notes to ordinary durable worker notices. The
//! worker journals and replays those; there is no memory acknowledgement.
use super::*;
use crate::store::{NewCommand, insert_command};
use c6_proto::{DelegationEnded, SessionCommand, TaskNotice, session_command::Kind};
use prost::Message;
use std::{sync::Arc, time::Duration};

pub(crate) async fn run(st: Arc<HeadState>) -> anyhow::Result<()> {
    let mut rev = None;
    loop {
        // Idle sessions get no notice: they read current notes from their
        // settings, which lazy workers pull again after a new config_rev.
        match announce(&st, rev).await {
            Ok(now) => rev = Some(now),
            Err(e) => tracing::warn!("reading memory revision: {e:#}"),
        }
        let result = tokio::select! {
            _ = st.shutdown.cancelled() => return Ok(()),
            result = sweep(&st, now_ms()) => result,
        };
        match result {
            Ok(64) => continue,
            Ok(_) => (),
            Err(e) => tracing::warn!("reading pending memory changes: {e:#}"),
        }
        tokio::select! {
            _ = st.shutdown.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(1)) => (),
        }
    }
}

/// The notes' revision, announcing settings changes when it moved since `seen`.
async fn announce(st: &HeadState, seen: Option<i64>) -> anyhow::Result<i64> {
    let rev: i64 = sqlx::query_scalar("SELECT rev FROM memory_rev WHERE id = 1").fetch_one(&st.store.pool).await?;
    if seen.is_some_and(|seen| seen != rev) {
        st.registry.config_changed();
    }
    Ok(rev)
}

async fn sweep(st: &HeadState, now: i64) -> anyhow::Result<usize> {
    let rows: Vec<(i64, String, String, i64)> =
        sqlx::query_as("SELECT seq,session,note,version FROM memory_push WHERE command IS NULL AND due<=? ORDER BY due,seq LIMIT 64")
            .bind(now)
            .fetch_all(&st.store.pool)
            .await?;
    for (seq, session, note, version) in &rows {
        if let Err(e) = deliver(st, *seq, session, note, *version).await {
            tracing::warn!(seq, "queueing memory change: {e:#}");
            sqlx::query("UPDATE memory_push SET due=? WHERE seq=? AND command IS NULL")
                .bind(now + 5000)
                .bind(seq)
                .execute(&st.store.pool)
                .await?;
        }
    }
    Ok(rows.len())
}

async fn deliver(st: &HeadState, seq: i64, session: &str, note: &str, version: i64) -> anyhow::Result<()> {
    let pool = &st.store.pool;
    let Some(s) = st.store.session(session).await?.filter(|s| s.archived == 0 && !s.incognito && s.status != "failed") else {
        sqlx::query("DELETE FROM memory_push WHERE seq=? AND command IS NULL").bind(seq).execute(pool).await?;
        return Ok(());
    };
    let project = crate::sessions::session_project(st, &s, None).await?;
    let ctx = select::Context::new(st, &s, project.as_deref()).await?;
    let template = crate::prompts::get(st, "memory.changed", &s.realm).await;
    let commons = crate::grants::reads_commons(st, &s.realm).await;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // Superseded, withdrawn or out-of-scope candidates must not leak a
    // stale body. A newer revision has its own candidate.
    let mut candidate = get(&mut tx, note, &s.realm).await?;
    if candidate.is_none() && commons {
        candidate = get(&mut tx, note, crate::realms::COMMONS).await?.filter(|m| m.details.fact.is_some());
    }
    let Some(m) = candidate.filter(|m| active(m) && m.details.version == version && ctx.allows_note(m)) else {
        sqlx::query("DELETE FROM memory_push WHERE seq=? AND command IS NULL").bind(seq).execute(&mut *tx).await?;
        return Ok(tx.commit().await?);
    };
    let id = format!("memory:{}", uuid::Uuid::now_v7());
    if sqlx::query("UPDATE memory_push SET command=? WHERE seq=? AND command IS NULL")
        .bind(&id)
        .bind(seq)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 0
    {
        return Ok(());
    }
    let summary = if m.details.rule { m.text.clone() } else { m.text.chars().take(240).collect() };
    let report = api::prompts::fill(
        &template,
        &[
            ("kind", if m.details.rule { "rule" } else { "note" }),
            ("id", note),
            ("version", &version.to_string()),
            ("name", &m.details.name),
            ("summary", &summary),
        ],
    );
    let cmd = SessionCommand {
        command_id: id.clone(),
        session_id: session.into(),
        ownership_epoch: 0,
        kind: Some(Kind::DelegationEnded(DelegationEnded {
            child_session_id: id.clone(),
            report,
            task_notice: Some(TaskNotice { kind: "memory".into(), title: m.details.name, ..Default::default() }),
            ..Default::default()
        })),
    };
    let worker_id = s.worker_id.parse()?;
    insert_command(&mut tx, &NewCommand { id: &id, session_id: session, worker_id, data: cmd.encode_to_vec(), text: None }, false).await?;
    tx.commit().await?;
    st.registry.deliver(worker_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scoped_changes_retry_rejection_without_waking() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let pool = &st.store.pool;
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("UPDATE sessions SET worker_id='00000000-0000-0000-0000-000000000001',status='running' WHERE id='session'")
            .execute(&mut *tx)
            .await
            .unwrap();
        for (id, scope) in [("match", "repo:notes"), ("other", "repo:other")] {
            sqlx::query("INSERT INTO records(id,realm,collection,fields,created_by,updated_by,created_at,updated_at) VALUES(?,'home','memory',?,'you','you',1,1)")
                .bind(id).bind(json!({"scope":scope,"text":"old"}).to_string()).execute(&mut *tx).await.unwrap();
        }
        sqlx::query("UPDATE records SET fields=?,version=2 WHERE id='match'")
            .bind(json!({"scope":"repo:notes","text":"new guidance","rule":true}).to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        // Keep the live sweeper out of the fixture; advance due times by hand.
        sqlx::query("UPDATE memory_push SET due=?").bind(i64::MAX).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        sweep(st, i64::MAX).await.unwrap();
        let sql = "SELECT data FROM commands WHERE id GLOB 'memory:*' AND state='pending'";
        let pending: Vec<Vec<u8>> = sqlx::query_scalar(sql).fetch_all(pool).await.unwrap();
        assert_eq!(pending.len(), 1);
        let Some(Kind::DelegationEnded(d)) = c6_proto::decode_stored_command(&pending[0]).unwrap().kind else { panic!("notice") };
        assert!(!d.wake && d.report.contains("rule") && d.report.contains("new guidance"));
        assert_eq!(d.task_notice.unwrap().kind, "memory");
        sqlx::query("UPDATE commands SET state='rejected' WHERE id GLOB 'memory:*'").execute(pool).await.unwrap();
        sweep(st, i64::MAX).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_, Vec<u8>>(sql).fetch_all(pool).await.unwrap().len(), 1);
        sqlx::query("UPDATE commands SET state='done' WHERE id GLOB 'memory:*' AND state='pending'").execute(pool).await.unwrap();
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM memory_push").fetch_one(pool).await.unwrap(), 0);
        assert!(mock.requests().is_empty());
    }
}
