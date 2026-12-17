//! Policy writes are coupled to the decision and, for project scope, the record history.
use crate::{HeadState, api::ApiResult, bad_request, conflict, not_found, realms::Caller};
use axum::{
    Extension, Json,
    extract::{Path, State},
};
use c6_api::{
    Decision, DecisionIn,
    principles::{Proposal, RuleRef},
    project_contract::{ProjectContract, Provenance},
    projects::ProjectFields,
};
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};
use std::sync::Arc;

pub(crate) mod policy;
pub(crate) mod review;
pub(crate) mod scans;

fn validate(p: &Proposal) -> anyhow::Result<()> {
    if p.statement.trim().is_empty()
        || p.statement.len() > 4000
        || p.scope_ref.trim().is_empty()
        || !matches!(p.severity.as_str(), "advisory" | "blocking")
        || serde_json::to_vec(p)?.len() > 32768
        || p.questions.iter().any(|q| q.trim().is_empty())
        || p.evidence_refs.iter().any(|r| r.trim().is_empty())
        || p.applicability.includes.iter().any(|i| p.applicability.excludes.contains(i))
    {
        return Err(bad_request("invalid principle, applicability, severity or evidence"));
    }
    match (&p.previous, p.action.as_str()) {
        (None, "create") => Ok(()),
        (Some(r), "refine" | "supersede" | "retire") if r.version > 0 && !p.reason.trim().is_empty() => Ok(()),
        _ => Err(bad_request("changes need an exact predecessor and reason")),
    }
}

async fn check_scope(db: &mut SqliteConnection, realm: &str, p: &Proposal) -> anyhow::Result<()> {
    let exists: bool = match p.scope.as_str() {
        "project" | "work" | "carbon6" => {
            // Removing a designation must not prevent retiring its old rule.
            // The exact active predecessor and same-realm project are still checked.
            let designated =
                p.scope != "carbon6" || p.action == "retire" || policy::product_project(db, realm).await?.as_deref() == Some(&p.scope_ref);
            designated
                && sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM records WHERE collection=? AND id=? AND realm=?)")
                    .bind(if p.scope == "work" { crate::work::WORK } else { crate::projects::PROJECTS })
                    .bind(&p.scope_ref)
                    .bind(realm)
                    .fetch_one(&mut *db)
                    .await?
        }
        "session" => {
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND realm=?)")
                .bind(&p.scope_ref)
                .bind(realm)
                .fetch_one(&mut *db)
                .await?
        }
        "all_agents" => p.scope_ref == realm,
        _ => false,
    };
    if !exists {
        return Err(not_found("no such principle scope"));
    }
    if let Some(id) = &p.note_id {
        let found: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM records WHERE collection=? AND id=? AND realm=?)")
            .bind(crate::lists::MEMORY)
            .bind(id)
            .bind(realm)
            .fetch_one(&mut *db)
            .await?;
        if !found {
            return Err(not_found("no such memory note"));
        }
    }
    if let Some(r) = &p.previous {
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM principles WHERE realm=? AND id=? AND version=? AND scope=? AND scope_ref=? AND state='active')",
        )
        .bind(realm)
        .bind(&r.id)
        .bind(r.version)
        .bind(&p.scope)
        .bind(&p.scope_ref)
        .fetch_one(&mut *db)
        .await?;
        if !active {
            return Err(conflict("principle changed; propose again"));
        }
    }
    Ok(())
}

