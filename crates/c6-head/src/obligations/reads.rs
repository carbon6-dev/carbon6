//! One authorization/redaction path for HTTP, the bound tool and status ticks.
//! Raw subject_refs and transport errors are deliberately never serialized.
use std::collections::HashSet;

use anyhow::{Result, ensure};
use c6_api::obligations::{Abandon, Counts, Item, ListQuery, Page, Reference};
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};

use crate::{HeadState, bad_request, conflict, not_found, realms::Caller};

pub(crate) enum Scope<'a> {
    Session(&'a str),
    Own(&'a str),
    Project(&'a str),
}

/// Traverse only actual delegated children, never side chats, template roots
/// or cross-realm links. UNION also bounds corrupt ancestry cycles.
fn visible_sql(rooted: bool) -> String {
    // Keep the session seed a primary-key lookup even in a large realm. Walk
    // from each parent via sessions_by_parent, not vice versa.
    let seed = if rooted {
        "SELECT id FROM sessions WHERE realm=?1 AND id=?2"
    } else {
        "SELECT id FROM sessions WHERE realm=?1 AND ?2 IS NULL AND parent_id IS NULL AND parent_call_id IS NULL AND remote_template=''"
    };
    format!(
        "WITH RECURSIVE visible(id) AS ({seed} UNION SELECT s.id FROM visible p CROSS JOIN sessions s INDEXED BY sessions_by_parent \
         WHERE s.parent_id=p.id AND ?3 AND s.realm=?1 AND s.parent_call_id IS NOT NULL AND s.fork_seq IS NULL \
         AND s.remote_template='') SELECT id FROM visible"
    )
}

async fn visible_ids(tx: &mut SqliteConnection, realm: &str, root: Option<&str>, tree: bool) -> Result<HashSet<String>> {
    Ok(sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(visible_sql(root.is_some())))
        .bind(realm)
        .bind(root)
        .bind(tree)
        .fetch_all(tx)
        .await?
        .into_iter()
        .collect())
}

pub(crate) async fn list(st: &HeadState, caller: &Caller, scope: Scope<'_>, q: &ListQuery, now: i64) -> Result<Page> {
    let (realm, root, project, tree) = match scope {
        Scope::Session(id) | Scope::Own(id) => {
            let s = st.store.session(id).await?.filter(|s| caller.sees(&s.realm)).ok_or_else(|| not_found("no such session"))?;
            if s.incognito || s.parent_id.as_deref().is_some_and(|p| st.store.is_incognito(p)) {
                return Ok(Page { observed_at: now, ..Default::default() });
            }
            (s.realm, Some(id), None, matches!(scope, Scope::Session(_)))
        }
        Scope::Project(id) => (crate::projects::get(st, id, caller).await?.realm, None, Some(id), true),
    };
    let mut tx = st.store.pool().begin().await?;
    let page = read(st, &mut tx, &realm, root, project, tree, q, now, false).await?;
    tx.commit().await?;
    Ok(page.0)
}

// All counts and page entries come from the same authorized SQLite snapshot.
// The opaque cursor carries the complete ordering tuple, not an offset or an
// obligation id that might disappear between requests.
type Key = (bool, i64, i64, String);
// This SQL is shared verbatim by aggregation and keyset pagination. Values
// remain bound; no caller-controlled SQL is formatted into either statement.
const SCOPED: &str = "WITH scoped AS (SELECT o.*,disposition IS NULL AND state NOT IN ('acknowledged','abandoned') AS is_open,\
    disposition IS NULL AND state NOT IN ('acknowledged','abandoned') AND (escalation_level>0 OR deadline_at<=?4) IS TRUE AS stuck,\
    disposition IS NULL AND state NOT IN ('acknowledged','abandoned') AND (waiter_type='user' OR escalation_level>=3) AS needs_user,\
    CASE WHEN owner_session_id IN (SELECT value FROM json_each(?3)) THEN owner_session_id WHEN waiter_type='session' THEN waiter_id END AS group_session \
    FROM obligations o WHERE realm=?1 AND \
    ((?2 IS NOT NULL AND project_id=?2 AND (owner_session_id IN (SELECT value FROM json_each(?3)) \
      OR (waiter_type='session' AND waiter_id IN (SELECT value FROM json_each(?3))))) \
    OR (?2 IS NULL AND (owner_session_id IN (SELECT value FROM json_each(?3)) \
      OR (waiter_type='session' AND waiter_id IN (SELECT value FROM json_each(?3))))))) ";

#[allow(clippy::too_many_arguments)]
async fn read(
    st: &HeadState,
    tx: &mut SqliteConnection,
    realm: &str,
    root: Option<&str>,
    project: Option<&str>,
    tree: bool,
    q: &ListQuery,
    now: i64,
    snapshot: bool,
) -> Result<(Page, String)> {
    let cursor: Option<Key> =
        q.cursor.as_deref().map(serde_json::from_str).transpose().map_err(|_| bad_request("invalid obligations cursor"))?;
    let limit = if snapshot { usize::MAX } else { q.limit.unwrap_or(25).clamp(1, 100) as usize };
    let mut visible = visible_ids(tx, realm, root, tree).await?;
    visible.retain(|id| !st.store.is_incognito(id));
    let ids = serde_json::to_string(&visible)?;
    // Audited composition of static SQL only. Aggregate over the full scoped
    // relation without pulling historical subject payloads into head memory.
    let group_root = root.filter(|_| tree);
    let aggregates = sqlx::query(sqlx::AssertSqlSafe(format!("{SCOPED} SELECT CASE WHEN group_session!=?5 THEN group_session END AS child,\
        sum(is_open AND NOT stuck) AS pending,sum(stuck) AS stuck,sum(needs_user) AS needs_user,\
        sum(disposition IS 'unknown') AS unknown,sum(state='acknowledged' OR disposition IS 'superseded') AS finished,\
        coalesce(sum((SELECT count(*) FROM obligation_events e WHERE e.obligation_id=scoped.id AND e.stage IN ('start_stalled','report_stalled','phase_stalled'))),0) AS escalations,\
        coalesce(sum(max(delivery_attempts-1,0)),0) AS retries,coalesce(sum(state='abandoned'),0) AS abandoned,\
        count(started_at) AS started_samples,coalesce(sum(max(started_at-coalesce(start_eligible_at,created_at),0)),0) AS start_latency_ms,\
        coalesce(sum(finished_at IS NOT NULL AND acknowledged_at IS NOT NULL),0) AS receipt_samples,\
        coalesce(sum(max(acknowledged_at-finished_at,0)),0) AS receipt_latency_ms FROM scoped GROUP BY child")))
        .bind(realm).bind(project).bind(&ids).bind(now).bind(group_root).fetch_all(&mut *tx).await?;
    let mut page = Page { observed_at: now, ..Default::default() };
    for aggregate in aggregates {
        let number = |name| aggregate.get::<i64, _>(name).max(0) as u64;
        let counts = Counts {
            pending: number("pending"),
            stuck: number("stuck"),
            unknown: number("unknown"),
            finished: number("finished"),
            needs_user: number("needs_user"),
            escalations: number("escalations"),
            retries: number("retries"),
            abandoned: number("abandoned"),
            started_samples: number("started_samples"),
            start_latency_ms: number("start_latency_ms"),
            receipt_samples: number("receipt_samples"),
            receipt_latency_ms: number("receipt_latency_ms"),
        };
        if let Some(child) = aggregate.get::<Option<String>, _>("child") {
            page.children.insert(child, counts);
        } else {
            page.counts = counts;
        }
    }
    let (rank, due, since, id) = cursor.clone().unwrap_or_default();
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "{SCOPED} SELECT * FROM scoped WHERE (is_open OR (?5 AND disposition IS NOT 'unknown') OR (?12 AND disposition='unknown')) \
        AND (?6 OR (NOT stuck,coalesce(deadline_at,9223372036854775807),state_since,id)>(?7,?8,?9,?10)) \
        ORDER BY NOT stuck,coalesce(deadline_at,9223372036854775807),state_since,id LIMIT ?11"
    )))
    .bind(realm)
    .bind(project)
    .bind(&ids)
    .bind(now)
    .bind(q.history)
    .bind(cursor.is_none())
    .bind(rank)
    .bind(due)
    .bind(since)
    .bind(id)
    .bind(if snapshot { i64::MAX } else { limit as i64 + 1 })
    .bind(q.unknown)
    .fetch_all(&mut *tx)
    .await?;
    for row in rows {
        let owner: Option<String> = row.get("owner_session_id");
        let waiter_type: String = row.get("waiter_type");
        let waiter: String = row.get("waiter_id");
        let state: String = row.get::<Option<String>, _>("disposition").unwrap_or_else(|| row.get("state"));
        let open = row.get::<bool, _>("is_open");
        let due: Option<i64> = row.get("deadline_at");
        let stuck = row.get("stuck");
        let needs_user = row.get("needs_user");
        let hidden_owner = owner.as_ref().is_some_and(|id| !visible.contains(id));
        let owner = owner.filter(|id| visible.contains(id));
        let mut refs = Vec::new();
        if let Some(id) = &owner {
            refs.push(Reference { kind: "session".into(), id: id.clone(), version: None });
        }
        let waiter = match waiter_type.as_str() {
            "user" => Some("user".into()),
            "session" if visible.contains(&waiter) => Some(waiter),
            _ => None,
        };
        if waiter_type == "session"
            && let Some(id) = &waiter
        {
            refs.push(Reference { kind: "session".into(), id: id.clone(), version: None });
        }
        let subject: Value = serde_json::from_str(row.get("subject_refs"))?;
        let artifact = &subject["artifact"];
        if artifact["kind"] == "document"
            && let (Some(id), Some(version)) = (artifact["id"].as_str(), artifact["revision"].as_i64())
        {
            // Uses the ordinary document visibility and actual history-version
            // checks. A deleted/inaccessible artifact reveals neither id nor title.
            if crate::docs::read(st, realm, id, &c6_api::docs::DocRead { at: Some(version), view: "outline".into(), ..Default::default() })
                .await
                .is_ok()
            {
                refs.push(Reference { kind: "document".into(), id: id.into(), version: Some(version) });
            }
        }
        if artifact["kind"] == "output"
            && let (Some(id), Some(seq)) = (artifact["session_id"].as_str(), artifact["seq"].as_i64())
            && visible.contains(id)
            && seq > 0
        {
            let data: Option<Vec<u8>> = sqlx::query_scalar("SELECT data FROM events WHERE session_id=? AND seq=?")
                .bind(id)
                .bind(seq)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(data) = data {
                use prost::Message;
                if matches!(c6_proto::SessionEvent::decode(data.as_slice())?.kind, Some(c6_proto::session_event::Kind::Output(_))) {
                    refs.push(Reference { kind: "output".into(), id: id.into(), version: Some(seq) });
                }
            }
        }
        let since = row.get("state_since");
        let kind: String = row.get("kind");
        let next_step = match (kind.as_str(), state.as_str()) {
            (_, "unknown") => "No completion receipt survived",
            (_, "superseded") => "Continued in a newer task",
            (_, "acknowledged") => "Complete",
            (_, "abandoned") => "Closed by user",
            (_, "delivered") => "Waiting for acknowledgment",
            (_, "finished") => "Waiting for delivery",
            ("command", "created") if subject["action"] == "create" => "Waiting for the session to start",
            ("command", "created") => "Your message has not started yet",
            ("command", _) => "Waiting for the reply",
            ("subagent" | "report", _) => "Waiting for the agent’s report",
            ("decision", _) => "Waiting for a decision",
            ("handoff", "created") => "Waiting for someone to claim the handoff",
            ("subscription", _) => "Waiting for the event or timeout",
            _ => "Waiting for a result",
        }
        .to_owned();
        page.items.push(Item {
            child_session: row.get::<Option<String>, _>("group_session").filter(|s| group_root.is_some_and(|r| r != s)),
            next_step,
            id: row.get("id"),
            kind,
            owner,
            owner_role: if hidden_owner { None } else { row.get("owner_role") },
            waiter_type,
            waiter,
            stage: state.clone(),
            outcome: row.get("outcome"),
            state_since: since,
            age_ms: now.saturating_sub(since).max(0),
            due_at: due,
            stuck,
            needs_user,
            blocker: if open {
                Some(
                    match state.as_str() {
                        "created" => "start_evidence_missing",
                        "started" => "result_evidence_missing",
                        "finished" => "delivery_evidence_missing",
                        _ => "consumption_evidence_missing",
                    }
                    .into(),
                )
            } else {
                None
            },
            episode: row.get("episode"),
            revision: row.get("revision"),
            refs,
        });
    }
    if page.items.len() > limit {
        page.items.truncate(limit);
        let item = page.items.last().unwrap();
        page.next_cursor = Some(serde_json::to_string(&(!item.stuck, item.due_at.unwrap_or(i64::MAX), item.state_since, &item.id))?);
    }
    if let Some(root) = root.filter(|_| !snapshot) {
        let saved: Option<(String, String)> = sqlx::query_as("SELECT json_extract(subject_refs,'$.snapshot'),json_extract(subject_refs,'$.snapshot_scope') FROM obligations WHERE realm=? AND owner_session_id=? AND kind='status_tick' AND json_type(subject_refs,'$.snapshot')='text' AND json_type(subject_refs,'$.snapshot_scope')='array' ORDER BY created_at DESC,id DESC LIMIT 1")
            .bind(realm).bind(root).fetch_optional(&mut *tx).await?;
        if let Some((text, scope)) = saved {
            let saved: HashSet<String> = serde_json::from_str(&scope)?;
            // A historical rendered string must not bypass today's linked
            // target authorization after erase, realm move or tree change.
            if saved == visible {
                page.latest_snapshot = Some(text);
            }
        }
    }
    Ok((page, ids))
}

