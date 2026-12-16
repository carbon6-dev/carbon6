//! User-only changes use the same version history and settings guards as edits.
use super::*;

async fn replace(
    tx: &mut sqlx::SqliteConnection,
    realm: &str,
    id: &str,
    version: i64,
    fields: &Value,
    by: &str,
    now: i64,
) -> anyhow::Result<()> {
    crate::throughput::settings_guard::check(tx, realm, MEMORY).await?;
    let result = sqlx::query(
        "UPDATE records SET fields=?,version=version+1,updated_by=?,updated_at=? WHERE realm=? AND collection=? AND id=? AND version=?",
    )
    .bind(fields.to_string())
    .bind(by)
    .bind(now)
    .bind(realm)
    .bind(MEMORY)
    .bind(id)
    .bind(version)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() != 1 {
        return Err(crate::conflict("note changed; review again"));
    }
    history(tx, id, version + 1, "update", fields, by, now).await?;
    crate::throughput::settings_guard::attributed(tx, realm, MEMORY).await
}

pub(crate) async fn change(st: &HeadState, caller: &Caller, id: &str, action: &str, p: &Value) -> anyhow::Result<api::Memory> {
    let realm = realm_of(st, id).await?.filter(|r| caller.sees(r)).ok_or_else(|| not_found("no such note"))?;
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let r = sqlx::query("SELECT * FROM records WHERE realm=? AND collection=? AND id=?")
        .bind(&realm)
        .bind(MEMORY)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| not_found("no such note"))?;
    let m = row(&r);
    if p["version"].as_i64() != Some(m.details.version) {
        return Err(crate::conflict("provide the current note version"));
    }
    let mut f: Value = serde_json::from_str(&r.get::<String, _>("fields"))?;
    let now = now_ms();
    match action {
        "verify" if active(&m) => {
            let evidence = p["evidence"]
                .as_str()
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .ok_or_else(|| bad_request("verification requires evidence"))?;
            f["evidence"] = json!(evidence);
            f["last_verified_at"] = json!(now);
            f["stale"] = Value::Null;
        }
        "archive" if active(&m) && m.enforced_by.is_empty() => f["archived_at"] = json!(now),
        "undo" if m.details.archived_at.is_some() && m.details.merged_into.is_none() && f["archive_batch"].is_null() => {
            f["archived_at"] = Value::Null
        }
        _ => return Err(bad_request("action unavailable; restore cleanup changes as a batch and review standards separately")),
    }
    replace(&mut tx, &realm, id, m.details.version, &f, "you", now).await?;
    let saved = get(&mut tx, id, &realm).await?.ok_or_else(|| not_found("no such note"))?;
    tx.commit().await?;
    project(st, &realm, &saved, !active(&saved)).await;
    Ok(saved)
}
