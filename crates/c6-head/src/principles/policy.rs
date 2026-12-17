//! Scope resolution, bounded deterministic selection and session-bound recall.
//! No model decides membership; reads and acknowledgment use the same predicate.
use crate::{HeadState, bad_request, conflict, forbidden, store::SessionRow};
use c6_api::principles::{Policy, PolicyRule, Proposal, Recall, RecallOutcome, RecallReceipt, RuleRef};
use c6_core::now_ms;
use prost::Message;
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};
use std::collections::BTreeSet;

#[derive(Default, serde::Serialize)]
pub(super) struct Context {
    sessions: BTreeSet<String>,
    pub(super) works: BTreeSet<String>,
    pub(super) projects: BTreeSet<String>,
    refs: BTreeSet<String>,
    role: String,
    product: Option<String>,
}

fn private_subject<'a>(st: &HeadState, row: &'a SessionRow) -> (std::borrow::Cow<'a, SessionRow>, Option<String>) {
    if !row.incognito {
        return (std::borrow::Cow::Borrowed(row), None);
    }
    let mut subject = row.clone();
    let mut seen = BTreeSet::from([row.id.clone()]);
    // Private descendants have no SQLite rows. Walk only their memory-only,
    // same-realm chain before resolving the first durable ancestor in SQL.
    while let Some(parent) = subject.parent_id.as_deref().and_then(|id| st.store.incognito.get(id)) {
        if parent.realm != row.realm || !seen.insert(parent.id) {
            subject.parent_id = None;
            break;
        }
        subject.parent_id = parent.parent_id;
    }
    (std::borrow::Cow::Owned(subject), st.store.incognito.topology_role(&row.id))
}

pub(super) async fn product_project(db: &mut SqliteConnection, realm: &str) -> anyhow::Result<Option<String>> {
    // Reuse the existing human-only, realm-scoped designation setting.
    let value: Option<String> =
        sqlx::query_scalar("SELECT coalesce((SELECT value FROM settings WHERE key=?),(SELECT value FROM settings WHERE key='principles'))")
            .bind(format!("principles@{realm}"))
            .fetch_one(db)
            .await?;
    Ok(value.and_then(|v| serde_json::from_str::<Value>(&v).ok()).and_then(|v| v["product_project"].as_str().map(str::to_owned)))
}

pub(super) async fn context(db: &mut SqliteConnection, row: &SessionRow, project: Option<&str>) -> anyhow::Result<Context> {
    let mut c = Context { role: row.agent.clone(), ..Default::default() };
    if let Some(data) = sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM events WHERE session_id=? ORDER BY seq LIMIT 1")
        .bind(&row.id)
        .fetch_optional(&mut *db)
        .await?
        && let Some(c6_proto::session_event::Kind::Started(started)) = c6_proto::SessionEvent::decode(data.as_slice())?.kind
        && !started.topology_role.is_empty()
    {
        c.role = started.topology_role;
    }
    if let Some(data) = sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM commands WHERE session_id=? ORDER BY seq LIMIT 1")
        .bind(&row.id)
        .fetch_optional(&mut *db)
        .await?
        && let Some(c6_proto::session_command::Kind::Create(spec)) = c6_proto::decode_stored_command(&data)?.kind
        && let Some(role) = spec.topology_role_json.as_deref().map(serde_json::from_str::<c6_api::topology::Role>).transpose()?
    {
        c.role = role.name;
    }
    c.refs.extend(row.all_labels());
    c.sessions = sqlx::query_scalar::<_, String>(
        "WITH RECURSIVE ancestry(id,parent_id) AS (SELECT id,parent_id FROM sessions WHERE (id=?1 OR id=?3) AND realm=?2 \
         UNION SELECT s.id,s.parent_id FROM sessions s JOIN ancestry a ON s.id=a.parent_id WHERE s.realm=?2) SELECT id FROM ancestry",
    )
    .bind(&row.id)
    .bind(&row.realm)
    .bind(row.incognito.then_some(row.parent_id.as_deref()).flatten())
    .fetch_all(&mut *db)
    .await?
    .into_iter()
    .collect();
    // Private rows are memory-only and therefore absent from the durable table.
    c.sessions.insert(row.id.clone());
    for id in &c.sessions {
        let works: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT r.id,json_extract(r.fields,'$.project') FROM records r,json_each(r.fields,'$.attached') a \
             WHERE r.collection='work' AND r.realm=? AND json_extract(a.value,'$.ref')=?",
        )
        .bind(&row.realm)
        .bind(format!("session:{id}"))
        .fetch_all(&mut *db)
        .await?;
        for (work, project) in works {
            c.works.insert(work);
            c.projects.extend(project.filter(|p| !p.is_empty()));
        }
        c.projects.extend(
            sqlx::query_scalar::<_, String>(
                "SELECT r.id FROM records r,json_each(r.fields,'$.sessions') s WHERE r.collection='projects' AND r.realm=? \
             AND json_extract(s.value,'$.session')=?",
            )
            .bind(&row.realm)
            .bind(id)
            .fetch_all(&mut *db)
            .await?,
        );
    }
    c.projects.extend(project.map(str::to_owned));
    // Verify even indirect work/project references, never trust free-form labels.
    let mut verified = BTreeSet::new();
    for id in &c.projects {
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM records WHERE collection='projects' AND id=? AND realm=?)")
            .bind(id)
            .bind(&row.realm)
            .fetch_one(&mut *db)
            .await?;
        if exists {
            verified.insert(id.clone());
        }
    }
    c.projects = verified;
    c.refs.insert(format!("session:{}", row.id));
    c.refs.extend(c.works.iter().map(|id| format!("work:{id}")));
    c.refs.extend(c.projects.iter().map(|id| format!("project:{id}")));
    c.product = product_project(db, &row.realm).await?;
    Ok(c)
}

