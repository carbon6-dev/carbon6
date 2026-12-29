//! Admission before dispatch. A TemplateStart is independent for access and
//! reporting, but not for delegation limits. Never infer ancestry from labels.
use crate::{HeadState, bad_request, store::SessionRow};
use c6_api::SubagentLimits;
use sha2::{Digest, Sha256};

const HOUR: i64 = 3_600_000;
// Reserve a live slot until the first journal upload, without leaking a
// permanent slot when a worker dies between admission and starting its child.
const PENDING: i64 = 60_000;

#[derive(Clone)]
pub(crate) struct Start {
    pub child: String,
    root: String,
    pub depth: u32,
    started: i64,
    brief: Vec<u8>,
}

fn fingerprint(realm: &str, template: &str, input: &str) -> Vec<u8> {
    let text = input.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    if template.is_empty() || text.is_empty() {
        return vec![];
    }
    Sha256::digest(format!("{realm}\0{template}\0{text}")).to_vec()
}

async fn ancestry(st: &HeadState, parent: &SessionRow) -> anyhow::Result<(String, u32, Vec<u8>)> {
    let mut row = parent.clone();
    let mut extra = 0;
    loop {
        let entry: Option<(String, i64, Vec<u8>)> = if row.incognito {
            // Private starts belong to the root and disappear with it.
            st.store.incognito.rows().into_iter().find_map(|r| {
                st.store
                    .incognito
                    .with_starts(&r.id, |v| {
                        v.iter().find(|s| s.child == row.id).map(|s| (s.root.clone(), i64::from(s.depth), s.brief.clone()))
                    })
                    .flatten()
            })
        } else {
            sqlx::query_as("SELECT root, depth, brief FROM tree_starts WHERE child=?").bind(&row.id).fetch_optional(st.store.pool()).await?
        };
        if let Some((root, depth, brief)) = entry {
            return Ok((root, u32::try_from(depth)? + extra, if extra == 0 { brief } else { vec![] }));
        }
        // Older workers can still upload local children without a reservation.
        let Some(id) = row.parent_id.as_ref().filter(|_| row.parent_call_id.is_some()) else { return Ok((row.id, extra, vec![])) };
        extra += 1;
        if extra > 8 {
            return Err(bad_request("tree limit: too deeply nested"));
        }
        row = st.store.session(id).await?.ok_or_else(|| bad_request("missing delegation parent"))?;
    }
}

pub(crate) async fn note(st: &HeadState, parent: &SessionRow, realm: &str, template: &str, input: &str) -> Option<String> {
    let key = fingerprint(realm, template, input);
    if key.is_empty() || ancestry(st, parent).await.ok()?.2 != key {
        return None;
    }
    Some(crate::prompts::get(st, "session.subagent_recursion", &parent.realm).await)
}

fn check(limits: &SubagentLimits, depth: u32, live: i64, starts: i64) -> anyhow::Result<()> {
    if depth > limits.max_depth {
        return Err(bad_request(format!("tree limit: subagents nest at most {} deep; this session may not start more", limits.max_depth)));
    }
    if live >= i64::from(limits.max_live_descendants) {
        return Err(bad_request(format!("tree limit: {live} live sessions under the root; finish or stop some first")));
    }
    if starts >= i64::from(limits.max_starts_per_hour) {
        return Err(bad_request(format!("tree limit: {starts} starts under the root in the last hour; wait before starting more")));
    }
    Ok(())
}

pub(crate) async fn reserve(
    st: &HeadState,
    parent: &SessionRow,
    child: String,
    realm: &str,
    template: &str,
    input: &str,
) -> anyhow::Result<Start> {
    let (root, depth, _) = ancestry(st, parent).await?;
    let owner = st.store.session(&root).await?.ok_or_else(|| bad_request("missing delegation root"))?;
    let limits = crate::sessions::subagent_limits(st, Some(&owner.realm)).await?;
    let now = c6_core::now_ms();
    let start = Start { child, root, depth: depth + 1, started: now, brief: fingerprint(realm, template, input) };
    if parent.incognito {
        let rows = st.store.incognito.rows();
        st.store
            .incognito
            .with_starts(&start.root, |v| -> anyhow::Result<()> {
                let live = v
                    .iter()
                    .filter(|s| {
                        rows.iter()
                            .find(|r| r.id == s.child)
                            .map_or(s.started > now - PENDING, |r| matches!(r.status.as_str(), "starting" | "running"))
                    })
                    .count();
                let recent = v.iter().filter(|s| s.started > now - HOUR).count();
                check(&limits, start.depth, live as i64, recent as i64)?;
                v.push(start.clone());
                Ok(())
            })
            .ok_or_else(|| bad_request("missing private delegation root"))??;
    } else {
        admit(st.store.pool(), &start, &limits).await?;
    }
    Ok(start)
}

