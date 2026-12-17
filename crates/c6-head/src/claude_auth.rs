//! Authentication rejection pauses a credential; missing bubblewrap pauses
//! launches on the affected machine only, without invalidating the token.

use crate::HeadState;
use crate::sessions::claude_credential_revision;

pub(crate) const NOTICE_PROMPT: &str = "claude_code.auth_rejected";
pub(crate) const BWRAP_PROMPT: &str = "claude_code.bubblewrap_required";
pub(crate) const HEAD: &str = "head";

#[derive(Debug, thiserror::Error)]
#[error("Claude Code authentication is paused. Update the credential or select Retry authentication in Settings → Connections.")]
pub(crate) struct Paused;

pub(crate) async fn ensure_ready(st: &HeadState, id: &str) -> anyhow::Result<()> {
    // Automated jobs use this before starting a turn. Never decrypt a token
    // here; the CLI-specific grant path checks again before spawning.
    let credential = st.store.claude_code_oauth_token(id).await?;
    let revision = claude_credential_revision(credential.as_deref());
    if blocked(st, id, &revision).await?.is_some() {
        return Err(Paused.into());
    }
    if credential.is_some() {
        check_head(st, id, &revision, None).await?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Accepted,
    WorkerAccepted,
    WorkerReady,
    Rejected,
    WorkerBubblewrap { cli_rejected: bool },
    HeadBubblewrap { cli_rejected: bool },
}

pub(crate) async fn head_credential(st: &HeadState, realm: &str, id: &str) -> anyhow::Result<c6_proto::CredentialGrant> {
    let grant = crate::sessions::head_claude_credential(st, realm, id).await;
    anyhow::ensure!(grant.error.is_empty(), "{}", grant.error);
    anyhow::ensure!(grant.kind == "claude_code" && !grant.claude_credential_revision.is_empty(), "Claude Code credential unavailable");
    if blocked(st, id, &grant.claude_credential_revision).await?.is_some() {
        return Err(Paused.into());
    }
    if !grant.claude_oauth_token.is_empty() {
        check_head(st, id, &grant.claude_credential_revision, Some(realm)).await?;
    }
    Ok(grant)
}

// A scheduler check (no realm) only revisits an existing pause. Never
// retry the CLI itself to probe recovery. If the CLI rejected a working
// --version probe, require explicit Retry rather than looping forever.
async fn check_head(st: &HeadState, id: &str, revision: &str, realm: Option<&str>) -> anyhow::Result<()> {
    let rejected: Option<bool> = sqlx::query_scalar(
        "SELECT cli_rejected FROM claude_bubblewrap_failures WHERE connection_id = ? AND credential_revision = ? AND hosted = 1",
    )
    .bind(id)
    .bind(revision)
    .fetch_optional(&st.store.pool)
    .await?;
    if rejected.is_none() && realm.is_none() {
        return Ok(());
    }
    #[cfg(test)]
    let binary = st.bwrap.get().map(|p| p.as_path());
    #[cfg(not(test))]
    let binary = None;
    if rejected == Some(true) || (cfg!(target_os = "linux") && !c6_worker::claude_code::sandbox_available(binary).await) {
        if rejected.is_none()
            && let Some(realm) = realm
        {
            record(st, id, revision, Outcome::HeadBubblewrap { cli_rejected: false }, realm, HEAD, head_os_user()).await;
        }
        return Err(anyhow::Error::new(Paused).context(c6_worker::claude_code::MissingBubblewrap::here()));
    }
    if rejected.is_some() {
        sqlx::query("DELETE FROM claude_bubblewrap_failures WHERE connection_id = ? AND credential_revision = ? AND hosted = 1 AND cli_rejected = 0")
            .bind(id).bind(revision).execute(&st.store.pool).await?;
    }
    Ok(())
}

pub(crate) fn head_os_user() -> &'static str {
    static USER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    USER.get_or_init(|| {
        std::process::Command::new("/usr/bin/id")
            .arg("-un")
            .env_clear()
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "unknown".into())
    })
}