pub(super) fn applies(p: &Proposal, row: &SessionRow, c: &Context) -> bool {
    let scope = match p.scope.as_str() {
        "session" => p.scope_ref == row.id,
        "work" => c.works.contains(&p.scope_ref),
        "project" => c.projects.contains(&p.scope_ref),
        "carbon6" => c.product.as_deref() == Some(&p.scope_ref) && c.projects.contains(&p.scope_ref),
        "all_agents" => p.scope_ref == row.realm,
        _ => false,
    };
    let a = &p.applicability;
    scope
        && (a.includes.is_empty() || a.includes.iter().any(|r| c.refs.contains(r)))
        && !a.excludes.iter().any(|r| c.refs.contains(r))
        && (a.roles.is_empty() || a.roles.contains(&c.role))
        && a.labels.iter().all(|r| c.refs.contains(r))
}

pub(super) async fn rules(db: &mut SqliteConnection, row: &SessionRow, c: &Context) -> anyhow::Result<(i64, Vec<PolicyRule>)> {
    let revision = sqlx::query_scalar("SELECT coalesce(max(revision),0) FROM principle_history WHERE realm=?")
        .bind(&row.realm)
        .fetch_one(&mut *db)
        .await?;
    let rows = sqlx::query("SELECT id,version,payload FROM principles WHERE realm=? AND state='active' ORDER BY id,version")
        .bind(&row.realm)
        .fetch_all(&mut *db)
        .await?;
    let mut rules = Vec::new();
    for r in rows {
        let rule: Proposal = serde_json::from_str(r.get("payload"))?;
        if applies(&rule, row, c) {
            rules.push(PolicyRule { reference: RuleRef { id: r.get("id"), version: r.get("version") }, rule });
        }
    }
    Ok((revision, rules))
}

fn words(s: &str) -> BTreeSet<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

fn select(revision: i64, mut rules: Vec<PolicyRule>, recalls: Vec<Recall>, row: &SessionRow) -> anyhow::Result<Policy> {
    let terms = words(&format!("{} {} {}", row.title, row.agent, row.all_labels().join(" ")));
    let forced = |r: &PolicyRule| recalls.iter().any(|x| x.reference == r.reference);
    let pinned = |r: &PolicyRule| r.rule.pinned || r.rule.severity == "blocking" || forced(r);
    rules.sort_by_key(|r| {
        (!pinned(r), std::cmp::Reverse(words(&r.rule.statement).intersection(&terms).count()), r.reference.id.clone(), r.reference.version)
    });
    let total = rules.len();
    let mut out = Policy { revision, recalls, ..Default::default() };
    let mut bytes = 0;
    for rule in rules {
        let size = serde_json::to_vec(&rule)?.len();
        if out.rules.len() == 32 || bytes + size > 8000 {
            out.pinned_overflow |=
                rule.rule.pinned || rule.rule.severity == "blocking" || out.recalls.iter().any(|r| r.reference == rule.reference);
            continue;
        }
        bytes += size;
        out.rules.push(rule);
    }
    out.omitted = total - out.rules.len();
    out.digest = c6_core::sha256_hex(&serde_json::to_vec(&out)?);
    Ok(out)
}