pub(crate) async fn propose(st: &HeadState, realm: &str, p: Proposal, source: &str) -> anyhow::Result<Decision> {
    validate(&p)?;
    let mut key = p.clone();
    key.evidence_refs.clear();
    use sha2::{Digest, Sha256};
    let reference = format!("principle:{}", hex::encode(Sha256::digest(serde_json::to_vec(&key)?)));
    let d = DecisionIn {
        kind: "principle_proposal".into(),
        title: format!("{} principle for {} {}?", p.action, p.scope, p.scope_ref),
        source: source.into(),
        document: format!("```json\n{}\n```", serde_json::to_string_pretty(&p)?),
        context: json!({"proposal":p}),
        options: ["Confirm", "Edit", "Dismiss"]
            .into_iter()
            .map(|s| c6_api::DecisionOption { label: s.into(), ..Default::default() })
            .collect(),
        form: vec![c6_api::FormField {
            name: "statement".into(),
            kind: "long".into(),
            label: "Replacement statement (Edit accepts this text)".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    crate::decisions::open(st, &d, realm, &reference).await
}

async fn history(db: &mut SqliteConnection, realm: &str, r: &RuleRef, card: i64, now: i64) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO principle_history(realm,id,version,state,card,at,payload) SELECT realm,id,version,state,?,?,payload FROM principles WHERE realm=? AND id=? AND version=?")
        .bind(card).bind(now).bind(realm).bind(&r.id).bind(r.version).execute(db).await?;
    Ok(())
}

pub(crate) async fn register(db: &mut SqliteConnection, realm: &str, d: &DecisionIn, card: i64, now: i64) -> anyhow::Result<()> {
    let p: Proposal = serde_json::from_value(d.context["proposal"].clone())?;
    validate(&p)?;
    check_scope(db, realm, &p).await?;
    let id = if p.action == "refine" { p.previous.as_ref().unwrap().id.clone() } else { uuid::Uuid::now_v7().to_string() };
    let version: i64 = sqlx::query_scalar("SELECT coalesce(max(version),0)+1 FROM principles WHERE realm=? AND id=?")
        .bind(realm)
        .bind(&id)
        .fetch_one(&mut *db)
        .await?;
    sqlx::query("INSERT INTO principles(realm,id,version,scope,scope_ref,payload,state,card,proposer,predecessor) VALUES(?,?,?,?,?,?,'proposed',?,?,?)")
        .bind(realm).bind(&id).bind(version).bind(&p.scope).bind(&p.scope_ref).bind(serde_json::to_string(&p)?).bind(card).bind(&d.source)
        .bind(p.previous.as_ref().map(serde_json::to_string).transpose()?).execute(&mut *db).await?;
    history(db, realm, &RuleRef { id, version }, card, now).await
}

async fn contract(db: &mut SqliteConnection, d: &Decision, p: &Proposal, r: &RuleRef, now: i64) -> anyhow::Result<()> {
    let row = sqlx::query("SELECT fields,version FROM records WHERE collection=? AND realm=? AND id=?")
        .bind(crate::projects::PROJECTS)
        .bind(&d.realm)
        .bind(&p.scope_ref)
        .fetch_one(&mut *db)
        .await?;
    let mut fields: ProjectFields = serde_json::from_str(row.get("fields"))?;
    let mut next: ProjectContract = fields.contract_history.last().cloned().unwrap_or_default();
    if next.version != p.expected_contract_version {
        return Err(conflict("contract changed; propose again"));
    }
    if let Some(old) = &p.previous {
        if !next.content.principles.contains(old) {
            return Err(conflict("missing predecessor reference"));
        }
        next.content.principles.retain(|x| x != old);
    }
    if p.action != "retire" {
        next.content.principles.push(r.clone())
    }
    next.version += 1;
    let by = crate::agent_ops::by("you");
    next.provenance = Provenance { by: by.clone(), at: now, suggested_by: Some(format!("decision:{}", d.id)) };
    fields.contract_history.push(next);
    let version = row.get::<i64, _>("version") + 1;
    let value = serde_json::to_value(fields)?;
    sqlx::query("UPDATE records SET fields=?,version=?,updated_by=?,updated_at=? WHERE id=? AND realm=? AND collection=?")
        .bind(value.to_string())
        .bind(version)
        .bind(&by)
        .bind(now)
        .bind(&p.scope_ref)
        .bind(&d.realm)
        .bind(crate::projects::PROJECTS)
        .execute(&mut *db)
        .await?;
    crate::projects::history(db, &p.scope_ref, version, "update", &value, &by, now).await
}

pub(crate) async fn decide(db: &mut SqliteConnection, d: &Decision, a: &c6_api::DecisionAnswer, now: i64) -> anyhow::Result<()> {
    let row = sqlx::query("SELECT id,version,payload FROM principles WHERE realm=? AND card=? AND state='proposed'")
        .bind(&d.realm)
        .bind(d.id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| conflict("no pending principle"))?;
    let r = RuleRef { id: row.get("id"), version: row.get("version") };
    let mut p: Proposal = serde_json::from_str(row.get("payload"))?;
    let edit = a.values.get("statement").and_then(Value::as_str).unwrap_or_default().trim();
    let state = match a.option.as_deref() {
        Some("Dismiss") => "retired",
        Some("Edit") if !edit.is_empty() && p.action != "retire" => {
            p.statement = edit.into();
            "active"
        }
        Some("Confirm") if edit.is_empty() => {
            if p.action == "retire" {
                "retired"
            } else {
                "active"
            }
        }
        _ => return Err(bad_request("use Edit with a replacement statement, or Confirm without edits")),
    };
    let accepted = a.option.as_deref() != Some("Dismiss");
    if accepted {
        validate(&p)?;
        check_scope(db, &d.realm, &p).await?;
        if p.scope == "project" {
            contract(db, d, &p, &r, now).await?;
        }
        if let Some(old) = &p.previous {
            let status = match p.action.as_str() {
                "refine" => "refined",
                "supersede" => "superseded",
                _ => "retired",
            };
            sqlx::query("UPDATE principles SET state=?,successor=? WHERE realm=? AND id=? AND version=? AND state='active'")
                .bind(status)
                .bind((state == "active").then_some(serde_json::to_string(&r)?))
                .bind(&d.realm)
                .bind(&old.id)
                .bind(old.version)
                .execute(&mut *db)
                .await?;
            history(db, &d.realm, old, d.id, now).await?;
        }
    }
    sqlx::query("UPDATE principles SET state=?,payload=?,accepter=?,accepted_at=? WHERE realm=? AND card=?")
        .bind(state)
        .bind(serde_json::to_string(&p)?)
        .bind(accepted.then(|| crate::agent_ops::by("you")))
        .bind(accepted.then_some(now))
        .bind(&d.realm)
        .bind(d.id)
        .execute(&mut *db)
        .await?;
    history(db, &d.realm, &r, d.id, now).await?;
    if accepted {
        if let Some(old) = &p.previous {
            policy::cancel(db, &d.realm, old, now).await?;
        }
        if state == "active" {
            policy::accepted(db, &d.realm, &r, &p, now).await?;
            scans::enqueue(db, &d.realm, &r, &p, now).await?;
        }
    }
    Ok(())
}

pub(crate) async fn post(
    State(st): State<Arc<HeadState>>,
    Extension(c): Extension<Caller>,
    Json(p): Json<Proposal>,
) -> ApiResult<Json<Decision>> {
    let realm = c.realm_for_new(None)?;
    let source = crate::agent_ops::by(if c.human_origin(st.auth.required) { "you" } else { "api" });
    Ok(Json(propose(&st, &realm, p, &source).await?))
}

async fn read(st: &HeadState, realm: &str, project: Option<&str>, id: Option<&str>) -> anyhow::Result<Value> {
    let rows:Vec<String>=sqlx::query_scalar("SELECT json_object('id',id,'version',version,'state',state,'card',card,'proposer',proposer,'accepter',accepter,'accepted_at',accepted_at,'rule',json(payload),'successor',json(successor)) FROM principles WHERE realm=? AND (? IS NULL OR (scope='project' AND scope_ref=?)) AND (? IS NULL OR id=?) ORDER BY id,version")
        .bind(realm).bind(project).bind(project).bind(id).bind(id).fetch_all(&st.store.pool).await?;
    if id.is_some() && rows.is_empty() {
        return Err(not_found("no such principle"));
    }
    let mut values: Vec<Value> = rows.iter().map(|s| serde_json::from_str(s)).collect::<Result<_, _>>()?;
    for rule in &mut values {
        let version = format!("{}@{}", rule["id"].as_str().unwrap_or_default(), rule["version"]);
        let recalls = sqlx::query("SELECT o.state,s.worker_id,r.conflict_card FROM obligations o JOIN sessions s ON s.id=o.owner_session_id AND s.realm=o.realm \
            LEFT JOIN principle_receipts r ON r.obligation_id=o.id WHERE o.realm=? AND o.kind='principle_recall' AND json_extract(o.subject_refs,'$.principle_version')=?")
            .bind(realm).bind(version).fetch_all(&st.store.pool).await?;
        let (mut pending, mut acknowledged, mut obsolete, mut unsupported, mut offline, mut conflicts) = (0, 0, 0, 0, 0, 0);
        for recall in recalls {
            match recall.get::<&str, _>("state") {
                "acknowledged" => acknowledged += 1,
                "abandoned" => obsolete += 1,
                _ => {
                    pending += 1;
                    match recall.get::<String, _>("worker_id").parse().ok().and_then(|w| st.registry.get(w)) {
                        Some(w) if !w.capabilities.iter().any(|c| c == c6_api::principles::POLICY_CAPABILITY) => unsupported += 1,
                        None => offline += 1,
                        _ => {}
                    }
                }
            }
            if recall.get::<Option<i64>, _>("conflict_card").is_some() {
                conflicts += 1;
            }
        }
        rule["recalls"] = json!({"pending":pending,"acknowledged":acknowledged,"obsolete":obsolete,"unsupported":unsupported,"offline":offline,"conflicts":conflicts});
        rule["scans"] =
            scans::read(st, realm, rule["id"].as_str().unwrap_or_default(), rule["version"].as_i64().unwrap_or_default()).await?;
    }
    Ok(Value::Array(values))
}

pub(crate) async fn get(
    State(st): State<Arc<HeadState>>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(read(&st, &c.realm_for_new(None)?, None, Some(&id)).await?))
}

pub(crate) async fn project(
    State(st): State<Arc<HeadState>>,
    Extension(c): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let p = crate::projects::load(&st, &id).await?.filter(|p| c.sees(&p.realm)).ok_or_else(|| not_found("no such project"))?;
    Ok(Json(read(&st, &p.realm, Some(&id), None).await?))
}
