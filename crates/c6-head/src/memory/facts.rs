//! Environment knowledge (docs/follow-through.md §6): what agents learn
//! about the systems around the code, kept as facts with how each is known
//! (status), how long it holds (volatility), where it applies (scope), how
//! to re-check it, and the evidence. Agents write everything they figure
//! out; nothing waits for the user: disputes become action items on the
//! head.

use c6_api as api;
use serde_json::{Value, json};
use sqlx::Row;

use super::MEMORY;
use crate::HeadState;
use c6_memex::store::clip;

/// Slow facts are due for a re-check after this long.
const SLOW_DAYS: i64 = 30;
const DAY_MS: i64 = 86_400_000;
const STATUSES: [&str; 6] = ["reviewed", "verified", "observed", "inferred", "disputed", "retired"];

/// A claim, normalized for spotting duplicates.
pub fn key_of(claim: &str) -> String {
    claim
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '.' && c != '/' && c != '-' && c != '_')
        .map(|w| w.trim_matches('.'))
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_owned())).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default()
}

fn fact_of(r: &sqlx::sqlite::SqliteRow, now: i64) -> api::Fact {
    let volatility: String = r.get("volatility");
    let status: String = r.get("status");
    let last: Option<i64> = r.get("last_verified");
    let created: i64 = r.get("created_at");
    let check_cmd: String = r.get("check_cmd");
    let valid_to: Option<i64> = r.get("valid_to");
    let due = valid_to.is_none()
        && volatility == "slow"
        && !matches!(status.as_str(), "disputed" | "retired")
        && now - last.unwrap_or(created) > SLOW_DAYS * DAY_MS;
    api::Fact {
        id: r.get("id"),
        claim: r.get("claim"),
        about: serde_json::from_str(&r.get::<String, _>("about")).unwrap_or_default(),
        status,
        volatility,
        labels: serde_json::from_str(&r.get::<String, _>("labels")).unwrap_or_default(),
        conditions: r.get("conditions"),
        negative: r.get::<i64, _>("negative") != 0,
        check: (!check_cmd.is_empty()).then(|| api::Probe {
            command: check_cmd,
            on: r.get("check_on"),
            worker: r.get("check_worker"),
            ..Default::default()
        }),
        evidence: serde_json::from_str(&r.get::<String, _>("evidence")).unwrap_or_default(),
        supports: serde_json::from_str(&r.get::<String, _>("supports")).unwrap_or_default(),
        replaced_by: r.get("replaced_by"),
        valid_from: r.get("valid_from"),
        valid_to,
        last_verified: last,
        due,
        made_by: r.get("made_by"),
        created_at: created,
        updated_at: r.get("updated_at"),
    }
}

// Import each physical database only after its own migrations. The note id
// is the old fact id, including for decisions and replacement links. Commit
// to the head before deleting projections; a crash can replay this safely.
pub(crate) async fn migrate(st: &HeadState, m: &c6_memex::Memex) -> anyhow::Result<()> {
    import(st, &m.realm, &m.store).await
}

pub(crate) async fn import(st: &HeadState, realm: &str, store: &c6_memex::store::Store) -> anyhow::Result<()> {
    let pool = &store.pool;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='facts')").fetch_one(pool).await?;
    if !exists {
        return Ok(());
    }
    let rows = sqlx::query("SELECT * FROM facts").fetch_all(pool).await?;
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    for row in &rows {
        let f = fact_of(row, c6_core::now_ms());
        let mut db = Notes { tx: &mut tx, realm, by: &f.made_by, owner: row.get("owner"), todo: None };
        if get(&mut db, &f.id).await?.is_none() {
            save(&mut db, &f).await?;
        }
    }
    tx.commit().await?;
    for row in rows {
        store.delete(row.get("item_id")).await?;
    }
    sqlx::query("DROP TABLE facts").execute(pool).await?;
    Ok(())
}

struct Notes<'a> {
    tx: &'a mut sqlx::SqliteConnection,
    realm: &'a str,
    by: &'a str,
    owner: &'a str,
    todo: Option<Value>,
}

