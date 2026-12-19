use crate::{bad_request, forbidden, store::SessionRow};
use c6_api::BrowserPolicy;
use c6_core::now_ms;
use serde_json::{Value, json};
use sqlx::{SqliteConnection, SqlitePool};

pub(crate) async fn http(
    axum::extract::State(st): axum::extract::State<std::sync::Arc<crate::HeadState>>,
    axum::Extension(caller): axum::Extension<crate::realms::Caller>,
    method: axum::http::Method,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    body: Option<axum::Json<Value>>,
) -> crate::api::ApiResult<axum::Json<Value>> {
    if method != axum::http::Method::GET && (!caller.human_origin(true) || crate::agent_ops::actor().is_some()) {
        return Err(forbidden("browser policy changes require your signed-in browser").into());
    }
    let realm = caller.realm_for_new(query.get("realm").map(String::as_str))?;
    Ok(axum::Json(settings(&st.store.pool, &realm, method.as_str(), body.map_or(Value::Null, |b| b.0)).await?))
}

async fn policy(conn: &mut SqliteConnection, realm: &str) -> anyhow::Result<BrowserPolicy> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT policy FROM browser_policy WHERE realm=?").bind(realm).fetch_optional(conn).await?;
    // A corrupt saved policy must never silently remove a user's restrictions.
    Ok(raw.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default())
}

async fn settings(pool: &SqlitePool, realm: &str, method: &str, body: Value) -> anyhow::Result<Value> {
    if method == "GET" {
        let mut conn = pool.acquire().await?;
        return Ok(json!(policy(&mut conn, realm).await?));
    }
    let p: BrowserPolicy = serde_json::from_value(body).map_err(|_| bad_request("expected deny, readOnly and eval"))?;
    for host in p.deny.iter().chain(&p.read_only) {
        if host.is_empty() || host.len() > 253 || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.*_".contains(&b)) {
            return Err(bad_request("use hostname globs such as *.example.org, without schemes, ports or paths"));
        }
    }
    sqlx::query("INSERT INTO browser_policy(realm,policy) VALUES (?,?) ON CONFLICT(realm) DO UPDATE SET policy=excluded.policy")
        .bind(realm)
        .bind(serde_json::to_string(&p)?)
        .execute(pool)
        .await?;
    Ok(json!(p))
}

