//! Compare and attribute a setting trial in the same transaction as the write.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;

use crate::{conflict, prompts::PROMPTS, realms::ROOT};

#[derive(Clone)]
pub(crate) struct Trial {
    pub(crate) realm: String,
    pub(crate) collection: String,
    pub(crate) expected: Value,
    pub(crate) decision: i64,
    pub(crate) applied_at: i64,
}

tokio::task_local! {
    pub(crate) static TRIAL: Trial;
    /// Ordinary read/modify/write editors also refuse a stale snapshot.
    pub(crate) static EDIT_SNAPSHOT: (String, String, Value);
}

fn generation_key(realm: &str, collection: &str) -> String {
    // Length-prefix the realm so even identifiers containing ':' cannot alias.
    format!("throughput.settings.generation:{}:{realm}:{collection}", realm.len())
}

/// One statement gives a consistent snapshot even when called outside a write
/// transaction. Include the root prompts when a realm can inherit from root.
/// The digest covers raw fields as well as versions and positions, without
/// copying unrelated settings text into the decision context.
pub(crate) async fn version(conn: &mut SqliteConnection, realm: &str, collection: &str) -> anyhow::Result<Value> {
    type Row = (String, String, Option<String>, Option<i64>, Option<i64>, Option<String>, Option<String>);
    let rows: Vec<Row> = sqlx::query_as(
        "WITH targets(realm, generation_key, slot) AS (SELECT ?, ?, 0 UNION ALL SELECT ?, ?, 1 WHERE ?) \
         SELECT t.realm, COALESCE(s.value, '0'), r.id, r.version, r.position, r.fields, r.updated_by \
         FROM targets t LEFT JOIN settings s ON s.key = t.generation_key \
         LEFT JOIN records r ON r.realm = t.realm AND r.collection = ? ORDER BY t.slot, r.id",
    )
    .bind(realm)
    .bind(generation_key(realm, collection))
    .bind(ROOT)
    .bind(generation_key(ROOT, collection))
    .bind(collection == PROMPTS && realm != ROOT)
    .bind(collection)
    .fetch_all(conn)
    .await?;
    let digest = hex::encode(Sha256::digest(serde_json::to_vec(&rows)?));
    Ok(json!({"format": 1, "realm": realm, "collection": collection, "digest": digest}))
}

fn trial_for(realm: &str, collection: &str) -> anyhow::Result<Option<Trial>> {
    let Ok(trial) = TRIAL.try_with(Clone::clone) else { return Ok(None) };
    if trial.realm != realm || trial.collection != collection {
        return Err(conflict("this setting write does not match the approved trial target"));
    }
    Ok(Some(trial))
}

/// Check before mutation, using the writer's `BEGIN IMMEDIATE` transaction.
/// With no trial in scope, the ordinary writer proceeds unchanged.
pub(crate) async fn check(conn: &mut SqliteConnection, realm: &str, collection: &str) -> anyhow::Result<()> {
    if let Ok((expected_realm, expected_collection, expected)) = EDIT_SNAPSHOT.try_with(Clone::clone) {
        if realm != expected_realm || collection != expected_collection || version(&mut *conn, realm, collection).await? != expected {
            return Err(conflict("this setting changed while the editor was preparing its update; retry the edit"));
        }
    }
    if let Some(trial) = trial_for(realm, collection)?
        && version(conn, realm, collection).await? != trial.expected
    {
        return Err(conflict("this setting changed since the trial was proposed"));
    }
    Ok(())
}