async fn admit(pool: &sqlx::SqlitePool, s: &Start, limits: &SubagentLimits) -> anyhow::Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let (live, recent): (i64, i64) = sqlx::query_as(
        "SELECT
        count(*) FILTER (WHERE status IN ('starting','running') OR (sessions.id IS NULL AND started>?)),
        count(*) FILTER (WHERE started>?) FROM tree_starts LEFT JOIN sessions ON sessions.id=child WHERE root=?",
    )
    .bind(s.started - PENDING)
    .bind(s.started - HOUR)
    .bind(&s.root)
    .fetch_one(&mut *tx)
    .await?;
    check(limits, s.depth, live, recent)?;
    sqlx::query("INSERT INTO tree_starts(child, root, depth, started, brief) VALUES (?,?,?,?,?)")
        .bind(&s.child)
        .bind(&s.root)
        .bind(i64::from(s.depth))
        .bind(s.started)
        .bind(&s.brief)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

impl Start {
    pub async fn undo_failed(&self, st: &HeadState, private: bool) {
        if private {
            if !st.store.is_incognito(&self.child) {
                st.store.incognito.with_starts(&self.root, |v| v.retain(|s| s.child != self.child));
            }
        } else {
            let _ = sqlx::query("DELETE FROM tree_starts WHERE child=? AND NOT EXISTS (SELECT 1 FROM sessions WHERE id=child)")
                .bind(&self.child)
                .execute(st.store.pool())
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(child: &str, started: i64) -> Start {
        Start { child: child.into(), root: "root".into(), depth: 1, started, brief: vec![] }
    }

    #[tokio::test]
    async fn reservations_share_slots_and_roll_off_at_one_hour() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE sessions(id TEXT PRIMARY KEY, parent_id TEXT, parent_call_id TEXT, created_at INTEGER, status TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../migrations/0134_tree_budget.sql")).execute(&pool).await.unwrap();
        let limits = SubagentLimits { max_live_descendants: 1, max_starts_per_hour: 2, ..Default::default() };
        admit(&pool, &start("a", 0), &limits).await.unwrap();
        assert!(admit(&pool, &start("b", 1), &limits).await.unwrap_err().to_string().contains("live sessions"));
        sqlx::query("INSERT INTO sessions VALUES ('a','root','call',0,'running')").execute(&pool).await.unwrap();
        assert!(admit(&pool, &start("b", PENDING), &limits).await.is_err());
        sqlx::query("UPDATE sessions SET status='idle'").execute(&pool).await.unwrap();
        admit(&pool, &start("b", PENDING), &limits).await.unwrap();
        assert!(admit(&pool, &start("c", HOUR - 1), &limits).await.unwrap_err().to_string().contains("last hour"));
        admit(&pool, &start("c", HOUR), &limits).await.unwrap();
        admit(&pool, &Start { root: "other".into(), ..start("d", HOUR) }, &limits).await.unwrap();
    }

    #[tokio::test]
    async fn detached_template_and_local_task_share_server_depth_and_recursion_is_only_a_note() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        for id in ["root", "template", "local", "nested"] {
            sqlx::query("INSERT INTO sessions (id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at) VALUES (?, 'w','','','','','idle',0,0)")
                .bind(id).execute(st.store.pool()).await.unwrap();
        }
        let root = st.store.session("root").await.unwrap().unwrap();
        let template = st.store.session("template").await.unwrap().unwrap();
        let local = st.store.session("local").await.unwrap().unwrap();
        let nested = st.store.session("nested").await.unwrap().unwrap();
        reserve(st, &root, template.id.clone(), "realm", "review", " One\nTWO ").await.unwrap();
        assert_eq!(
            note(st, &template, "realm", "review", "one two").await.as_deref(),
            Some("your parent ran this template with a similar brief")
        );
        assert!(note(st, &template, "realm", "review", "one three").await.is_none());
        assert!(note(st, &template, "other", "review", "one two").await.is_none());
        assert!(note(st, &template, "realm", "other", "one two").await.is_none());
        let second = reserve(st, &template, local.id.clone(), "realm", "review", "one two").await.unwrap();
        assert_eq!(second.depth, 2);
        assert_eq!(reserve(st, &local, nested.id.clone(), "realm", "", "").await.unwrap().depth, 3);
        let params = serde_json::json!({"depth":0,"local_child":uuid::Uuid::now_v7().to_string()});
        assert!(crate::remote::for_session(st, &nested, "start", &params).await.unwrap_err().to_string().contains("nest at most"));
    }
}