pub(crate) async fn snapshot(st: &HeadState, tx: &mut SqliteConnection, realm: &str, session: &str, now: i64) -> Result<(String, String)> {
    let (mut page, scope) = read(st, tx, realm, Some(session), None, true, &ListQuery::default(), now, true).await?;
    let Counts { pending, stuck, unknown, finished, needs_user, .. } = page.counts;
    let mut text = format!(
        "Obligation snapshot at {now} (head evidence): {stuck} stuck; {pending} pending; {unknown} unknown; {finished} finished; {needs_user} need user.\n"
    );
    for (child, c) in &page.children {
        text.push_str(&format!(
            "Child {child}: {} stuck; {} pending; {} unknown; {} finished.\n",
            c.stuck, c.pending, c.unknown, c.finished
        ));
    }
    page.items.sort_by_key(|item| (!item.stuck, item.state_since, item.id.clone()));
    for item in page.items.iter().take(10) {
        text.push_str(&format!(
            "{} {}: {}; owner {}; since {}; due {}; {}\n",
            item.id,
            item.kind,
            item.stage,
            item.owner.as_deref().unwrap_or("unassigned or unavailable"),
            item.state_since,
            item.due_at.map_or_else(|| "unbounded".into(), |d| d.to_string()),
            item.next_step
        ));
    }
    for item in page.items.iter().filter(|item| item.needs_user).take(5) {
        text.push_str(&format!(
            "Needs user: {} {}; since {}; due {}\n",
            item.id,
            item.kind,
            item.state_since,
            item.due_at.map_or_else(|| "unbounded".into(), |d| d.to_string())
        ));
    }
    text.push_str(
        "Queued is not started; delivered is not consumed. This snapshot grants no retry, cancellation or abandonment authority.",
    );
    Ok((text, scope))
}

