//! Explicit, revision-fenced artifact hand-offs. Journal receipts deliver a
//! result; only the issuer's explicit acknowledgment settles it. No phrase in
//! an agent message, role label supplied by a caller, or elapsed time is a claim.

use anyhow::{Result, ensure};
use c6_core::now_ms;
use prost::Message;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{FromRow, SqliteConnection};

use crate::{HeadState, bad_request, conflict, not_found, store::SessionRow};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Artifact {
    Document { id: String, revision: i64 },
    Output { session_id: String, seq: u64 },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    action: String,
    id: Option<String>,
    expected_revision: Option<i64>,
    to_session: Option<String>,
    to_role: Option<String>,
    artifact: Option<Artifact>,
    intended_action: Option<String>,
    deadline_at: Option<i64>,
    outcome: Option<String>,
    summary: Option<String>,
    source_id: Option<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
struct Refs {
    issuer: String,
    admission: Value,
    recipient: Option<String>,
    role: Option<String>,
    topology: Option<String>,
    artifact: Artifact,
    intended_action: String,
    declined_by: Option<String>,
    summary: Option<String>,
    result_command: Option<String>,
}

#[derive(FromRow)]
struct Handoff {
    id: String,
    owner_session_id: Option<String>,
    owner_role: Option<String>,
    owner_epoch: Option<i64>,
    state: String,
    outcome: Option<String>,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    delivered_at: Option<i64>,
    acknowledged_at: Option<i64>,
    deadline_at: Option<i64>,
    budget_ms: Option<i64>,
    budget_basis: String,
    episode: i64,
    revision: i64,
    subject_refs: String,
}

impl Handoff {
    fn response(&self, refs: &Refs) -> Value {
        json!({"id":self.id,"revision":self.revision,"state":self.state,"outcome":self.outcome,
            "owner":self.owner_session_id,"role":self.owner_role,"issuer":refs.issuer,"artifact":refs.artifact,
            "intended_action":refs.intended_action,"deadline_at":self.deadline_at,"summary":refs.summary})
    }
}

async fn artifact(st: &HeadState, realm: &str, issuer: &str, artifact: &Artifact) -> Result<()> {
    match artifact {
        Artifact::Document { id, revision } => {
            ensure!(*revision > 0, bad_request("no such document version"));
            crate::docs::read(st, realm, id, &c6_api::docs::DocRead { at: Some(*revision), view: "outline".into(), ..Default::default() })
                .await?;
        }
        Artifact::Output { session_id, seq } => {
            ensure!(
                session_id == issuer && *seq > 0 && *seq <= i64::MAX as u64,
                bad_request("an output artifact must be your own published Output")
            );
            let data: Option<Vec<u8>> = sqlx::query_scalar(
                "SELECT e.data FROM events e JOIN sessions s ON s.id=e.session_id WHERE s.realm=? AND s.id=? AND e.seq=?",
            )
            .bind(realm)
            .bind(session_id)
            .bind(*seq as i64)
            .fetch_optional(st.store.pool())
            .await?;
            let event = c6_proto::SessionEvent::decode(data.ok_or_else(|| not_found("no such published output"))?.as_slice())?;
            ensure!(
                matches!(event.kind, Some(c6_proto::session_event::Kind::Output(_))),
                bad_request("that journal version is not a published Output")
            );
        }
    }
    Ok(())
}

async fn recipient(st: &HeadState, issuer: &SessionRow, request: &Request) -> Result<(Option<SessionRow>, Option<String>, Option<String>)> {
    match (&request.to_session, &request.to_role) {
        (Some(id), None) => {
            let to = st
                .store
                .session(id)
                .await?
                .filter(|s| s.realm == issuer.realm && !s.incognito && s.archived == 0 && !s.observed && s.status != "failed")
                .ok_or_else(|| not_found("no such available hand-off recipient"))?;
            ensure!(
                !to.parent_id.as_deref().is_some_and(|id| st.store.is_incognito(id)),
                not_found("no such available hand-off recipient")
            );
            ensure!(to.id != issuer.id, bad_request("a hand-off must name another receiver"));
            Ok((Some(to), None, None))
        }
        (None, Some(role)) => {
            let Some((root, _, topology)) = crate::sessions::handoff_topology(st, issuer).await? else {
                return Err(bad_request("role hand-offs require an original topology instance"));
            };
            ensure!(topology.role(role).is_some(), bad_request("that role is not in this topology instance"));
            Ok((None, Some(role.clone()), Some(root)))
        }
        _ => Err(bad_request("supply exactly one of to_session or to_role")),
    }
}

async fn row(tx: &mut SqliteConnection, realm: &str, id: &str) -> Result<Handoff> {
    sqlx::query_as("SELECT * FROM obligations WHERE realm=? AND id=? AND kind='handoff'")
        .bind(realm)
        .bind(id)
        .fetch_optional(tx)
        .await?
        .ok_or_else(|| not_found("no such hand-off"))
}

async fn receiver_current(tx: &mut SqliteConnection, session: Option<&SessionRow>) -> Result<()> {
    if let Some(session) = session {
        let current: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND realm=? AND worker_id=? AND ownership_epoch=? AND archived=0 AND observed=0 AND status!='failed')")
            .bind(&session.id).bind(&session.realm).bind(&session.worker_id).bind(session.ownership_epoch).fetch_one(tx).await?;
        ensure!(current, conflict("the receiver changed; resolve it again"));
    }
    Ok(())
}

