//! All three reads use the same eligibility predicate, before scoring or counting.
use super::*;
use crate::store::SessionRow;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    pub index_bytes: usize,
    pub pinned_bytes: usize,
    pub max_candidates: usize,
    pub lint: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self { index_bytes: 8000, pinned_bytes: 2000, max_candidates: 2000, lint: "refuse".into() }
    }
}

impl Settings {
    pub fn check(&self) -> anyhow::Result<()> {
        if !(512..=32000).contains(&self.index_bytes)
            || self.pinned_bytes > 8000
            || !(1..=10000).contains(&self.max_candidates)
            || !matches!(self.lint.as_str(), "refuse" | "warn" | "off")
        {
            return Err(bad_request("index_bytes 512–32000, pinned_bytes 0–8000, max_candidates 1–10000, lint refuse/warn/off"));
        }
        Ok(())
    }
    pub async fn load(st: &HeadState, realm: &str) -> anyhow::Result<Self> {
        let s: Self = serde_json::from_str(&st.store.setting_for("memory", realm).await?.unwrap_or_else(|| "{}".into()))?;
        s.check()?;
        Ok(s)
    }
}

pub(super) fn words(s: &str) -> BTreeSet<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}
fn score(m: &api::Memory, tokens: &BTreeSet<String>, body: bool) -> usize {
    let hits = |s: &str| words(s).intersection(tokens).count();
    4 * hits(&m.details.name) + 2 * hits(&m.details.description) + if body { hits(&m.text) } else { hits(&m.scope) }
}
type Rank = (bool, bool, Reverse<usize>, Reverse<i64>, String);

#[derive(Default, serde::Serialize)]
pub(super) struct Context {
    pub(super) realm: String,
    instance: String,
    labels: Vec<String>,
    lineage: BTreeSet<String>,
    project: Option<String>,
    terms: BTreeSet<String>,
    management: bool,
}

