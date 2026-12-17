//! Observe only committed, verified human exchanges. A single consumer drains the
//! durable queue; a restart can retry a draft but cannot activate a rule.
use crate::{HeadState, api::ApiResult, realms::Caller};
use axum::{Extension, Json, extract::State};
use c6_proto::{SessionEvent, content_block::Block, session_event::Kind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use std::{collections::BTreeMap, sync::Arc};
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct Phrases {
    concession: Vec<String>,
    withdrawal: Vec<String>,
    addition: Vec<String>,
    drift: Vec<String>,
}
impl Default for Phrases {
    fn default() -> Self {
        let words = |s: &str| s.split('|').map(str::to_owned).collect();
        Self {
            concession: words("you're right|you are right|i was wrong|yes, you're right|good catch|agreed|fair challenge"),
            withdrawal: words("i withdraw my proposal|i retract my suggestion"),
            addition: words("yes, and|approved, but"),
            drift: words("check your memory|i asked for"),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    phrases: Phrases,
    overrides: BTreeMap<String, Phrases>,
    enabled_projects: Vec<String>,
    fallback: bool,
    fallback_per_hour: i64,
    drift_days: i64,
    context_tokens: usize,
    item_cap: usize,
    product_project: Option<String>,
    pub(crate) scan_places: Vec<c6_api::principles::ScanPlace>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            phrases: Default::default(),
            overrides: Default::default(),
            enabled_projects: vec![],
            fallback: false,
            fallback_per_hour: 4,
            drift_days: 7,
            context_tokens: 2000,
            item_cap: 40,
            product_project: None,
            scan_places: vec![],
        }
    }
}
pub(crate) async fn settings(st: &HeadState, realm: &str) -> anyhow::Result<Settings> {
    Ok(st.store.setting_for("principles", realm).await?.map(|s| serde_json::from_str(&s)).transpose()?.unwrap_or_default())
}
pub(crate) async fn get(State(st): State<Arc<HeadState>>, Extension(c): Extension<Caller>) -> ApiResult<Json<Settings>> {
    let asked = crate::store::SETTINGS_REALM.try_with(Clone::clone).ok();
    Ok(Json(settings(&st, &c.realm_for_new(asked.as_deref())?).await?))
}
pub(crate) async fn put(
    State(st): State<Arc<HeadState>>,
    Extension(c): Extension<Caller>,
    Json(s): Json<Settings>,
) -> ApiResult<Json<Settings>> {
    if !c.human_origin(st.auth.required) && !crate::authority::acting("settings") {
        return Err(crate::forbidden("only the user can enable detection").into());
    }
    let asked = crate::store::SETTINGS_REALM.try_with(Clone::clone).ok();
    let realm = c.realm_for_new(asked.as_deref())?;
    crate::principles::scans::validate_places(&st, &realm, &s.scan_places).await.map_err(|e| crate::bad_request(e.to_string()))?;
    for id in s.enabled_projects.iter().chain(s.overrides.keys()).chain(s.product_project.iter()) {
        if !crate::projects::load(&st, id).await?.is_some_and(|p| p.realm == realm) {
            return Err(crate::not_found("no such project").into());
        }
    }
    let text = serde_json::to_string(&s).map_err(anyhow::Error::from)?;
    if text.len() > 65536 || !(1..=365).contains(&s.drift_days) || !(0..=100).contains(&s.fallback_per_hour) {
        return Err(crate::bad_request("invalid correction limits").into());
    }
    crate::store::SETTINGS_REALM.scope(realm, st.store.set_setting("principles", &text)).await?;
    // Product-project designation is a policy scope input, not just a draft
    // detector setting. Existing agents recompute it at their quiet boundary.
    st.registry.config_changed();
    Ok(Json(s))
}

fn normalize(text: &str) -> String {
    text.nfkc().collect::<String>().to_lowercase().replace(['’', '‘'], "'").split_whitespace().collect::<Vec<_>>().join(" ")
}
fn matches(text: &str, phrases: &[String], clause: bool) -> bool {
    let t = normalize(text);
    phrases.iter().any(|phrase| {
        let prefix = normalize(phrase);
        !prefix.is_empty()
            && t.strip_prefix(&prefix).is_some_and(|rest| {
                !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') && (!clause || rest.chars().any(char::is_alphanumeric))
            })
    })
}
fn plain(t: &str) -> Option<String> {
    let t = t.trim();
    if t.is_empty() || t.starts_with(['>', '`', '"', '\'', '“', '‘']) {
        return None;
    }
    Some(t.lines().take_while(|l| !l.trim_start().starts_with(['>', '`'])).collect::<Vec<_>>().join("\n").chars().take(1600).collect())
}
async fn project(st: &HeadState, id: &str) -> anyhow::Result<Option<String>> {
    if let Some(p) = crate::projects::of_session(st, id).await {
        return Ok(Some(p));
    }
    for work in crate::work::holding(st, &format!("session:{id}")).await? {
        if let Some(p) = crate::work::project_of(st, &work).await {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

pub(crate) async fn observe(st: &HeadState, id: &str, events: &[SessionEvent]) -> anyhow::Result<()> {
    if st.store.is_incognito(id) || !events.iter().any(|e| matches!(&e.kind, Some(Kind::User(_) | Kind::Assistant(_) | Kind::Rewound(_)))) {
        return Ok(());
    }
    let Some(s) = st.store.session(id).await?.filter(|s| !s.incognito) else { return Ok(()) };
    let realm = &s.realm;
    let cfg = settings(st, realm).await?;
    let pid = project(st, id).await?;
    let enabled = pid.as_ref().is_some_and(|p| cfg.enabled_projects.contains(p));
    let phrases = pid.as_ref().and_then(|p| cfg.overrides.get(p)).unwrap_or(&cfg.phrases);
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let row =
        sqlx::query("SELECT * FROM principle_turns WHERE realm=? AND session=?").bind(realm).bind(id).fetch_optional(&mut *tx).await?;
    let mut last = row.as_ref().map_or(-1, |r| r.get::<i64, _>("seq"));
    let mut pending =
        row.as_ref().and_then(|r| r.get::<Option<String>, _>("pending")).map(|t| serde_json::from_str::<Value>(&t)).transpose()?;
    let mut drift = row
        .as_ref()
        .and_then(|r| r.get::<Option<i64>, _>("drift_seq").map(|seq| (seq, r.get::<i64, _>("drift_at"), r.get::<String, _>("drift_text"))));
    for e in events {
        let seq = i64::try_from(e.seq)?;
        if seq <= last {
            continue;
        }
        last = seq;
        let now = c6_core::now_ms();
        let (trigger, refs, text) = match &e.kind {
            Some(Kind::User(u)) => {
                pending = None;
                if !u.human_origin
                    || u.api_origin.is_some()
                    || !u.from_session_id.is_empty()
                    || !u.delegated_by.is_empty()
                    || matches!(u.command.as_str(), "task-notification" | "stop-hook" | "card-answer")
                {
                    continue;
                }
                let Some(t) = plain(&u.text) else { continue };
                let body = if enabled { t.clone() } else { String::new() };
                if matches(&t, &phrases.addition, true) {
                    ("addition", vec![seq], json!([body]))
                } else if matches(&t, &phrases.drift, false)
                    && let Some((old, at, prior)) = drift.replace((seq, now, body.clone()))
                    && now - at <= cfg.drift_days * 86400000
                    && (!enabled || !prior.is_empty())
                {
                    ("drift", vec![old, seq], json!([prior, body]))
                } else {
                    pending = Some(json!({"seq":seq,"text":body,"project":pid}));
                    continue;
                }
            }
            Some(Kind::Assistant(a)) => {
                let Some(t) = a.blocks.iter().find_map(|b| match &b.block {
                    Some(Block::Text(t)) if !t.trim().is_empty() => Some(t),
                    _ => None,
                }) else {
                    continue;
                };
                let Some(h) = pending.take() else { continue };
                // An opt-in must not promote an exchange observed in shadow mode.
                if enabled && h["text"].as_str().is_none_or(str::is_empty) {
                    continue;
                }
                let Some(reply) = plain(t) else { continue };
                if h["project"] != json!(pid) {
                    continue;
                }
                let trigger = if matches(&reply, &phrases.concession, false) || matches(&reply, &phrases.withdrawal, false) {
                    "concession"
                } else if enabled && cfg.fallback {
                    let count: i64 =
                        sqlx::query_scalar("SELECT count(*) FROM principle_candidates WHERE realm=? AND trigger='fallback' AND at>?")
                            .bind(realm)
                            .bind(now - 3600000)
                            .fetch_one(&mut *tx)
                            .await?;
                    if count >= cfg.fallback_per_hour {
                        continue;
                    }
                    "fallback"
                } else {
                    continue;
                };
                (trigger, vec![h["seq"].as_i64().unwrap_or_default(), seq], json!([h["text"], reply]))
            }
            Some(Kind::Rewound(_)) => {
                pending = None;
                drift = None;
                continue;
            }
            _ => continue,
        };
        let refs: Vec<String> = refs.iter().map(|n| format!("event:{id}:{n}")).collect();
        let evidence = json!({"session":id,"project":pid,"event_refs":refs,"exchange":text,"trigger":trigger});
        sqlx::query(
            "INSERT OR IGNORE INTO principle_candidates(realm,source,event_key,trigger,evidence,project,at,status) VALUES(?,?,?,?,?,?,?,?)",
        )
        .bind(realm)
        .bind(id)
        .bind(refs.join(","))
        .bind(trigger)
        .bind(enabled.then(|| evidence.to_string()))
        .bind(&pid)
        .bind(now)
        .bind(if enabled { "queued" } else { "shadow" })
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("INSERT OR REPLACE INTO principle_turns(realm,session,seq,pending,drift_at,drift_seq,drift_text) VALUES(?,?,?,?,?,?,?)")
        .bind(realm)
        .bind(id)
        .bind(last)
        .bind(pending.map(|v| v.to_string()))
        .bind(drift.as_ref().map(|x| x.1))
        .bind(drift.as_ref().map(|x| x.0))
        .bind(drift.map(|x| x.2))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// Resolve settings and authoritative membership before the caller takes its
// write transaction. Never acquire another pool lease inside that transaction.
pub(crate) async fn reversal_project(st: &HeadState, d: &c6_api::Decision) -> anyhow::Result<Option<String>> {
    let source = d.context["session"].as_str().or_else(|| d.source.strip_prefix("session:")).unwrap_or_default();
    let pid = match st.store.session(source).await? {
        Some(s) if s.realm == d.realm && !s.incognito => project(st, source).await?,
        Some(_) => return Ok(None),
        None => d.context["project"].as_str().map(str::to_owned),
    };
    let cfg = settings(st, &d.realm).await?;
    let Some(pid) = pid.filter(|p| cfg.enabled_projects.contains(p)) else { return Ok(None) };
    Ok(crate::projects::load(st, &pid).await?.filter(|p| p.realm == d.realm).map(|_| pid))
}

pub(crate) async fn reversal(
    db: &mut sqlx::SqliteConnection,
    d: &c6_api::Decision,
    answer: &Value,
    now: i64,
    enabled_project: Option<&str>,
) -> anyhow::Result<()> {
    let source = d.context["session"].as_str().or_else(|| d.source.strip_prefix("session:")).unwrap_or_default();
    let key = format!("decision:{}:{}", d.id, d.updated_at);
    let evidence = json!({"session":source,"project":enabled_project,"trigger":"reversal","old":d.answer,"new":answer,"event_refs":[key]});
    if evidence.to_string().len() <= 8192 {
        sqlx::query("INSERT OR IGNORE INTO principle_candidates(realm,source,event_key,trigger,evidence,project,at,status) VALUES(?,?,?,'reversal',?,?,?,?)")
            .bind(&d.realm).bind(source).bind(key).bind(enabled_project.map(|_| evidence.to_string()))
            .bind(enabled_project).bind(now).bind(if enabled_project.is_some() { "queued" } else { "shadow" }).execute(db).await?;
    }
    Ok(())
}

async fn process(st: &HeadState, realm: &str, source: &str, mut evidence: Value) -> anyhow::Result<(&'static str, Option<i64>)> {
    let cfg = settings(st, realm).await?;
    let session = st.store.session(source).await?;
    if session.as_ref().is_some_and(|s| s.realm != realm || s.incognito) {
        return Ok(("stale", None));
    }
    let pid = if session.is_some() { project(st, source).await? } else { evidence["project"].as_str().map(str::to_owned) };
    let Some(pid) = pid.filter(|id| cfg.enabled_projects.contains(id)) else { return Ok(("shadow", None)) };
    let Some(project) = crate::projects::load(st, &pid).await?.filter(|p| p.realm == realm) else { return Ok(("stale", None)) };
    if evidence["trigger"] != "reversal" && (session.is_none() || evidence["project"] != pid) {
        return Ok(("stale", None));
    }
    evidence["project"] = json!(pid);
    let fallback = if let Some(s) = &session
        && !s.connection_id.is_empty()
        && crate::pools::cannot_answer(st, &s.connection_id).await.is_none()
    {
        Some((s.connection_id.clone(), s.model.clone()))
    } else {
        None
    };
    let Some((connection, model)) = crate::work::model_for_route(st, realm, "task:principle", fallback).await? else {
        return Ok(("no_route", None));
    };
    let input = evidence.to_string();
    let ask = |name: &'static str| {
        let (input, connection, model) = (&input, &connection, &model);
        async move {
            let prompt = crate::prompts::get(st, name, realm).await.replace("{{evidence}}", input);
            crate::watchers::ask_json(st, realm, name, source, connection, model, prompt).await.map(|v| v.0)
        }
    };
    if evidence["trigger"] == "fallback" {
        if !cfg.fallback {
            return Ok(("disabled", None));
        }
        let result = ask("principle.detect_correction").await?;
        if result["result"] != "correction" || result["event_refs"] != evidence["event_refs"] {
            return Ok(("none", None));
        }
    }
    let mut draft = ask("principle.draft").await?;
    if draft["no_proposal"] == true {
        return Ok(("none", None));
    }
    if !draft.is_object() {
        return Ok(("invalid", None));
    }
    if draft.get("scope").is_none() {
        draft["scope"] = json!("session");
        draft["scope_ref"] = json!(source);
    }
    let mut p: c6_api::principles::Proposal = serde_json::from_value(draft)?;
    if p.action != "create" || p.previous.is_some() || p.note_id.is_some() || p.pinned || !p.evidence_refs.is_empty() {
        return Ok(("invalid", None));
    }
    match p.scope.as_str() {
        "session" if session.is_some() && p.scope_ref == source => {}
        "project" if p.scope_ref == pid => p.expected_contract_version = project.fields.contract_history.last().map_or(0, |c| c.version),
        _ => return Ok(("invalid", None)),
    }
    p.evidence_refs = serde_json::from_value(evidence["event_refs"].clone())?;
    let card = crate::principles::propose(st, realm, p, "correction").await?;
    Ok(("proposed", Some(card.id)))
}

async fn drain(st: &HeadState) -> anyhow::Result<bool> {
    let Some(row) =
        sqlx::query("SELECT * FROM principle_candidates WHERE status='queued' ORDER BY at LIMIT 1").fetch_optional(&st.store.pool).await?
    else {
        return Ok(false);
    };
    let realm: &str = row.get("realm");
    let evidence: Value = serde_json::from_str(row.get("evidence"))?;
    let (status, card) = process(st, realm, row.get("source"), evidence).await.unwrap_or(("failed", None));
    sqlx::query("UPDATE principle_candidates SET status=?,card=?,evidence=NULL WHERE realm=? AND event_key=?")
        .bind(status)
        .bind(card)
        .bind(realm)
        .bind(row.get::<&str, _>("event_key"))
        .execute(&st.store.pool)
        .await?;
    Ok(true)
}
pub(crate) fn spawn(st: Arc<HeadState>) {
    let weak = Arc::downgrade(&st);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            let Some(st) = weak.upgrade() else { break };
            for _ in 0..8 {
                if !matches!(drain(&st).await, Ok(true)) {
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(seq: u64, text: &str, human_origin: bool) -> SessionEvent {
        SessionEvent {
            seq,
            kind: Some(Kind::User(c6_proto::UserMessage { text: text.into(), human_origin, ..Default::default() })),
            ..Default::default()
        }
    }

    fn assistant(seq: u64, text: &str) -> SessionEvent {
        SessionEvent {
            seq,
            kind: Some(Kind::Assistant(c6_proto::AssistantMessage {
                blocks: vec![c6_proto::ContentBlock { block: Some(Block::Text(text.into())), ..Default::default() }],
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    async fn enable(st: &HeadState, pid: &str) {
        let cfg = Settings { enabled_projects: vec![pid.into()], ..Default::default() };
        let text = serde_json::to_string(&cfg).unwrap();
        crate::store::SETTINGS_REALM.scope(crate::realms::HOME.into(), st.store.set_setting("principles", &text)).await.unwrap();
    }

    async fn fixture_project(st: &HeadState) -> String {
        let caller = Caller::in_realm(crate::realms::HOME);
        let p = crate::projects::create(
            st,
            &caller,
            &c6_api::projects::ProjectNew { title: "Synthetic project".into(), ..Default::default() },
            "you",
        )
        .await
        .unwrap();
        crate::projects::add_session(st, &p.id, "session", "you").await.unwrap();
        p.id
    }

    #[tokio::test]
    async fn shadow_exchanges_and_reversals_never_become_drafts_after_opt_in() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let pid = fixture_project(st).await;
        let cfg = settings(st, realm).await.unwrap();
        assert!(cfg.enabled_projects.is_empty());
        assert!(!cfg.fallback);
        let before = st.notifier.sent_count();
        let events = [user(1, "Keep the API stable.", true), assistant(2, "You're right, I will.")];
        observe(st, "session", &events).await.unwrap();
        observe(st, "session", &events).await.unwrap();
        observe(st, "session", &[user(3, "Yes, and document it.", false), assistant(4, "Agreed.")]).await.unwrap();
        observe(st, "session", &[user(5, "\"Yes, and document it.\"", true), assistant(6, "Agreed.")]).await.unwrap();
        let d = c6_api::Decision { id: 42, realm: realm.into(), context: json!({"session":"session","project":pid}), ..Default::default() };
        assert!(reversal_project(st, &d).await.unwrap().is_none());
        let mut tx = st.store.pool.begin().await.unwrap();
        reversal(&mut tx, &d, &json!({"option":"No"}), 1, None).await.unwrap();
        tx.commit().await.unwrap();
        // A user turn seen while off must not be upgraded by a later assistant turn.
        observe(st, "session", &[user(7, "Keep it stable.", true)]).await.unwrap();
        enable(st, &pid).await;
        observe(st, "session", &[assistant(8, "Agreed.")]).await.unwrap();
        let rows: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT status,evidence FROM principle_candidates ORDER BY event_key").fetch_all(&st.store.pool).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r == &("shadow".into(), None)));
        assert!(!drain(st).await.unwrap());
        assert!(mock.requests().is_empty());
        assert_eq!(st.notifier.sent_count(), before);
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM decisions").fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(count, 0);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn opted_in_project_drafts_only_proposals_and_rechecks_opt_out_and_incognito() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let realm = crate::realms::HOME;
        let pid = fixture_project(st).await;
        sqlx::query("UPDATE sessions SET connection_id='api',model='mock' WHERE id='session'").execute(&st.store.pool).await.unwrap();
        let evidence = json!({"session":"session","project":pid,"trigger":"concession","exchange":["Keep it stable.","Agreed."],"event_refs":["event:session:1","event:session:2"]});
        assert_eq!(process(st, realm, "session", evidence.clone()).await.unwrap(), ("shadow", None));
        enable(st, &pid).await;
        mock.push(c6_testkit::Reply::Text(json!({"scope":"project","scope_ref":pid,"statement":"Keep public APIs stable."}).to_string()));
        let (status, card) = process(st, realm, "session", evidence.clone()).await.unwrap();
        assert_eq!(status, "proposed");
        let card = crate::decisions::get(st, card.unwrap()).await.unwrap().unwrap();
        assert_eq!(card.state, "open");
        let state: String =
            sqlx::query_scalar("SELECT state FROM principles WHERE card=?").bind(card.id).fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(state, "proposed");
        let project = crate::projects::load(st, &pid).await.unwrap().unwrap();
        assert!(project.fields.contract_history.is_empty());
        assert_eq!(mock.requests().len(), 1);
        mock.push(c6_testkit::Reply::Text(
            json!({"scope":"all_agents","scope_ref":realm,"statement":"Never accept model-created global rules."}).to_string(),
        ));
        assert_eq!(process(st, realm, "session", evidence.clone()).await.unwrap(), ("invalid", None));
        let count = mock.requests().len();
        let mut fallback = evidence.clone();
        fallback["trigger"] = json!("fallback");
        assert_eq!(process(st, realm, "session", fallback).await.unwrap(), ("disabled", None));
        let mut private = st.store.session("session").await.unwrap().unwrap();
        private.incognito = true;
        st.store.incognito.insert(private);
        assert_eq!(process(st, realm, "session", evidence.clone()).await.unwrap(), ("stale", None));
        observe(st, "session", &[user(10, "Yes, and document it.", true)]).await.unwrap();
        let turns: i64 = sqlx::query_scalar("SELECT count(*) FROM principle_turns").fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(turns, 0);
        crate::store::SETTINGS_REALM.scope(realm.into(), st.store.set_setting("principles", "{}")).await.unwrap();
        assert_eq!(process(st, realm, "session", evidence).await.unwrap(), ("stale", None));
        assert_eq!(mock.requests().len(), count);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn detection_settings_http_require_a_human_and_write_only_the_selected_realm() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let pid = fixture_project(st).await;
        let url = format!("http://{}/api/v1", head.ui_addrs[0]);
        let cfg = json!({"enabled_projects":[pid]});
        let token = st.store.create_api_token("synthetic", Some(crate::realms::HOME)).await.unwrap().token.unwrap();
        let denied = st.http.put(format!("{url}/settings/principles")).bearer_auth(&token).json(&cfg).send().await.unwrap();
        assert_eq!(denied.status(), axum::http::StatusCode::FORBIDDEN);
        let link = st.store.create_login_link().await.unwrap();
        let login = st.http.post(format!("{url}/auth/link")).json(&json!({"token":link})).send().await.unwrap();
        assert_eq!(login.status(), axum::http::StatusCode::NO_CONTENT);
        let cookie = login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        let updated = st
            .http
            .put(format!("{url}/settings/principles"))
            .header("cookie", cookie)
            .header("x-c6-realm", crate::realms::HOME)
            .json(&cfg)
            .send()
            .await
            .unwrap();
        assert_eq!(updated.status(), axum::http::StatusCode::OK);
        assert_eq!(settings(st, crate::realms::HOME).await.unwrap().enabled_projects, vec![pid]);
        assert!(settings(st, crate::realms::ROOT).await.unwrap().enabled_projects.is_empty());
        assert!(settings(st, crate::realms::COMMONS).await.unwrap().enabled_projects.is_empty());
        let response = st.http.get(format!("{url}/settings/principles?realm=home")).header("cookie", cookie).send().await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(response.json::<Value>().await.unwrap()["enabled_projects"], cfg["enabled_projects"]);
        let cross = st
            .http
            .put(format!("{url}/settings/principles?realm=commons"))
            .header("cookie", cookie)
            .header("x-c6-realm", crate::realms::HOME)
            .json(&cfg)
            .send()
            .await
            .unwrap();
        assert_eq!(cross.status(), axum::http::StatusCode::FORBIDDEN);
        head.shutdown().await.unwrap();
    }
    #[test]
    fn literal_openings_and_boundaries() {
        let p = Phrases::default();
        for s in [" Yes,  you’re RIGHT!", "Good catch:", "Agreed.", "Fair challenge", "Ｉ was wrong"] {
            assert!(matches(s, &p.concession, false), "{s}")
        }
        for s in ["agreedness", "not agreed", "\"agreed\"", "> agreed", "```agreed"] {
            assert!(!matches(s, &p.concession, false))
        }
        assert!(matches("I withdraw my proposal.", &p.withdrawal, false));
        assert!(matches("Check your memory.", &p.drift, false));
        assert!(!matches("Yes, and...", &p.addition, true));
        assert!(matches("Yes, and document it.", &p.addition, true));
    }
}