/// Capture recipients in the accepting transaction. Session-scoped rules never
/// fan out to a child; work/project scope follows verified same-realm ancestry.
pub(super) async fn accepted(db: &mut SqliteConnection, realm: &str, rule: &RuleRef, p: &Proposal, now: i64) -> anyhow::Result<()> {
    let mut after = String::new();
    loop {
        // Keep the recipient snapshot atomic with acceptance, but bound each
        // materialized page. Imported and head-assistant rows cannot act on it.
        let rows: Vec<SessionRow> = sqlx::query_as(
            "SELECT * FROM sessions WHERE realm=? AND archived=0 AND observed=0 AND status!='failed' AND id>? AND id NOT IN (SELECT session_id FROM principle_scan_sessions) ORDER BY id LIMIT 128",
        )
        .bind(realm)
        .bind(&after)
        .fetch_all(&mut *db)
        .await?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            after.clone_from(&row.id);
            if row.all_labels().iter().any(|label| label == "assistant") {
                continue;
            }
            let c = context(db, &row, None).await?;
            if applies(p, &row, &c) {
                let version = format!("{}@{}", rule.id, rule.version);
                crate::obligations::create_principle_recall(db, realm, &version, &row.id, &format!("principle:{version}"), now).await?;
            }
        }
    }
    Ok(())
}

pub(super) async fn cancel(db: &mut SqliteConnection, realm: &str, rule: &RuleRef, now: i64) -> anyhow::Result<()> {
    sqlx::query("UPDATE obligations SET state='abandoned',outcome='obsolete_policy',abandoned_at=?,state_since=?,deadline_at=NULL,revision=revision+1 \
        WHERE realm=? AND kind='principle_recall' AND json_extract(subject_refs,'$.principle_version')=? AND state NOT IN ('acknowledged','abandoned')")
        .bind(now).bind(now).bind(realm).bind(format!("{}@{}", rule.id, rule.version)).execute(&mut *db).await?;
    super::scans::cancel(db, realm, rule, now).await?;
    Ok(())
}

pub(crate) async fn snapshot(st: &HeadState, row: &SessionRow, project: Option<&str>, role: Option<&str>) -> anyhow::Result<String> {
    let (subject, private_role) = private_subject(st, row);
    let mut db = st.store.pool.begin_with(if row.incognito { "BEGIN" } else { "BEGIN IMMEDIATE" }).await?;
    let mut c = context(&mut db, &subject, project).await?;
    if let Some(role) = private_role {
        c.role = role;
    }
    if let Some(role) = role.map(serde_json::from_str::<c6_api::topology::Role>).transpose()? {
        c.role = role.name;
    }
    let (revision, rules) = rules(&mut db, row, &c).await?;
    let mut recalls = Vec::new();
    if !row.incognito {
        let pending = sqlx::query("SELECT id,owner_epoch,json_extract(subject_refs,'$.principle_version') AS version FROM obligations \
            WHERE realm=? AND owner_session_id=? AND kind='principle_recall' AND state NOT IN ('acknowledged','abandoned') ORDER BY created_at,id")
            .bind(&row.realm).bind(&row.id).fetch_all(&mut *db).await?;
        for pending in pending {
            let version: String = pending.get("version");
            let id: String = pending.get("id");
            let active = rules.iter().find(|r| format!("{}@{}", r.reference.id, r.reference.version) == version);
            if let Some(active) = active {
                // Ownership moves do not create receipts; the new owner must confirm.
                sqlx::query("UPDATE obligations SET owner_epoch=? WHERE id=? AND owner_epoch!=?")
                    .bind(row.ownership_epoch)
                    .bind(&id)
                    .bind(row.ownership_epoch)
                    .execute(&mut *db)
                    .await?;
                recalls.push(Recall { obligation_id: id, reference: active.reference.clone(), epoch: row.ownership_epoch });
            } else {
                sqlx::query("UPDATE obligations SET state='abandoned',outcome='out_of_scope',abandoned_at=?,deadline_at=NULL,revision=revision+1 WHERE id=?")
                    .bind(now_ms()).bind(&id).execute(&mut *db).await?;
            }
        }
    }
    let policy = select(revision, rules, recalls, row)?;
    db.commit().await?;
    Ok(serde_json::to_string(&policy)?)
}

