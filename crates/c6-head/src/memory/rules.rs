use super::*;
use axum::{
    Extension, Json,
    extract::{Path, State},
};
use std::sync::Arc;

/// One immutable source key per realm. A repeat never overwrites a user's edits.
#[allow(clippy::too_many_arguments)]
pub async fn import_rule(
    store: &crate::store::Store,
    realm: &str,
    scope_label: &str,
    name: &str,
    description: &str,
    text: &str,
    why: &str,
    how_to_apply: &str,
    provenance: &str,
) -> anyhow::Result<String> {
    let compact = |s: &str, n| s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(n).collect::<String>();
    let note = api::Memory {
        id: uuid::Uuid::now_v7().simple().to_string(),
        scope: scope_label.trim().into(),
        text: format!("{}\nWhy: {}\nApply: {}", text.trim(), why.trim(), how_to_apply.trim()),
        details: api::MemoryDetails {
            kind: "feedback".into(),
            rule: true,
            name: compact(name, 60),
            description: compact(description, 150),
            ..Default::default()
        },
        ..Default::default()
    };
    import_note(store, realm, note, provenance).await
}

pub(crate) async fn import_note(
    store: &crate::store::Store,
    realm: &str,
    mut note: api::Memory,
    provenance: &str,
) -> anyhow::Result<String> {
    anyhow::ensure!(!provenance.trim().is_empty(), "a source key is required");
    let mut tx = store.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(id) = sqlx::query_scalar("SELECT note_id FROM memory_imports WHERE realm=? AND provenance=?")
        .bind(realm)
        .bind(provenance)
        .fetch_optional(&mut *tx)
        .await?
    {
        return Ok(id);
    }
    metadata(&mut note);
    upsert(&mut tx, &note, realm, "import", None).await?;
    sqlx::query("INSERT INTO memory_imports(realm,provenance,note_id) VALUES(?,?,?)")
        .bind(realm)
        .bind(provenance)
        .bind(&note.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(note.id)
}

pub(super) async fn enqueue(tx: &mut sqlx::SqliteConnection, realm: &str, note: &api::Memory, source: &str) -> anyhow::Result<String> {
    check(note)?;
    let id = uuid::Uuid::now_v7().simple().to_string();
    sqlx::query("INSERT INTO memory_proposals(id,realm,source,note,created_at) VALUES(?,?,?,?,?)")
        .bind(&id)
        .bind(realm)
        .bind(source)
        .bind(serde_json::to_string(note)?)
        .bind(now_ms())
        .execute(tx)
        .await?;
    Ok(id)
}

pub(super) async fn propose(st: &HeadState, realm: &str, note: api::Memory, source: &str) -> anyhow::Result<String> {
    enqueue(&mut *st.store.pool.acquire().await?, realm, &note, source).await
}

pub(crate) async fn pending(State(st): State<Arc<HeadState>>, Extension(c): Extension<Caller>) -> crate::api::ApiResult<Json<Value>> {
    if !c.human_origin(st.auth.required) {
        return Err(crate::forbidden("user review only").into());
    }
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT id,source,note FROM memory_proposals WHERE realm=? ORDER BY created_at,id")
            .bind(c.realm_for_new(None)?)
            .fetch_all(&st.store.pool)
            .await
            .map_err(anyhow::Error::from)?;
    let mut pending = Vec::new();
    for (id, source, raw) in rows {
        let m: api::Memory = serde_json::from_str(&raw).map_err(anyhow::Error::from)?;
        pending.push((id, source, m));
    }
    Ok(Json(json!(pending)))
}

pub(crate) async fn answer(
    State(st): State<Arc<HeadState>>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
    Json(p): Json<Value>,
) -> crate::api::ApiResult<Json<Value>> {
    if !c.human_origin(st.auth.required) {
        return Err(crate::forbidden("user review only").into());
    }
    let realm = c.realm_for_new(None)?;
    let edit = match p["action"].as_str() {
        Some("delete") => {
            confirm_delete(&st, &realm, &id).await?;
            return Ok(Json(json!({"ok":true})));
        }
        Some("confirm") => Some(serde_json::from_value(p["note"].clone()).map_err(anyhow::Error::from)?),
        Some("reject") => None,
        _ => return Err(bad_request("confirm or reject the proposal").into()),
    };
    settle(&st, &realm, &id, edit).await?;
    Ok(Json(json!({"ok":true})))
}

async fn confirm_delete(st: &HeadState, realm: &str, id: &str) -> anyhow::Result<()> {
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let raw: String = sqlx::query_scalar(
        "DELETE FROM memory_proposals WHERE realm=? AND id=? AND source LIKE 'Delete requested by session:%' RETURNING note",
    )
    .bind(realm)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| not_found("no pending deletion"))?;
    let draft: api::Memory = serde_json::from_str(&raw)?;
    let note = get(&mut tx, &draft.id, realm).await?.filter(active).ok_or_else(|| not_found("no such note"))?;
    if note.details.version != draft.details.version || !note.enforced_by.is_empty() {
        return Err(crate::conflict("note changed; review again"));
    }
    remove(&mut tx, &draft.id, "you").await?;
    tx.commit().await?;
    project(st, realm, &note, true).await;
    Ok(())
}

