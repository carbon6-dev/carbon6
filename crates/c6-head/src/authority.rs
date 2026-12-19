//! Head-only delegation. Never infer privilege from message text, a claimed
//! maker, a family root supplied by a worker, or browser-looking headers.
use crate::{
    HeadState,
    catalog::{Effect, Op},
    forbidden,
};
use axum::{
    Extension, Json,
    extract::{Query, State},
    http::{Method, Uri},
};
use c6_core::now_ms;
use serde_json::Value;
use serde_json::json;
use sqlx::Row;
use sqlx::{SqliteConnection, SqlitePool};
use std::{collections::HashMap, sync::Arc};

tokio::task_local! { pub(crate) static AREA: &'static str; }

pub(crate) fn acting(area: &str) -> bool {
    AREA.try_with(|a| *a == area).unwrap_or(false)
}

mod browser;
pub(crate) use browser::browser_call;

const AREAS: &[&str] = &["push", "placement", "decisions", "projects", "work", "topologies", "tasks", "settings", "connections", "browser"];

pub(crate) async fn timeout_ms(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT timeout_minutes FROM authority_settings WHERE realm='' ")
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(15)
        * 60_000
}

// Only persistent sessions can have grants. Today realms have a single
// owner, not member lists; commons is the built-in shared namespace.
pub(crate) async fn default_grant(conn: &mut SqliteConnection, session: &str) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO authority_grants(realm,session_id,includes_descendants,scopes,granted_by,granted_at,origin)
        SELECT realm,id,1,'all','user',?2,'default' FROM sessions s WHERE id=?1 AND realm!='commons'
        AND NOT EXISTS(SELECT 1 FROM authority_settings WHERE realm IN ('',s.realm) AND enabled=0)
        AND NOT EXISTS(SELECT 1 FROM principle_scan_sessions WHERE session_id=s.id)
        AND NOT EXISTS(SELECT 1 FROM authority_grants WHERE session_id=?1)",
    )
    .bind(session)
    .bind(now_ms())
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Default)]
struct Counts {
    granted: usize,
    skipped: std::collections::BTreeMap<String, usize>,
}

impl Counts {
    fn summary(&self) -> String {
        let reasons = self.skipped.iter().map(|(reason, n)| format!("{reason}: {n}")).collect::<Vec<_>>().join(", ");
        let mut text = format!("Authority backfill: granted {}, skipped {}", self.granted, self.skipped.values().sum::<usize>());
        if !reasons.is_empty() {
            text.push_str(&format!(" ({reasons})"));
        }
        text
    }
}

fn excluded_label(label: &str) -> bool {
    matches!(
        label.split(':').next(),
        Some("trigger" | "watcher" | "schedule" | "webhook" | "mail" | "chat" | "intake" | "side-chat" | "principle-scan" | "incognito")
    )
}

// sessions::insert queues Create and the opening input consecutively in one
// transaction. The input UUIDv7 is allocated before the Create UUIDv7;
// later sends get fresh IDs. Never search for a human follow-up.
async fn opening_input(conn: &mut SqliteConnection, id: &str) -> anyhow::Result<Option<&'static str>> {
    use c6_proto::session_command::Kind;
    let pair: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "SELECT c.data,i.data FROM commands c JOIN commands i ON i.seq=c.seq+1 AND i.session_id=c.session_id
         WHERE c.seq=(SELECT min(seq) FROM commands WHERE session_id=?) AND i.enqueued_after_seq=0
         AND substr(i.id,15,1)='7' AND substr(c.id,15,1)='7' AND i.id<c.id",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    let unknown = Some("unknown origin");
    let Some((create, input)) = pair else { return Ok(unknown) };
    let (Ok(create), Ok(input)) = (c6_proto::decode_stored_command(&create), c6_proto::decode_stored_command(&input)) else {
        return Ok(unknown);
    };
    if create.session_id != id || input.session_id != id {
        return Ok(unknown);
    }
    let (Some(Kind::Create(spec)), Some(Kind::Input(first))) = (create.kind, input.kind) else { return Ok(unknown) };
    if spec.incognito {
        return Ok(Some("incognito"));
    }
    if !spec.seed.is_empty() || spec.labels.iter().any(|l| excluded_label(l)) {
        return Ok(Some("excluded start"));
    }
    if !first.human_origin || first.api_origin.is_some() || first.task_card_origin != 0 || !first.delegated_by.is_empty() {
        return Ok(Some("no human start"));
    }
    Ok(None)
}

