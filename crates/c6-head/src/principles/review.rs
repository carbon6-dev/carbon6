//! Immutable evidence capture. No independent-review dispatch, exceptions,
//! obligation settlement or integration gate is enabled by these endpoints.
use super::policy;
use crate::{HeadState, api::ApiResult, bad_request, conflict, forbidden, not_found, realms::Caller, store::SessionRow};
use axum::{
    Extension, Json,
    extract::{Path, State},
};
use c6_api::principles::review::{ReviewBaseline, ReviewRequest, SelfCheck};
use serde_json::{Value, json};
use sqlx::Row;
use std::sync::Arc;

const MAX_BYTES: usize = 512000;

pub(crate) async fn session_call(st: &HeadState, row: &SessionRow, method: &str, args: &Value) -> anyhow::Result<Value> {
    if row.incognito || row.realm == crate::realms::COMMONS {
        return Err(forbidden("private and commons sessions cannot persist review evidence"));
    }
    let mut args = args.clone();
    if let Some(a) = args.as_object_mut() {
        a.remove("session_id");
    }
    if serde_json::to_vec(&args)?.len() > MAX_BYTES {
        return Err(bad_request("review evidence exceeds the bounded input limit"));
    }
    // Lock the document before the head writer, matching doc editing order.
    // The receipt pins a revision; later edits make it stale, never current.
    let check = (method == "self_check").then(|| serde_json::from_value::<SelfCheck>(args.clone())).transpose()?;
    let _doc_lock = if let Some(c) = &check {
        let id = c.artifact_ref.strip_prefix("doc:").ok_or_else(|| bad_request("self-check needs doc:<id>"))?;
        Some(crate::docs::write_lock(st, &row.realm, id).await)
    } else {
        None
    };
    let mut db = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let current: SessionRow = sqlx::query_as("SELECT * FROM sessions WHERE id=? AND realm=?")
        .bind(&row.id)
        .bind(&row.realm)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| not_found("no such session"))?;
    if current.worker_id != row.worker_id || current.ownership_epoch != row.ownership_epoch || current.incognito {
        return Err(conflict("session ownership changed; retry from its current worker"));
    }
    let scan: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM principle_scan_sessions WHERE session_id=?)")
        .bind(&row.id)
        .fetch_one(&mut *db)
        .await?;
    if scan {
        return Err(forbidden("read-only scanners cannot submit author evidence"));
    }
    let context = policy::context(&mut db, &current, None).await?;
    let (revision, rules) = policy::rules(&mut db, &current, &context).await?;
    let digest = c6_core::sha256_hex(&serde_json::to_vec(&rules)?);
    let project = check.as_ref().map(|c| c.project.as_str()).or_else(|| args["project"].as_str()).unwrap_or_default();
    if !context.projects.contains(project) {
        return Err(forbidden("review evidence needs an actual same-realm project membership"));
    }
    let now = c6_core::now_ms();
    let id = uuid::Uuid::now_v7().to_string();
    if let Some(c) = check {
        c.validate(revision, &digest, &rules).map_err(bad_request)?;
        let doc = crate::docs::get(st, &row.realm, c.artifact_ref.strip_prefix("doc:").unwrap_or_default()).await?;
        if doc.summary.archived_at.is_some() || doc.summary.rev != c.artifact_version {
            return Err(conflict("artifact changed or archived; self-check the current revision"));
        }
        let payload = serde_json::to_string(&c)?;
        let saved: String = sqlx::query_scalar("INSERT INTO principle_self_checks(id,realm,project,actor_session,actor_epoch,artifact_ref,artifact_version,payload,created_at) \
            VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(realm,actor_session,artifact_ref,artifact_version,payload) DO UPDATE SET id=id RETURNING id")
            .bind(&id).bind(&row.realm).bind(&c.project).bind(&row.id).bind(row.ownership_epoch)
            .bind(&c.artifact_ref).bind(c.artifact_version).bind(&payload).bind(now).fetch_one(&mut *db).await?;
        db.commit().await?;
        return Ok(json!({"id":saved,"self_check":c,"author_session":row.id,"independent":false,"exceptions_granted":false}));
    }
    if method != "principle_review_baseline" {
        return Err(bad_request("unknown review evidence operation"));
    }
    let request: ReviewRequest = serde_json::from_value(args)?;
    if request.realm != row.realm || request.author_session != row.id {
        return Err(forbidden("baseline author and realm must match the authenticated session"));
    }
    let latest: Option<String> = sqlx::query_scalar("SELECT payload FROM principle_review_baselines WHERE realm=? AND actor_session=? AND json_extract(payload,'$.request.review_obligation')=? ORDER BY created_at DESC,id DESC LIMIT 1")
        .bind(&row.realm).bind(&row.id).bind(&request.review_obligation).fetch_optional(&mut *db).await?;
    if let Some(payload) = &latest {
        let prior: ReviewBaseline = serde_json::from_str(payload)?;
        if prior.request == request {
            return Ok(json!({"baseline":prior,"integration_gate":false,"obligation_settled":false}));
        }
        if request.previous_baseline.as_deref() != Some(&prior.id) {
            return Err(conflict("name the latest baseline and record a rebase reason"));
        }
    }
    let expected: Vec<_> = rules.iter().map(|r| r.reference.clone()).collect();
    if request.realm != row.realm
        || request.author_session != row.id
        || request.policy_revision != revision
        || request.policy_digest != digest
        || !c6_api::principles::review::exact_versions(&expected, &request.principle_versions)
        || request.work.as_ref().is_some_and(|w| !context.works.contains(w))
    {
        return Err(conflict("baseline must name the authenticated author and complete current policy/scope"));
    }
    if let Some(work) = &request.work {
        let matches: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM records WHERE collection='work' AND realm=? AND id=? AND json_extract(fields,'$.project')=?)",
        )
        .bind(&row.realm)
        .bind(work)
        .bind(&request.project)
        .fetch_one(&mut *db)
        .await?;
        if !matches {
            return Err(forbidden("baseline work must belong to its named project"));
        }
    }
    // A named review obligation must already belong to this session and realm.
    // Capturing evidence never changes its state, deadline or ownership.
    let owns: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM obligations WHERE id=? AND realm=? AND owner_session_id=? AND state NOT IN ('acknowledged','abandoned') AND (owner_epoch IS NULL OR owner_epoch=?) AND (project_id IS NULL OR project_id=?) AND (work_id IS NULL OR work_id=?))")
        .bind(&request.review_obligation).bind(&row.realm).bind(&row.id).bind(row.ownership_epoch)
        .bind(&request.project).bind(&request.work).fetch_one(&mut *db).await?;
    if !owns {
        return Err(forbidden("baseline requires an existing open obligation owned by its author"));
    }
    let fields: String = sqlx::query_scalar("SELECT fields FROM records WHERE collection='projects' AND id=? AND realm=?")
        .bind(&request.project)
        .bind(&row.realm)
        .fetch_one(&mut *db)
        .await?;
    let fields: c6_api::projects::ProjectFields = serde_json::from_str(&fields)?;
    let baseline = ReviewBaseline {
        id: id.clone(),
        request,
        contract: fields.contract_history.last().cloned().unwrap_or_default(),
        scope_inputs: serde_json::to_value(&context)?,
        rules,
        created_at: now,
    };
    baseline.validate().map_err(bad_request)?;
    if let Some(previous) = &baseline.request.previous_baseline {
        let payload: String =
            sqlx::query_scalar("SELECT payload FROM principle_review_baselines WHERE id=? AND realm=? AND project=? AND actor_session=?")
                .bind(previous)
                .bind(&row.realm)
                .bind(&baseline.request.project)
                .bind(&row.id)
                .fetch_optional(&mut *db)
                .await?
                .ok_or_else(|| not_found("no such prior baseline"))?;
        baseline.validate_rebase(&serde_json::from_str(&payload)?).map_err(conflict)?;
    } else {
        let prior: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM principle_review_baselines WHERE realm=? AND actor_session=? AND json_extract(payload,'$.request.review_obligation')=?)")
            .bind(&row.realm).bind(&row.id).bind(&baseline.request.review_obligation).fetch_one(&mut *db).await?;
        if prior {
            return Err(conflict("review already has a baseline; name it and record a rebase reason"));
        }
    }
    let payload = serde_json::to_string(&baseline)?;
    if payload.len() > MAX_BYTES {
        return Err(bad_request("full baseline exceeds capture limit; cannot silently truncate policy"));
    }
    sqlx::query("INSERT INTO principle_review_baselines VALUES(?,?,?,?,?,?)")
        .bind(&id)
        .bind(&row.realm)
        .bind(&baseline.request.project)
        .bind(&row.id)
        .bind(payload)
        .bind(now)
        .execute(&mut *db)
        .await?;
    db.commit().await?;
    Ok(json!({"baseline":baseline,"integration_gate":false,"obligation_settled":false}))
}