async fn notice(
    tx: &mut SqliteConnection,
    realm: &str,
    recipient: &str,
    handoff: &Handoff,
    action: &str,
    refs: &Refs,
) -> Result<Option<c6_core::WorkerId>> {
    let to: Option<SessionRow> = sqlx::query_as("SELECT * FROM sessions WHERE realm=? AND id=? AND archived=0 AND observed=0")
        .bind(realm)
        .bind(recipient)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(to) = to else {
        return Ok(None);
    };
    let command = format!("handoff:{}:{}:{action}", handoff.id, handoff.revision);
    let text = format!(
        "Hand-off {} revision {}: {action}. Issuer {}; owner {:?}; role {:?}. Artifact {}. Intended action: {}. Outcome: {:?}. {}\nUse handoff get for the current revision. Claim before work; the issuer explicitly acknowledges the outcome. This grants no additional permissions.",
        handoff.id,
        handoff.revision,
        refs.issuer,
        handoff.owner_session_id,
        refs.role,
        serde_json::to_string(&refs.artifact)?,
        refs.intended_action,
        handoff.outcome,
        refs.summary.as_deref().unwrap_or("")
    );
    Ok(Some(
        crate::remote::queue_task_notice(
            tx,
            &to,
            &command,
            c6_proto::TaskNotice {
                kind: "handoff".into(),
                title: format!("Artifact hand-off: {action}"),
                status: action.into(),
                task_id: handoff.id.clone(),
                markdown: text,
                ..Default::default()
            },
        )
        .await?,
    ))
}