pub(crate) async fn session_call(st: &HeadState, row: &SessionRow, method: &str, args: &Value) -> anyhow::Result<Value> {
    if method == "principles_in_scope" {
        let (subject, private_role) = private_subject(st, row);
        let mut db = st.store.pool.begin().await?;
        let mut c = context(&mut db, &subject, None).await?;
        if let Some(role) = private_role {
            c.role = role;
        }
        let (revision, rules) = rules(&mut db, row, &c).await?;
        // Bind pagination to both policy history and effective membership. A
        // changed scope or rule requires restarting rather than mixing pages.
        let digest = c6_core::sha256_hex(&serde_json::to_vec(&rules)?);
        let after = if let Some(cursor) = args["cursor"].as_str().filter(|s| !s.is_empty()) {
            let (prior_revision, prior_digest, after): (i64, String, String) =
                serde_json::from_str(cursor).map_err(|_| bad_request("invalid policy cursor"))?;
            if prior_revision != revision || prior_digest != digest {
                return Err(conflict("policy or membership changed; restart principles_in_scope without a cursor"));
            }
            after
        } else {
            String::new()
        };
        let mut page: Vec<_> = rules.into_iter().filter(|r| r.reference.id > after).take(51).collect();
        let next = if page.len() > 50 {
            page.pop();
            page.last().map(|r| serde_json::to_string(&(revision, &digest, &r.reference.id))).transpose()?
        } else {
            None
        };
        return Ok(json!({"revision":revision,"digest":digest,"rules":page,"cursor":next}));
    }
    if row.incognito {
        return Err(forbidden("private sessions cannot create principle receipts"));
    }
    let mut args = args.clone();
    if let Some(args) = args.as_object_mut() {
        args.remove("session_id");
    }
    let receipt: RecallReceipt = serde_json::from_value(args)?;
    if receipt.epoch != row.ownership_epoch
        || receipt.detail.trim().is_empty()
        || receipt.detail.len() > 8000
        || receipt.evidence_refs.is_empty()
        || receipt.evidence_refs.iter().any(|r| r.trim().is_empty() || r.len() > 2000)
        || receipt.evidence_refs.len() > 32
    {
        return Err(bad_request("recall requires current epoch, explanation and bounded evidence references"));
    }
    // Journal ingestion writes concurrently with this tool. Reserve the writer
    // before reading, rather than upgrading an already stale read snapshot.
    let mut db = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let c = context(&mut db, row, None).await?;
    let (_, rules) = rules(&mut db, row, &c).await?;
    let r = RuleRef { id: receipt.principle_id.clone(), version: receipt.version };
    if !rules.iter().any(|p| p.reference == r) {
        return Err(conflict("principle is no longer active or in scope"));
    }
    let version = format!("{}@{}", r.id, r.version);
    let obligation = crate::obligations::principle_recall(&mut db, &row.realm, &version, &row.id)
        .await?
        .filter(|o| o.id == receipt.obligation_id && o.owner_epoch == receipt.epoch && o.state != "abandoned")
        .ok_or_else(|| forbidden("no matching recall for this session and epoch"))?;
    let payload = serde_json::to_string(&receipt)?;
    if let Some((id, prior)) =
        sqlx::query_as::<_, (String, String)>("SELECT id,payload FROM principle_receipts WHERE realm=? AND obligation_id=?")
            .bind(&row.realm)
            .bind(&obligation.id)
            .fetch_optional(&mut *db)
            .await?
    {
        if prior != payload {
            return Err(conflict("receipt already recorded; changed evidence needs a new attempt"));
        }
        return Ok(json!({"id":id,"replayed":true}));
    }
    let delivered: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM principle_deliveries WHERE obligation_id=? AND epoch=?)")
        .bind(&obligation.id)
        .bind(receipt.epoch)
        .fetch_one(&mut *db)
        .await?;
    if !delivered {
        return Err(conflict("policy is not yet confirmed at the worker's quiet boundary; retry after delivery"));
    }
    let id = uuid::Uuid::now_v7().to_string();
    let now = now_ms();
    let card = if receipt.outcome == RecallOutcome::Conflicts {
        Some(sqlx::query_scalar::<_,i64>("INSERT INTO decisions(kind,title,document,context,source,priority,grp,created_at,updated_at,realm,options,form,default_answer,ref) \
            VALUES('question','Resolve a principle conflict',?,?,'principle_receipt','normal','principle_conflict',?,?,?,'[]','[]','',?) RETURNING id")
            .bind(&receipt.detail).bind(json!({"session":row.id,"principle":r,"receipt":id,"evidence_refs":receipt.evidence_refs}).to_string())
            .bind(now).bind(now).bind(&row.realm).bind(format!("principle-conflict:{}",obligation.id)).fetch_one(&mut *db).await?)
    } else {
        None
    };
    sqlx::query("INSERT INTO principle_receipts(id,realm,obligation_id,actor_session,actor_role,actor_epoch,purpose,payload,conflict_card,created_at) \
        VALUES(?,?,?,?,?,?,'recall',?,?,?)").bind(&id).bind(&row.realm).bind(&obligation.id).bind(&row.id).bind(&c.role)
        .bind(receipt.epoch).bind(payload).bind(card).bind(now).execute(&mut *db).await?;
    crate::obligations::record_principle_recall(
        &mut db,
        &row.realm,
        &obligation.id,
        &row.id,
        receipt.epoch,
        &format!("principle_receipt:{id}"),
        true,
        now,
    )
    .await?;
    db.commit().await?;
    st.registry.config_changed();
    st.registry.bump();
    st.attention.changed();
    if let Some(card) = card
        && let Some(decision) = crate::decisions::get(st, card).await?
    {
        // The card and receipt already committed atomically. Use the same
        // post-commit publication path as ordinary human-review decisions.
        crate::decisions::announce(st, &decision, &format!("principle-conflict:{}", obligation.id)).await;
        Box::pin(crate::triggers::on_decision(st, &decision, "opened")).await;
    }
    Ok(json!({"id":id,"conflict_card":card}))
}