pub(crate) async fn backfill(st: &HeadState, auth_required: bool) -> anyhow::Result<()> {
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM authority_backfill WHERE realm='')").fetch_one(&mut *tx).await? {
        return Ok(());
    }
    let rows = sqlx::query(
        "SELECT id,realm,labels,CASE
         WHEN realm='commons' OR EXISTS(SELECT 1 FROM authority_settings WHERE realm IN ('',s.realm) AND enabled=0) THEN 'excluded realm'
         WHEN EXISTS(SELECT 1 FROM authority_grants WHERE session_id=s.id) THEN 'grant history'
         WHEN EXISTS(SELECT 1 FROM principle_scan_sessions WHERE session_id=s.id) THEN 'principle scan'
         WHEN parent_call_id IS NOT NULL OR fork_seq IS NOT NULL OR remote_template!='' OR (root_id IS NOT NULL AND root_id!=id) THEN 'linked start'
         WHEN created_at >= coalesce((SELECT unixepoch(installed_on)*1000 FROM _sqlx_migrations WHERE version=104),0) THEN 'after rollout'
         END AS reason FROM sessions s WHERE archived=0 AND parent_id IS NULL AND authority_parent_id IS NULL AND realm!=''",
    ).fetch_all(&mut *tx).await?;
    let mut counts = HashMap::<String, Counts>::new();
    counts.entry(String::new()).or_default();
    let now = now_ms();
    for row in &rows {
        let id: &str = row.get("id");
        let realm: &str = row.get("realm");
        let reason = if let Some(reason) = row.get::<Option<String>, _>("reason") {
            Some(reason)
        } else if !auth_required {
            Some("sign-in optional".into())
        } else if !serde_json::from_str::<Vec<String>>(row.get("labels")).is_ok_and(|labels| !labels.iter().any(|l| excluded_label(l))) {
            Some("excluded or invalid labels".into())
        } else {
            opening_input(&mut tx, id).await?.map(String::from)
        };
        if reason.is_none() {
            let grant = sqlx::query(
                "INSERT INTO authority_grants(realm,session_id,includes_descendants,scopes,granted_by,granted_at,origin)
                VALUES(?,?,1,'all','backfill',?,'backfill')",
            )
            .bind(realm)
            .bind(id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            sqlx::query("INSERT INTO authority_audit(grant_id,session_id,op,target,at) VALUES(?,?,'grant.backfill',?,?)")
                .bind(grant.last_insert_rowid())
                .bind(id)
                .bind(id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
        for key in [realm, ""] {
            let count = counts.entry(key.to_owned()).or_default();
            if let Some(reason) = &reason {
                *count.skipped.entry(reason.clone()).or_default() += 1;
            } else {
                count.granted += 1;
            }
        }
    }
    for (realm, count) in &counts {
        sqlx::query("INSERT INTO authority_backfill VALUES(?,?)").bind(realm).bind(count.summary()).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    if !rows.is_empty() {
        st.notifier.send(crate::notify::Note {
            event: "notice",
            priority: "normal",
            title: "Delegated authority updated".into(),
            message: counts[""].summary(),
            ..Default::default()
        });
    }
    Ok(())
}

/// A narrower explicit grant or a revoke masks inherited authority. Do not
/// fall through to an older, wider grant when the nearest grant expires.
pub(crate) async fn effective(pool: &SqlitePool, session: &str, area: &str) -> anyhow::Result<Option<i64>> {
    let mut conn = pool.acquire().await?;
    effective_on(&mut conn, session, area).await
}

async fn effective_on(conn: &mut SqliteConnection, session: &str, area: &str) -> anyhow::Result<Option<i64>> {
    if area != "any" && !AREAS.contains(&area) {
        return Ok(None);
    }
    let Some(grant) = current_grant(conn, session, false).await? else { return Ok(None) };
    let allowed = match area {
        "browser" => grant.browser,
        "any" => grant.browser || grant.scopes.split(',').any(|s| s != "browser"),
        _ => grant.scopes == "all" || grant.scopes.split(',').any(|s| s == area),
    };
    Ok(allowed.then_some(grant.id))
}

#[derive(sqlx::FromRow)]
struct CurrentGrant {
    id: i64,
    scopes: String,
    includes_descendants: bool,
    browser: bool,
    active: bool,
}

// Management must see suspended grants too, so a revoke while the realm is
// disabled sticks and a browser grant cannot shadow suspended authority.
async fn current_grant(conn: &mut SqliteConnection, session: &str, managing: bool) -> anyhow::Result<Option<CurrentGrant>> {
    let row: Option<CurrentGrant> = sqlx::query_as(
        "WITH RECURSIVE lineage(id,parent_id,realm,depth,path) AS (
        SELECT id,coalesce(authority_parent_id,parent_id),realm,0,json_array(id) FROM sessions WHERE id=?1
        AND NOT EXISTS(SELECT 1 FROM principle_scan_sessions WHERE session_id=?1)
        UNION ALL SELECT s.id,coalesce(s.authority_parent_id,s.parent_id),s.realm,l.depth+1,json_insert(l.path,'$[#]',s.id)
        FROM sessions s JOIN lineage l ON s.id=l.parent_id AND s.realm=l.realm
        WHERE NOT EXISTS(SELECT 1 FROM json_each(l.path) WHERE value=s.id))
        SELECT g.id,g.scopes,g.includes_descendants,g.revoked_at IS NULL AND (g.expires_at IS NULL OR g.expires_at>?2) AS active,
        coalesce(b.enabled AND (b.expires_at IS NULL OR b.expires_at>?2),instr(','||g.scopes||',',',browser,')>0) AS browser
        FROM lineage l JOIN authority_grants g ON g.session_id=l.id AND g.realm=l.realm
        LEFT JOIN authority_browser_areas b ON b.grant_id=g.id AND b.session_id=?1
        WHERE (l.depth=0 OR g.includes_descendants) AND (?3 OR NOT EXISTS
        (SELECT 1 FROM authority_settings WHERE realm=l.realm AND enabled=0))
        ORDER BY l.depth,g.id DESC LIMIT 1",
    )
    .bind(session)
    .bind(now_ms())
    .bind(managing)
    .fetch_optional(conn)
    .await?;
    Ok(row.filter(|g| g.active))
}

/// Record authorization before dispatch so an audit failure fails closed.
pub(crate) async fn audit(pool: &SqlitePool, grant: i64, session: &str, op: &str, target: &str) -> anyhow::Result<()> {
    let n=sqlx::query("WITH RECURSIVE lineage(id,parent_id,realm,depth,path) AS (
        SELECT id,coalesce(authority_parent_id,parent_id),realm,0,json_array(id) FROM sessions WHERE id=?2
        AND NOT EXISTS(SELECT 1 FROM principle_scan_sessions WHERE session_id=?2)
        UNION ALL SELECT s.id,coalesce(s.authority_parent_id,s.parent_id),s.realm,l.depth+1,json_insert(l.path,'$[#]',s.id)
        FROM sessions s JOIN lineage l ON s.id=l.parent_id AND s.realm=l.realm
        WHERE NOT EXISTS(SELECT 1 FROM json_each(l.path) WHERE value=s.id))
        INSERT INTO authority_audit(grant_id,session_id,op,target,at)
        SELECT id,?2,?3,?4,?5 FROM authority_grants g WHERE id=?1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>?5)
        AND realm=(SELECT realm FROM sessions WHERE id=?2) AND NOT EXISTS (SELECT 1 FROM authority_settings WHERE realm=g.realm AND enabled=0)
        AND id=(SELECT candidate.id FROM lineage l JOIN authority_grants candidate ON candidate.session_id=l.id AND candidate.realm=l.realm
            WHERE l.depth=0 OR candidate.includes_descendants ORDER BY l.depth,candidate.id DESC LIMIT 1)")
        .bind(grant).bind(session).bind(op).bind(target).bind(now_ms()).execute(pool).await?;
    if n.rows_affected() != 1 {
        return Err(forbidden("authority no longer active"));
    }
    Ok(())
}

pub(crate) fn area_for(op: &Op, args: &Value) -> Option<&'static str> {
    if op.name == "sessions.tasks.stop" && op.effect == Effect::Destructive {
        return Some("tasks");
    }
    if matches!(op.effect, Effect::Secret | Effect::Destructive | Effect::Read) {
        return None;
    }
    Some(match op.name {
        "sessions.place.change" | "sessions.place.move" => "placement",
        "sessions.interrupt" | "sessions.tasks.stop" => "tasks",
        "projects.contract.set" | "projects.contract.propose" | "principles.propose" => "projects",
        "topologies.create" | "topologies.edit" => "topologies",
        "connections.update" | "connections.create" if args["body"]["oauth_token"].is_null() && args["body"]["api_key"].is_null() => {
            "connections"
        }
        "settings.decision_clarity.put"
        | "settings.decision_backfill.put"
        | "settings.brief.put"
        | "settings.subagent_limits.put"
        | "settings.principles.put"
        | "settings.capability_dedupe_seconds.put"
        | "settings.memory.put"
        | "settings.assistant.put"
        | "settings.prompts.put"
        | "work.settings.put" => "settings",
        "work.edit"
        | "work.attach"
        | "work.detach"
        | "work.todos.edit"
        | "work.todos.add"
        | "projects.edit"
        | "projects.work"
        | "projects.detach"
        | "projects.docs"
        | "projects.links"
        | "projects.sessions.add"
        | "projects.sessions.promote"
        | "projects.propose" => "work",
        _ => return None,
    })
}