pub(crate) async fn browser_call(st: &crate::HeadState, session: &SessionRow, what: &str, args: &Value) -> anyhow::Result<Value> {
    let pool = &st.store.pool;
    // Allow an in-flight operation to report its outcome even after revocation.
    if what == "browser.finish" {
        let id = args["auditId"].as_i64().ok_or_else(|| bad_request("expected auditId"))?;
        let ok = args["ok"].as_bool().ok_or_else(|| bad_request("expected ok"))?;
        // Never persist a path, credentials or query string, even from a buggy worker.
        let origin = args["origin"]
            .as_str()
            .and_then(|s| url::Url::parse(s).ok())
            .filter(|u| matches!(u.scheme(), "https" | "http"))
            .map(|u| u.origin().ascii_serialization());
        let result = sqlx::query("UPDATE browser_audit SET origin=?,ok=? WHERE id=? AND session_id=? AND realm=? AND ok IS NULL")
            .bind(origin)
            .bind(ok)
            .bind(id)
            .bind(&session.id)
            .bind(&session.realm)
            .execute(pool)
            .await?;
        if result.rows_affected() != 1 {
            return Err(forbidden("no pending browser action for this session"));
        }
        return Ok(json!({}));
    }

    // Trust is head-owned root provenance; browser leases remain per calling session.
    if !crate::sessions::trusted(st, &session.id).await? {
        return Err(forbidden("browser access requires a user-started trusted session"));
    }
    let mut tx = if what == "browser.begin" { pool.begin_with("BEGIN IMMEDIATE").await? } else { pool.begin().await? };
    let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND realm=? AND worker_id=? AND archived=0)")
        .bind(&session.id)
        .bind(&session.realm)
        .bind(&session.worker_id)
        .fetch_one(&mut *tx)
        .await?;
    if !active {
        return Err(forbidden("browser access requires an active persistent session"));
    }
    let policy = policy(&mut tx, &session.realm).await?;
    if !policy.enabled {
        return Err(forbidden("browser access is disabled for this realm"));
    }
    let mut reply = json!({"policy":policy});
    if what == "browser.begin" {
        let action = args["action"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 80 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)))
            .ok_or_else(|| bad_request("expected browser action name"))?;
        let row = sqlx::query("INSERT INTO browser_audit(session_id,realm,at,action) VALUES (?,?,?,?)")
            .bind(&session.id)
            .bind(&session.realm)
            .bind(now_ms())
            .bind(action)
            .execute(&mut *tx)
            .await?;
        reply["auditId"] = json!(row.last_insert_rowid());
    }
    tx.commit().await?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fabric::handle;

    #[tokio::test]
    async fn browser_release_upgrade_preserves_policies_and_audits_without_grants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true))
            .await
            .unwrap();
        let old = sqlx::migrate::Migrator {
            migrations: crate::store::MIGRATOR.iter().filter(|m| m.version <= 114).cloned().collect(),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        old.run(&pool).await.unwrap();
        let raw = r#"{"deny":["*.private.test"],"readOnly":["example.org"],"eval":false}"#;
        sqlx::query("INSERT INTO browser_policy VALUES('home',?)").bind(raw).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO browser_audit(session_id,grant_id,realm,at,action,origin,ok) VALUES('historical',42,'home',1,'browser_read','https://example.org',1)")
            .execute(&pool).await.unwrap();
        pool.close().await;
        let store = crate::store::Store::open(&path).await.unwrap();
        let saved: String =
            sqlx::query_scalar("SELECT policy FROM browser_policy WHERE realm='home'").fetch_one(&store.pool).await.unwrap();
        assert_eq!(saved, raw);
        assert!(!serde_json::from_str::<BrowserPolicy>(&saved).unwrap().enabled, "old policies require explicit enablement");
        let row: (String, String, bool) =
            sqlx::query_as("SELECT session_id,origin,ok FROM browser_audit").fetch_one(&store.pool).await.unwrap();
        assert_eq!(row, ("historical".into(), "https://example.org".into(), true));
        let grants: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='authority_grants')")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert!(!grants);
        store.pool.close().await;
    }

    #[tokio::test]
    async fn browser_requires_trusted_start_and_enabled_policy_and_audits_only_dispatch() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
            let st = &head.state;
            let pool = &st.store.pool;
            let worker = c6_core::WorkerId::new();
            sqlx::query("UPDATE sessions SET worker_id=? WHERE id='session'").bind(worker.to_string()).execute(pool).await.unwrap();
            let args = json!({"session_id":"session","action":"browser_tabs.list"});
            assert!(handle(st, worker, "session.browser.begin", args.clone()).await.is_err());
            let custom = json!({"enabled":true,"deny":["*.example.org"],"readOnly":["example.com"],"eval":true});
            settings(pool, "home", "PUT", custom.clone()).await.unwrap();
            assert!(handle(st, worker, "session.browser.begin", args.clone()).await.is_err());
            sqlx::query("UPDATE sessions SET trusted=1,root_id=id WHERE id='session'").execute(pool).await.unwrap();
            settings(pool, "home", "PUT", json!(BrowserPolicy::default())).await.unwrap();
            assert!(handle(st, worker, "session.browser.policy", args.clone()).await.is_err());
            settings(pool, "home", "PUT", custom.clone()).await.unwrap();
            let peek = handle(st, worker, "session.browser.policy", args.clone()).await.unwrap();
            assert_eq!(peek, json!({"policy":custom}));
            assert_eq!(settings(pool, "other", "GET", Value::Null).await.unwrap(), json!(BrowserPolicy::default()));
            let begin = handle(st, worker, "session.browser.begin", args.clone()).await.unwrap();
            assert_eq!(begin["policy"], custom);
            st.store.set_archived("session", true).await.unwrap();
            for method in ["session.browser.policy", "session.browser.begin"] {
                assert!(handle(st, worker, method, args.clone()).await.is_err());
            }
            let finish = json!({"session_id":"session","auditId":begin["auditId"],"origin":"https://example.com/private?q=x","ok":false});
            handle(st, worker, "session.browser.finish", finish.clone()).await.unwrap();
            assert!(handle(st, worker, "session.browser.finish", finish).await.is_err());
            let rows: Vec<(String, String, String, bool)> =
                sqlx::query_as("SELECT session_id,action,origin,ok FROM browser_audit").fetch_all(pool).await.unwrap();
            assert_eq!(rows, vec![("session".to_string(), "browser_tabs.list".to_string(), "https://example.com".to_string(), false)]);
            head.shutdown().await.unwrap();
        })
        .await
        .expect("browser trust and audit fixture timed out");
    }
}