/// Runs in the owner-fenced journal-ingestion transaction. Admission is delivery
/// only, never an applied/not-relevant/conflict receipt.
pub(crate) async fn delivered(
    db: &mut SqliteConnection,
    realm: &str,
    session: &str,
    epoch: i64,
    event: &c6_proto::SessionEvent,
) -> anyhow::Result<()> {
    let Some(c6_proto::session_event::Kind::SpecRefreshed(fresh)) = &event.kind else { return Ok(()) };
    let Some(policy) = fresh.spec.as_ref().and_then(|s| s.principles_policy_json.as_deref()) else { return Ok(()) };
    let policy: Policy = serde_json::from_str(policy)?;
    for recall in policy.recalls {
        if recall.epoch != epoch {
            continue;
        }
        let state: Option<String> = sqlx::query_scalar("SELECT state FROM obligations WHERE realm=? AND id=? AND owner_session_id=? AND owner_epoch=? AND kind='principle_recall' AND json_extract(subject_refs,'$.principle_version')=? AND state NOT IN ('acknowledged','abandoned')")
            .bind(realm).bind(&recall.obligation_id).bind(session).bind(epoch)
            .bind(format!("{}@{}", recall.reference.id, recall.reference.version)).fetch_optional(&mut *db).await?;
        if let Some(state) = state {
            sqlx::query("INSERT OR IGNORE INTO principle_deliveries VALUES(?,?,?)")
                .bind(&recall.obligation_id)
                .bind(epoch)
                .bind(event.seq as i64)
                .execute(&mut *db)
                .await?;
            if state == "created" {
                crate::obligations::record_principle_recall(
                    db,
                    realm,
                    &recall.obligation_id,
                    session,
                    epoch,
                    &format!("journal:{session}:{}", event.seq),
                    false,
                    event.ts_ms,
                )
                .await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn accept(st: &HeadState, p: Proposal) -> RuleRef {
        let d = crate::principles::propose(st, crate::realms::HOME, p, "you").await.unwrap();
        crate::decisions::answer_as(
            st,
            d.id,
            &c6_api::DecisionAnswer { option: Some("Confirm".into()), ..Default::default() },
            "browser",
            Some(&crate::realms::Caller { browser: true, ..crate::realms::Caller::in_realm(crate::realms::HOME) }),
        )
        .await
        .unwrap();
        let (id, version) =
            sqlx::query_as("SELECT id,version FROM principles WHERE card=?").bind(d.id).fetch_one(&st.store.pool).await.unwrap();
        RuleRef { id, version }
    }

    fn proposal(scope: &str, scope_ref: &str, text: &str) -> Proposal {
        Proposal {
            scope: scope.into(),
            scope_ref: scope_ref.into(),
            statement: text.into(),
            action: "create".into(),
            severity: "advisory".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn policy_selection_is_deterministic_bounded_and_marks_pinned_overflow() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let row = head.state.store.session("session").await.unwrap().unwrap();
        let rules: Vec<_> = (0..60)
            .map(|i| PolicyRule {
                reference: RuleRef { id: format!("p{i:02}"), version: 1 },
                rule: Proposal {
                    pinned: true,
                    ..proposal("all_agents", &row.realm, &format!("Keep the pager stable {}", "x".repeat(160)))
                },
            })
            .collect();
        let first = select(7, rules.clone(), vec![], &row).unwrap();
        let mut reverse = rules;
        reverse.reverse();
        assert_eq!(first, select(7, reverse, vec![], &row).unwrap());
        assert!(first.pinned_overflow && first.omitted > 0 && first.rules.len() <= 32);
        assert!(first.rules.iter().map(|r| serde_json::to_vec(r).unwrap().len()).sum::<usize>() <= 8000);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn policy_membership_is_saved_same_realm_and_session_scope_is_not_inherited() {
        let (_dir, head, _mock, work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let parent = st.store.session("session").await.unwrap().unwrap();
        let mut child = parent.clone();
        child.id = "child".into();
        child.parent_id = Some(parent.id.clone());
        sqlx::query(
            "INSERT INTO sessions(id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm,parent_id) \
            VALUES('child','','Child','','api','test','idle',1,1,?,'session')",
        )
        .bind(&parent.realm)
        .execute(&st.store.pool)
        .await
        .unwrap();
        let mut db = st.store.pool.acquire().await.unwrap();
        let c = context(&mut db, &child, None).await.unwrap();
        assert!(applies(&proposal("work", &work, "Keep work stable"), &child, &c));
        assert!(!applies(&proposal("session", "session", "Parent only"), &child, &c));
        let mut private = child.clone();
        private.id = "private-parent".into();
        private.incognito = true;
        private.parent_id = Some(child.id.clone());
        st.store.incognito.insert(private.clone());
        private.id = "private-grandchild".into();
        private.parent_id = Some("private-parent".into());
        st.store.incognito.insert(private.clone());
        let (subject, _) = private_subject(st, &private);
        let private_context = context(&mut db, &subject, None).await.unwrap();
        assert!(applies(&proposal("work", &work, "Read-only inherited work policy"), &private, &private_context));
        assert!(!applies(&proposal("session", "child", "Never inherit session policy"), &private, &private_context));
        let mut excluded = proposal("work", &work, "Filtered");
        excluded.applicability.excludes.push("session:child".into());
        assert!(!applies(&excluded, &child, &c));
        excluded.applicability.excludes.clear();
        excluded.applicability.roles.push("reviewer".into());
        assert!(!applies(&excluded, &child, &c));
        sqlx::query("UPDATE sessions SET realm='other' WHERE id='session'").execute(&mut *db).await.unwrap();
        let c = context(&mut db, &child, None).await.unwrap();
        assert!(!applies(&proposal("work", &work, "Cross-realm ancestry is not membership"), &child, &c));
        drop(db);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn policy_pull_waits_for_child_admission_instead_of_validating_an_empty_snapshot() {
        let (_dir, head, _mock, work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let worker = c6_core::WorkerId::new();
        let rule = accept(st, proposal("work", &work, "CHILD-ADMISSION-POLICY")).await;
        let pull = c6_proto::SpecPull { session_id: "not-yet-admitted".into(), ..Default::default() };
        let capabilities = vec![c6_api::principles::POLICY_CAPABILITY.into()];
        let reply = crate::sessions::spec_reply(st, worker, &capabilities, pull.clone()).await;
        assert!(!reply.error.is_empty() && reply.refresh.is_none(), "an unknown child must retry, not start without policy");
        sqlx::query("INSERT INTO sessions(id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm,parent_id) VALUES('not-yet-admitted',?,'Child','','cc','opus','idle',1,1,?,'session')")
            .bind(worker.to_string()).bind(crate::realms::HOME).execute(&st.store.pool).await.unwrap();
        let reply = crate::sessions::spec_reply(st, worker, &capabilities, pull.clone()).await;
        assert!(reply.error.is_empty(), "{}", reply.error);
        let Some(c6_proto::session_command::Kind::RefreshSpec(spec)) = reply.refresh.and_then(|c| c.kind) else {
            panic!("an admitted child needs a complete first snapshot");
        };
        let policy: Policy = serde_json::from_str(spec.principles_policy_json.as_deref().unwrap()).unwrap();
        assert!(policy.rules.iter().any(|r| r.reference == rule));
        assert!(!crate::sessions::spec_reply(st, c6_core::WorkerId::new(), &capabilities, pull.clone()).await.error.is_empty());
        assert!(
            !crate::sessions::spec_reply(st, worker, &capabilities, c6_proto::SpecPull { ownership_epoch: 1, ..pull })
                .await
                .error
                .is_empty()
        );
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn acceptance_excludes_imports_assistants_archived_failed_and_other_realms() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        for (id, observed, archived, status, realm, labels) in [
            ("imported", 1, 0, "idle", crate::realms::HOME, "[]"),
            ("assistant", 0, 0, "idle", crate::realms::HOME, r#"["assistant"]"#),
            ("archived", 0, 1, "idle", crate::realms::HOME, "[]"),
            ("failed", 0, 0, "failed", crate::realms::HOME, "[]"),
            ("other", 0, 0, "idle", "other", "[]"),
        ] {
            sqlx::query("INSERT INTO sessions(id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm,observed,archived,labels) VALUES(?,'','Fixture','','api','test',?,1,1,?,?,?,?)")
                .bind(id).bind(status).bind(realm).bind(observed).bind(archived).bind(labels).execute(&st.store.pool).await.unwrap();
        }
        let rule = accept(st, proposal("all_agents", crate::realms::HOME, "Only actionable durable recipients")).await;
        let recipients: Vec<String> = sqlx::query_scalar(
            "SELECT owner_session_id FROM obligations WHERE kind='principle_recall' AND json_extract(subject_refs,'$.principle_version')=? ORDER BY owner_session_id",
        )
        .bind(format!("{}@{}", rule.id, rule.version))
        .fetch_all(&st.store.pool)
        .await
        .unwrap();
        assert_eq!(recipients, ["session"]);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn recall_requires_quiet_delivery_and_exact_owner_epoch_then_replays_atomically_with_conflict() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let row = st.store.session("session").await.unwrap().unwrap();
        let rule = accept(st, proposal("session", "session", "Keep the pager stable")).await;
        let policy: Policy = serde_json::from_str(&snapshot(st, &row, None, None).await.unwrap()).unwrap();
        assert_eq!(policy.recalls.len(), 1);
        let recall = &policy.recalls[0];
        let receipt = RecallReceipt {
            obligation_id: recall.obligation_id.clone(),
            principle_id: rule.id.clone(),
            version: rule.version,
            epoch: 0,
            outcome: RecallOutcome::Conflicts,
            detail: "The current design conflicts with the accepted rule.".into(),
            evidence_refs: vec!["design:fixture@1".into()],
        };
        let args = serde_json::to_value(&receipt).unwrap();
        assert!(session_call(st, &row, "principle_receipt", &args).await.is_err(), "injection is not delivery or acknowledgment");
        let event = c6_proto::SessionEvent {
            seq: 2,
            ts_ms: now_ms(),
            kind: Some(c6_proto::session_event::Kind::SpecRefreshed(c6_proto::SpecRefreshed {
                spec: Some(c6_proto::CreateSession {
                    principles_policy_json: Some(serde_json::to_string(&policy).unwrap()),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        };
        // Match Store::ingest_batch's writer reservation before delivery reads.
        let mut db = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        delivered(&mut db, &row.realm, &row.id, 0, &event).await.unwrap();
        delivered(&mut db, &row.realm, &row.id, 0, &event).await.unwrap();
        db.commit().await.unwrap();
        let mut wrong = args.clone();
        wrong["epoch"] = json!(1);
        assert!(session_call(st, &row, "principle_receipt", &wrong).await.is_err());
        let mut other = row.clone();
        other.id = "unrelated".into();
        assert!(session_call(st, &other, "principle_receipt", &args).await.is_err());
        let result = session_call(st, &row, "principle_receipt", &args).await.unwrap();
        assert!(result["conflict_card"].as_i64().is_some());
        let replay = session_call(st, &row, "principle_receipt", &args).await.unwrap();
        assert_eq!(result["id"], replay["id"]);
        let mut changed = args.clone();
        changed["detail"] = json!("A changed result");
        assert!(session_call(st, &row, "principle_receipt", &changed).await.is_err());
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM principle_receipts").fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(count, 1);
        let state: String = sqlx::query_scalar("SELECT state FROM obligations WHERE id=?")
            .bind(&recall.obligation_id)
            .fetch_one(&st.store.pool)
            .await
            .unwrap();
        assert_eq!(state, "acknowledged");
        let mut private = row.clone();
        private.incognito = true;
        assert!(session_call(st, &private, "principle_receipt", &args).await.is_err());
        assert!(serde_json::from_str::<Policy>(&snapshot(st, &private, None, None).await.unwrap()).unwrap().recalls.is_empty());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn supersession_cancels_pending_recall_without_acknowledging_it() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let first = accept(st, proposal("session", "session", "First rule")).await;
        let next = Proposal {
            previous: Some(first.clone()),
            action: "refine".into(),
            reason: "Clarify the rule".into(),
            ..proposal("session", "session", "Clearer rule")
        };
        let second = accept(st, next).await;
        let row = st.store.session("session").await.unwrap().unwrap();
        let p: Policy = serde_json::from_str(&snapshot(st, &row, None, None).await.unwrap()).unwrap();
        assert_eq!(p.recalls.len(), 1);
        assert_eq!(p.recalls[0].reference, second);
        let (state, ack): (String, Option<i64>) =
            sqlx::query_as("SELECT state,acknowledged_at FROM obligations WHERE json_extract(subject_refs,'$.principle_version')=?")
                .bind(format!("{}@{}", first.id, first.version))
                .fetch_one(&st.store.pool)
                .await
                .unwrap();
        assert_eq!(state, "abandoned");
        assert!(ack.is_none());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn policy_pages_reject_changed_revision_or_membership_and_bare_cursors() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let row = st.store.session("session").await.unwrap().unwrap();
        let rule = accept(st, proposal("session", "session", "Initial policy")).await;
        let mut db = st.store.pool.begin().await.unwrap();
        let c = context(&mut db, &row, None).await.unwrap();
        let (revision, rules) = rules(&mut db, &row, &c).await.unwrap();
        let digest = c6_core::sha256_hex(&serde_json::to_vec(&rules).unwrap());
        let cursor = serde_json::to_string(&(revision, digest, &rule.id)).unwrap();
        db.commit().await.unwrap();
        let page = session_call(st, &row, "principles_in_scope", &json!({"cursor":cursor})).await.unwrap();
        assert_eq!(page["rules"], json!([]));
        assert!(session_call(st, &row, "principles_in_scope", &json!({"cursor":rule.id})).await.is_err());
        let mut unrelated = row.clone();
        unrelated.id = "unrelated".into();
        assert!(session_call(st, &unrelated, "principles_in_scope", &json!({"cursor":cursor})).await.is_err());
        accept(st, proposal("session", "session", "Additional policy")).await;
        assert!(session_call(st, &row, "principles_in_scope", &json!({"cursor":cursor})).await.is_err());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn moved_recall_requires_new_epoch_delivery_and_rejects_forged_rule_reference() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let rule = accept(st, proposal("session", "session", "Epoch-fenced rule")).await;
        let old = st.store.session("session").await.unwrap().unwrap();
        let policy: Policy = serde_json::from_str(&snapshot(st, &old, None, None).await.unwrap()).unwrap();
        let event = |policy: &Policy| c6_proto::SessionEvent {
            seq: 2,
            ts_ms: now_ms(),
            kind: Some(c6_proto::session_event::Kind::SpecRefreshed(c6_proto::SpecRefreshed {
                spec: Some(c6_proto::CreateSession {
                    principles_policy_json: Some(serde_json::to_string(policy).unwrap()),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        };
        let mut forged = policy.clone();
        forged.recalls[0].reference.version += 1;
        let mut db = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        delivered(&mut db, &old.realm, &old.id, 0, &event(&forged)).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM principle_deliveries").fetch_one(&mut *db).await.unwrap();
        assert_eq!(count, 0, "an obligation ID alone cannot prove delivery of another rule version");
        delivered(&mut db, &old.realm, &old.id, 0, &event(&policy)).await.unwrap();
        sqlx::query("UPDATE sessions SET ownership_epoch=1 WHERE id='session'").execute(&mut *db).await.unwrap();
        db.commit().await.unwrap();
        let row = st.store.session("session").await.unwrap().unwrap();
        let fresh: Policy = serde_json::from_str(&snapshot(st, &row, None, None).await.unwrap()).unwrap();
        assert_eq!(fresh.recalls[0].epoch, 1);
        let args = json!({"obligation_id":fresh.recalls[0].obligation_id,"principle_id":rule.id,
            "version":rule.version,"epoch":1,"outcome":"not_relevant","detail":"No affected fixture artifact.","evidence_refs":["fixture:inventory@1"]});
        assert!(session_call(st, &row, "principle_receipt", &args).await.is_err(), "old epoch delivery is not new epoch evidence");
        let mut db = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        delivered(&mut db, &row.realm, &row.id, 1, &event(&fresh)).await.unwrap();
        db.commit().await.unwrap();
        session_call(st, &row, "principle_receipt", &args).await.unwrap();
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn product_scope_requires_explicit_same_realm_designation_and_membership() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let project = crate::projects::create(
            st,
            &crate::realms::Caller::in_realm(crate::realms::HOME),
            &c6_api::projects::ProjectNew { title: "Product fixture".into(), plan: false, ..Default::default() },
            "you",
        )
        .await
        .unwrap();
        crate::projects::add_session(st, &project.id, "session", "you").await.unwrap();
        let p = proposal("carbon6", &project.id, "Explicit product scope only");
        assert!(crate::principles::propose(st, crate::realms::HOME, p.clone(), "you").await.is_err());
        crate::store::SETTINGS_REALM
            .scope(crate::realms::HOME.into(), st.store.set_setting("principles", &json!({"product_project":project.id}).to_string()))
            .await
            .unwrap();
        let reference = accept(st, p.clone()).await;
        let row = st.store.session("session").await.unwrap().unwrap();
        let policy: Policy = serde_json::from_str(&snapshot(st, &row, None, None).await.unwrap()).unwrap();
        assert!(policy.rules.iter().any(|r| r.reference == reference));
        crate::store::SETTINGS_REALM.scope(crate::realms::HOME.into(), st.store.set_setting("principles", "{}")).await.unwrap();
        let policy: Policy = serde_json::from_str(&snapshot(st, &row, None, None).await.unwrap()).unwrap();
        assert!(policy.rules.is_empty() && policy.recalls.is_empty());
        let (state, outcome): (String, String) =
            sqlx::query_as("SELECT state,outcome FROM obligations WHERE kind='principle_recall'").fetch_one(&st.store.pool).await.unwrap();
        assert_eq!((state.as_str(), outcome.as_str()), ("abandoned", "out_of_scope"));
        assert!(crate::principles::propose(st, crate::realms::HOME, p.clone(), "you").await.is_err());
        accept(st, Proposal { action: "retire".into(), previous: Some(reference), reason: "No longer designated".into(), ..p }).await;
        head.shutdown().await.unwrap();
    }
}
