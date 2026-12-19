//! Memory: durable notes, each scoped by a label (or none: every session).
//! Sessions get the notes for their labels in their system prompt, and
//! agents keep them current with remember/forget (as MemoryUpdate events,
//! applied here when ingested). Notes are records of the system collection
//! `memory` in their realm (docs/os.md §12.2), each with its history.

use c6_api as api;
use c6_core::now_ms;
use serde_json::{Value, json};
use sqlx::Row;

use crate::lists::MEMORY;
use crate::realms::Caller;
use crate::{HeadState, bad_request, not_found};
pub(crate) mod corrections;
mod curate;
pub(crate) mod facts;
pub(crate) mod legacy;
pub(crate) mod push;
pub(crate) mod rules;
pub(crate) use rules::import_note;
pub use rules::import_rule;
use rules::propose;
pub(crate) mod review;
mod select;
pub(crate) use select::{Settings, index, query, session_call};

pub const MAX_TEXT: usize = 2000;

fn metadata(m: &mut api::Memory) {
    let sentence = m.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let end = sentence.find(['.', '!', '?']).map_or(sentence.len(), |i| i + 1);
    let d = &mut m.details;
    d.provisional = d.name.is_empty() || d.description.is_empty() || d.kind.is_empty();
    if d.description.is_empty() {
        d.description = sentence[..end].chars().take(150).collect();
    }
    if d.name.is_empty() {
        d.name = d.description.chars().take(60).collect();
    }
    if d.name.is_empty() {
        d.name = format!("note-{}", m.id);
    }
    if d.kind.is_empty() {
        d.kind = "reference".into();
    }
    d.pinned.get_or_insert(false);
    d.links.get_or_insert_default();
}

fn active(m: &api::Memory) -> bool {
    m.details.archived_at.is_none() && m.details.merged_into.is_none()
}

fn row(r: &sqlx::sqlite::SqliteRow) -> api::Memory {
    let fields: Value = serde_json::from_str(&r.get::<String, _>("fields")).unwrap_or(Value::Null);
    let mut m = api::Memory {
        details: api::MemoryDetails {
            version: r.get("version"),
            created_by: r.get("created_by"),
            updated_by: r.get("updated_by"),
            created_at: r.get("created_at"),
            ..serde_json::from_value::<api::MemoryDetails>(fields.clone()).unwrap_or_default()
        },
        id: r.get("id"),
        scope: fields["scope"].as_str().unwrap_or("").to_owned(),
        text: fields["text"].as_str().unwrap_or("").to_owned(),
        session_id: fields["session_id"].as_str().map(str::to_owned),
        enforced_by: fields["enforced_by"].as_str().unwrap_or("").to_owned(),
        updated_at: r.get("updated_at"),
    };
    if let Some(f) = &mut m.details.fact {
        f.claim.clone_from(&m.text);
        f.last_verified = m.details.last_verified_at;
        facts::refresh(f);
    }
    metadata(&mut m);
    m
}

/// The notes the caller may see.
pub async fn list(st: &HeadState, caller: &Caller) -> anyhow::Result<Vec<api::Memory>> {
    view(st, caller, false).await
}

pub(crate) async fn view(st: &HeadState, caller: &Caller, archived: bool) -> anyhow::Result<Vec<api::Memory>> {
    let rows = sqlx::query(
        "SELECT * FROM records WHERE collection = ? AND (? IS NULL OR realm = ?) \
         ORDER BY coalesce(json_extract(fields, '$.rule'),0) DESC, json_extract(fields, '$.scope'), updated_at DESC",
    )
    .bind(MEMORY)
    .bind(&caller.realm)
    .bind(&caller.realm)
    .fetch_all(&st.store.pool)
    .await?;
    Ok(rows.iter().map(row).filter(|m| if archived { m.details.archived_at.is_some() } else { active(m) }).collect())
}

async fn package(st: &HeadState, realm: &str, instance: &str) -> anyhow::Result<Vec<api::Memory>> {
    let mut notes: Vec<api::Memory> = Vec::new();
    if !instance.is_empty()
        && let Some(i) = crate::instances::get(&st.store.pool, realm, instance).await?
    {
        for (n, m) in i.package.contents.memory.iter().enumerate() {
            let m = crate::instances::fill_settings(m, &i.settings);
            // Apps installed before instances copied their notes into the realm.
            if notes.iter().any(|x| Some(x.text.as_str()) == m["text"].as_str()) {
                continue;
            }
            let mut note = api::Memory {
                details: api::MemoryDetails { version: 1, rule: false, ..serde_json::from_value::<api::MemoryDetails>(m.clone())? },
                id: format!("app:{instance}:{n}:{}", c6_core::sha256_hex(m.to_string().as_bytes())),
                scope: m["scope"].as_str().unwrap_or("").to_owned(),
                text: m["text"].as_str().unwrap_or("").to_owned(),
                session_id: None,
                enforced_by: m["enforced_by"].as_str().unwrap_or("").to_owned(),
                updated_at: 0,
            };
            metadata(&mut note);
            if active(&note) {
                notes.push(note);
            }
        }
    }
    Ok(notes)
}