pub(crate) async fn call(st: &HeadState, realm: &str, method: &str, p: &Value) -> anyhow::Result<Value> {
    let write = matches!(method, "record" | "verify" | "set");
    let mut tx = st.store.pool.begin_with(if write { "BEGIN IMMEDIATE" } else { "BEGIN" }).await?;
    if write {
        crate::settings_guard::check(&mut tx, realm, MEMORY).await?;
    }
    let mut db =
        Notes { tx: &mut tx, realm, by: p["made_by"].as_str().unwrap_or("you"), owner: p["owner"].as_str().unwrap_or("you"), todo: None };
    let result = match method {
        "record" => record(&mut db, p).await?,
        "verify" => verify(&mut db, p).await?,
        "set" => set(&mut db, p).await?,
        "brief" => {
            let labels = strings(&p["labels"]);
            let now = c6_core::now_ms();
            let facts = for_brief(&mut db, &labels, &labels, 30).await?;
            json!(facts.iter().map(|f| brief_line(f, now)).collect::<Vec<_>>().join("\n"))
        }
        "list" => list(&mut db, p).await?,
        "get" => {
            let mut found = Vec::new();
            for id in strings(&p["ids"]) {
                if let Some(f) = get(&mut db, &id).await? {
                    found.push(f);
                }
            }
            json!(found)
        }
        _ => anyhow::bail!("unknown reference note operation {method}"),
    };
    let todo = db.todo;
    if write {
        crate::settings_guard::attributed(&mut tx, realm, MEMORY).await?;
    }
    tx.commit().await?;
    if let Some(todo) = todo {
        let d: api::DecisionIn = serde_json::from_value(todo)?;
        if let Err(e) = crate::decisions::open(st, &d, realm, "").await {
            tracing::warn!("raising an action item: {e:#}");
        }
    }
    Ok(result)
}

fn decode(fields: &str) -> anyhow::Result<api::Fact> {
    let v: Value = serde_json::from_str(fields)?;
    let mut f: api::Fact = serde_json::from_value(v["fact"].clone())?;
    f.claim = v["text"].as_str().unwrap_or_default().to_owned();
    f.last_verified = v["last_verified_at"].as_i64();
    refresh(&mut f);
    Ok(f)
}

pub(super) fn refresh(f: &mut api::Fact) {
    f.due = f.valid_to.is_none()
        && f.volatility == "slow"
        && !matches!(f.status.as_str(), "disputed" | "retired")
        && c6_core::now_ms() - f.last_verified.unwrap_or(f.created_at) > SLOW_DAYS * DAY_MS;
}

async fn get(m: &mut Notes<'_>, id: &str) -> anyhow::Result<Option<api::Fact>> {
    let fields:Option<String>=sqlx::query_scalar("SELECT fields FROM records WHERE collection=? AND realm=? AND id=? AND json_type(fields,'$.fact')='object' AND json_extract(fields,'$.merged_into') IS NULL")
        .bind(MEMORY).bind(m.realm).bind(id).fetch_optional(&mut *m.tx).await?;
    fields.as_deref().map(decode).transpose()
}

async fn about_notes(m: &mut Notes<'_>, keys: &[String], retired: bool, limit: u32) -> anyhow::Result<Vec<api::Fact>> {
    let rows:Vec<String>=sqlx::query_scalar("SELECT fields FROM records WHERE collection=?1 AND realm=?2 AND json_type(fields,'$.fact')='object' AND json_extract(fields,'$.merged_into') IS NULL AND (?3 OR json_extract(fields,'$.archived_at') IS NULL) AND (?4='[]' OR EXISTS (SELECT 1 FROM json_each(fields,'$.fact.about') WHERE value IN (SELECT value FROM json_each(?4)))) ORDER BY updated_at DESC LIMIT ?5")
        .bind(MEMORY).bind(m.realm).bind(retired).bind(serde_json::to_string(keys)?).bind(limit).fetch_all(&mut *m.tx).await?;
    rows.iter().map(|s| decode(s)).collect()
}