pub(crate) async fn for_session(st: &HeadState, actor: &SessionRow, params: &Value) -> Result<Value> {
    ensure!(!actor.incognito, crate::forbidden("hand-offs are unavailable in incognito"));
    let mut params = params.clone();
    if let Some(object) = params.as_object_mut() {
        object.remove("session_id");
    }
    let request: Request = serde_json::from_value(params).map_err(|_| bad_request("invalid hand-off request"))?;
    let now = now_ms();
    ensure!(request.summary.as_ref().is_none_or(|s| s.chars().count() <= 4000), bad_request("hand-off summary is too long"));
    ensure!(
        request.deadline_at.is_none_or(|due| due > 0 && due <= now.saturating_add(365 * 86400000)),
        bad_request("invalid hand-off deadline")
    );
    if request.action == "create" {
        return create(st, actor, &request, now).await;
    }
    let reassignment = if request.action == "reassign" { Some(recipient(st, actor, &request).await?) } else { None };
    let membership = crate::sessions::handoff_topology(st, actor).await?;
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    let mut handoff = row(&mut tx, &actor.realm, request.id.as_deref().ok_or_else(|| bad_request("id is required"))?).await?;
    let mut refs: Refs = serde_json::from_str(&handoff.subject_refs)?;
    let eligible_role =
        membership.as_ref().is_some_and(|(root, role, _)| refs.topology.as_ref() == Some(root) && refs.role.as_ref() == Some(role));
    let receiver = refs.recipient.as_deref() == Some(actor.id.as_str()) || eligible_role;
    let issuer = refs.issuer == actor.id;
    let owner = handoff.owner_session_id.as_deref() == Some(actor.id.as_str());
    ensure!(issuer || owner || receiver, not_found("no such hand-off"));
    if request.action == "get" {
        return Ok(handoff.response(&refs));
    }
    ensure!(request.expected_revision == Some(handoff.revision), conflict("hand-off changed; get its current revision"));
    ensure!(!matches!(handoff.state.as_str(), "acknowledged" | "abandoned"), conflict("hand-off is already settled"));
    let current: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND realm=? AND worker_id=? AND ownership_epoch=?)")
            .bind(&actor.id)
            .bind(&actor.realm)
            .bind(&actor.worker_id)
            .bind(actor.ownership_epoch)
            .fetch_one(&mut *tx)
            .await?;
    ensure!(current, conflict("the session owner changed; retry on its current worker"));
    let mut target = None;
    let mut withdrawn = None;
    match request.action.as_str() {
        "claim" => {
            ensure!(
                receiver && handoff.state == "created" && refs.declined_by.as_deref() != Some(&actor.id),
                conflict("this session cannot claim this hand-off")
            );
            handoff.owner_session_id = Some(actor.id.clone());
            handoff.owner_epoch = Some(actor.ownership_epoch);
            handoff.state = "started".into();
            handoff.started_at = Some(now);
            target = Some(refs.issuer.clone());
        }
        "decline" => {
            ensure!(
                (receiver && handoff.state == "created") || (owner && handoff.state == "started"),
                conflict("this session cannot decline this hand-off")
            );
            ensure!(request.summary.as_ref().is_some_and(|s| !s.trim().is_empty()), bad_request("give a decline reason"));
            handoff.owner_session_id = None;
            handoff.owner_epoch = None;
            handoff.state = "created".into();
            handoff.started_at = None;
            refs.declined_by = Some(actor.id.clone());
            refs.summary = request.summary.clone();
            target = Some(refs.topology.clone().unwrap_or_else(|| refs.issuer.clone()));
        }
        "reassign" => {
            ensure!(
                issuer && matches!(handoff.state.as_str(), "created" | "started"),
                crate::forbidden("only the issuer may reassign unfinished work")
            );
            ensure!(request.summary.as_ref().is_some_and(|s| !s.trim().is_empty()), bad_request("give a reassignment reason"));
            let (to, role, topology) = reassignment.expect("resolved before taking the writer");
            receiver_current(&mut tx, to.as_ref()).await?;
            withdrawn = handoff.owner_session_id.clone();
            refs.recipient = to.as_ref().map(|s| s.id.clone());
            refs.role = role.clone();
            refs.topology = topology;
            refs.declined_by = None;
            refs.summary = request.summary.clone();
            handoff.owner_session_id = refs.recipient.clone();
            handoff.owner_epoch = to.map(|s| s.ownership_epoch);
            handoff.owner_role = role;
            handoff.state = "created".into();
            handoff.started_at = None;
            target = refs.recipient.clone().or(refs.topology.clone());
        }
        "complete" => {
            ensure!(
                owner && handoff.owner_epoch == Some(actor.ownership_epoch) && handoff.state == "started",
                conflict("claim this hand-off before completing it")
            );
            ensure!(
                request.outcome.as_deref().is_some_and(|o| matches!(o, "completed" | "failed" | "cancelled")),
                bad_request("give an explicit completion outcome")
            );
            ensure!(request.summary.as_ref().is_some_and(|s| !s.trim().is_empty()), bad_request("give an outcome summary"));
            handoff.state = "finished".into();
            handoff.finished_at = Some(now);
            handoff.outcome = request.outcome.clone();
            refs.summary = request.summary.clone();
            refs.result_command = Some(format!("handoff:{}:{}:complete", handoff.id, handoff.revision + 1));
            target = Some(refs.issuer.clone());
        }
        "acknowledge" => {
            ensure!(
                issuer && matches!(handoff.state.as_str(), "finished" | "delivered"),
                crate::forbidden("only the issuer may acknowledge a completed outcome")
            );
            handoff.state = "acknowledged".into();
            handoff.delivered_at.get_or_insert(now);
            handoff.acknowledged_at = Some(now);
        }
        _ => return Err(bad_request("unknown hand-off action")),
    }
    handoff.revision += 1;
    handoff.episode += 1;
    if matches!(handoff.state.as_str(), "finished" | "delivered") {
        handoff.budget_ms = Some(super::exact::setting(&mut tx, &actor.realm, "receipt_ms", 120000, 1000, 3600000).await?);
        handoff.budget_basis = "receipt".into();
        handoff.deadline_at = Some(now + handoff.budget_ms.unwrap());
    } else if handoff.state == "acknowledged" {
        handoff.deadline_at = None;
    } else if handoff.budget_basis != "explicit_handoff" {
        handoff.deadline_at = Some(now + handoff.budget_ms.unwrap_or(1800000));
    }
    let changed = sqlx::query("UPDATE obligations SET owner_session_id=?,owner_role=?,owner_epoch=?,state=?,outcome=?,started_at=?,finished_at=?,delivered_at=?,acknowledged_at=?,deadline_at=?,next_action_at=?,budget_ms=?,budget_basis=?,episode=?,escalation_level=0,revision=?,state_since=?,subject_refs=?,last_error=NULL WHERE id=? AND revision=?")
        .bind(&handoff.owner_session_id).bind(&handoff.owner_role).bind(handoff.owner_epoch).bind(&handoff.state).bind(&handoff.outcome)
        .bind(handoff.started_at).bind(handoff.finished_at).bind(handoff.delivered_at).bind(handoff.acknowledged_at).bind(handoff.deadline_at).bind(handoff.deadline_at)
        .bind(handoff.budget_ms).bind(&handoff.budget_basis).bind(handoff.episode).bind(handoff.revision).bind(now).bind(serde_json::to_string(&refs)?)
        .bind(&handoff.id).bind(handoff.revision-1).execute(&mut *tx).await?.rows_affected();
    ensure!(changed == 1, conflict("hand-off changed; get its current revision"));
    sqlx::query("INSERT INTO obligation_events VALUES(?,?,?,?,?)")
        .bind(&handoff.id)
        .bind(format!("handoff:{}:{}", handoff.revision, request.action))
        .bind(&handoff.state)
        .bind(now)
        .bind(json!({"actor":actor.id,"epoch":actor.ownership_epoch,"action":request.action}).to_string())
        .execute(&mut *tx)
        .await?;
    let wake =
        if let Some(target) = target { notice(&mut tx, &actor.realm, &target, &handoff, &request.action, &refs).await? } else { None };
    let withdrawn_wake = if let Some(previous) = withdrawn.filter(|previous| Some(previous) != handoff.owner_session_id.as_ref()) {
        notice(&mut tx, &actor.realm, &previous, &handoff, "assignment_withdrawn", &refs).await?
    } else {
        None
    };
    tx.commit().await?;
    for worker in wake.into_iter().chain(withdrawn_wake) {
        st.registry.deliver(worker);
    }
    st.registry.bump();
    st.attention.changed();
    Ok(handoff.response(&refs))
}