fn check(m: &api::Memory) -> anyhow::Result<()> {
    validate(m, MAX_TEXT)
}

fn validate(m: &api::Memory, limit: usize) -> anyhow::Result<()> {
    if m.text.trim().is_empty() || m.text.chars().count() > limit {
        return Err(bad_request(format!("a note has 1 to {MAX_TEXT} characters")));
    }
    if m.scope.contains(char::is_whitespace) || m.scope.contains(',') {
        return Err(bad_request("a note's scope is one label"));
    }
    let d = &m.details;
    for (value, max) in [(&d.name, 60), (&d.description, 150)] {
        if value.trim().is_empty() || value.chars().count() > max || value.contains(char::is_control) {
            return Err(bad_request("provide a single-line name (1–60 characters) and description (1–150 characters)"));
        }
    }
    if !matches!(d.kind.as_str(), "user" | "feedback" | "project" | "reference") {
        return Err(bad_request("unknown memory type"));
    }
    if d.rule && d.kind != "feedback" {
        return Err(bad_request("only feedback can be a rule"));
    }
    if d.kind == "feedback" {
        let has = |prefix: &str| m.text.lines().any(|line| line.trim().strip_prefix(prefix).is_some_and(|s| !s.trim().is_empty()));
        if !has("Why:")
            || !has("Apply:")
            || !m.text.lines().map(str::trim).any(|s| !s.is_empty() && !s.starts_with("Why:") && !s.starts_with("Apply:"))
        {
            return Err(bad_request("feedback needs the correction and nonempty Why: and Apply: lines"));
        }
    }
    Ok(())
}

/// Adds or replaces a note (by id). A new note goes in `realm`; an edited
/// one stays where it is.
pub async fn put(st: &HeadState, m: api::Memory, realm: &str) -> anyhow::Result<api::Memory> {
    put_as(st, m, realm, &crate::agent_ops::by("you")).await
}

/// `put`, written by `by` (a watcher applying a lesson: `watcher:<name>`).
pub async fn put_as(st: &HeadState, mut m: api::Memory, realm: &str, by: &str) -> anyhow::Result<api::Memory> {
    m.text = m.text.trim().to_owned();
    m.enforced_by = m.enforced_by.trim().to_owned();
    m.scope = m.scope.trim().to_owned();
    if m.id.is_empty() {
        m.id = uuid::Uuid::now_v7().simple().to_string()[20..].to_owned();
    }
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    // An edit that doesn't say keeps what enforces it.
    upsert(&mut tx, &m, realm, by, None).await?;
    let saved = get(&mut tx, &m.id, realm).await?.ok_or_else(|| not_found("no such note"))?;
    tx.commit().await?;
    let realm = realm_of(st, &m.id).await?.unwrap_or_else(|| realm.to_owned());
    if crate::memex::has_memex(&realm) {
        let item = json!(crate::memex::memory_item(&m.id, &m.scope, &m.text));
        crate::memex::enqueue(st, "memex.ingest", crate::memex::in_realm(item, &realm)).await;
    }
    Ok(saved)
}

pub(crate) async fn is_rule(st: &HeadState, realm: &str, id: &str) -> anyhow::Result<bool> {
    Ok(get(&mut *st.store.pool.acquire().await?, id, realm).await?.is_some_and(|m| m.details.rule))
}

pub(crate) async fn realm_of(st: &HeadState, id: &str) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT realm FROM records WHERE collection = ? AND id = ?")
        .bind(MEMORY)
        .bind(id)
        .fetch_optional(&st.store.pool)
        .await?)
}

pub async fn delete(st: &HeadState, id: &str) -> anyhow::Result<()> {
    let realm = realm_of(st, id).await?.ok_or_else(|| not_found("no such note"))?;
    delete_checked(st, id, &realm, None).await
}

pub(crate) async fn delete_checked(st: &HeadState, id: &str, realm: &str, version: Option<i64>) -> anyhow::Result<()> {
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let m = get(&mut tx, id, realm).await?.filter(active).ok_or_else(|| not_found("no such note"))?;
    if version.is_some_and(|v| v != m.details.version) {
        return Err(crate::conflict("note changed; read before deleting"));
    }
    remove(&mut tx, id, &crate::agent_ops::by("you")).await?;
    tx.commit().await?;
    if crate::memex::has_memex(realm) {
        let params = json!({"source": "memory", "external_id": id});
        crate::memex::enqueue(st, "memex.delete", crate::memex::in_realm(params, realm)).await;
    }
    Ok(())
}