pub(crate) async fn status(st: &HeadState, id: &str) -> anyhow::Result<bool> {
    let credential = st.store.claude_code_oauth_token(id).await?;
    let revision = claude_credential_revision(credential.as_deref());
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM claude_code_auth_failures \
         WHERE connection_id = ?1 AND credential_revision = ?2 UNION ALL SELECT 1 FROM claude_bubblewrap_failures \
         WHERE connection_id = ?1 AND credential_revision = ?2)",
    )
    .bind(id)
    .bind(revision)
    .fetch_one(&st.store.pool)
    .await?)
}

pub(crate) async fn blocked(st: &HeadState, id: &str, revision: &str) -> anyhow::Result<Option<String>> {
    let failed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM claude_code_auth_failures \
         WHERE connection_id = ? AND credential_revision = ?)",
    )
    .bind(id)
    .bind(revision)
    .fetch_one(&st.store.pool)
    .await?;
    Ok(failed.then(|| Paused.to_string()))
}

/// Let the next normal call run; clearing does not itself invoke Claude Code.
pub(crate) async fn clear(st: &HeadState, id: &str) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM claude_bubblewrap_failures WHERE connection_id = ?").bind(id).execute(&st.store.pool).await?;
    sqlx::query("DELETE FROM claude_code_auth_failures WHERE connection_id = ?").bind(id).execute(&st.store.pool).await?;
    Ok(())
}

/// Callers authenticate the source of a report. Recheck the current revision
/// here too; a process launched before rotation must not pause the new token.
pub(crate) async fn record(st: &HeadState, id: &str, revision: &str, outcome: Outcome, realm: &str, worker: &str, os_user: &str) {
    if let Err(e) = record_inner(st, id, revision, outcome, realm, worker, os_user).await {
        tracing::warn!(connection = %id, "could not record Claude Code authentication status: {e:#}");
    }
}