impl Context {
    pub(super) async fn new(st: &HeadState, row: &SessionRow, project: Option<&str>) -> anyhow::Result<Self> {
        // Session and work rules follow real ancestry, not user-assigned labels.
        // A newly starting child may not have its own database row yet.
        let lineage = sqlx::query_scalar::<_, String>(
            "WITH RECURSIVE ancestors(id,parent_id) AS (
                SELECT ?1,?2 UNION SELECT s.id,s.parent_id FROM sessions s JOIN ancestors a ON s.id=a.parent_id WHERE s.realm=?3
             ) SELECT 'session:'||id FROM ancestors UNION
             SELECT 'work:'||r.id FROM records r,json_each(r.fields,'$.attached') a
             WHERE r.realm=?3 AND r.collection='work' AND json_extract(a.value,'$.ref') IN (SELECT 'session:'||id FROM ancestors)",
        )
        .bind(&row.id)
        .bind(&row.parent_id)
        .bind(&row.realm)
        .fetch_all(&st.store.pool)
        .await?
        .into_iter()
        .collect();
        let labels = row.all_labels();
        let terms = words(&format!("{} {} {}", labels.join(" "), row.title, row.agent));
        Ok(Self {
            realm: row.realm.clone(),
            lineage,
            instance: row.instance.clone(),
            labels,
            project: project.map(str::to_owned),
            terms,
            management: false,
        })
    }
    pub(super) fn allowed(&self, scope: &str) -> bool {
        if self.management || scope.is_empty() {
            return true;
        }
        match scope.trim().split_once(':') {
            Some(("session" | "work", _)) => self.lineage.contains(scope.trim()),
            Some(("project", id)) => !id.is_empty() && self.project.as_deref() == Some(id),
            _ => api::labels::label_matches(scope, &self.labels),
        }
    }
    pub(super) fn allows_note(&self, m: &api::Memory) -> bool {
        self.allowed(&m.scope)
            && (self.management || m.details.fact.as_ref().is_none_or(|f| f.labels.iter().all(|label| self.allowed(label))))
    }
    fn rank(&self, m: &api::Memory) -> Rank {
        (m.details.pinned != Some(true), m.scope.is_empty(), Reverse(score(m, &self.terms, false)), Reverse(m.updated_at), m.id.clone())
    }
    async fn scan(&self, st: &HeadState, mut visit: impl FnMut(api::Memory)) -> anyhow::Result<()> {
        let mut shipped = package(st, &self.realm, &self.instance).await?;
        let commons = !self.management && crate::grants::reads_commons(st, &self.realm).await;
        let mut tx = st.store.pool.begin().await?;
        let mut last = String::new();
        loop {
            let page = sqlx::query("SELECT * FROM records WHERE collection=? AND (realm=? OR (? AND realm=? AND json_type(fields,'$.fact')='object')) AND id>? ORDER BY id LIMIT 128")
                .bind(MEMORY)
                .bind(&self.realm)
                .bind(commons)
                .bind(crate::realms::COMMONS)
                .bind(&last)
                .fetch_all(&mut *tx)
                .await?;
            for r in &page {
                let m = row(r);
                last.clone_from(&m.id);
                if active(&m) && self.allows_note(&m) {
                    shipped.retain(|s| s.text != m.text);
                    visit(m);
                }
            }
            if page.len() < 128 {
                break;
            }
        }
        tx.commit().await?;
        for m in shipped {
            if self.allowed(&m.scope) {
                visit(m);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Index {
    rules: String,
    rule_count: usize,
    eligible: usize,
    best: BinaryHeap<(Rank, String, String)>,
}
impl Index {
    fn add(&mut self, ctx: &Context, m: api::Memory, s: &Settings) {
        if m.details.rule {
            self.rule_count += 1;
            self.rules.push_str(&format!("[{}] {}\n{}\n\n", m.id, m.details.name, m.text));
            return;
        }
        self.eligible += 1;
        let key = ctx.rank(&m);
        if self.best.len() >= s.max_candidates {
            if self.best.peek().is_some_and(|top| top.0 <= key) {
                return;
            }
            self.best.pop();
        }
        let d = &m.details;
        let clean = |v: &str| v.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = format!(
            "[{} {}{}] {} — {}\n",
            clean(&m.id),
            clean(&d.kind),
            if d.stale.is_some() { " stale" } else { "" },
            clean(&d.name),
            clean(&d.description)
        );
        let body = if d.pinned == Some(true) && m.text.len() <= s.pinned_bytes {
            format!("[{}] {}\n", clean(&m.id), json!(m.text))
        } else {
            String::new()
        };
        self.best.push((key, line, body));
    }
    fn finish(self, s: &Settings) -> Value {
        let mut index = String::new();
        let mut pinned = String::new();
        let mut more = self.eligible;
        for (_, line, body) in self.best.into_sorted_vec() {
            let reserve = if more > 1 { format!("{} more notes.\n", more - 1).len() } else { 0 };
            if index.len() + line.len() + reserve > s.index_bytes {
                break;
            }
            index.push_str(&line);
            more -= 1;
            if pinned.len() + body.len() <= s.pinned_bytes {
                pinned.push_str(&body);
            }
        }
        json!({"rules":self.rules,"index":index,"pinned":pinned,"more":more,"eligible":self.eligible+self.rule_count})
    }
}

pub(crate) async fn index(st: &HeadState, row: &SessionRow, project: Option<&str>) -> String {
    let Ok(ctx) = Context::new(st, row, project).await else { return String::new() };
    if let Some(live) = row.worker_id.parse().ok().and_then(|worker| st.registry.get(worker))
        && !live.capabilities.iter().any(|c| c == "memory_index_v1")
    {
        let mut legacy = Vec::new();
        let heading = crate::prompts::get(st, "session.memory.rules", &ctx.realm).await;
        if ctx
            .scan(st, |m| {
                let text = if m.details.rule { format!("{heading}\n{}", m.text) } else { m.text };
                legacy.push(json!({"id":m.id,"scope":m.scope,"text":text,"updated_at":m.updated_at,"rule":m.details.rule}));
            })
            .await
            .is_ok()
        {
            legacy.sort_by_key(|m| m["rule"] != true);
            return Value::Array(legacy).to_string();
        }
    }
    let mut value = async {
        let settings = Settings::load(st, &ctx.realm).await?;
        let mut idx = Index::default();
        ctx.scan(st, |m| idx.add(&ctx, m, &settings)).await?;
        Ok::<_, anyhow::Error>(idx.finish(&settings))
    }
    .await
    .unwrap_or_else(|_| json!({"unavailable":true}));
    if let Some(rules) = value["rules"].as_str().filter(|s| !s.is_empty()) {
        let heading = crate::prompts::get(st, "session.memory.rules", &ctx.realm).await;
        value["rules"] = json!(format!("{heading}\n{rules}"));
    }
    value["template"] = json!(crate::prompts::get(st, "session.memory", &ctx.realm).await);
    value.to_string()
}

fn summary(m: &api::Memory) -> Value {
    json!({"id":m.id,"version":m.details.version,"name":m.details.name,"description":m.details.description,"type":m.details.kind,"scope":m.scope,"rule":m.details.rule,"pinned":m.details.pinned,"stale":m.details.stale})
}

async fn retrieve(st: &HeadState, ctx: Context, op: &str, p: &Value) -> anyhow::Result<Value> {
    let mut notes = Vec::new();
    ctx.scan(st, |m| notes.push(m)).await?;
    let visible: BTreeSet<_> = notes.iter().map(|m| m.id.clone()).collect();
    for m in &mut notes {
        if let Some(links) = &mut m.details.links {
            links.retain(|id| visible.contains(id));
        }
    }
    if op == "list" {
        return Ok(json!(notes));
    }
    let normalize = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    if op == "read" {
        let id = p["id"].as_str().unwrap_or("");
        let name = normalize(p["name"].as_str().unwrap_or(id));
        if let Some(m) = notes.iter().find(|m| m.id == id) {
            return Ok(json!(m));
        }
        let found = notes.iter().filter(|m| normalize(&m.details.name) == name).collect::<Vec<_>>();
        return match found.as_slice() {
            [] => Err(not_found("no such note")),
            [m] => Ok(json!(m)),
            _ => Ok(json!({"choices":found.into_iter().map(summary).collect::<Vec<_>>()})),
        };
    }
    let q = normalize(p["q"].as_str().unwrap_or(""));
    let tokens = words(&q);
    let revision = notes.iter().map(|m| (&m.id, m.details.version)).collect::<Vec<_>>();
    let digest = c6_core::sha256_hex(&serde_json::to_vec(&(&ctx, &q, &p["scope"], &p["type"], revision))?);
    let mut hits = Vec::new();
    for m in notes {
        if p["scope"].as_str().is_some_and(|s| s != m.scope) || p["type"].as_str().is_some_and(|s| s != m.details.kind) {
            continue;
        }
        let n = score(&m, &tokens, true);
        if !q.is_empty() && n == 0 {
            continue;
        }
        hits.push(((normalize(&m.details.name) != q, Reverse(n), ctx.rank(&m)), summary(&m)));
    }
    hits.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let after = p["cursor"]
        .as_str()
        .and_then(|s| s.split_once(':'))
        .filter(|(d, _)| *d == digest)
        .and_then(|(_, id)| hits.iter().position(|h| h.1["id"] == id))
        .map_or(0, |i| i + 1);
    let next = (hits.len() > after + 25).then(|| format!("{digest}:{}", hits[after + 24].1["id"].as_str().unwrap_or_default()));
    Ok(json!({"notes":hits.into_iter().skip(after).take(25).map(|h|h.1).collect::<Vec<_>>(),"next_cursor":next}))
}

pub(crate) async fn query(st: &HeadState, realm: String, op: &str, p: &Value) -> anyhow::Result<Value> {
    retrieve(st, Context { realm, management: true, ..Default::default() }, op, p).await
}

pub(crate) async fn session_call(st: &HeadState, row: &SessionRow, op: &str, p: &Value) -> anyhow::Result<Value> {
    let project = crate::sessions::session_project(st, row, None).await?;
    let ctx = Context::new(st, row, project.as_deref()).await?;
    match op {
        "read" if !row.incognito => {
            let note = retrieve(st, ctx, op, p).await?;
            // Ambiguous name matches return choices, not a read. Never stamp a
            // later revision if a writer got there between selection and insert.
            if let (Some(id), Some(version)) = (note["id"].as_str(), note["version"].as_i64()) {
                sqlx::query(
                    "INSERT OR REPLACE INTO memory_reads(session_id,note_id,version) \
                     SELECT ?,id,version FROM records WHERE id=? AND realm=? AND collection='memory' AND version=?",
                )
                .bind(&row.id)
                .bind(id)
                .bind(&row.realm)
                .bind(version)
                .execute(&st.store.pool)
                .await?;
            }
            Ok(note)
        }
        "list" | "read" | "search" => retrieve(st, ctx, op, p).await,
        "remember" | "forget" if !row.incognito => super::write(st, row, &ctx, op, p).await,
        _ => Err(crate::forbidden("memory operation not available")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_bypass_all_three_index_limits() {
        let mut idx = Index::default();
        let settings = Settings { max_candidates: 1, pinned_bytes: 0, index_bytes: 1, ..Default::default() };
        for name in ["first", "second"] {
            let mut note = api::Memory { text: "Read it.\nWhy: Important.\nApply: Always.".into(), ..Default::default() };
            note.details.rule = true;
            note.details.name = name.into();
            idx.add(&Context::default(), note, &settings);
        }
        let result = idx.finish(&settings);
        assert_eq!(result["rules"].as_str().unwrap().matches("Apply: Always.").count(), 2);
        assert_eq!(result["more"], 0);
        assert_eq!(result["eligible"], 2);
    }

    #[tokio::test]
    async fn index_caps_do_not_hide_eligible_notes_from_paginated_retrieval() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let session = st.store.session("session").await.unwrap().unwrap();
        let mut tx = st.store.pool.begin().await.unwrap();
        for i in 0..181 {
            let scope = if i < 150 { "repo:other" } else { "repo:notes" };
            let fields = json!({"name":format!("Reference {i:03}"),"description":"Where to read the synthetic reference",
                "type":"reference","text":format!("Synthetic body {i}"),"scope":scope});
            sqlx::query("INSERT INTO records(id,realm,collection,fields,created_by,updated_by,created_at,updated_at) VALUES(?,'home','memory',?,'you','you',1,1)")
                .bind(format!("page-{i:03}")).bind(fields.to_string()).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
        let settings = Settings { max_candidates: 2, index_bytes: 512, ..Default::default() };
        crate::store::SETTINGS_REALM
            .scope("home".to_owned(), st.store.set_setting("memory", &serde_json::to_string(&settings).unwrap()))
            .await
            .unwrap();
        crate::prompts::set(st, "session.memory", "Custom memory {{index}} {{tools}}").await.unwrap();
        let index: Value = serde_json::from_str(&index(st, &session, None).await).unwrap();
        assert_eq!(index["eligible"], 31);
        assert_eq!(index["more"], 29);
        assert_eq!(index["template"], "Custom memory {{index}} {{tools}}");
        assert!(!index["index"].as_str().unwrap().contains("Synthetic body"));
        let mut ids = BTreeSet::new();
        let mut p = json!({"q":"synthetic"});
        loop {
            let page = session_call(st, &session, "search", &p).await.unwrap();
            for note in page["notes"].as_array().unwrap() {
                assert_eq!(note["scope"], "repo:notes");
                assert!(ids.insert(note["id"].as_str().unwrap().to_owned()), "no duplicated page entries");
            }
            if page["next_cursor"].is_null() {
                break;
            }
            p["cursor"] = page["next_cursor"].clone();
        }
        assert_eq!(ids.len(), 31, "all eligible notes remain discoverable beyond the index cap");
        assert!(session_call(st, &session, "read", &json!({"id":"page-000"})).await.is_err());
        let read = session_call(st, &session, "read", &json!({"name":"Reference 180"})).await.unwrap();
        assert_eq!(read["text"], "Synthetic body 180");
        assert!(mock.requests().is_empty());
        head.shutdown().await.unwrap();
    }

    #[test]
    fn eligible_before_caps_and_rank() {
        let ctx = Context { labels: vec!["project:forged".into()], terms: words("CI"), ..Default::default() };
        assert!(!ctx.allowed("project:forged"));
        for cap in [1, 2000] {
            let s = Settings { max_candidates: cap, index_bytes: 512, ..Default::default() };
            let mut idx = Index::default();
            for i in 0..631 {
                let mut m = api::Memory {
                    id: i.to_string(),
                    updated_at: i,
                    text: if i == 0 { "Check CI" } else { "Run report" }.into(),
                    ..Default::default()
                };
                metadata(&mut m);
                idx.add(&ctx, m, &s);
            }
            let v = idx.finish(&s);
            let text = v["index"].as_str().unwrap();
            assert!(text.starts_with("[0 reference]") && text.len() <= 512);
            assert_eq!(v["more"], 631 - text.lines().count());
        }
    }
}