async fn create(st: &HeadState, actor: &SessionRow, request: &Request, now: i64) -> Result<Value> {
    let source = request
        .source_id
        .as_deref()
        .filter(|id| !id.is_empty() && id.len() <= 512)
        .ok_or_else(|| bad_request("missing hand-off source identity"))?;
    let action = request
        .intended_action
        .as_deref()
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 4000)
        .ok_or_else(|| bad_request("give a bounded intended action"))?;
    let art = request.artifact.as_ref().ok_or_else(|| bad_request("an exact artifact version is required"))?;
    artifact(st, &actor.realm, &actor.id, art).await?;
    let (to, role, topology) = recipient(st, actor, request).await?;
    let refs = Refs {
        issuer: actor.id.clone(),
        admission: json!({"to_session":request.to_session,"to_role":request.to_role,"deadline_at":request.deadline_at}),
        recipient: to.as_ref().map(|s| s.id.clone()),
        role: role.clone(),
        topology,
        artifact: art.clone(),
        intended_action: action.into(),
        declined_by: None,
        summary: None,
        result_command: None,
    };
    let key = json!([actor.id, source]).to_string();
    let mut tx = st.store.pool().begin_with("BEGIN IMMEDIATE").await?;
    receiver_current(&mut tx, to.as_ref()).await?;
    let current: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND realm=? AND worker_id=? AND ownership_epoch=?)")
            .bind(&actor.id)
            .bind(&actor.realm)
            .bind(&actor.worker_id)
            .bind(actor.ownership_epoch)
            .fetch_one(&mut *tx)
            .await?;
    ensure!(current, conflict("the session owner changed; retry on its current worker"));
    if let Some(existing) = sqlx::query_as::<_, Handoff>("SELECT * FROM obligations WHERE realm=? AND kind='handoff' AND idempotency_key=?")
        .bind(&actor.realm)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?
    {
        let saved: Refs = serde_json::from_str(&existing.subject_refs)?;
        ensure!(
            saved.artifact == refs.artifact && saved.intended_action == refs.intended_action && saved.admission == refs.admission,
            conflict("this source already admitted a different hand-off")
        );
        return Ok(existing.response(&saved));
    }
    let budget = super::exact::setting(&mut tx, &actor.realm, "work_ms", 1800000, 1000, 86400000).await?;
    let due = request.deadline_at.unwrap_or(now + budget);
    // Capture authorized work/project scope from the issuer via the existing
    // admission trigger, then bind the requested receiver in this same TX.
    let id:String = sqlx::query_scalar("INSERT INTO obligations(realm,kind,idempotency_key,owner_session_id,owner_role,owner_epoch,waiter_type,waiter_id,subject_refs,created_at,state_since,deadline_at,next_action_at,budget_ms,budget_basis) VALUES(?,'handoff',?,?,?,?, 'session',?,?,?,?,?,?,?,?) RETURNING id")
        .bind(&actor.realm).bind(key).bind(&actor.id).bind(&actor.agent).bind(actor.ownership_epoch).bind(&actor.id)
        .bind(serde_json::to_string(&refs)?).bind(now).bind(now).bind(due).bind(due).bind(budget)
        .bind(if request.deadline_at.is_some(){"explicit_handoff"}else{"default_work"}).fetch_one(&mut *tx).await?;
    let grace = super::exact::setting(&mut tx, &actor.realm, "receipt_ms", 120000, 1000, 3600000).await?;
    sqlx::query("UPDATE obligations SET owner_session_id=?,owner_role=?,owner_epoch=?,start_grace_ms=? WHERE id=?")
        .bind(to.as_ref().map(|s| &s.id))
        .bind(role)
        .bind(to.as_ref().map(|s| s.ownership_epoch))
        .bind(grace)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    let handoff = row(&mut tx, &actor.realm, &id).await?;
    let target = refs.recipient.as_ref().or(refs.topology.as_ref()).unwrap_or(&refs.issuer);
    let wake = notice(&mut tx, &actor.realm, target, &handoff, "create", &refs).await?;
    tx.commit().await?;
    if let Some(worker) = wake {
        st.registry.deliver(worker);
    }
    st.registry.bump();
    st.attention.changed();
    Ok(handoff.response(&refs))
}