async fn get(tx: &mut sqlx::SqliteConnection, id: &str, realm: &str) -> anyhow::Result<Option<api::Memory>> {
    Ok(sqlx::query("SELECT * FROM records WHERE collection=? AND id=? AND realm=?")
        .bind(MEMORY)
        .bind(id)
        .bind(realm)
        .fetch_optional(tx)
        .await?
        .as_ref()
        .map(row))
}

/// Creates the note, or changes its scope and text (keeping who wrote it
/// first, and its realm); either way a version in its history.
async fn upsert(tx: &mut sqlx::SqliteConnection, input: &api::Memory, realm: &str, by: &str, session: Option<&str>) -> anyhow::Result<()> {
    let id = &input.id;
    let scope = &input.scope;
    let text = &input.text;
    let now = now_ms();
    let current: Option<(String, i64, String)> =
        sqlx::query_as("SELECT fields, version, realm FROM records WHERE collection = ? AND id = ?")
            .bind(MEMORY)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if current.as_ref().is_some_and(|(_, _, r)| r != realm) {
        return Err(not_found("no such note"));
    }
    if input.details.version != 0 && current.as_ref().map(|v| v.1) != Some(input.details.version) {
        return Err(crate::conflict("note changed; read its current version and retry"));
    }
    let mut fields = match &current {
        Some((old, _, _)) => serde_json::from_str::<Value>(old)?,
        None => json!({"session_id":session}),
    };
    if !fields.is_object() || ["archived_at", "merged_into"].iter().any(|key| !fields[*key].is_null()) {
        return Err(not_found("no such note"));
    }
    let d = &input.details;
    if fields["fact"].is_object()
        && (fields["text"] != *text || fields["scope"] != *scope || !d.kind.is_empty() && d.kind != "reference" || d.rule)
    {
        return Err(bad_request("use knowledge_set to correct or rescope an evidence-backed reference note"));
    }
    if fields["text"] != *text || fields["scope"] != *scope || !d.kind.is_empty() && fields["type"] != d.kind {
        fields["last_verified_at"] = Value::Null;
        fields["evidence"] = Value::Null;
    }
    fields["scope"] = json!(scope);
    fields["text"] = json!(text);
    fields["rule"] = json!(d.rule);
    for (key, value) in [("name", &d.name), ("description", &d.description), ("type", &d.kind), ("enforced_by", &input.enforced_by)] {
        if !value.is_empty() {
            fields[key] = json!(value.trim());
        }
    }
    if let Some(pin) = d.pinned {
        fields["pinned"] = json!(pin);
    }
    if let Some(reason) = &d.stale {
        if reason.trim().is_empty() {
            return Err(bad_request("stale needs a reason"));
        }
        fields["stale"] = json!(reason);
    }
    if let Some(links) = &d.links {
        for link in links {
            if link == id || !get(tx, link, realm).await?.as_ref().is_some_and(active) {
                return Err(not_found("no such linked note"));
            }
        }
        fields["links"] = json!(links);
    }
    let mut m: api::Memory = serde_json::from_value(fields.clone())?;
    metadata(&mut m);
    // Imported rules predate the ordinary note limit. Preserve their full text.
    validate(&m, if by == "import" && m.details.rule { usize::MAX } else { MAX_TEXT })?;
    if current.is_none() {
        fields["name"] = json!(m.details.name);
        fields["description"] = json!(m.details.description);
        fields["type"] = json!(m.details.kind);
    }
    crate::settings_guard::check(tx, realm, MEMORY).await?;
    let (fields, version) = match current {
        Some((_, version, _)) => {
            sqlx::query("UPDATE records SET fields = ?, version = ?, updated_by = ?, updated_at = ? WHERE id = ?")
                .bind(fields.to_string())
                .bind(version + 1)
                .bind(by)
                .bind(now)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            (fields, version + 1)
        }
        None => {
            sqlx::query(
                "INSERT INTO records (id, realm, collection, fields, version, created_by, updated_by, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(realm)
            .bind(MEMORY)
            .bind(fields.to_string())
            .bind(by)
            .bind(by)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            (fields, 1)
        }
    };
    history(tx, id, version, if version == 1 { "create" } else { "update" }, &fields, by, now).await?;
    crate::settings_guard::attributed(tx, realm, MEMORY).await
}

async fn own(tx: &mut sqlx::SqliteConnection, session: &str, note: &api::Memory) -> anyhow::Result<bool> {
    let maker = crate::agent_ops::made_by(&note.details.created_by);
    if maker.is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sessions s JOIN sessions m ON m.realm=s.realm AND coalesce(m.root_id,m.id)=coalesce(s.root_id,s.id)
         WHERE s.id=? AND m.id=?)",
    )
    .bind(session)
    .bind(maker)
    .fetch_one(tx)
    .await?)
}

