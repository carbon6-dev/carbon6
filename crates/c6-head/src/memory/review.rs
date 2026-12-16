//! User-only changes use the same version history and settings guards as edits.
use super::*;
use std::collections::BTreeMap;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn model_review_only_applies_validated_metadata_after_a_human_answer() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let caller = Caller { browser: true, ..Caller::in_realm(realm) };
        st.store
            .set_setting(crate::assistant::SETTING, &json!({"model":{"connection":"api","model":"synthetic-review"}}).to_string())
            .await
            .unwrap();
        // A pre-upgrade note has no persisted retrieval metadata. New notes
        // already get metadata at creation and do not need this backfill.
        sqlx::query("INSERT INTO records(id,realm,collection,fields,created_by,updated_by,created_at,updated_at) VALUES('model-review-note',?,'memory',?,'you','you',1,1)")
            .bind(realm).bind(json!({"text":"Use a disposable fixture.","scope":""}).to_string())
            .execute(&st.store.pool).await.unwrap();
        let saved = list(st, &caller).await.unwrap().remove(0);
        assert!(saved.details.provisional);
        mock.push(c6_testkit::Reply::Text(
            json!({"notes":[{"id":saved.id,"name":"Disposable fixtures",
            "description":"Before an integration test","type":"reference","class":"durable","reason":"A reusable testing convention"}]})
            .to_string(),
        ));
        let proposal = propose(st, realm, true).await.unwrap();
        assert_eq!(list(st, &caller).await.unwrap(), vec![saved.clone()]);
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["model"], "synthetic-review");
        assert!(requests[0].to_string().contains("Use a disposable fixture."));
        crate::decisions::answer_as(
            st,
            proposal["decision"].as_i64().unwrap(),
            &api::DecisionAnswer { option: Some("Apply".into()), ..Default::default() },
            "browser",
            Some(&caller),
        )
        .await
        .unwrap();
        let notes = list(st, &caller).await.unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].text, saved.text, "classification must not rewrite the body");
        assert_eq!(notes[0].details.name, "Disposable fixtures");
        assert_eq!(notes[0].details.version, 2);
        // Malformed model replies fall back to a reviewable plan, not writes.
        mock.push(c6_testkit::Reply::Text("not JSON".into()));
        let fallback = propose(st, realm, true).await.unwrap();
        let manifest: String = sqlx::query_scalar("SELECT manifest FROM memory_reviews WHERE id=?")
            .bind(fallback["batch"].as_str().unwrap())
            .fetch_one(&st.store.pool)
            .await
            .unwrap();
        assert!(manifest.contains("Fallback classification"));
        assert_eq!(list(st, &caller).await.unwrap(), notes);
        head.shutdown().await.unwrap();
    }

    #[test]
    fn malformed_classification_and_protected_notes() {
        let mut m = api::Memory { id: "a".into(), text: "Merged abc1234".into(), ..Default::default() };
        metadata(&mut m);
        let reply = json!({"notes":[{"id":"other","class":"durable"}]});
        let fallback = plan(&m, &reply, None);
        assert_eq!(fallback.action, "archive");
        assert!(fallback.reason.contains("Fallback"));
        m.details.pinned = Some(true);
        assert_eq!(plan(&m, &reply, None).action, "separate review");
        m.details.pinned = Some(false);
        m.enforced_by = "review".into();
        assert_eq!(plan(&m, &reply, None).action, "separate review");
    }

    #[test]
    fn merge_only_identical_content_and_scope() {
        let mut m = api::Memory { id: "a".into(), text: "See the CI dashboard.".into(), ..Default::default() };
        metadata(&mut m);
        let mut other = m.clone();
        other.id = "b".into();
        assert_eq!(plan(&m, &Value::Null, Some(&other)).action, "merge");
        other.scope = "project:test".into();
        assert_ne!(plan(&m, &Value::Null, Some(&other)).action, "merge");
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Item {
    id: String,
    version: i64,
    scope: String,
    class: String,
    reason: String,
    action: String,
    patch: Value,
}

async fn classify(st: &HeadState, realm: &str, input: Value) -> anyhow::Result<Value> {
    use c6_llm::{Accumulator, Block, Message, ModelRequest, Role};
    use futures::StreamExt;
    let (connection, model) = crate::assistant::model(st, realm).await?;
    let origin = c6_llm::activity::Origin {
        what: "memory review".into(),
        about: "Review existing notes".into(),
        connection: connection.clone(),
        realm: realm.into(),
        via: String::new(),
    };
    let client = crate::pools::client(st, &connection, realm, origin).await?;
    let req = ModelRequest {
        model,
        system: crate::prompts::get(st, "memory.review", realm).await,
        messages: vec![Message { role: Role::User, blocks: vec![Block::Text(input.to_string())] }],
        tools: vec![],
        max_output_tokens: Some(4096),
        cache_key: None,
        effort: Some("low".into()),
        web_search: false,
        json: true,
    };
    let mut stream = client.stream(&req).await?;
    let mut acc = Accumulator::default();
    while let Some(e) = stream.next().await {
        acc.push(&e?);
    }
    let text: String = acc.finish(true).blocks.iter().filter_map(Block::text).collect();
    Ok(serde_json::from_str(&text)?)
}

fn candidate(m: &api::Memory, reply: &Value) -> Option<(String, String, Value)> {
    let mut matches = reply["notes"].as_array()?.iter().filter(|v| v["id"] == m.id);
    let v = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let class = v["class"].as_str()?;
    let reason = v["reason"].as_str()?;
    if !matches!(class, "durable" | "feedback" | "status" | "stale" | "duplicate")
        || reason.trim().is_empty()
        || reason.chars().count() > 300
    {
        return None;
    }
    let mut proposed = m.clone();
    proposed.details.name = v["name"].as_str()?.into();
    proposed.details.description = v["description"].as_str()?.into();
    proposed.details.kind = v["type"].as_str()?.into();
    check(&proposed).ok()?;
    Some((class.into(), reason.into(), json!({"name":v["name"],"description":v["description"],"type":v["type"]})))
}

fn plan(m: &api::Memory, reply: &Value, prior: Option<&api::Memory>) -> Item {
    let (class, reason, metadata) = candidate(m, reply).unwrap_or_else(|| {
        let class = if curate::status(&m.text).is_some() {
            "status"
        } else if prior.is_some() {
            "duplicate"
        } else {
            "durable"
        };
        (
            class.into(),
            "Fallback classification; check manually".into(),
            json!({"name":m.details.name,"description":m.details.description,"type":m.details.kind}),
        )
    });
    let mut item = Item {
        id: m.id.clone(),
        version: m.details.version,
        scope: m.scope.clone(),
        class,
        reason,
        action: "keep".into(),
        patch: json!({}),
    };
    if !m.enforced_by.is_empty() || m.details.pinned == Some(true) {
        item.action = "separate review".into();
        return item;
    }
    match item.class.as_str() {
        "status" if curate::status(&m.text).is_some() => item.action = "archive".into(),
        "duplicate" => {
            // Never synthesize text: only fold identical notes with identical links.
            if let Some(other) = prior.filter(|o| {
                o.scope == m.scope
                    && o.text == m.text
                    && o.details.links == m.details.links
                    && o.enforced_by.is_empty()
                    && o.details.pinned != Some(true)
            }) {
                item.action = "merge".into();
                item.patch = json!({"merged_into":other.id});
            } else {
                item.action = "separate review".into();
            }
        }
        "stale" => {
            item.action = "mark stale".into();
            item.patch = json!({"stale":item.reason});
        }
        "durable" | "feedback" if m.details.provisional => {
            item.action = "metadata".into();
            item.patch = metadata;
        }
        "durable" => {}
        _ => item.action = "separate review".into(),
    }
    item
}

pub(crate) async fn propose(st: &HeadState, realm: &str, use_model: bool) -> anyhow::Result<Value> {
    let mut notes = list(st, &Caller::in_realm(realm)).await?;
    if notes.is_empty() {
        return Err(bad_request("no active notes to review"));
    }
    notes.sort_by_key(|m| (m.details.created_at, m.id.clone()));
    let mut items = Vec::new();
    let mut survivors: Vec<&api::Memory> = Vec::new();
    let mut counts = BTreeMap::new();
    let mut lines = String::new();
    for batch in notes.chunks(12) {
        let input = batch
            .iter()
            .map(|m| {
                let similar = notes
                    .iter()
                    .filter(|o| o.scope == m.scope && o.id != m.id && curate::similar(o, m))
                    .take(5)
                    .map(|o| &o.id)
                    .collect::<Vec<_>>();
                json!({"id":m.id,"text":m.text,"scope":m.scope,"similar":similar})
            })
            .collect::<Vec<_>>();
        let reply = if use_model { classify(st, realm, json!(input)).await.unwrap_or_default() } else { Value::Null };
        for m in batch {
            let prior = survivors.iter().copied().find(|o| o.scope == m.scope && curate::similar(o, m));
            let item = plan(m, &reply, prior);
            if matches!(item.action.as_str(), "keep" | "metadata") {
                survivors.push(m);
            }
            *counts.entry(item.action.clone()).or_insert(0usize) += 1;
            let before = json!({"name":m.details.name,"description":m.details.description,"type":m.details.kind,"provisional":m.details.provisional});
            let merge = if item.action == "merge" {
                format!(" · retained text {} · links unchanged {}", json!(m.text), json!(m.details.links))
            } else {
                String::new()
            };
            let line = format!(
                "{} v{} · {} · {} · {} · {} · {} → {}{}",
                m.id, m.details.version, m.scope, item.class, item.action, item.reason, before, item.patch, merge
            );
            lines.push_str(&format!("- `{}`\n\n", line.replace(['`', '\n', '\r', '<', '>'], " ")));
            items.push(item);
        }
    }
    let id = uuid::Uuid::now_v7().to_string();
    let manifest = serde_json::to_string(&items)?;
    let digest = c6_core::sha256_hex(manifest.as_bytes());
    let markdown = format!("Batch {id} · {} notes · {}\n\n{}", items.len(), json!(counts), lines);
    let n = api::docs::DocNew { title: "Memory cleanup review".into(), markdown, ..Default::default() };
    let (doc, _) = crate::docs::create(st, realm, &n, "you").await?;
    let doc = doc.summary;
    sqlx::query("INSERT INTO memory_reviews(id,realm,doc,rev,manifest,digest,updated_at) VALUES(?,?,?,?,?,?,?)")
        .bind(&id)
        .bind(realm)
        .bind(&doc.id)
        .bind(doc.rev)
        .bind(manifest)
        .bind(&digest)
        .bind(now_ms())
        .execute(&st.store.pool)
        .await?;
    let d = api::DecisionIn {
        kind: "choose".into(),
        title: "Apply this memory cleanup?".into(),
        document: format!(
            "Review doc:{} revision {} before approving. Actions: {}. No notes change without approval. Undo the whole batch in Settings → Memory unless a note changes later.",
            doc.id,
            doc.rev,
            json!(counts)
        ),
        context: json!({"batch":id,"doc":doc.id,"rev":doc.rev,"digest":digest}),
        source: "memory".into(),
        options: vec![
            api::DecisionOption { label: "Apply".into(), does: "Apply only this reviewed batch.".into() },
            api::DecisionOption { label: "Reject".into(), does: "Leave all notes unchanged.".into() },
        ],
        ..Default::default()
    };
    let decision = crate::decisions::open(st, &d, realm, &format!("memory:{id}:{digest}")).await?;
    sqlx::query("UPDATE memory_reviews SET decision=? WHERE id=?").bind(decision.id).bind(&id).execute(&st.store.pool).await?;
    Ok(json!({"batch":id,"doc":doc.id,"decision":decision.id,"counts":counts}))
}

pub(crate) async fn decided(st: &HeadState, d: &api::Decision, batch: &str, digest: &str, option: Option<&str>) -> anyhow::Result<()> {
    if option != Some("Apply") {
        sqlx::query("UPDATE memory_reviews SET state='rejected' WHERE id=? AND realm=? AND decision=? AND state='pending'")
            .bind(batch)
            .bind(&d.realm)
            .bind(d.id)
            .execute(&st.store.pool)
            .await?;
        return Ok(());
    }
    apply_batch(st, &d.realm, batch, Some((d.id, digest))).await?;
    Ok(())
}

pub(crate) async fn apply_batch(st: &HeadState, realm: &str, batch: &str, approval: Option<(i64, &str)>) -> anyhow::Result<Value> {
    let r = sqlx::query("SELECT * FROM memory_reviews WHERE realm=? AND id=?")
        .bind(realm)
        .bind(batch)
        .fetch_optional(&st.store.pool)
        .await?
        .ok_or_else(|| not_found("no such review"))?;
    let manifest: String = r.get("manifest");
    let digest = c6_core::sha256_hex(manifest.as_bytes());
    if digest != r.get::<String, _>("digest") {
        return Err(crate::conflict("review manifest changed"));
    }
    let doc: String = r.get("doc");
    let _guard = crate::docs::write_lock(st, realm, &doc).await;
    let undo = approval.is_none();
    if let Some((id, hash)) = approval {
        if hash != digest || Some(id) != r.get::<Option<i64>, _>("decision") {
            return Err(crate::conflict("decision does not match review"));
        }
        if crate::docs::get(st, realm, &doc).await?.summary.rev != r.get::<i64, _>("rev") {
            return Err(crate::conflict("review document changed"));
        }
    }
    let items: Vec<Item> = serde_json::from_str(&manifest)?;
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let state: String = sqlx::query_scalar("SELECT state FROM memory_reviews WHERE id=? AND realm=? AND digest=?")
        .bind(batch)
        .bind(realm)
        .bind(digest)
        .fetch_one(&mut *tx)
        .await?;
    let (from, to) = if undo { ("applied", "undone") } else { ("pending", "applied") };
    if state != from && state != to {
        return Err(crate::conflict("review is no longer applicable"));
    }
    let now = now_ms();
    let by = format!("memory:{batch}:{to}");
    let mut changed = Vec::new();
    for item in items {
        let touched = !matches!(item.action.as_str(), "keep" | "separate review");
        if undo && !touched {
            continue;
        }
        let row = sqlx::query("SELECT * FROM records WHERE collection=? AND realm=? AND id=?")
            .bind(MEMORY)
            .bind(realm)
            .bind(&item.id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| crate::conflict("reviewed note is missing"))?;
        let expected = item.version + i64::from(undo);
        if state == from && row.get::<i64, _>("version") != expected {
            return Err(crate::conflict("a reviewed note changed; review again"));
        }
        if !touched {
            continue;
        }
        if state == from {
            let mut fields: Value = serde_json::from_str(&row.get::<String, _>("fields"))?;
            if undo {
                let prior: String = sqlx::query_scalar("SELECT fields FROM record_history WHERE record_id=? AND version=?")
                    .bind(&item.id)
                    .bind(item.version)
                    .fetch_one(&mut *tx)
                    .await?;
                fields = serde_json::from_str(&prior)?;
            } else {
                // Older imported rows may have no initial history. Capture it before writing.
                sqlx::query(
                    "INSERT OR IGNORE INTO record_history(record_id,version,op,fields,changed_by,changed_at) VALUES(?,?,'update',?,?,?)",
                )
                .bind(&item.id)
                .bind(expected)
                .bind(fields.to_string())
                .bind(row.get::<String, _>("updated_by"))
                .bind(row.get::<i64, _>("updated_at"))
                .execute(&mut *tx)
                .await?;
                for (key, value) in item.patch.as_object().ok_or_else(|| bad_request("invalid patch"))? {
                    fields[key.as_str()] = value.clone();
                }
                if matches!(item.action.as_str(), "archive" | "merge") {
                    fields["archived_at"] = json!(now);
                    fields["archive_batch"] = json!(batch);
                }
            }
            replace(&mut tx, realm, &item.id, expected, &fields, &by, now).await?;
        }
        changed.push(item.id);
    }
    if state == from {
        sqlx::query("UPDATE memory_reviews SET state=?,updated_at=? WHERE id=?").bind(to).bind(now).bind(batch).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    // Replays re-project committed records, never the model's suggested fields.
    for id in &changed {
        let mut conn = st.store.pool.acquire().await?;
        let saved = get(&mut conn, id, realm).await?;
        drop(conn);
        if let Some(m) = saved {
            project(st, realm, &m, !active(&m)).await;
        }
    }
    Ok(json!({"batch":batch,"state":to,"changed":changed.len()}))
}

/// TODO(principles): call only inside the acceptance transaction after checking
/// principle version, scope and visibility. The caller must remove the derivative
/// memex item after commit. There is deliberately no standalone promotion API.
#[allow(dead_code)]
pub(crate) async fn redirect_feedback(
    tx: &mut sqlx::SqliteConnection,
    realm: &str,
    id: &str,
    version: i64,
    principle: &str,
    by: &str,
    now: i64,
) -> anyhow::Result<()> {
    let m = get(tx, id, realm).await?.filter(active).ok_or_else(|| not_found("no such note"))?;
    if m.details.version != version || m.details.kind != "feedback" || !m.enforced_by.is_empty() || principle.trim().is_empty() {
        return Err(crate::conflict("review the current feedback version before promotion"));
    }
    let fields = json!({"text":"","scope":m.scope,"type":"feedback","session_id":m.session_id,"principle_id":principle});
    replace(tx, realm, id, version, &fields, by, now).await
}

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