async fn save(m: &mut Notes<'_>, f: &api::Fact) -> anyhow::Result<()> {
    let current: Option<(String, i64)> = sqlx::query_as(
        "SELECT fields,version FROM records WHERE collection=? AND realm=? AND id=? AND json_type(fields,'$.fact')='object'",
    )
    .bind(MEMORY)
    .bind(m.realm)
    .bind(&f.id)
    .fetch_optional(&mut *m.tx)
    .await?;
    let (mut fields, version) = match current {
        Some((raw, v)) => (serde_json::from_str::<Value>(&raw)?, v + 1),
        None => (json!({"type":"reference","name":clip(&f.claim,60),"fact_owner":m.owner}), 1),
    };
    fields["text"] = json!(f.claim);
    fields["description"] = json!(clip(&format!("{} · {} · {}", f.status, f.about.join(", "), f.conditions), 150));
    fields["scope"] = json!(f.labels.first().map(String::as_str).unwrap_or_default());
    fields["fact"] = json!(f);
    fields["last_verified_at"] = json!(f.last_verified);
    fields["evidence"] = json!(f.evidence.last().map(Value::to_string));
    fields["stale"] = json!((f.status == "disputed").then_some("disputed"));
    fields["archived_at"] = json!(f.valid_to);
    if version == 1 {
        sqlx::query("INSERT INTO records (id,realm,collection,fields,version,created_by,updated_by,created_at,updated_at) VALUES(?,?,?,?,1,?,?,?,?)").bind(&f.id).bind(m.realm).bind(MEMORY).bind(fields.to_string()).bind(&f.made_by).bind(m.by).bind(f.created_at).bind(f.updated_at).execute(&mut *m.tx).await?;
    } else {
        sqlx::query("UPDATE records SET fields=?, version=?, updated_by=?, updated_at=? WHERE id=? AND realm=? AND collection=?")
            .bind(fields.to_string())
            .bind(version)
            .bind(m.by)
            .bind(f.updated_at)
            .bind(&f.id)
            .bind(m.realm)
            .bind(MEMORY)
            .execute(&mut *m.tx)
            .await?;
    }
    super::history(m.tx, &f.id, version, if version == 1 { "create" } else { "update" }, &fields, m.by, f.updated_at).await
}

fn evidence_of(params: &Value, made_by: &str) -> Option<Value> {
    let e = &params["evidence"];
    let has = ["command", "excerpt", "source"].iter().any(|k| e[*k].as_str().is_some_and(|s| !s.trim().is_empty()));
    has.then(|| {
        json!({
            "at": c6_core::now_ms(), "by": made_by,
            "where": e["where"].as_str().unwrap_or(""),
            "command": e["command"].as_str().unwrap_or(""),
            "excerpt": clip(e["excerpt"].as_str().unwrap_or(""), 1500),
            "source": e["source"].as_str().unwrap_or(""),
        })
    })
}