async fn write(st: &HeadState, session: &crate::store::SessionRow, ctx: &select::Context, op: &str, p: &Value) -> anyhow::Result<Value> {
    let realm = &session.realm;
    let request = p["request_id"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad_request("request_id required"))?;
    let digest = c6_core::sha256_hex(&serde_json::to_vec(&(op, p))?);
    let settings = Settings::load(st, realm).await?;
    let trusted = crate::sessions::trusted(st, &session.id).await?;
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let current: Option<crate::store::SessionRow> =
        sqlx::query_as("SELECT * FROM sessions WHERE id=? AND worker_id=? AND realm=? AND ownership_epoch=?")
            .bind(&session.id)
            .bind(&session.worker_id)
            .bind(realm)
            .bind(session.ownership_epoch)
            .fetch_optional(&mut *tx)
            .await?;
    if current.is_none_or(|s| s.all_labels() != session.all_labels() || s.instance != session.instance) {
        return Err(crate::conflict("session changed"));
    }
    if let Some((hash, result)) =
        sqlx::query_as::<_, (String, String)>("SELECT digest,result FROM memory_requests WHERE session_id=? AND request_id=?")
            .bind(&session.id)
            .bind(request)
            .fetch_optional(&mut *tx)
            .await?
    {
        if hash != digest {
            return Err(crate::conflict("request id reused"));
        }
        return Ok(serde_json::from_str(&result)?);
    }
    let by = format!("session:{}", session.id);
    let replacement = p[if op == "forget" { "id" } else { "replaces" }].as_str().filter(|id| !id.is_empty());
    let mut m = if let Some(id) = replacement {
        let old = get(&mut tx, id, realm).await?.filter(|m| active(m) && ctx.allows_note(m)).ok_or_else(|| not_found("no such note"))?;
        let version = old.details.version;
        let current = match p.get("version") {
            Some(v) => v.as_i64() == Some(version),
            None if version == 1 => true,
            None => {
                sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM memory_reads WHERE session_id=? AND note_id=? AND version=?)")
                    .bind(&session.id)
                    .bind(id)
                    .bind(version)
                    .fetch_one(&mut *tx)
                    .await?
            }
        };
        if !current {
            return Err(crate::conflict(format!(
                "Use memory_read on {id}, reconcile changes and retry with the current version {version}. Full current text:\n{}",
                old.text
            )));
        }
        if !old.enforced_by.is_empty() {
            return Err(crate::forbidden("change standards through watcher review"));
        }
        old
    } else {
        if op == "forget" {
            return Err(bad_request("forget needs id"));
        }
        api::Memory { id: uuid::Uuid::now_v7().simple().to_string()[20..].into(), ..Default::default() }
    };
    let version = m.details.version + 1;
    let mut warning = None;
    let review = !trusted && (m.details.rule || p["rule"] == true || (replacement.is_some() && !own(&mut tx, &session.id, &m).await?));
    let mut pending = None;
    if op == "forget" {
        if review {
            pending = Some(rules::enqueue(&mut tx, realm, &m, &format!("Delete requested by {by}")).await?);
        } else {
            remove(&mut tx, &m.id, &by).await?;
        }
    } else {
        m.text = p["text"].as_str().unwrap_or_default().trim().into();
        if let Some(scope) = p["scope"].as_str() {
            m.scope = scope.trim().into();
        }
        if !ctx.allowed(&m.scope) {
            return Err(crate::forbidden("scope is not a session label"));
        }
        if replacement.is_none() {
            m.details.name = m.text.lines().next().unwrap_or_default().chars().take(60).collect();
            metadata(&mut m);
            m.details.provisional = false;
        }
        let d = &mut m.details;
        for (key, dst) in [("name", &mut d.name), ("description", &mut d.description), ("type", &mut d.kind)] {
            if let Some(s) = p[key].as_str() {
                *dst = s.trim().into();
            }
        }
        d.pinned = p["pinned"].as_bool();
        d.rule = p["rule"].as_bool().unwrap_or(d.rule);
        d.links = serde_json::from_value(p["links"].clone())?;
        for id in d.links.iter().flatten() {
            if !get(&mut tx, id, realm).await?.is_some_and(|m| active(&m) && ctx.allows_note(&m)) {
                return Err(not_found("no such linked note"));
            }
        }
        if m.details.kind.is_empty() {
            m.details.kind = "reference".into();
        }
        check(&m)?;
        warning = curate::check_write(&mut tx, realm, &m, p, &settings).await?;
        if review {
            m.session_id = Some(session.id.clone());
            pending = Some(rules::enqueue(&mut tx, realm, &m, &by).await?);
        } else {
            upsert(&mut tx, &m, realm, &by, Some(&session.id)).await?;
        }
    }
    let result = if let Some(id) = &pending {
        json!({"proposal":id,"status":"pending_user_confirmation","warning":warning})
    } else {
        json!({"id":m.id,"version":version,"operation":op,"warning":warning})
    };
    sqlx::query("INSERT INTO memory_requests(session_id,request_id,digest,result) VALUES(?,?,?,?)")
        .bind(&session.id)
        .bind(request)
        .bind(digest)
        .bind(result.to_string())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if pending.is_none() {
        project(st, realm, &m, op == "forget").await;
    }
    Ok(result)
}