pub(super) async fn receipt(tx: &mut SqliteConnection, session: &str, command: &str, now: i64, reference: &str) -> Result<()> {
    let ids:Vec<String> = sqlx::query_scalar("SELECT o.id FROM obligations o JOIN sessions s ON s.realm=o.realm AND s.id=? WHERE o.kind='handoff' AND o.waiter_id=s.id AND o.state='finished' AND json_extract(o.subject_refs,'$.result_command')=?")
        .bind(session).bind(command).fetch_all(&mut *tx).await?;
    for id in ids {
        super::exact::advance(tx, &id, "delivered", now, reference, "").await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_proto::{SessionEvent, session_event::Kind};

    async fn fixture() -> (tempfile::TempDir, crate::Head, c6_testkit::MockLlm, SessionRow, SessionRow) {
        let (dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        head.state.shutdown.cancel();
        let worker = c6_core::WorkerId::new();
        sqlx::query("UPDATE sessions SET worker_id=? WHERE id='session'")
            .bind(worker.to_string())
            .execute(head.state.store.pool())
            .await
            .unwrap();
        for (id, realm) in [("receiver", "home"), ("replacement", "home"), ("outsider", "other")] {
            sqlx::query("INSERT INTO sessions(id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm) VALUES(?,?,'Receiver','','cc','opus','idle',1,1,?)")
                .bind(id).bind(worker.to_string()).bind(realm).execute(head.state.store.pool()).await.unwrap();
        }
        head.state
            .store
            .ingest(
                worker,
                "session",
                &[SessionEvent {
                    seq: 1,
                    ts_ms: 1,
                    kind: Some(Kind::Output(c6_proto::Output { name: "artifact.txt".into(), ..Default::default() })),
                }],
            )
            .await
            .unwrap();
        let issuer = head.state.store.session("session").await.unwrap().unwrap();
        let receiver = head.state.store.session("receiver").await.unwrap().unwrap();
        (dir, head, mock, issuer, receiver)
    }

    fn admission() -> Value {
        json!({"action":"create","source_id":"call-a","to_session":"receiver",
            "artifact":{"kind":"output","session_id":"session","seq":1},"intended_action":"Review the exact artifact"})
    }

    #[tokio::test]
    async fn handoff_requires_claim_exact_revision_and_explicit_issuer_acknowledgment() {
        let (_dir, head, _mock, issuer, receiver) = fixture().await;
        let st = &head.state;
        let created = for_session(st, &issuer, &admission()).await.unwrap();
        assert_eq!(created["state"], "created");
        assert_eq!(for_session(st, &issuer, &admission()).await.unwrap(), created);
        let id = created["id"].as_str().unwrap();
        let mutate = |action, revision| {
            json!({"action":action,"id":id,"expected_revision":revision,
            "outcome":"completed","summary":"Reviewed"})
        };
        assert!(for_session(st, &receiver, &mutate("complete", 1)).await.is_err());
        let claimed = for_session(st, &receiver, &mutate("claim", 1)).await.unwrap();
        assert_eq!(claimed["state"], "started");
        assert!(for_session(st, &receiver, &mutate("claim", 1)).await.is_err());
        let finished = for_session(st, &receiver, &mutate("complete", 2)).await.unwrap();
        assert_eq!(finished["state"], "finished");
        assert!(for_session(st, &receiver, &mutate("acknowledge", 3)).await.is_err());
        // Neither an unrelated receipt nor merely queueing the result delivers it.
        let mut tx = st.store.pool().begin().await.unwrap();
        receipt(&mut tx, &issuer.id, "unrelated", 10, "test:unrelated").await.unwrap();
        assert_eq!(row(&mut tx, "home", id).await.unwrap().state, "finished");
        tx.commit().await.unwrap();
        st.store
            .ingest(
                issuer.worker_id.parse().unwrap(),
                &issuer.id,
                &[SessionEvent {
                    seq: 2,
                    ts_ms: 2,
                    kind: Some(Kind::InputDelivered(c6_proto::InputDelivered {
                        command_id: format!("handoff:{id}:3:complete"),
                        ..Default::default()
                    })),
                }],
            )
            .await
            .unwrap();
        let delivered = for_session(st, &issuer, &json!({"action":"get","id":id})).await.unwrap();
        assert_eq!(delivered["state"], "delivered");
        // Journal delivery increments the optimistic revision; fetch it first.
        let acknowledged = for_session(st, &issuer, &mutate("acknowledge", delivered["revision"].as_i64().unwrap())).await.unwrap();
        assert_eq!(acknowledged["state"], "acknowledged");
        assert!(for_session(st, &issuer, &mutate("acknowledge", acknowledged["revision"].as_i64().unwrap())).await.is_err());
    }

    #[tokio::test]
    async fn handoff_role_claim_is_scoped_to_original_instance_not_sidechat_or_template() {
        let (_dir, head, _mock, issuer, _) = fixture().await;
        let st = &head.state;
        let topology = json!({"id":"review","revision":1,"name":"Review","kind":"development","playbook":"Review",
            "roles":[{"name":"lead","count":1,"prompt":"Lead","capabilities":{}},
                     {"name":"reviewer","count":1,"prompt":"Review","capabilities":{}}]});
        for root in ["session", "replacement"] {
            let command = c6_proto::SessionCommand {
                command_id: format!("topology:{root}"),
                session_id: root.into(),
                kind: Some(c6_proto::session_command::Kind::Create(c6_proto::CreateSession {
                    topology_json: Some(topology.to_string()),
                    ..Default::default()
                })),
                ..Default::default()
            };
            st.store
                .enqueue_command(&crate::store::NewCommand {
                    id: &command.command_id,
                    session_id: root,
                    worker_id: issuer.worker_id.parse().unwrap(),
                    data: command.encode_to_vec(),
                    text: None,
                })
                .await
                .unwrap();
        }
        for (id, parent, call, template) in [
            ("role", "session", Some("call"), ""),
            ("other-instance", "replacement", Some("call"), ""),
            ("sidechat", "session", None, ""),
            ("template", "session", Some("call"), "standalone"),
        ] {
            let mut child = issuer.clone();
            child.id = id.into();
            child.parent_id = Some(parent.into());
            child.parent_call_id = call.map(str::to_owned);
            child.remote_template = template.into();
            st.store.create_session(&child, &[], false).await.unwrap();
            st.store
                .ingest(
                    issuer.worker_id.parse().unwrap(),
                    id,
                    &[SessionEvent {
                        seq: 1,
                        ts_ms: 1,
                        kind: Some(Kind::Started(c6_proto::SessionStarted { topology_role: "reviewer".into(), ..Default::default() })),
                    }],
                )
                .await
                .unwrap();
        }
        let mut request = admission();
        request.as_object_mut().unwrap().remove("to_session");
        request["to_role"] = json!("reviewer");
        let created = for_session(st, &issuer, &request).await.unwrap();
        assert!(created["owner"].is_null(), "a role label is not a durable claim");
        let claim = json!({"action":"claim","id":created["id"],"expected_revision":1});
        for id in ["other-instance", "sidechat", "template"] {
            let session = st.store.session(id).await.unwrap().unwrap();
            assert!(for_session(st, &session, &claim).await.is_err(), "{id} must not claim another instance's hand-off");
        }
        let role = st.store.session("role").await.unwrap().unwrap();
        let claimed = for_session(st, &role, &claim).await.unwrap();
        assert_eq!(claimed["owner"], "role");
        assert_eq!(claimed["state"], "started");
    }

    #[tokio::test]
    async fn handoff_replay_scope_and_reassignment_are_fenced() {
        let (_dir, head, _mock, issuer, receiver) = fixture().await;
        let st = &head.state;
        let created = for_session(st, &issuer, &admission()).await.unwrap();
        let id = created["id"].as_str().unwrap();
        let mut changed = admission();
        changed["to_session"] = json!("replacement");
        assert!(for_session(st, &issuer, &changed).await.is_err());
        changed["source_id"] = json!("other-call");
        changed["to_session"] = json!("outsider");
        assert!(for_session(st, &issuer, &changed).await.is_err());
        changed["to_session"] = json!("receiver");
        changed["artifact"]["seq"] = json!(99);
        assert!(for_session(st, &issuer, &changed).await.is_err());
        let outsider = st.store.session("outsider").await.unwrap().unwrap();
        assert!(for_session(st, &outsider, &json!({"action":"get","id":id})).await.is_err());
        for_session(st, &receiver, &json!({"action":"claim","id":id,"expected_revision":1})).await.unwrap();
        let reassigned = for_session(
            st,
            &issuer,
            &json!({"action":"reassign","id":id,"expected_revision":2,
            "to_session":"replacement","summary":"A different reviewer is needed"}),
        )
        .await
        .unwrap();
        assert_eq!(reassigned["state"], "created");
        assert_eq!(reassigned["owner"], "replacement");
        assert!(
            for_session(
                st,
                &receiver,
                &json!({"action":"complete","id":id,"expected_revision":3,
            "outcome":"completed","summary":"Old claim"})
            )
            .await
            .is_err()
        );
        let withdrawals: i64 = sqlx::query_scalar("SELECT count(*) FROM commands WHERE session_id='receiver' AND id=?")
            .bind(format!("handoff:{id}:3:assignment_withdrawn"))
            .fetch_one(st.store.pool())
            .await
            .unwrap();
        assert_eq!(withdrawals, 1);
        let replacement = st.store.session("replacement").await.unwrap().unwrap();
        let declined = for_session(
            st,
            &replacement,
            &json!({"action":"decline","id":id,"expected_revision":3,
            "summary":"Cannot take this review"}),
        )
        .await
        .unwrap();
        assert_eq!(declined["state"], "created");
        assert!(declined["owner"].is_null());
        assert!(for_session(st, &replacement, &json!({"action":"claim","id":id,"expected_revision":4})).await.is_err());
        for_session(
            st,
            &issuer,
            &json!({"action":"reassign","id":id,"expected_revision":4,
            "to_session":"receiver","summary":"Return to the first reviewer"}),
        )
        .await
        .unwrap();
        let resumed = for_session(st, &receiver, &json!({"action":"claim","id":id,"expected_revision":5})).await.unwrap();
        assert_eq!(resumed["state"], "started");
        let mut stale = issuer.clone();
        stale.ownership_epoch += 1;
        assert!(for_session(st, &stale, &admission()).await.is_err());
    }
}