/// `memex.knowledge.record`: a fact a session figured out. The same claim
/// about the same things again adds its evidence instead of a duplicate;
/// `replaces` ends an older fact; `contradicts` disputes one (an action
/// item for you).
async fn record(m: &mut Notes<'_>, params: &Value) -> anyhow::Result<Value> {
    let claim = params["claim"].as_str().unwrap_or("").trim().to_owned();
    anyhow::ensure!(!claim.is_empty() && claim.len() <= 2000, "a fact needs a claim (up to 2000 characters)");
    let mut about = strings(&params["about"]);
    anyhow::ensure!(!about.is_empty(), "say which systems it is about (thing keys like ci:argo or repo:github.com/you/app)");
    about.sort();
    about.dedup();
    let status = params["status"].as_str().unwrap_or("observed");
    anyhow::ensure!(
        matches!(status, "observed" | "inferred"),
        "record what you observed or inferred; confirmation comes from checks and the user"
    );
    let volatility = params["volatility"].as_str().unwrap_or("stable");
    anyhow::ensure!(
        matches!(volatility, "stable" | "slow"),
        "volatility is stable (structural) or slow (addresses, versions, reachability); a current state (volatile) is not a fact"
    );
    let made_by = params["made_by"].as_str().unwrap_or("you").to_owned();
    let evidence = evidence_of(params, &made_by);
    anyhow::ensure!(
        status == "inferred" || evidence.is_some(),
        "an observed fact needs evidence: the command you ran and an excerpt of what it showed (or the source you read)"
    );
    let now = c6_core::now_ms();
    // The same claim about the same things: one fact, more evidence.
    let key = key_of(&claim);
    let labels = strings(&params["labels"]);
    let conditions = params["conditions"].as_str().unwrap_or("").trim();
    let negative = params["negative"].as_bool().unwrap_or(false);
    if let Some(mut f) = about_notes(m, &about, false, u32::MAX)
        .await?
        .into_iter()
        .find(|f| f.about == about && f.labels == labels && f.conditions == conditions && f.negative == negative && key_of(&f.claim) == key)
    {
        if let Some(e) = evidence {
            f.evidence.push(e);
            let n = f.evidence.len();
            if n > 10 {
                f.evidence.drain(..n - 10);
            }
        }
        // Seen where it was only inferred: now observed.
        if f.status == "inferred" && status == "observed" {
            f.status = "observed".into();
        }
        f.updated_at = now;
        save(m, &f).await?;
        return Ok(json!({"id": f.id, "merged": true, "status": f.status}));
    }
    let check = params["check"]["command"].as_str().filter(|c| !c.trim().is_empty()).map(|c| api::Probe {
        command: c.trim().to_owned(),
        on: params["check"]["on"].as_str().unwrap_or("").to_owned(),
        worker: params["check"]["worker"].as_str().unwrap_or("").to_owned(),
        ..Default::default()
    });
    let f = api::Fact {
        id: uuid::Uuid::now_v7().to_string(),
        claim,
        about,
        status: status.into(),
        volatility: volatility.into(),
        labels: strings(&params["labels"]),
        conditions: params["conditions"].as_str().unwrap_or("").trim().to_owned(),
        negative: params["negative"].as_bool().unwrap_or(false),
        check,
        evidence: evidence.into_iter().collect(),
        supports: strings(&params["supports"]),
        replaced_by: None,
        valid_from: now,
        valid_to: None,
        last_verified: None,
        due: false,
        made_by: made_by.clone(),
        created_at: now,
        updated_at: now,
    };
    save(m, &f).await?;
    let mut note = Vec::new();
    if let Some(old) = params["replaces"].as_str().filter(|s| !s.is_empty()) {
        end(m, old, "retired", Some(&f.id)).await?;
        note.push(format!("replaced {old}"));
    }
    if let Some(old) = params["contradicts"].as_str().filter(|s| !s.is_empty()) {
        dispute(m, old, &f, &made_by).await?;
        note.push(format!("disputed {old} (an action item asks the user to settle it)"));
    }
    Ok(json!({"id": f.id, "merged": false, "status": f.status, "note": note.join("; ")}))
}

/// Ends a fact (retired, or replaced by another).
async fn end(m: &mut Notes<'_>, id: &str, status: &str, replaced_by: Option<&str>) -> anyhow::Result<()> {
    let Some(mut f) = get(m, id).await? else { anyhow::bail!("no fact {id}") };
    let now = c6_core::now_ms();
    f.status = status.into();
    f.valid_to = Some(now);
    f.replaced_by = replaced_by.map(str::to_owned);
    f.updated_at = now;
    save(m, &f).await
}

/// A newer observation contradicts a fact: it is disputed, and you get an
/// action item to settle it.
async fn dispute(m: &mut Notes<'_>, id: &str, newer: &api::Fact, by: &str) -> anyhow::Result<()> {
    let Some(mut old) = get(m, id).await? else { anyhow::bail!("no fact {id}") };
    old.status = "disputed".into();
    old.updated_at = c6_core::now_ms();
    save(m, &old).await?;
    todo(
        m,
        "dispute",
        &format!("Which is true: \"{}\" or \"{}\"?", clip(&old.claim, 120), clip(&newer.claim, 120)),
        &format!("{by} observed something that contradicts an earlier fact. Settle it: keep one, correct it, or say where each applies."),
        json!({"facts": [old.id, newer.id], "things": old.about}),
        &format!("dispute:{}", old.id),
        "normal",
    )
    .await;
    Ok(())
}

/// Raises an action item on the head (best effort: knowledge never waits).
async fn todo(m: &mut Notes<'_>, kind: &str, title: &str, detail: &str, context: Value, group: &str, priority: &str) {
    let p = json!({"kind": kind, "title": title, "detail": detail, "context": context, "source": "memex", "group": group, "priority": priority, "realm": m.realm});
    m.todo = Some(p);
}