pub(crate) async fn authorize(st: &HeadState, session: &str, realm: &str, op: &Op, args: &Value) -> anyhow::Result<Option<&'static str>> {
    let Some(area) = area_for(op, args) else { return Ok(None) };
    let pool = &st.store.pool;
    let Some(id) = effective(pool, session, area).await? else { return Ok(None) };
    if [&args["realm"], &args["body"]["realm"]].iter().filter_map(|v| v.as_str()).any(|r| !r.is_empty() && r != realm)
        || !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND realm=?)")
            .bind(session)
            .bind(realm)
            .fetch_one(pool)
            .await?
    {
        return Err(forbidden("authority cannot cross realms"));
    }
    let target = args["id"].as_str().or_else(|| args["body"]["id"].as_str()).unwrap_or(realm);
    audit(pool, id, session, op.name, target).await?;
    Ok(Some(area))
}

pub(crate) async fn http(
    State(st): State<Arc<HeadState>>,
    Extension(c): Extension<crate::realms::Caller>,
    method: Method,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
    body: Option<Json<Value>>,
) -> crate::api::ApiResult<Json<Value>> {
    if !c.human_origin(true) || crate::agent_ops::actor().is_some() {
        return Err(forbidden("only the signed-in user manages authority").into());
    }
    let realm = query.get("realm").map(String::as_str).filter(|s| !s.is_empty()).or(c.listing_realm()).unwrap_or(crate::realms::HOME);
    if !c.sees(realm) || !crate::realms::exists(&st, realm).await? {
        return Err(forbidden("unknown realm").into());
    }
    let body = body.map(|v| v.0).unwrap_or(Value::Null);
    Ok(Json(manage(&st, realm, method.as_str(), uri.path(), query.get("session_id"), body).await?))
}