/// Call after mutation and before commit, even for ordinary edits. The local
/// generation detects delete/recreate ABA even when the original rows and
/// versions are restored. History lacks a realm/collection on tombstones;
/// using a global history watermark would invalidate unrelated editors' trials.
pub(crate) async fn attributed(conn: &mut SqliteConnection, realm: &str, collection: &str) -> anyhow::Result<()> {
    let trial = trial_for(realm, collection)?;
    let key = generation_key(realm, collection);
    let generation: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = ?").bind(&key).fetch_optional(&mut *conn).await?;
    let next =
        generation.as_deref().unwrap_or("0").parse::<u64>()?.checked_add(1).ok_or_else(|| conflict("setting generation exhausted"))?;
    sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
        .bind(key)
        .bind(next.to_string())
        .execute(&mut *conn)
        .await?;

    let Some(trial) = trial else { return Ok(()) };
    let applied = version(conn, realm, collection).await?;
    let changed = sqlx::query(
        "UPDATE decisions SET context = json_set(context, \
            '$.topology_proposal.applied_setting_version', json(?), \
            '$.topology_proposal.applied_at', ?, '$.topology_proposal.trial_decision', ?), updated_at = ? \
         WHERE id = ? AND state IN ('open', 'snoozed') \
           AND json_extract(context, '$.topology_proposal.setting_realm') = ? \
           AND json_extract(context, '$.topology_proposal.setting_collection') = ? \
           AND json_extract(context, '$.topology_proposal.applied_setting_version') IS NULL",
    )
    .bind(applied.to_string())
    .bind(trial.applied_at)
    .bind(trial.decision)
    .bind(trial.applied_at)
    .bind(trial.decision)
    .bind(realm)
    .bind(collection)
    .execute(conn)
    .await?
    .rows_affected();
    if changed != 1 {
        return Err(conflict("this setting proposal has the wrong target, has already been applied, or is closed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Connection;

    async fn fixture() -> SqliteConnection {
        let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE settings (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL);
             CREATE TABLE records (id TEXT PRIMARY KEY NOT NULL, realm TEXT NOT NULL, collection TEXT NOT NULL,
               fields TEXT NOT NULL, version INTEGER NOT NULL, position INTEGER NOT NULL, updated_by TEXT NOT NULL);
             CREATE TABLE decisions (id INTEGER PRIMARY KEY, state TEXT NOT NULL, context TEXT NOT NULL, updated_at INTEGER NOT NULL);",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        conn
    }

    #[tokio::test]
    async fn generations_detect_aba_without_staling_unrelated_writes() {
        let mut conn = fixture().await;
        let before = version(&mut conn, "example", "memory").await.unwrap();
        let prompt_before = version(&mut conn, "example", PROMPTS).await.unwrap();
        let mut tx = conn.begin().await.unwrap();
        attributed(&mut tx, "other", "memory").await.unwrap();
        attributed(&mut tx, ROOT, PROMPTS).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(before, version(&mut conn, "example", "memory").await.unwrap());
        assert_ne!(prompt_before, version(&mut conn, "example", PROMPTS).await.unwrap());

        let mut tx = conn.begin().await.unwrap();
        sqlx::query("INSERT INTO records VALUES ('note', 'example', 'memory', '{}', 1, 0, 'you')").execute(&mut *tx).await.unwrap();
        attributed(&mut tx, "example", "memory").await.unwrap();
        tx.commit().await.unwrap();
        let mut tx = conn.begin().await.unwrap();
        sqlx::query("DELETE FROM records WHERE id = 'note'").execute(&mut *tx).await.unwrap();
        attributed(&mut tx, "example", "memory").await.unwrap();
        tx.commit().await.unwrap();

        let trial = Trial { realm: "example".into(), collection: "memory".into(), expected: before, decision: 1, applied_at: 42 };
        TRIAL
            .scope(trial, async {
                let mut tx = conn.begin().await.unwrap();
                assert!(check(&mut tx, "example", PROMPTS).await.unwrap_err().to_string().contains("target"));
                assert!(check(&mut tx, "example", "memory").await.unwrap_err().to_string().contains("changed"));
            })
            .await;
    }

    #[tokio::test]
    async fn ordinary_editor_snapshot_refuses_a_concurrent_write() {
        let mut conn = fixture().await;
        let before = version(&mut conn, "example", "prompts").await.unwrap();
        attributed(&mut conn, "example", "prompts").await.unwrap();
        let current = version(&mut conn, "example", "prompts").await.unwrap();
        EDIT_SNAPSHOT
            .scope(("example".into(), "prompts".into(), before), async {
                let mut tx = conn.begin().await.unwrap();
                assert!(check(&mut tx, "example", "prompts").await.unwrap_err().to_string().contains("retry"));
                tx.rollback().await.unwrap();
            })
            .await;
        assert_eq!(current, version(&mut conn, "example", "prompts").await.unwrap());
        EDIT_SNAPSHOT
            .scope(("example".into(), "prompts".into(), current), async {
                check(&mut conn, "example", "prompts").await.unwrap();
                assert!(check(&mut conn, "example", "memory").await.is_err());
            })
            .await;
    }

    #[tokio::test]
    async fn attributes_only_matching_open_decisions_and_rolls_back_failed_writes() {
        let mut conn = fixture().await;
        for (id, target) in [(1, "other"), (2, "example")] {
            let context = json!({"topology_proposal": {"setting_realm": target, "setting_collection": "memory", "before": []}});
            sqlx::query("INSERT INTO decisions VALUES (?, 'open', ?, 0)")
                .bind(id)
                .bind(context.to_string())
                .execute(&mut conn)
                .await
                .unwrap();
        }
        let before = version(&mut conn, "example", "memory").await.unwrap();
        for decision in [1, 2] {
            let trial = Trial { realm: "example".into(), collection: "memory".into(), expected: before.clone(), decision, applied_at: 42 };
            TRIAL
                .scope(trial, async {
                    let mut tx = conn.begin().await.unwrap();
                    check(&mut tx, "example", "memory").await.unwrap();
                    sqlx::query("INSERT INTO records VALUES ('note', 'example', 'memory', '{}', 1, 0, 'you')")
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                    let result = attributed(&mut tx, "example", "memory").await;
                    if decision == 1 {
                        assert!(result.is_err());
                        tx.rollback().await.unwrap();
                        assert_eq!(before, version(&mut conn, "example", "memory").await.unwrap());
                    } else {
                        result.unwrap();
                        tx.commit().await.unwrap();
                    }
                })
                .await;
        }
        let context: String = sqlx::query_scalar("SELECT context FROM decisions WHERE id = 2").fetch_one(&mut conn).await.unwrap();
        let context: Value = serde_json::from_str(&context).unwrap();
        let proposal = &context["topology_proposal"];
        assert_eq!(proposal["before"], json!([]));
        assert_eq!(proposal["applied_setting_version"], version(&mut conn, "example", "memory").await.unwrap());
        assert_eq!(proposal["applied_at"], 42);
        assert_eq!(proposal["trial_decision"], 2);
    }
}