async fn project(st: &HeadState, realm: &str, m: &api::Memory, delete: bool) {
    if crate::memex::has_memex(realm) {
        let (method, params) = if delete {
            ("memex.delete", json!({"source":"memory","external_id":m.id}))
        } else {
            ("memex.ingest", json!(crate::memex::memory_item(&m.id, &m.scope, &m.text)))
        };
        crate::memex::enqueue(st, method, crate::memex::in_realm(params, realm)).await;
    }
}

async fn remove(tx: &mut sqlx::SqliteConnection, id: &str, by: &str) -> anyhow::Result<()> {
    let current: Option<(String, i64, String)> =
        sqlx::query_as("SELECT fields, version, realm FROM records WHERE collection = ? AND id = ?")
            .bind(MEMORY)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some((fields, version, realm)) = current {
        crate::settings_guard::check(tx, &realm, MEMORY).await?;
        sqlx::query("DELETE FROM records WHERE id = ?").bind(id).execute(&mut *tx).await?;
        let fields: Value = serde_json::from_str(&fields).unwrap_or(Value::Null);
        history(tx, id, version + 1, "delete", &fields, by, now_ms()).await?;
        crate::settings_guard::attributed(tx, &realm, MEMORY).await?;
    }
    Ok(())
}

async fn history(
    tx: &mut sqlx::SqliteConnection,
    id: &str,
    version: i64,
    op: &str,
    fields: &Value,
    by: &str,
    at: i64,
) -> anyhow::Result<()> {
    sqlx::query("INSERT OR REPLACE INTO record_history (record_id, version, op, fields, changed_by, changed_at) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(id)
        .bind(version)
        .bind(op)
        .bind(fields.to_string())
        .bind(by)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// Applies an agent's MemoryUpdate (while its event is stored).
pub async fn apply(tx: &mut sqlx::SqliteConnection, session_id: &str, u: &c6_proto::MemoryUpdate) -> anyhow::Result<()> {
    // Only an existing durable session can change stored memory. Incognito
    // sessions have no row, even if an event reaches this path by mistake.
    let Some((realm, labels, trusted)) = sqlx::query_as::<_, (String, String, bool)>(
        "SELECT s.realm, s.labels, r.trusted FROM sessions s JOIN sessions r ON r.id=coalesce(s.root_id,s.id)
             WHERE s.id=? AND r.realm=s.realm AND r.parent_id IS NULL",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(());
    };
    let by = format!("session:{session_id}");
    let labels: Vec<String> = serde_json::from_str(&labels)?;
    let allowed = |s: &str| s.is_empty() || (!s.starts_with("project:") && api::labels::label_matches(s, &labels));
    let old = get(tx, &u.id, &realm).await?;
    if !allowed(u.scope.trim())
        || old.as_ref().is_some_and(|m| m.details.rule || !m.enforced_by.is_empty() || !active(m) || !allowed(&m.scope))
    {
        return Ok(());
    }
    // Legacy events cannot ask for review; never treat them as approval.
    if !trusted
        && let Some(note) = &old
        && !own(tx, session_id, note).await?
    {
        return Ok(());
    }
    match u.op.as_str() {
        "remember" if !u.id.is_empty() && !u.text.trim().is_empty() => {
            if u.text.chars().count() > MAX_TEXT {
                return Ok(());
            }
            let m = api::Memory { id: u.id.clone(), scope: u.scope.trim().into(), text: u.text.trim().into(), ..Default::default() };
            upsert(tx, &m, &realm, &by, Some(session_id)).await
        }
        "forget" if old.is_some() => remove(tx, &u.id, &by).await,
        _ => Ok(()),
    }
}

/// The standards a watcher enforces for a session (docs/watchers.md §7):
/// notes of its realm whose `enforced_by` names the watcher and whose scope
/// is one of the session's labels (or none).
pub async fn enforced_by(st: &HeadState, realm: &str, watcher: &str, labels: &[String]) -> anyhow::Result<Vec<api::Memory>> {
    let rows = sqlx::query(
        "SELECT * FROM records WHERE collection = ? AND realm = ? AND json_extract(fields, '$.enforced_by') = ? ORDER BY updated_at DESC",
    )
    .bind(MEMORY)
    .bind(realm)
    .bind(watcher)
    .fetch_all(&st.store.pool)
    .await?;
    Ok(rows.iter().map(row).filter(active).filter(|m| m.scope.is_empty() || api::labels::label_matches(&m.scope, labels)).collect())
}

#[cfg(test)]
mod trial_tests {
    use super::*;

    #[tokio::test]
    async fn upgrade_keeps_legacy_records_and_history_byte_for_byte() {
        use std::borrow::Cow;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        let old = sqlx::migrate::Migrator {
            migrations: Cow::Owned(crate::store::MIGRATOR.iter().filter(|m| m.version <= 95).cloned().collect()),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        old.run(&pool).await.unwrap();
        for i in 0..137 {
            let fields = format!("{{\"text\":\"Legacy synthetic note {i}.\", \"scope\":\"repo:notes\"}}");
            sqlx::query("INSERT INTO records(id,realm,collection,fields,version,created_by,updated_by,created_at,updated_at) VALUES(?,?,'memory',?,3,'you','you',11,22)")
                .bind(format!("legacy-{i:03}")).bind(crate::realms::HOME).bind(&fields).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO record_history(record_id,version,op,fields,changed_by,changed_at) VALUES(?,3,'update',?,'you',22)")
                .bind(format!("legacy-{i:03}"))
                .bind(&fields)
                .execute(&pool)
                .await
                .unwrap();
        }
        let snapshot = |pool: sqlx::SqlitePool| async move {
            let records: Vec<(String, String, i64, String, String, i64, i64)> = sqlx::query_as(
                "SELECT id,fields,version,created_by,updated_by,created_at,updated_at FROM records WHERE collection='memory' ORDER BY id",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            let history: Vec<(String, i64, String, String, String, i64)> = sqlx::query_as(
                    "SELECT record_id,version,op,fields,changed_by,changed_at FROM record_history WHERE record_id IN (SELECT id FROM records WHERE collection='memory') ORDER BY record_id,version",
                )
                .fetch_all(&pool)
                .await
                .unwrap();
            (records, history)
        };
        let before = snapshot(pool.clone()).await;
        pool.close().await;
        let store = crate::store::Store::open(&path).await.unwrap();
        assert_eq!(snapshot(store.pool.clone()).await, before);
        let rows = sqlx::query("SELECT * FROM records WHERE collection='memory'").fetch_all(&store.pool).await.unwrap();
        for r in &rows {
            let note = row(r);
            assert!(active(&note) && note.details.provisional);
            assert_eq!(note.details.version, 3);
        }
        assert_eq!(snapshot(store.pool.clone()).await, before, "reading fallback metadata must not persist it");
        store.pool.close().await;
        let reopened = crate::store::Store::open(&path).await.unwrap();
        assert_eq!(snapshot(reopened.pool.clone()).await, before);
        reopened.pool.close().await;
    }

    #[tokio::test]
    async fn memory_settings_http_writes_only_the_requested_realm() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let http = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{}/api/v1/settings/memory", head.ui_addrs[0].port());
        let settings = Settings { index_bytes: 1234, ..Default::default() };
        let response = http.put(format!("{url}?realm=home")).header("x-c6-page", "true").json(&settings).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
        assert_eq!(Settings::load(st, crate::realms::HOME).await.unwrap().index_bytes, 1234);
        for realm in [crate::realms::ROOT, crate::realms::COMMONS] {
            assert_eq!(Settings::load(st, realm).await.unwrap().index_bytes, Settings::default().index_bytes);
        }
        let response = http.get(format!("{url}?realm=home")).header("x-c6-page", "true").send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.json::<Value>().await.unwrap()["index_bytes"], 1234);
        // A realm browser omits ?realm; its write must still be realm-local.
        let settings = Settings { index_bytes: 2345, ..Default::default() };
        let response = http.put(&url).header("x-c6-realm", "home").json(&settings).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
        assert_eq!(Settings::load(st, crate::realms::HOME).await.unwrap().index_bytes, 2345);
        for realm in [crate::realms::ROOT, crate::realms::COMMONS] {
            assert_eq!(Settings::load(st, realm).await.unwrap().index_bytes, Settings::default().index_bytes);
        }
        let denied = http.get(format!("{url}?realm=root")).header("x-c6-realm", "home").send().await.unwrap();
        assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cleanup_approval_is_version_bound_atomic_replayable_and_undoable() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let caller = Caller::in_realm(realm);
        let human = Caller { browser: true, ..caller.clone() };
        for id in ["cleanup-a", "cleanup-b"] {
            put(st, api::Memory { id: id.into(), text: "Merged abc1234; CI passed run #27".into(), ..Default::default() }, realm)
                .await
                .unwrap();
        }
        let before = list(st, &caller).await.unwrap();
        let proposal = review::propose(st, realm, false).await.unwrap();
        assert_eq!(list(st, &caller).await.unwrap(), before, "proposing must never mutate a note");
        let batch = proposal["batch"].as_str().unwrap();
        let decision = proposal["decision"].as_i64().unwrap();
        let digest: String =
            sqlx::query_scalar("SELECT digest FROM memory_reviews WHERE id=?").bind(batch).fetch_one(&st.store.pool).await.unwrap();
        assert!(review::apply_batch(st, realm, batch, Some((decision, "wrong-digest"))).await.is_err());
        assert_eq!(list(st, &caller).await.unwrap(), before);
        // A changed later item must roll back even earlier items in the batch.
        review::change(st, &caller, "cleanup-b", "verify", &json!({"version":1,"evidence":"Synthetic inspection"})).await.unwrap();
        assert!(review::apply_batch(st, realm, batch, Some((decision, &digest))).await.is_err());
        let unchanged = list(st, &caller).await.unwrap();
        assert_eq!(unchanged.len(), 2);
        assert_eq!(unchanged.iter().find(|m| m.id == "cleanup-a").unwrap().details.version, 1);
        let edited = review::propose(st, realm, false).await.unwrap();
        let edited_batch = edited["batch"].as_str().unwrap();
        let edited_digest: String =
            sqlx::query_scalar("SELECT digest FROM memory_reviews WHERE id=?").bind(edited_batch).fetch_one(&st.store.pool).await.unwrap();
        let ops = serde_json::from_value(json!({"ops":[{"op":"insert","markdown":"Changed after review"}]})).unwrap();
        crate::docs::apply(st, realm, edited["doc"].as_str().unwrap(), &ops, "you", None).await.unwrap();
        let error =
            review::apply_batch(st, realm, edited_batch, Some((edited["decision"].as_i64().unwrap(), &edited_digest))).await.unwrap_err();
        assert!(error.to_string().contains("document changed"));
        assert_eq!(list(st, &caller).await.unwrap(), unchanged);
        let fresh = review::propose(st, realm, false).await.unwrap();
        let id = fresh["decision"].as_i64().unwrap();
        assert!(
            crate::decisions::answer(st, id, &api::DecisionAnswer { option: Some("Apply".into()), ..Default::default() }, "agent")
                .await
                .is_err(),
            "agents must not approve cleanup"
        );
        crate::decisions::answer_as(
            st,
            id,
            &api::DecisionAnswer { option: Some("Apply".into()), ..Default::default() },
            "browser",
            Some(&human),
        )
        .await
        .unwrap();
        assert!(list(st, &caller).await.unwrap().is_empty());
        let batch = fresh["batch"].as_str().unwrap();
        let digest: String =
            sqlx::query_scalar("SELECT digest FROM memory_reviews WHERE id=?").bind(batch).fetch_one(&st.store.pool).await.unwrap();
        review::apply_batch(st, realm, batch, Some((id, &digest))).await.unwrap();
        review::apply_batch(st, realm, batch, None).await.unwrap();
        let restored = list(st, &caller).await.unwrap();
        assert_eq!(restored.len(), 2);
        assert!(restored.iter().all(|m| m.text == before[0].text));
        let versions: Vec<_> = restored.iter().map(|m| m.details.version).collect();
        review::apply_batch(st, realm, batch, None).await.unwrap();
        assert_eq!(list(st, &caller).await.unwrap().iter().map(|m| m.details.version).collect::<Vec<_>>(), versions);
        let rejected = review::propose(st, realm, false).await.unwrap();
        crate::decisions::answer_as(
            st,
            rejected["decision"].as_i64().unwrap(),
            &api::DecisionAnswer { option: Some("Reject".into()), ..Default::default() },
            "browser",
            Some(&human),
        )
        .await
        .unwrap();
        assert_eq!(list(st, &caller).await.unwrap(), restored);
        assert!(mock.requests().is_empty());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn legacy_memory_writes_require_an_unchanged_note_or_a_current_session_read() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let session = st.store.session("session").await.unwrap().unwrap();
        let create = json!({"request_id":"old-create","text":"Use the east mirror. Local only.\nIt is private."});
        let saved = session_call(st, &session, "remember", &create).await.unwrap();
        let id = &saved["id"];
        let read = json!({"id":id});
        let note = session_call(st, &session, "read", &read).await.unwrap();
        assert_eq!(note["name"], "Use the east mirror. Local only.");
        assert_eq!(note["description"], "Use the east mirror.");
        let edit = json!({"request_id":"old-edit","replaces":id,"text":"Use the west mirror.\nOnly for builds."});
        assert_eq!(session_call(st, &session, "remember", &edit).await.unwrap()["version"], 2);
        let forget = json!({"request_id":"old-forget","id":id});
        let retry = json!({"request_id":"old-retry","replaces":id,"text":"Use the north mirror."});
        for (op, input) in [("forget", &forget), ("remember", &retry)] {
            let err = session_call(st, &session, op, input).await.unwrap_err().to_string();
            assert!(err.contains("current version 2") && err.contains(edit["text"].as_str().unwrap()), "{err}");
        }
        session_call(st, &session, "read", &read).await.unwrap();
        assert_eq!(session_call(st, &session, "remember", &retry).await.unwrap()["version"], 3);
        assert!(session_call(st, &session, "forget", &forget).await.is_err());
        session_call(st, &session, "read", &read).await.unwrap();
        session_call(st, &session, "forget", &forget).await.unwrap();
        assert!(session_call(st, &session, "read", &read).await.is_err());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn session_writes_are_scoped_versioned_linted_and_replayable() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let session = st.store.session("session").await.unwrap().unwrap();
        let mut p = json!({"request_id":"status", "name":"Release record", "description":"A completed release",
            "text":"Merged abc1234; CI passed run #27", "scope":"repo:notes"});
        let err = session_call(st, &session, "remember", &p).await.unwrap_err();
        assert!(err.to_string().contains("Put status"), "{err:#}");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM memory_requests").fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(count, 0, "refused writes must not consume request IDs");
        p["allow_status_like"] = json!(true);
        let saved = session_call(st, &session, "remember", &p).await.unwrap();
        assert_eq!(saved["version"], 1);
        assert_eq!(session_call(st, &session, "remember", &p).await.unwrap(), saved);
        p["text"] = json!("A different body");
        assert!(session_call(st, &session, "remember", &p).await.unwrap_err().to_string().contains("request id reused"));
        p["request_id"] = json!("duplicate");
        assert!(session_call(st, &session, "remember", &p).await.unwrap_err().to_string().contains("Possible duplicate"));
        p["distinct_reason"] = json!("A separately maintained reference");
        let separate = session_call(st, &session, "remember", &p).await.unwrap();
        assert_ne!(separate["id"], saved["id"]);
        p["request_id"] = json!("replace");
        p["replaces"] = saved["id"].clone();
        p["version"] = json!(0);
        assert!(session_call(st, &session, "remember", &p).await.unwrap_err().to_string().contains("current version"));
        p["version"] = json!(1);
        assert_eq!(session_call(st, &session, "remember", &p).await.unwrap()["version"], 2);
        let read = session_call(st, &session, "read", &json!({"id":saved["id"]})).await.unwrap();
        assert!(read.to_string().contains("A different body"));
        let search = session_call(st, &session, "search", &json!({"q":"different"})).await.unwrap();
        assert!(search.to_string().contains(saved["id"].as_str().unwrap()));
        for (n, scope) in [("wrong-label", "repo:other"), ("forged-project", "project:forged")] {
            p["request_id"] = json!(n);
            p["replaces"] = Value::Null;
            p["scope"] = json!(scope);
            assert!(session_call(st, &session, "remember", &p).await.is_err());
        }
        let other =
            put(st, api::Memory { text: "Private synthetic reference".into(), ..Default::default() }, crate::realms::ROOT).await.unwrap();
        assert!(session_call(st, &session, "read", &json!({"id":other.id})).await.is_err());
        let mut incognito = session.clone();
        incognito.incognito = true;
        assert!(session_call(st, &incognito, "remember", &p).await.is_err());
        assert!(mock.requests().is_empty(), "memory operations must not call a provider");
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reviewed_note_changes_require_versions_and_verification_evidence() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let caller = Caller::in_realm(crate::realms::HOME);
        let original =
            put(st, api::Memory { text: "Use disposable fixtures for tests.".into(), ..Default::default() }, crate::realms::HOME)
                .await
                .unwrap();
        let id = &original.id;
        assert!(review::change(st, &caller, id, "verify", &json!({"version":1})).await.is_err());
        let verified =
            review::change(st, &caller, id, "verify", &json!({"version":1,"evidence":"Read the synthetic fixture"})).await.unwrap();
        assert_eq!(verified.details.version, 2);
        assert!(verified.details.last_verified_at.is_some());
        assert!(review::change(st, &caller, id, "archive", &json!({"version":1})).await.is_err());
        let archived = review::change(st, &caller, id, "archive", &json!({"version":2})).await.unwrap();
        assert!(archived.details.archived_at.is_some());
        assert!(list(st, &caller).await.unwrap().is_empty());
        let restored = review::change(st, &caller, id, "undo", &json!({"version":3})).await.unwrap();
        assert_eq!(restored.text, original.text);
        assert_eq!(restored.details.version, 4);
        assert!(active(&restored));
        assert!(mock.requests().is_empty());
        head.shutdown().await.unwrap();
    }

    #[test]
    fn unicode_limits_and_provisional_cues() {
        let mut m = api::Memory { text: "界".repeat(MAX_TEXT), ..Default::default() };
        metadata(&mut m);
        assert!(m.details.provisional && check(&m).is_ok());
        m.text.push('界');
        assert!(check(&m).is_err());
        m.details.kind = "feedback".into();
        m.text = "Use a fixture.\nWhy: repeatability".into();
        assert!(check(&m).is_err());
        m.text.push_str("\nApply: in tests");
        assert!(check(&m).is_ok());
    }

    #[tokio::test]
    async fn missing_note_is_a_noop_for_editors() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let mut tx = head.state.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        remove(&mut tx, "missing-synthetic-note", "you").await.unwrap();
        tx.rollback().await.unwrap();
        head.shutdown().await.unwrap();
    }
}