pub(crate) async fn project(
    State(st): State<Arc<HeadState>>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(project_read(&st, &c, &id).await?))
}

async fn project_read(st: &HeadState, c: &Caller, id: &str) -> anyhow::Result<Value> {
    let p = crate::projects::load(st, id).await?.filter(|p| c.sees(&p.realm)).ok_or_else(|| not_found("no such project"))?;
    let rows = sqlx::query("SELECT id,actor_session,payload,created_at FROM principle_self_checks WHERE realm=? AND project=? ORDER BY created_at DESC,id DESC LIMIT 51")
        .bind(&p.realm).bind(&p.id).fetch_all(&st.store.pool).await?;
    let baselines: Vec<String> = sqlx::query_scalar("SELECT json_object('id',id,'request',json_remove(json_extract(payload,'$.request'),'$.principle_versions','$.criteria_refs','$.decision_refs'),'contract_version',json_extract(payload,'$.contract.version'),'rule_count',json_array_length(payload,'$.rules'),'created_at',created_at) FROM principle_review_baselines WHERE realm=? AND project=? ORDER BY created_at DESC,id DESC LIMIT 51")
        .bind(&p.realm).bind(&p.id).fetch_all(&st.store.pool).await?;
    let mut truncated = rows.len() > 50 || baselines.len() > 50 || p.fields.documents.len() > 50;
    let mut checks = Vec::new();
    let mut bytes = 0;
    for r in rows.into_iter().take(50) {
        bytes += r.get::<String, _>("payload").len();
        if bytes > MAX_BYTES {
            truncated = true;
            break;
        }
        checks.push(json!({"id":r.get::<String,_>("id"),"author_session":r.get::<String,_>("actor_session"),
            "self_check":serde_json::from_str::<Value>(r.get("payload"))?,"created_at":r.get::<i64,_>("created_at")}));
    }
    let mut presentations = Vec::new();
    for d in p.fields.documents.iter().filter(|d| matches!(d.role.as_str(), "plan" | "spec")).take(50) {
        let doc = crate::docs::get(st, &p.realm, &d.doc).await;
        let mut status = "missing";
        let mut receipt = Value::Null;
        if let Ok(doc) = &doc {
            let r: Option<(String,String)> = sqlx::query_as("SELECT actor_session,payload FROM principle_self_checks WHERE realm=? AND project=? AND artifact_ref=? ORDER BY created_at DESC,id DESC LIMIT 1")
                .bind(&p.realm).bind(&p.id).bind(format!("doc:{}",d.doc)).fetch_optional(&st.store.pool).await?;
            if let Some((author, payload)) = r {
                let check: SelfCheck = serde_json::from_str(&payload)?;
                receipt = json!({"artifact_version":check.artifact_version,"policy_revision":check.policy_revision,
                    "policy_digest":check.policy_digest,"bends":check.bends});
                status = "stale";
                if let Some(row) = st.store.session(&author).await?.filter(|r| r.realm == p.realm && !r.incognito) {
                    let mut db = st.store.pool.begin().await?;
                    let context = policy::context(&mut db, &row, None).await?;
                    let (revision, rules) = policy::rules(&mut db, &row, &context).await?;
                    let digest = c6_core::sha256_hex(&serde_json::to_vec(&rules)?);
                    if context.projects.contains(&p.id)
                        && doc.summary.archived_at.is_none()
                        && doc.summary.rev == check.artifact_version
                        && check.validate(revision, &digest, &rules).is_ok()
                    {
                        status = if check.bends.is_empty() { "current_no_bends" } else { "current_with_bends" };
                    }
                }
            }
        } else {
            status = "unavailable";
        }
        if serde_json::to_vec(&receipt)?.len() > MAX_BYTES / 50 {
            receipt = Value::Null;
            status = "omitted";
            truncated = true;
        }
        presentations.push(json!({"artifact_ref":format!("doc:{}",d.doc),"role":d.role,"status":status,"self_check":receipt}));
    }
    let baselines: Vec<Value> = baselines.into_iter().take(50).map(|s| serde_json::from_str(&s)).collect::<Result<_, _>>()?;
    Ok(json!({"checks":checks,"baselines":baselines,"presentations":presentations,"truncated":truncated,"integration_gate":false}))
}

