use crate::{bad_request, forbidden, store::SessionRow};
use c6_api::BrowserPolicy;
use c6_core::now_ms;
use serde_json::{Value, json};
use sqlx::{SqliteConnection, SqlitePool};

async fn policy(conn: &mut SqliteConnection, realm: &str) -> anyhow::Result<BrowserPolicy> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT policy FROM browser_policy WHERE realm=?").bind(realm).fetch_optional(conn).await?;
    // A corrupt saved policy must never silently remove a user's restrictions.
    Ok(raw.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default())
}

pub(super) async fn settings(pool: &SqlitePool, realm: &str, method: &str, body: Value) -> anyhow::Result<Value> {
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

pub(crate) async fn browser_call(pool: &SqlitePool, session: &SessionRow, what: &str, args: &Value) -> anyhow::Result<Value> {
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

    // Authorize against the actual calling session, not the conversation root.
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
    let grant =
        super::effective_on(&mut tx, &session.id, "browser").await?.ok_or_else(|| forbidden("explicit browser authority required"))?;
    let mut reply = json!({"policy":policy(&mut tx, &session.realm).await?});
    if what == "browser.begin" {
        let action = args["action"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 80 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)))
            .ok_or_else(|| bad_request("expected browser action name"))?;
        let row = sqlx::query("INSERT INTO browser_audit(session_id,grant_id,realm,at,action) VALUES (?,?,?,?,?)")
            .bind(&session.id)
            .bind(grant)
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
    use crate::{authority::manage, fabric::handle};

    #[tokio::test]
    async fn browser_requires_explicit_scope_and_audits_only_dispatch() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let pool = &st.store.pool;
        let worker = c6_core::WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id=? WHERE id='session'").bind(worker.to_string()).execute(pool).await.unwrap();
        let args = json!({"session_id":"session","action":"browser_tabs.list"});
        let grant = "/api/v1/authority/grants";
        manage(st, "home", "POST", grant, None, json!({"session_id":"session"})).await.unwrap();
        assert!(handle(st, worker, "session.browser.begin", args.clone()).await.is_err());
        manage(st, "home", "POST", grant, None, json!({"session_id":"session","scopes":["browser"]})).await.unwrap();
        let peek = handle(st, worker, "session.browser.policy", args.clone()).await.unwrap();
        assert_eq!(peek, json!({"policy":BrowserPolicy::default()}));
        let custom = json!({"deny":["*.example.org"],"readOnly":["example.com"],"eval":true});
        settings(pool, "home", "PUT", custom.clone()).await.unwrap();
        assert_eq!(settings(pool, "other", "GET", Value::Null).await.unwrap(), peek["policy"]);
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
    }
}