async fn manage(st: &HeadState, realm: &str, method: &str, path: &str, session: Option<&String>, body: Value) -> anyhow::Result<Value> {
    let pool = &st.store.pool;
    match (method, path) {
        ("GET" | "PUT", "/api/v1/settings/browser") => browser::settings(pool, realm, method, body).await,
        ("GET", "/api/v1/settings/authority") => {
            let (enabled,realm_enabled):(bool,bool)=sqlx::query_as("SELECT NOT EXISTS(SELECT 1 FROM authority_settings WHERE realm='' AND enabled=0),NOT EXISTS(SELECT 1 FROM authority_settings WHERE realm=? AND enabled=0)").bind(realm).fetch_one(pool).await?;
            Ok(json!({"enabled":enabled,"realm_enabled":realm_enabled,"timeout_minutes":timeout_ms(pool).await/60_000}))
        }
        ("PUT", "/api/v1/settings/authority") => {
            let (Some(enabled), Some(local), Some(minutes)) = (
                body["enabled"].as_bool(),
                body["realm_enabled"].as_bool(),
                body["timeout_minutes"].as_i64().filter(|v| (1..=1440).contains(v)),
            ) else {
                return Err(crate::bad_request("expected enabled, realm_enabled and timeout_minutes (1–1440)"));
            };
            sqlx::query("INSERT INTO authority_settings(realm,enabled,timeout_minutes) VALUES ('',?,?),(?,?,?) ON CONFLICT(realm) DO UPDATE SET enabled=excluded.enabled,timeout_minutes=excluded.timeout_minutes")
                .bind(enabled).bind(minutes).bind(realm).bind(local).bind(minutes).execute(pool).await?;
            Ok(body)
        }
        ("GET", "/api/v1/authority/grants") => {
            let (effective_id, browser_access) = if let Some(s) = session {
                if st.store.session(s).await?.is_none_or(|r| r.realm != realm) {
                    return Err(crate::not_found("no such session"));
                }
                (effective(pool, s, "any").await?, effective(pool, s, "browser").await?.is_some())
            } else {
                (None, false)
            };
            let grants:Vec<Value>=sqlx::query("SELECT * FROM authority_grants WHERE realm=? AND (?2 IS NULL OR session_id=?2) ORDER BY id DESC").bind(realm).bind(session.map(String::as_str)).fetch_all(pool).await?.into_iter().map(|r|json!({
                "id":r.get::<i64,_>("id"),"realm":realm,"session_id":r.get::<String,_>("session_id"),"scopes":r.get::<String,_>("scopes"),
                "includes_descendants":r.get::<bool,_>("includes_descendants"),"origin":r.get::<String,_>("origin"),"granted_by":r.get::<String,_>("granted_by"),
                "granted_at":r.get::<i64,_>("granted_at"),"expires_at":r.get::<Option<i64>,_>("expires_at"),"revoked_at":r.get::<Option<i64>,_>("revoked_at")
            })).collect();
            let backfill: Option<String> =
                sqlx::query_scalar("SELECT summary FROM authority_backfill WHERE realm=?").bind(realm).fetch_optional(pool).await?;
            Ok(json!({"grants":grants,"effective_grant_id":effective_id,"backfill":backfill,"browser_access":browser_access}))
        }
        ("GET", "/api/v1/authority/audit") => {
            let actions:Vec<Value>=sqlx::query("SELECT a.* FROM authority_audit a JOIN authority_grants g ON a.grant_id=g.id WHERE g.realm=? ORDER BY a.id DESC LIMIT 200").bind(realm).fetch_all(pool).await?.into_iter().map(|r|json!({
                "grant_id":r.get::<i64,_>("grant_id"),"session_id":r.get::<String,_>("session_id"),"op":r.get::<String,_>("op"),"target":r.get::<String,_>("target"),"at":r.get::<i64,_>("at")
            })).collect();
            Ok(json!({"actions":actions}))
        }
        ("POST", "/api/v1/authority/reopen") => {
            let id = body["id"].as_i64().ok_or_else(|| crate::bad_request("expected id"))?;
            crate::decisions::reopen_delegated(st, realm, id).await?;
            Ok(json!({"id":id}))
        }
        ("POST", "/api/v1/authority/grants" | "/api/v1/authority/revoke") => {
            let session = body["session_id"].as_str().ok_or_else(|| crate::bad_request("expected session_id"))?;
            let revoke = path.ends_with("revoke");
            let scopes = match body.get("scopes") {
                None => "all".to_owned(),
                Some(Value::String(s)) if s == "all" => s.clone(),
                Some(Value::Array(v)) if !v.is_empty() && v.iter().all(|a| a.as_str().is_some_and(|s| AREAS.contains(&s))) => {
                    v.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")
                }
                _ => return Err(crate::bad_request("expected all or a list of authority areas")),
            };
            let now = now_ms();
            let expires = body["expires_at"].as_i64();
            if (!body["expires_at"].is_null() && expires.is_none_or(|t| t <= now))
                || body.get("includes_descendants").is_some_and(|v| !v.is_boolean())
            {
                return Err(crate::bad_request("invalid grant expiry or descendant flag"));
            }
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            if scopes.split(',').all(|s| s == "browser") {
                if body["includes_descendants"] == true {
                    return Err(crate::bad_request("browser changes apply to one session only"));
                }
                let exists: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND realm=?
                    AND NOT EXISTS(SELECT 1 FROM principle_scan_sessions WHERE session_id=sessions.id))",
                )
                .bind(session)
                .bind(realm)
                .fetch_one(&mut *tx)
                .await?;
                if !exists {
                    return Err(crate::not_found("no persistent session in this realm"));
                }
                // Attach to the exact grant, never snapshot inherited scopes. A
                // parent revoke, expiry or replacement invalidates this edit.
                let id = if let Some(grant) = current_grant(&mut tx, session, true).await? {
                    if revoke && grant.scopes == "browser" && !grant.includes_descendants {
                        sqlx::query("UPDATE authority_grants SET revoked_at=? WHERE id=?")
                            .bind(now)
                            .bind(grant.id)
                            .execute(&mut *tx)
                            .await?;
                    } else {
                        sqlx::query(
                            "INSERT INTO authority_browser_areas(grant_id,session_id,enabled,expires_at,changed_at)
                        VALUES(?,?,?,?,?) ON CONFLICT(grant_id,session_id) DO UPDATE SET
                        enabled=excluded.enabled,expires_at=excluded.expires_at,changed_at=excluded.changed_at",
                        )
                        .bind(grant.id)
                        .bind(session)
                        .bind(!revoke)
                        .bind(expires)
                        .bind(now)
                        .execute(&mut *tx)
                        .await?;
                    }
                    Some(grant.id)
                } else if revoke {
                    None
                } else {
                    let row = sqlx::query(
                        "INSERT INTO authority_grants(realm,session_id,includes_descendants,scopes,expires_at,granted_by,granted_at,origin)
                        VALUES(?,?,0,'browser',?,'user',?,'explicit')",
                    )
                    .bind(realm)
                    .bind(session)
                    .bind(expires)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                    Some(row.last_insert_rowid())
                };
                tx.commit().await?;
                return Ok(json!({"id":id}));
            }
            sqlx::query("UPDATE authority_grants SET revoked_at=? WHERE session_id=? AND realm=? AND revoked_at IS NULL")
                .bind(now)
                .bind(session)
                .bind(realm)
                .execute(&mut *tx)
                .await?;
            // A revoked marker also turns off an inherited grant on this branch.
            let descendants =
                revoke || body["includes_descendants"].as_bool().unwrap_or_else(|| !scopes.split(',').any(|s| s == "browser"));
            let result=sqlx::query("INSERT INTO authority_grants(realm,session_id,includes_descendants,scopes,expires_at,granted_by,granted_at,revoked_at,origin)
                SELECT realm,id,?,?,?,'user',?,?,'explicit' FROM sessions s WHERE realm=? AND id=?
                AND NOT EXISTS(SELECT 1 FROM principle_scan_sessions WHERE session_id=s.id)")
                .bind(descendants).bind(scopes).bind(expires).bind(now).bind(revoke.then_some(now)).bind(realm).bind(session).execute(&mut *tx).await?;
            if result.rows_affected() != 1 {
                return Err(crate::not_found("no persistent session in this realm"));
            }
            tx.commit().await?;
            Ok(json!({"id":result.last_insert_rowid()}))
        }
        _ => Err(crate::not_found("unknown authority action")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn backfill_migration_preserves_grants_and_audit_references() {
        use sqlx::Connection;
        let mut conn = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(include_str!("../migrations/0104_authority_grants.sql")).execute(&mut conn).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO authority_grants VALUES(41,'home','root',1,'work',99,'user',10,20,'explicit');
             INSERT INTO authority_audit VALUES(71,41,'root','work.edit','target',15);",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!("../migrations/0112_authority_backfill.sql")).execute(&mut conn).await.unwrap();
        let grant: (i64, String, String, i64, i64) =
            sqlx::query_as("SELECT id,scopes,origin,expires_at,revoked_at FROM authority_grants").fetch_one(&mut conn).await.unwrap();
        assert_eq!(grant, (41, "work".into(), "explicit".into(), 99, 20));
        let audit: (i64, i64, String, String, i64) =
            sqlx::query_as("SELECT id,grant_id,op,target,at FROM authority_audit").fetch_one(&mut conn).await.unwrap();
        assert_eq!(audit, (71, 41, "work.edit".into(), "target".into(), 15));
        assert!(sqlx::query("PRAGMA foreign_key_check").fetch_all(&mut conn).await.unwrap().is_empty());
        sqlx::query("INSERT INTO authority_grants VALUES(42,'home','other',1,'all',NULL,'backfill',30,NULL,'backfill')")
            .execute(&mut conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn backfill_only_proven_user_roots_once() {
        use c6_proto::session_command::Kind;
        use prost::Message;
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let pool = &st.store.pool;
        sqlx::query("DELETE FROM authority_backfill").execute(pool).await.unwrap();
        for (n, name) in ["old", "child", "trigger", "watcher", "scan", "private", "explicit", "revoked", "automated", "archived", "later"]
            .into_iter()
            .enumerate()
        {
            sqlx::query("INSERT INTO sessions(id,parent_id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm,labels,archived)
                SELECT ?,?,worker_id,title,cwd,connection_id,model,status,1,1,realm,?,? FROM sessions WHERE id='session'")
                .bind(name).bind((name=="child").then_some("old")).bind(json!([format!("{name}:fixture")]).to_string())
                .bind(name=="archived").execute(pool).await.unwrap();
            for (index, kind) in [
                Kind::Create(c6_proto::CreateSession { incognito: name == "private", ..Default::default() }),
                Kind::Input(c6_proto::UserInput { human_origin: name != "automated", ..Default::default() }),
            ]
            .into_iter()
            .enumerate()
            {
                let order = if name == "later" { index } else { 1 - index };
                let cmd = c6_proto::SessionCommand {
                    command_id: format!("00000000-0001-700{order}-8000-{n:012}"),
                    session_id: name.into(),
                    kind: Some(kind),
                    ..Default::default()
                };
                sqlx::query("INSERT INTO commands(id,session_id,worker_id,data,created_at,state) VALUES(?,?,'',?,1,'done')")
                    .bind(&cmd.command_id)
                    .bind(name)
                    .bind(cmd.encode_to_vec())
                    .execute(pool)
                    .await
                    .unwrap();
            }
        }
        sqlx::query("INSERT INTO principle_scans(id,realm,principle_id,version,project_id,created_at,updated_at) VALUES('run','home','rule',1,'',0,0)").execute(pool).await.unwrap();
        sqlx::query("INSERT INTO principle_scan_sessions(session_id,run_id,attempt) VALUES('scan','run',0)").execute(pool).await.unwrap();
        for (name, path) in [("explicit", "/api/v1/authority/grants"), ("revoked", "/api/v1/authority/revoke")] {
            manage(st, "home", "POST", path, None, json!({"session_id":name,"scopes":["work"]})).await.unwrap();
        }
        backfill(st, true).await.unwrap();
        backfill(st, true).await.unwrap();
        assert_eq!(st.notifier.sent_title_count("notice", "Delegated authority updated"), 1);
        let grants: Vec<String> =
            sqlx::query_scalar("SELECT session_id FROM authority_grants WHERE origin='backfill'").fetch_all(pool).await.unwrap();
        assert_eq!(grants, ["old"]);
        let grant: (String, bool, String) =
            sqlx::query_as("SELECT scopes,includes_descendants,granted_by FROM authority_grants WHERE origin='backfill'")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(grant, ("all".into(), true, "backfill".into()));
        assert!(effective(pool, "child", "push").await.unwrap().is_some());
        let listed = manage(st, "home", "GET", "/api/v1/authority/grants", None, json!({})).await.unwrap();
        assert!(listed["backfill"].as_str().unwrap().starts_with("Authority backfill: granted 1,"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authority_audit WHERE op='grant.backfill'").fetch_one(pool).await.unwrap(),
            1
        );
        assert!(effective(pool, "explicit", "work").await.unwrap().is_some());
        assert!(effective(pool, "explicit", "settings").await.unwrap().is_none());
        assert!(effective(pool, "revoked", "work").await.unwrap().is_none());
        crate::agent_ops::call_for(st, "child", "settings.decision_clarity.put", json!({"body":false})).await.unwrap();
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn management_requires_an_authenticated_browser_even_when_sign_in_is_optional() {
        use crate::realms::Caller;
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        assert!(!st.auth.required);
        let signed = Caller { browser: true, authenticated_browser: true, ..Caller::in_realm("home") };
        let call = |caller| {
            http(
                State(st.clone()),
                Extension(caller),
                Method::POST,
                "/api/v1/authority/grants".parse().unwrap(),
                Query(HashMap::new()),
                Some(Json(json!({"session_id":"session"}))),
            )
        };
        for caller in [
            Caller { browser: true, ..Caller::in_realm("home") },
            Caller { api_token_name: Some("fixture".into()), ..signed.clone() },
            Caller::in_realm("home"),
        ] {
            assert!(call(caller).await.is_err());
        }
        assert!(crate::agent_ops::ACTOR.scope("session:session".into(), call(signed.clone())).await.is_err());
        assert!(call(signed).await.is_ok());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn browser_edits_preserve_grant_identity_and_inheritance() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let pool = &st.store.pool;
        let add = "/api/v1/authority/grants";
        let remove = "/api/v1/authority/revoke";
        let root = json!({"session_id":"session","scopes":["browser"]});
        let child = json!({"session_id":"child","scopes":["browser"]});
        sqlx::query(
            "INSERT INTO sessions(id,parent_id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm)
            SELECT 'child',id,worker_id,title,cwd,connection_id,model,status,0,0,realm FROM sessions WHERE id='session'",
        )
        .execute(pool)
        .await
        .unwrap();
        manage(st, "home", "POST", add, None, root.clone()).await.unwrap();
        assert!(effective(pool, "session", "browser").await.unwrap().is_some());
        assert_eq!(effective(pool, "session", "push").await.unwrap(), None);
        assert_eq!(effective(pool, "child", "browser").await.unwrap(), None);
        manage(st, "home", "POST", remove, None, root.clone()).await.unwrap();
        assert_eq!(effective(pool, "session", "any").await.unwrap(), None);

        for scopes in [json!("all"), json!(["projects"])] {
            let body = json!({"session_id":"session","scopes":scopes,"expires_at":now_ms()+60000});
            let id = manage(st, "home", "POST", add, None, body).await.unwrap()["id"].as_i64().unwrap();
            for (target, other, edit) in [("session", "child", &root), ("child", "session", &child)] {
                assert_eq!(effective(pool, target, "browser").await.unwrap(), None);
                manage(st, "home", "POST", add, None, edit.clone()).await.unwrap();
                assert_eq!(effective(pool, target, "browser").await.unwrap(), Some(id));
                assert_eq!(effective(pool, other, "browser").await.unwrap(), None);
                assert_eq!(effective(pool, target, "projects").await.unwrap(), Some(id));
                assert_eq!(effective(pool, target, "push").await.unwrap().is_some(), scopes == "all");
                manage(st, "home", "POST", remove, None, edit.clone()).await.unwrap();
                assert_eq!(effective(pool, target, "browser").await.unwrap(), None);
                assert_eq!(effective(pool, target, "projects").await.unwrap(), Some(id));
                assert_eq!(effective(pool, other, "projects").await.unwrap(), Some(id));
            }
            manage(st, "home", "POST", add, None, child.clone()).await.unwrap();
            sqlx::query("UPDATE authority_grants SET expires_at=1 WHERE id=?").bind(id).execute(pool).await.unwrap();
            assert_eq!(effective(pool, "child", "any").await.unwrap(), None);
        }
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn inherited_authority_is_scoped_and_revocable() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let pool = &st.store.pool;
        let args = json!({"body":false});
        let op = "settings.decision_clarity.put";
        assert!(crate::agent_ops::call_for(st, "session", op, args.clone()).await.is_err());
        sqlx::query(
            "INSERT INTO sessions(id,parent_id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm)
            SELECT 'child',id,worker_id,title,cwd,connection_id,model,status,0,0,realm FROM sessions WHERE id='session'",
        )
        .execute(pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        default_grant(&mut conn, "session").await.unwrap();
        drop(conn);
        let grant = effective(pool, "child", "settings").await.unwrap().unwrap();
        crate::agent_ops::call_for(st, "child", op, args.clone()).await.unwrap();
        let action: (i64, String) =
            sqlx::query_as("SELECT grant_id,session_id FROM authority_audit WHERE op=?").bind(op).fetch_one(pool).await.unwrap();
        assert_eq!(action, (grant, "child".to_string()));
        for name in ["authority.grants.grant", "authority.grants.revoke", "settings.authority.put", "auth.tokens.create"] {
            assert!(crate::agent_ops::call_for(st, "child", name, json!({"body":{"session_id":"child"}})).await.is_err());
        }
        assert!(effective(pool, "child", "secrets").await.unwrap().is_none());
        manage(st, "home", "POST", "/api/v1/authority/revoke", None, json!({"session_id":"session"})).await.unwrap();
        assert!(effective(pool, "child", "any").await.unwrap().is_none());
        assert!(crate::agent_ops::call_for(st, "child", op, args).await.is_err());
        manage(st, "home", "POST", "/api/v1/authority/grants", None, json!({"session_id":"session","scopes":["projects"]})).await.unwrap();
        assert!(effective(pool, "child", "projects").await.unwrap().is_some());
        assert!(effective(pool, "child", "settings").await.unwrap().is_none());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn audit_rejects_shadowed_or_detached_grants_and_scans_never_gain_authority() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let pool = &st.store.pool;
        sqlx::query(
            "INSERT INTO sessions(id,parent_id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm)
            SELECT 'child',id,worker_id,title,cwd,connection_id,model,status,0,0,realm FROM sessions WHERE id='session'",
        )
        .execute(pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        default_grant(&mut conn, "session").await.unwrap();
        drop(conn);
        let inherited = effective(pool, "child", "work").await.unwrap().unwrap();
        manage(st, "home", "POST", "/api/v1/authority/grants", None, json!({"session_id":"child","scopes":["projects"]})).await.unwrap();
        assert!(audit(pool, inherited, "child", "work.edit", "target").await.is_err());
        let own = effective(pool, "child", "projects").await.unwrap().unwrap();
        assert!(effective(pool, "child", "work").await.unwrap().is_none());
        audit(pool, own, "child", "projects.contract.set", "target").await.unwrap();
        sqlx::query("UPDATE sessions SET parent_id=NULL WHERE id='child'").execute(pool).await.unwrap();
        assert!(audit(pool, inherited, "child", "work.edit", "target").await.is_err());
        assert!(manage(st, "other", "POST", "/api/v1/authority/grants", None, json!({"session_id":"child"})).await.is_err());
        sqlx::query(
            "INSERT INTO principle_scans(id,realm,principle_id,version,project_id,created_at,updated_at)
            VALUES('scan','home','rule',1,'',0,0)",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO principle_scan_sessions(session_id,run_id,attempt) VALUES('child','scan',0)").execute(pool).await.unwrap();
        assert!(effective(pool, "child", "any").await.unwrap().is_none());
        assert!(audit(pool, own, "child", "projects.contract.set", "target").await.is_err());
        assert!(manage(st, "home", "POST", "/api/v1/authority/grants", None, json!({"session_id":"child"})).await.is_err());
        head.shutdown().await.unwrap();
    }
}