/// `memex.knowledge.verify`: a session re-checked a fact. True: verified
/// (and when); false: disputed, with an action item.
async fn verify(m: &mut Notes<'_>, params: &Value) -> anyhow::Result<Value> {
    let id = params["id"].as_str().unwrap_or_default();
    let Some(mut f) = get(m, id).await? else { anyhow::bail!("no fact {id}") };
    anyhow::ensure!(f.valid_to.is_none(), "that fact is no longer current (status {})", f.status);
    let made_by = params["made_by"].as_str().unwrap_or("you").to_owned();
    let now = c6_core::now_ms();
    if let Some(e) = evidence_of(params, &made_by) {
        f.evidence.push(e);
    }
    let holds = params["holds"].as_bool().unwrap_or(true);
    if holds {
        if f.status != "reviewed" {
            f.status = "verified".into();
        }
        f.last_verified = Some(now);
        f.updated_at = now;
        save(m, &f).await?;
        Ok(json!({"id": f.id, "status": f.status}))
    } else {
        f.status = "disputed".into();
        f.updated_at = now;
        save(m, &f).await?;
        todo(
            m,
            "dispute",
            &format!("No longer true? \"{}\"", clip(&f.claim, 140)),
            &format!("{made_by} re-checked it and it did not hold. {}", params["note"].as_str().unwrap_or("")),
            json!({"facts": [f.id], "things": f.about}),
            &format!("dispute:{}", f.id),
            "normal",
        )
        .await;
        Ok(json!({"id": f.id, "status": "disputed"}))
    }
}

/// `memex.knowledge.set`: you settle a fact: reviewed (confirmed), retired
/// (no longer true), or corrected (a new reviewed fact replaces it).
async fn set(m: &mut Notes<'_>, params: &Value) -> anyhow::Result<Value> {
    let id = params["id"].as_str().unwrap_or_default();
    let status = params["status"].as_str().unwrap_or("");
    let Some(mut f) = get(m, id).await? else { anyhow::bail!("no fact {id}") };
    // A fact is a claim (docs/apps.md §9): only its owner (or you) retires or
    // replaces it; anyone else records a fact of their own.
    let caller = params["owner"].as_str().filter(|o| !o.is_empty()).unwrap_or("you");
    let owner: String = sqlx::query_scalar("SELECT coalesce(json_extract(fields,'$.fact_owner'),'you') FROM records WHERE id = ?")
        .bind(&f.id)
        .fetch_one(&mut *m.tx)
        .await?;
    if caller != "you" && caller != owner && (status == "retired" || params["claim"].as_str().is_some_and(|c| !c.trim().is_empty())) {
        anyhow::bail!("fact {} is {owner}'s: record a fact of your own instead (it may dispute this one)", f.id);
    }
    let now = c6_core::now_ms();
    let by = params["made_by"].as_str().unwrap_or("you").to_owned();
    if let Some(correct) = params["claim"].as_str().filter(|c| !c.trim().is_empty()) {
        let mut new = f.clone();
        new.id = uuid::Uuid::now_v7().to_string();
        new.claim = correct.trim().to_owned();
        new.status = "reviewed".into();
        new.evidence = vec![json!({"at": now, "by": by, "source": "corrected by the user"})];
        new.last_verified = Some(now);
        new.valid_from = now;
        new.valid_to = None;
        new.replaced_by = None;
        new.created_at = now;
        new.updated_at = now;
        if let Some(l) = params["labels"].as_array() {
            new.labels = strings(&Value::Array(l.clone()));
        }
        if let Some(c) = params["conditions"].as_str() {
            new.conditions = c.to_owned();
        }
        save(m, &new).await?;
        end(m, &f.id, "retired", Some(&new.id)).await?;
        return Ok(json!({"id": new.id, "status": "reviewed", "replaced": f.id}));
    }
    anyhow::ensure!(STATUSES.contains(&status) && status != "verified", "status is reviewed, observed, inferred, disputed or retired");
    if status == "retired" {
        end(m, &f.id, "retired", None).await?;
        return Ok(json!({"id": f.id, "status": "retired"}));
    }
    f.status = status.into();
    if status == "reviewed" {
        f.last_verified = Some(now);
        f.evidence.push(json!({"at": now, "by": by, "source": "confirmed by the user"}));
    }
    if let Some(l) = params["labels"].as_array() {
        f.labels = strings(&Value::Array(l.clone()));
    }
    if let Some(c) = params["conditions"].as_str() {
        f.conditions = c.to_owned();
    }
    f.updated_at = now;
    save(m, &f).await?;
    Ok(json!({"id": f.id, "status": f.status}))
}