pub(crate) async fn abandon(st: &HeadState, caller: &Caller, id: &str, request: &Abandon, now: i64) -> Result<()> {
    ensure!(caller.human_origin(st.auth.required), crate::forbidden("only the user may abandon an obligation"));
    let reason = request.reason.trim();
    ensure!(
        !reason.is_empty() && reason.len() <= 4000 && request.expected_revision > 0,
        bad_request("a reason and current expected_revision are required")
    );
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let realm = sqlx::query_scalar::<_, String>("SELECT realm FROM obligations WHERE id=?")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .filter(|r| caller.sees(r))
        .ok_or_else(|| not_found("no such obligation"))?;
    let changed = sqlx::query("UPDATE obligations SET state='abandoned',abandoned_at=?,state_since=?,next_action_at=NULL,deadline_at=NULL,revision=revision+1 WHERE id=? AND realm=? AND revision=? AND disposition IS NULL AND state NOT IN ('acknowledged','abandoned')")
        .bind(now).bind(now).bind(id).bind(&realm).bind(request.expected_revision).execute(&mut *tx).await?.rows_affected();
    ensure!(changed == 1, conflict("obligation changed or is already closed"));
    sqlx::query("INSERT INTO obligation_events VALUES(?,?,'abandoned',?,?)")
        .bind(id)
        .bind(format!("user:abandon:{}", request.expected_revision))
        .bind(now)
        .bind(json!({"actor":"user","reason":reason,"expected_revision":request.expected_revision}).to_string())
        .execute(&mut *tx)
        .await?;
    // Stop this obligation's dispatcher/reminders, not the underlying work or
    // any command already admitted to the source/destination queue.
    tx.commit().await?;
    st.registry.bump();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn session(st: &HeadState, id: &str, realm: &str, parent: Option<&str>, delegated: bool) {
        sqlx::query("INSERT INTO sessions(id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm,parent_id,parent_call_id) VALUES(?,'','Fixture','','cc','opus','idle',1,1,?,?,?)")
            .bind(id).bind(realm).bind(parent).bind(delegated.then_some("call")).execute(st.store.pool()).await.unwrap();
    }

    async fn promise(st: &HeadState, id: &str, owner: &str, realm: &str, due: Option<i64>) {
        sqlx::query("INSERT INTO obligations(id,realm,kind,idempotency_key,owner_session_id,owner_epoch,waiter_type,waiter_id,subject_refs,created_at,state_since,deadline_at,budget_basis) VALUES(?,?,'handoff',?,?,0,'session',?,'{}',10,20,?,'work')")
            .bind(id).bind(realm).bind(id).bind(owner).bind(owner).bind(due).execute(st.store.pool()).await.unwrap();
    }

    #[tokio::test]
    async fn visible_tree_walk_uses_parent_index() {
        crate::store::tests::assert_parent_walk_plan(&visible_sql(true), &[Some("fixture"), Some("root"), Some("1")]).await;
        crate::store::tests::assert_parent_walk_plan(&visible_sql(false), &[Some("fixture"), None, Some("1")]).await;
    }

    #[tokio::test]
    async fn reads_authorize_before_counts_page_stably_and_redact_deleted_or_hidden_refs() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        session(st, "child", "home", Some("session"), true).await;
        session(st, "side", "home", Some("session"), false).await;
        session(st, "template", "home", Some("session"), true).await;
        sqlx::query("UPDATE sessions SET remote_template='external' WHERE id='template'").execute(st.store.pool()).await.unwrap();
        session(st, "foreign", "other", Some("session"), true).await;
        for (id, owner, realm, due) in [
            ("a", "session", "home", Some(40)),
            ("b", "child", "home", Some(30)),
            ("c", "side", "home", Some(1)),
            ("d", "foreign", "other", Some(1)),
            ("e", "template", "home", Some(1)),
        ] {
            promise(st, id, owner, realm, due).await;
        }
        let refs = json!({"artifact":{"kind":"document","id":"deleted-secret-document","revision":1},"summary":"private raw text","target":"hidden-child","provider_error":"do not serialize"});
        sqlx::query("UPDATE obligations SET subject_refs=? WHERE id='a'").bind(refs.to_string()).execute(st.store.pool()).await.unwrap();
        let caller = Caller::in_realm("home");
        let q = ListQuery { limit: Some(1), ..Default::default() };
        let first = list(st, &caller, Scope::Session("session"), &q, 50).await.unwrap();
        assert_eq!((first.counts.pending, first.counts.stuck), (0, 1));
        assert_eq!(first.children["child"].stuck, 1);
        assert_eq!(first.items[0].child_session.as_deref(), Some("child"));
        assert_eq!(first.items[0].id, "b");
        let next = list(st, &caller, Scope::Session("session"), &ListQuery { cursor: first.next_cursor, ..q }, 50).await.unwrap();
        assert_eq!(next.items[0].id, "a");
        assert_eq!(next.children["child"].stuck, 1, "counts do not follow the page cursor");
        assert!(next.next_cursor.is_none());
        let text = serde_json::to_string(&next).unwrap();
        for secret in ["deleted-secret-document", "private raw text", "hidden-child", "do not serialize"] {
            assert!(!text.contains(secret));
        }
        let own = list(st, &caller, Scope::Own("session"), &ListQuery::default(), 50).await.unwrap();
        assert_eq!(own.counts.stuck, 1, "bound tool cannot traverse even delegated children");
        assert!(own.children.is_empty());
        assert!(list(st, &Caller::in_realm("other"), Scope::Session("session"), &ListQuery::default(), 50).await.is_err());
        assert!(
            list(st, &caller, Scope::Own("session"), &ListQuery { cursor: Some("bad".into()), ..Default::default() }, 50).await.is_err()
        );
        sqlx::query(
            "UPDATE obligations SET state='acknowledged',started_at=25,finished_at=30,acknowledged_at=40,delivery_attempts=3 WHERE id='b'",
        )
        .execute(st.store.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO obligation_events VALUES('b','fixture:escalation','phase_stalled',29,'created')")
            .execute(st.store.pool())
            .await
            .unwrap();
        let totals = list(st, &caller, Scope::Session("session"), &ListQuery::default(), 50).await.unwrap();
        assert_eq!(totals.counts.stuck, 1);
        let child = &totals.children["child"];
        assert_eq!((child.pending, child.stuck, child.finished), (0, 0, 1));
        assert_eq!((child.escalations, child.retries), (1, 2), "scorecard retains past episodes even after closure");
        assert_eq!((child.started_samples, child.start_latency_ms), (1, 15));
        assert_eq!((child.receipt_samples, child.receipt_latency_ms), (1, 10));
        sqlx::query("UPDATE obligations SET disposition='unknown' WHERE id='a'").execute(st.store.pool()).await.unwrap();
        let hidden = list(st, &caller, Scope::Session("session"), &ListQuery::default(), 50).await.unwrap();
        assert_eq!((hidden.counts.unknown, hidden.counts.stuck, hidden.counts.pending), (1, 0, 0));
        assert!(hidden.items.is_empty());
        let shown = list(st, &caller, Scope::Session("session"), &ListQuery { unknown: true, ..Default::default() }, 50).await.unwrap();
        assert_eq!(shown.items[0].stage, "unknown");
    }

    #[tokio::test]
    async fn project_scope_uses_captured_project_and_authorized_owners_not_hidden_counts() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        let caller = Caller::in_realm("home");
        let project =
            crate::projects::create(st, &caller, &c6_api::projects::ProjectNew { title: "Fixture".into(), ..Default::default() }, "you")
                .await
                .unwrap();
        session(st, "side", "home", Some("session"), false).await;
        promise(st, "visible", "session", "home", None).await;
        promise(st, "hidden", "side", "home", None).await;
        promise(st, "not-captured", "session", "home", None).await;
        sqlx::query("UPDATE obligations SET project_id=? WHERE id IN ('visible','hidden')")
            .bind(&project.id)
            .execute(st.store.pool())
            .await
            .unwrap();
        let page = list(st, &caller, Scope::Project(&project.id), &ListQuery::default(), 50).await.unwrap();
        assert_eq!(page.counts.pending, 1);
        assert_eq!(page.items[0].id, "visible");
        assert!(list(st, &Caller::in_realm("other"), Scope::Project(&project.id), &ListQuery::default(), 50).await.is_err());
    }

    #[tokio::test]
    async fn snapshot_is_native_publication_survives_reopen_and_is_hidden_after_scope_changes() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        session(st, "child", "home", Some("session"), true).await;
        promise(st, "blocked", "child", "home", Some(30)).await;
        sqlx::query("UPDATE obligations SET waiter_type='user',waiter_id='user' WHERE id='blocked'")
            .execute(st.store.pool())
            .await
            .unwrap();
        let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
        let (text, scope) = snapshot(st, &mut tx, "home", "session", 50).await.unwrap();
        assert!(text.contains("Child child: 1 stuck; 0 pending"));
        assert!(text.contains("blocked handoff: created; owner child; since 20; due 30"));
        assert!(text.contains("Needs user: blocked handoff; since 20; due 30"));
        super::super::ticks::register(&mut tx, "session", "tick", 50).await.unwrap();
        super::super::ticks::publish(&mut tx, "session", "tick", &text, &scope, 50).await.unwrap();
        super::super::ticks::publish(&mut tx, "session", "tick", "a replay cannot rewrite published evidence", &scope, 60).await.unwrap();
        tx.commit().await.unwrap();
        let caller = Caller::in_realm("home");
        let page = list(st, &caller, Scope::Session("session"), &ListQuery::default(), 60).await.unwrap();
        assert_eq!(page.latest_snapshot.as_deref(), Some(text.as_str()));
        assert_eq!(page.counts.pending, 0, "published tick is closed without model output");
        assert_eq!(page.children["child"].stuck, 1);
        let native: (String, bool, bool) =
            sqlx::query_as("SELECT state,started_at IS NULL,acknowledged_at=50 FROM obligations WHERE idempotency_key='tick'")
                .fetch_one(st.store.pool())
                .await
                .unwrap();
        assert_eq!(native, ("acknowledged".into(), true, true));
        assert!(
            list(st, &caller, Scope::Own("session"), &ListQuery::default(), 60).await.unwrap().latest_snapshot.is_none(),
            "own-only tools cannot see a tree snapshot"
        );
        // The publication is durable, not a cache belonging to this reader.
        let reopened = crate::store::Store::open(&st.data_dir.join("c6h.db")).await.unwrap();
        let persisted: String =
            sqlx::query_scalar("SELECT json_extract(subject_refs,'$.snapshot') FROM obligations WHERE idempotency_key='tick'")
                .fetch_one(reopened.pool())
                .await
                .unwrap();
        assert_eq!(persisted, text);
        reopened.pool().close().await;
        sqlx::query("UPDATE sessions SET realm='other' WHERE id='child'").execute(st.store.pool()).await.unwrap();
        let moved = list(st, &caller, Scope::Session("session"), &ListQuery::default(), 70).await.unwrap();
        assert!(moved.latest_snapshot.is_none(), "stored rendered strings cannot bypass current visibility");
        assert_eq!(moved.counts.pending, 0);
    }

    #[tokio::test]
    async fn actual_artifact_versions_are_linked_then_redacted_after_delete_and_incognito_never_persists() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        promise(st, "artifact", "session", "home", None).await;
        let (doc, _) = crate::docs::create(
            st,
            "home",
            &c6_api::docs::DocNew { title: "Fixture artifact".into(), markdown: "Synthetic".into(), ..Default::default() },
            "you",
        )
        .await
        .unwrap();
        sqlx::query("UPDATE obligations SET subject_refs=? WHERE id='artifact'")
            .bind(json!({"artifact":{"kind":"document","id":doc.summary.id,"revision":1}}).to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        let caller = Caller::in_realm("home");
        let page = list(st, &caller, Scope::Own("session"), &ListQuery::default(), 50).await.unwrap();
        assert!(page.items[0].refs.iter().any(|r| r.kind == "document" && r.id == doc.summary.id && r.version == Some(1)));
        let db = crate::docs::pool(st, "home").await.unwrap();
        sqlx::query("UPDATE docs SET deleted_at=50 WHERE id=?").bind(&doc.summary.id).execute(&db).await.unwrap();
        let page = list(st, &caller, Scope::Own("session"), &ListQuery::default(), 50).await.unwrap();
        assert!(!serde_json::to_string(&page).unwrap().contains(&doc.summary.id));
        use prost::Message;
        let event = c6_proto::SessionEvent {
            seq: 1,
            ts_ms: 10,
            kind: Some(c6_proto::session_event::Kind::Output(c6_proto::Output { name: "fixture.txt".into(), ..Default::default() })),
        };
        sqlx::query("INSERT INTO events(session_id,seq,ts,data) VALUES('session',1,10,?)")
            .bind(event.encode_to_vec())
            .execute(st.store.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE obligations SET subject_refs=? WHERE id='artifact'")
            .bind(json!({"artifact":{"kind":"output","session_id":"session","seq":1}}).to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        let page = list(st, &caller, Scope::Own("session"), &ListQuery::default(), 50).await.unwrap();
        assert!(page.items[0].refs.iter().any(|r| r.kind == "output" && r.id == "session" && r.version == Some(1)));
        sqlx::query("DELETE FROM events WHERE session_id='session' AND seq=1").execute(st.store.pool()).await.unwrap();
        let page = list(st, &caller, Scope::Own("session"), &ListQuery::default(), 50).await.unwrap();
        assert!(!page.items[0].refs.iter().any(|r| r.kind == "output"));
        let mut private = st.store.session("session").await.unwrap().unwrap();
        private.id = "private".into();
        private.incognito = true;
        st.store.incognito.insert(private);
        let before: i64 = sqlx::query_scalar("SELECT count(*) FROM obligations").fetch_one(st.store.pool()).await.unwrap();
        let page = list(st, &caller, Scope::Own("private"), &ListQuery::default(), 50).await.unwrap();
        assert_eq!(page.counts.pending, 0);
        assert!(page.items.is_empty());
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM obligations").fetch_one(st.store.pool()).await.unwrap();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn rpc_binds_worker_and_actual_child_while_http_enforces_realm_and_human_only_abandonment() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        let worker = c6_core::WorkerId::new();
        session(st, "child", "home", Some("session"), true).await;
        sqlx::query("UPDATE sessions SET worker_id=? WHERE id IN ('session','child')")
            .bind(worker.to_string())
            .execute(st.store.pool())
            .await
            .unwrap();
        promise(st, "parent-promise", "session", "home", None).await;
        promise(st, "child-promise", "child", "home", None).await;
        let value = crate::fabric::handle(st, worker, "session.obligations_list", json!({"session_id":"child"})).await.unwrap();
        assert_eq!(value["counts"]["pending"], 1);
        assert_eq!(value["items"][0]["id"], "child-promise");
        assert!(
            crate::fabric::handle(st, c6_core::WorkerId::new(), "session.obligations_list", json!({"session_id":"child"})).await.is_err()
        );
        assert!(crate::fabric::handle(st, worker, "session.obligations_list", json!({"session_id":"child","id":"session"})).await.is_err());
        let app = crate::api::router(st.clone());
        let request = |method, path, body: &str, caller| {
            let mut req = Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap();
            req.extensions_mut().insert(crate::assistant::InternalCall { caller });
            req
        };
        let caller = Caller::in_realm("home");
        let response = app.clone().oneshot(request("GET", "/api/v1/sessions/session/obligations", "", caller.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value = serde_json::from_slice(&to_bytes(response.into_body(), 100000).await.unwrap()).unwrap();
        assert_eq!(value["counts"]["pending"], 1);
        assert_eq!(value["children"]["child"]["pending"], 1);
        let response =
            app.clone().oneshot(request("GET", "/api/v1/sessions/session/obligations", "", Caller::in_realm("other"))).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let path = "/api/v1/obligations/parent-promise/abandon";
        let body = r#"{"expected_revision":1,"reason":"User no longer needs this promise"}"#;
        let response = app.clone().oneshot(request("POST", path, body, caller.clone())).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let user = Caller { browser: true, authenticated_browser: true, ..caller };
        let response = app.oneshot(request("POST", path, body, user)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn user_abandonment_is_cas_audited_not_a_receipt_or_cancellation_and_history_is_opt_in() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        st.shutdown.cancel();
        promise(st, "abandon-me", "session", "home", Some(30)).await;
        let caller = Caller::in_realm("home");
        let user = Caller { browser: true, authenticated_browser: true, ..caller.clone() };
        let req = Abandon { expected_revision: 1, reason: "No longer required".into() };
        assert!(abandon(st, &caller, "abandon-me", &req, 50).await.is_err(), "tokens and agents are not the user");
        assert!(abandon(st, &Caller { realm: Some("other".into()), ..user.clone() }, "abandon-me", &req, 50).await.is_err());
        assert!(abandon(st, &user, "abandon-me", &Abandon { expected_revision: 2, ..req.clone() }, 50).await.is_err());
        let before: Vec<(String, String, Vec<u8>)> =
            sqlx::query_as("SELECT id,state,data FROM commands ORDER BY id").fetch_all(st.store.pool()).await.unwrap();
        abandon(st, &user, "abandon-me", &req, 50).await.unwrap();
        assert!(abandon(st, &user, "abandon-me", &req, 51).await.is_err());
        let after: Vec<(String, String, Vec<u8>)> =
            sqlx::query_as("SELECT id,state,data FROM commands ORDER BY id").fetch_all(st.store.pool()).await.unwrap();
        assert_eq!(before, after);
        let stamps: (bool, bool, bool, bool, bool) = sqlx::query_as("SELECT started_at IS NULL,finished_at IS NULL,delivered_at IS NULL,acknowledged_at IS NULL,next_action_at IS NULL FROM obligations WHERE id='abandon-me'").fetch_one(st.store.pool()).await.unwrap();
        assert_eq!(stamps, (true, true, true, true, true));
        let audit: String = sqlx::query_scalar(
            "SELECT evidence_ref FROM obligation_events WHERE obligation_id='abandon-me' AND source_event='user:abandon:1'",
        )
        .fetch_one(st.store.pool())
        .await
        .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&audit).unwrap()["reason"], req.reason);
        let open = list(st, &caller, Scope::Own("session"), &ListQuery::default(), 60).await.unwrap();
        assert!(open.items.is_empty());
        assert_eq!(open.counts.abandoned, 1);
        let history = list(st, &caller, Scope::Own("session"), &ListQuery { history: true, ..Default::default() }, 60).await.unwrap();
        assert_eq!(history.items[0].stage, "abandoned");
    }
}