async fn settle(st: &HeadState, realm: &str, id: &str, edit: Option<api::Memory>) -> anyhow::Result<()> {
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let raw: String = sqlx::query_scalar(
        "DELETE FROM memory_proposals WHERE realm=? AND id=? AND (? OR source NOT LIKE 'Delete requested by session:%') RETURNING note",
    )
    .bind(realm)
    .bind(id)
    .bind(edit.is_none())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| not_found("no pending proposal"))?;
    if let Some(mut m) = edit {
        let draft: api::Memory = serde_json::from_str(&raw)?;
        m.id = if draft.details.version == 0 { uuid::Uuid::now_v7().simple().to_string() } else { draft.id };
        m.details.version = draft.details.version;
        m.enforced_by.clear();
        check(&m)?;
        upsert(&mut tx, &m, realm, "you", draft.session_id.as_deref()).await?;
        tx.commit().await?;
        project(st, realm, &m, false).await;
    } else {
        tx.commit().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn proposals_are_private_replayable_and_version_bound() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let s = st.store.session("session").await.unwrap().unwrap();
        sqlx::query("UPDATE sessions SET trusted=0 WHERE id='session'").execute(&st.store.pool).await.unwrap();
        let mut p = json!({"request_id":"propose", "type":"feedback", "name":"Review changes", "rule":true,
            "description":"Before saving", "text":"Read the diff.\nWhy: Avoid surprises.\nApply: Before saving."});
        let r = session_call(st, &s, "remember", &p).await.unwrap();
        assert_eq!(r, session_call(st, &s, "remember", &p).await.unwrap());
        let id = r["proposal"].as_str().unwrap();
        assert!(!index(st, &s, None).await.contains("Avoid surprises"));
        assert!(settle(st, "other", id, None).await.is_err());
        let mut note: api::Memory = serde_json::from_value(p.clone()).unwrap();
        note.text.push_str(" Check the scope.");
        settle(st, &s.realm, id, Some(note)).await.unwrap();
        assert!(settle(st, &s.realm, id, None).await.is_err());
        let active: Value = serde_json::from_str(&index(st, &s, None).await).unwrap();
        assert!(active["rules"].as_str().unwrap().contains("Check the scope."));
        let list = session_call(st, &s, "search", &json!({"q":"Review changes"})).await.unwrap();
        let key = &list["notes"][0]["id"];
        p["replaces"] = key.clone();
        p["version"] = json!(1);
        p["request_id"] = json!("replace");
        let proposal = session_call(st, &s, "remember", &p).await.unwrap();
        let pid = proposal["proposal"].as_str().unwrap();
        let deletion = session_call(st, &s, "forget", &json!({"request_id":"forget", "id":key, "version":1})).await.unwrap();
        let delete_id = deletion["proposal"].as_str().unwrap();
        sqlx::query("UPDATE sessions SET trusted=1 WHERE id='session'").execute(&st.store.pool).await.unwrap();
        p["request_id"] = json!("trusted");
        let result = session_call(st, &s, "remember", &p).await.unwrap();
        assert_eq!(result["version"], 2);
        assert!(settle(st, &s.realm, pid, Some(serde_json::from_value(p).unwrap())).await.is_err());
        settle(st, &s.realm, pid, None).await.unwrap();
        assert!(confirm_delete(st, &s.realm, delete_id).await.is_err());
        let result = session_call(st, &s, "forget", &json!({"request_id":"trusted-delete", "id":key, "version":2})).await.unwrap();
        assert_eq!(result["operation"], "forget");
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn imports_are_scoped_and_repeated_keys_do_not_overwrite() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let s = st.store.session("session").await.unwrap().unwrap();
        for (scope, source) in [("repo:notes", "one"), ("repo:hidden", "two")] {
            let id = import_rule(&st.store, &s.realm, scope, "Review", "Before saving", source, "Safety", "Always", source).await.unwrap();
            assert_eq!(
                import_rule(&st.store, &s.realm, "", "Changed", "Changed", "Changed", "Changed", "Changed", source).await.unwrap(),
                id
            );
        }
        let v: Value = serde_json::from_str(&index(st, &s, None).await).unwrap();
        let rules = v["rules"].as_str().unwrap();
        assert!(rules.contains("one\nWhy: Safety\nApply: Always"));
        assert!(!rules.contains("two") && !rules.contains("Changed"));
        head.shutdown().await.unwrap();
    }
}