async fn record_inner(
    st: &HeadState,
    id: &str,
    revision: &str,
    outcome: Outcome,
    realm: &str,
    worker: &str,
    os_user: &str,
) -> anyhow::Result<()> {
    if matches!(outcome, Outcome::Accepted | Outcome::WorkerAccepted | Outcome::WorkerReady) {
        sqlx::query(
            "DELETE FROM claude_bubblewrap_failures WHERE connection_id = ? AND credential_revision = ? AND worker = ? AND hosted = ?",
        )
        .bind(id)
        .bind(revision)
        .bind(worker)
        .bind(matches!(outcome, Outcome::Accepted))
        .execute(&st.store.pool)
        .await?;
        if matches!(outcome, Outcome::WorkerReady) {
            return Ok(());
        }
        sqlx::query("DELETE FROM claude_code_auth_failures WHERE connection_id = ? AND credential_revision = ?")
            .bind(id)
            .bind(revision)
            .execute(&st.store.pool)
            .await?;
        return Ok(());
    }
    // Rotation cannot race the revision check and subsequent INSERT.
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let Some((name, ciphertext)) = sqlx::query_as::<_, (String, Option<Vec<u8>>)>(
        "SELECT c.name, t.ciphertext FROM connections c LEFT JOIN claude_code_oauth_tokens t ON t.connection_id = c.id \
         WHERE c.id = ? AND c.kind = 'claude_code'",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    if revision != claude_credential_revision(ciphertext.as_deref()) {
        return Ok(());
    }
    let bubblewrap = matches!(outcome, Outcome::HeadBubblewrap { .. } | Outcome::WorkerBubblewrap { .. });
    let inserted = if bubblewrap {
        sqlx::query("INSERT OR IGNORE INTO claude_bubblewrap_failures (connection_id, credential_revision, worker, hosted, cli_rejected) VALUES (?, ?, ?, ?, ?)")
            .bind(id).bind(revision).bind(worker).bind(matches!(outcome, Outcome::HeadBubblewrap { .. }))
            .bind(matches!(outcome, Outcome::HeadBubblewrap { cli_rejected: true } | Outcome::WorkerBubblewrap { cli_rejected: true }))
            .execute(&mut *tx).await?.rows_affected()
    } else {
        sqlx::query(
            "INSERT OR IGNORE INTO claude_code_auth_failures \
         (connection_id, credential_revision, worker, os_user, rejected_at_ms) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(revision)
        .bind(worker)
        .bind(os_user)
        .bind(c6_core::now_ms())
        .execute(&mut *tx)
        .await?
        .rows_affected()
    };
    tx.commit().await?;
    if inserted != 0 {
        let template = crate::prompts::get(st, if bubblewrap { BWRAP_PROMPT } else { NOTICE_PROMPT }, realm).await;
        st.notifier.send(crate::notify::Note {
            event: "failed",
            title: if bubblewrap {
                format!("Claude Code needs bubblewrap and socat: {name}")
            } else {
                format!("Claude Code authentication failed: {name}")
            },
            message: c6_api::prompts::fill(&template, &[("connection", &name), ("worker", worker), ("os_user", os_user)]),
            priority: "normal",
            path: Some("/settings/models".into()),
            ..Default::default()
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejection_pauses_until_clear_and_ignores_stale_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let head = crate::start(crate::HeadConfig {
            data_dir: dir.path().join("head"),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        })
        .await
        .unwrap();
        let st = &head.state;
        let id = "claude-fixture";
        let realm = crate::realms::HOME;
        sqlx::query("INSERT INTO connections (id, name, kind, base_url, created_at) VALUES (?, 'Fixture', 'claude_code', '', 0)")
            .bind(id)
            .execute(&st.store.pool)
            .await
            .unwrap();
        let local = claude_credential_revision(None);
        record(st, id, &local, Outcome::Rejected, realm, HEAD, "alice").await;
        record(st, id, &local, Outcome::Rejected, realm, "another", "bob").await;
        assert!(status(st, id).await.unwrap());
        let failures: Vec<(String, String)> =
            sqlx::query_as("SELECT worker, os_user FROM claude_code_auth_failures WHERE connection_id = ?")
                .bind(id)
                .fetch_all(&st.store.pool)
                .await
                .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!((&*failures[0].0, &*failures[0].1), (HEAD, "alice"));
        assert!(blocked(st, id, &local).await.unwrap().is_some());
        record(st, id, &local, Outcome::Accepted, realm, "another", "bob").await;
        assert!(blocked(st, id, &local).await.unwrap().is_none());
        record(st, id, &local, Outcome::Rejected, realm, HEAD, "alice").await;
        clear(st, id).await.unwrap();
        assert!(blocked(st, id, &local).await.unwrap().is_none());

        let blob = b"fixture ciphertext";
        let mut tx = st.store.pool.begin().await.unwrap();
        crate::store::Store::set_claude_code_oauth_token_on(&mut tx, id, Some(blob)).await.unwrap();
        tx.commit().await.unwrap();
        record(st, id, &local, Outcome::Rejected, realm, HEAD, "alice").await;
        assert!(!status(st, id).await.unwrap());
        let managed = claude_credential_revision(Some(blob));
        let before = st.notifier.sent_count();
        for _ in 0..2 {
            record(st, id, &managed, Outcome::WorkerBubblewrap { cli_rejected: false }, realm, "worker", "bob").await;
        }
        assert_eq!(st.notifier.sent_count(), before + 1);
        assert!(status(st, id).await.unwrap());
        ensure_ready(st, id).await.expect("a worker dependency must not pause a healthy head");
        record(st, id, &managed, Outcome::WorkerReady, realm, "worker", "bob").await;
        assert!(!status(st, id).await.unwrap());
        record(st, id, &managed, Outcome::HeadBubblewrap { cli_rejected: true }, realm, HEAD, "alice").await;
        assert!(ensure_ready(st, id).await.unwrap_err().is::<Paused>());
        clear(st, id).await.unwrap();
        record(st, id, &managed, Outcome::Rejected, realm, "worker", "bob").await;
        record(st, id, &local, Outcome::Accepted, realm, HEAD, "alice").await;
        assert!(blocked(st, id, &managed).await.unwrap().is_some());
        let worker: String = sqlx::query_scalar("SELECT worker FROM claude_code_auth_failures WHERE connection_id = ?")
            .bind(id)
            .fetch_one(&st.store.pool)
            .await
            .unwrap();
        assert_eq!(worker, "worker");
    }
}