/// `memex.knowledge.list`: facts about things (or all), with filters.
async fn list(m: &mut Notes<'_>, params: &Value) -> anyhow::Result<Value> {
    let keys = strings(&params["about"]);
    let mut facts =
        about_notes(m, &keys, params["include_retired"].as_bool().unwrap_or(false), params["limit"].as_u64().unwrap_or(200) as u32).await?;
    if let Some(s) = params["status"].as_str().filter(|s| !s.is_empty()) {
        facts.retain(|f| f.status == s);
    }
    if params["due"].as_bool() == Some(true) {
        facts.retain(|f| f.due);
    }
    Ok(json!(facts))
}

pub fn brief_line(f: &api::Fact, now: i64) -> String {
    let age_days = (now - f.last_verified.unwrap_or(f.created_at)) / DAY_MS;
    let age = match age_days {
        0 => "today".to_owned(),
        1 => "1 day".to_owned(),
        d => format!("{d} days"),
    };
    let mut meta = vec![f.status.clone(), age];
    if !f.labels.is_empty() {
        meta.push(format!("only {}", f.labels.join(",")));
    }
    if !f.conditions.is_empty() {
        meta.push(f.conditions.clone());
    }
    let mut line = format!("- [{}] {}{}", meta.join(" · "), if f.negative { "NOT: " } else { "" }, f.claim);
    if let Some(c) = &f.check {
        line.push_str(&format!(" (check: `{}`{})", c.command, if f.due { "; due — re-check before relying on it" } else { "" }));
    }
    line.push_str(&format!(" [fact {}]", f.id));
    line
}

/// The environment knowledge for a brief: facts about these things, and
/// about the systems those facts mention (one step further).
async fn for_brief(m: &mut Notes<'_>, keys: &[String], labels: &[String], max: usize) -> anyhow::Result<Vec<api::Fact>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut facts = about_notes(m, keys, false, 100).await?;
    let mut next: Vec<String> = facts.iter().flat_map(|f| f.about.clone()).filter(|k| !keys.contains(k)).collect();
    next.sort();
    next.dedup();
    if !next.is_empty() {
        let more = about_notes(m, &next, false, 100).await?;
        facts.extend(more);
    }
    let mut seen = std::collections::HashSet::new();
    facts.retain(|f| api::labels::applies(&f.labels, labels) && seen.insert(f.id.clone()));
    let rank = |f: &api::Fact| match f.status.as_str() {
        "reviewed" => 0,
        "verified" => 1,
        "observed" => 2,
        "inferred" => 3,
        _ => 4,
    };
    facts.sort_by_key(rank);
    facts.truncate(max);
    Ok(facts)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn import_keeps_ids_evidence_scope_and_verification_once() {
        let (dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let store = c6_memex::store::Store::open(&dir.path().join("legacy.db")).await.unwrap();
        sqlx::query(r#"INSERT INTO facts (id,item_id,claim,key,about,status,volatility,labels,evidence,valid_from,last_verified,made_by,created_at,updated_at)
            VALUES ('legacy-ci','old-item','CI uses Argo','ci uses argo','["ci:argo"]','verified','slow','["repo:one","host:two"]','[{"source":"build.yml"}]',1,2,'session:old',1,3)"#)
            .execute(&store.pool).await.unwrap();
        for _ in 0..2 {
            super::import(st, "home", &store).await.unwrap();
        }
        let mut conn = st.store.pool.acquire().await.unwrap();
        let note = super::super::get(&mut conn, "legacy-ci", "home").await.unwrap().unwrap();
        assert_eq!(note.details.kind, "reference");
        assert_eq!(note.details.version, 1);
        assert_eq!(note.details.last_verified_at, Some(2));
        let fact = note.details.fact.unwrap();
        assert_eq!(fact.labels, ["repo:one", "host:two"]);
        assert_eq!(fact.evidence[0]["source"], "build.yml");
        assert!(fact.due);
        assert!(super::super::get(&mut conn, "legacy-ci", "commons").await.unwrap().is_none());
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='facts')").fetch_one(&store.pool).await.unwrap();
        assert!(!exists);
    }

    #[test]
    fn keys_ignore_case_and_punctuation() {
        assert_eq!(
            super::key_of("Workflows carry the commit as label `git-sha`."),
            super::key_of("workflows carry the commit as label git-sha")
        );
        assert_ne!(super::key_of("CI is Argo"), super::key_of("CI is Jenkins"));
    }
}