pub(crate) async fn get(
    State(st): State<Arc<HeadState>>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(read_baseline(&st, &c, &id).await?))
}

async fn read_baseline(st: &HeadState, c: &Caller, id: &str) -> anyhow::Result<Value> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT realm,payload FROM principle_review_baselines WHERE id=?").bind(id).fetch_optional(&st.store.pool).await?;
    let (_, payload) = row.filter(|(realm, _)| c.sees(realm)).ok_or_else(|| not_found("no such review baseline"))?;
    Ok(serde_json::from_str(&payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn project_fixture(st: &HeadState, work: &str) -> c6_api::projects::ProjectItem {
        let p = crate::projects::create(
            st,
            &Caller::in_realm(crate::realms::HOME),
            &c6_api::projects::ProjectNew { title: "Review fixture".into(), plan: true, ..Default::default() },
            "you",
        )
        .await
        .unwrap();
        sqlx::query("UPDATE records SET fields=json_set(fields,'$.project',?) WHERE collection='work' AND id=?")
            .bind(&p.id)
            .bind(work)
            .execute(&st.store.pool)
            .await
            .unwrap();
        p
    }

    async fn identity(st: &HeadState, row: &SessionRow) -> Value {
        super::super::policy::session_call(st, row, "principles_in_scope", &json!({})).await.unwrap()
    }

    #[tokio::test]
    async fn author_receipts_replay_without_waivers_and_typed_plans_show_missing_current_and_stale() {
        let (_dir, head, _mock, work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let p = project_fixture(st, &work).await;
        let row = st.store.session("session").await.unwrap().unwrap();
        let doc = crate::docs::get(st, &row.realm, &p.fields.documents[0].doc).await.unwrap();
        let read = || project(State(st.clone()), Extension(Caller::in_realm(&row.realm)), Path(p.id.clone()));
        assert_eq!(read().await.map_err(|e| e.1).unwrap().0["presentations"][0]["status"], "missing");
        let set = identity(st, &row).await;
        let args = json!({"session_id":row.id,"project":p.id,"artifact_ref":format!("doc:{}",doc.summary.id),"artifact_version":doc.summary.rev,
            "policy_revision":set["revision"],"policy_digest":set["digest"],"principle_versions":[],"bends":[]});
        let a = session_call(st, &row, "self_check", &args).await.unwrap();
        let b = session_call(st, &row, "self_check", &args).await.unwrap();
        assert_eq!(a, b);
        assert_eq!(a["exceptions_granted"], false);
        assert_eq!(read().await.map_err(|e| e.1).unwrap().0["presentations"][0]["status"], "current_no_bends");
        crate::docs::patch(
            st,
            &row.realm,
            &doc.summary.id,
            &c6_api::docs::DocPatch { title: Some("Revised plan".into()), ..Default::default() },
            "you",
        )
        .await
        .unwrap();
        assert_eq!(read().await.map_err(|e| e.1).unwrap().0["presentations"][0]["status"], "stale");
        assert!(session_call(st, &row, "self_check", &args).await.is_err());
        let mut private = row.clone();
        private.incognito = true;
        assert!(session_call(st, &private, "self_check", &args).await.is_err());
        let mut foreign = row.clone();
        foreign.realm = "foreign".into();
        assert!(session_call(st, &foreign, "self_check", &args).await.is_err());
        let mut moved = row.clone();
        moved.ownership_epoch += 1;
        assert!(session_call(st, &moved, "self_check", &args).await.is_err());
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM principle_self_checks").fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(count, 1);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn baseline_is_full_immutable_scoped_and_does_not_settle_its_obligation() {
        let (_dir, head, _mock, work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let p = project_fixture(st, &work).await;
        let row = st.store.session("session").await.unwrap().unwrap();
        // More than prompt selection; exact capture may not silently omit any.
        for i in 0..60 {
            let rule = c6_api::principles::Proposal {
                scope: "all_agents".into(),
                scope_ref: row.realm.clone(),
                statement: format!("Frozen question {i}"),
                questions: vec![format!("Did check {i} run?")],
                severity: "blocking".into(),
                ..Default::default()
            };
            sqlx::query("INSERT INTO principles(realm,id,version,scope,scope_ref,payload,state,card,proposer) VALUES(?,?,1,'all_agents',?,?,'active',?,'you')")
                .bind(&row.realm).bind(format!("rule-{i:02}")).bind(&row.realm).bind(serde_json::to_string(&rule).unwrap()).bind(10000+i)
                .execute(&st.store.pool).await.unwrap();
        }
        sqlx::query("INSERT INTO obligations(id,realm,kind,idempotency_key,owner_session_id,owner_epoch,waiter_type,waiter_id,subject_refs,created_at,state_since,budget_basis) VALUES('review-fixture',?,'review','fixture','session',0,'session','session','{}',1,1,'none')")
            .bind(&row.realm).execute(&st.store.pool).await.unwrap();
        let set = identity(st, &row).await;
        let mut db = st.store.pool.acquire().await.unwrap();
        let c = policy::context(&mut db, &row, None).await.unwrap();
        let (_, rules) = policy::rules(&mut db, &row, &c).await.unwrap();
        drop(db);
        let versions: Vec<_> = rules.iter().map(|r| r.reference.clone()).collect();
        let mut args = json!({"realm":row.realm,"project":p.id,"work":work,"candidate_ref":"a".repeat(40),"base_commit":"b".repeat(40),
            "policy_revision":set["revision"],"policy_digest":set["digest"],"principle_versions":versions,"criteria_refs":[],"decision_refs":[],
            "author_session":row.id,"review_obligation":"review-fixture","previous_baseline":null,"reason":"Initial explicit capture"});
        let first = session_call(st, &row, "principle_review_baseline", &args).await.unwrap();
        assert_eq!(first["baseline"]["rules"].as_array().unwrap().len(), 60);
        assert_eq!(first, session_call(st, &row, "principle_review_baseline", &args).await.unwrap());
        let id = first["baseline"]["id"].as_str().unwrap();
        assert!(get(State(st.clone()), Extension(Caller::in_realm("foreign")), Path(id.into())).await.is_err());
        args["candidate_ref"] = json!("c".repeat(40));
        assert!(session_call(st, &row, "principle_review_baseline", &args).await.is_err(), "cannot silently replace baseline");
        args["previous_baseline"] = json!(id);
        args["reason"] = json!("Explicit rebase");
        let second = session_call(st, &row, "principle_review_baseline", &args).await.unwrap();
        // Candidate/current-policy weakening cannot mutate the earlier snapshot.
        sqlx::query("UPDATE principles SET payload=json_set(payload,'$.severity','advisory')").execute(&st.store.pool).await.unwrap();
        let frozen = get(State(st.clone()), Extension(Caller::in_realm(&row.realm)), Path(id.into())).await.map_err(|e| e.1).unwrap().0;
        assert_eq!(frozen, first["baseline"]);
        assert_eq!(frozen["rules"][0]["rule"]["severity"], "blocking");
        assert_eq!(
            second,
            session_call(st, &row, "principle_review_baseline", &args).await.unwrap(),
            "identical retries retain the frozen policy"
        );
        args["candidate_ref"] = json!("d".repeat(40));
        args["previous_baseline"] = second["baseline"]["id"].clone();
        args["policy_digest"] = identity(st, &row).await["digest"].clone();
        assert!(session_call(st, &row, "principle_review_baseline", &args).await.is_err());
        let state: String =
            sqlx::query_scalar("SELECT state FROM obligations WHERE id='review-fixture'").fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(state, "created");
        head.shutdown().await.unwrap();
    }
}
