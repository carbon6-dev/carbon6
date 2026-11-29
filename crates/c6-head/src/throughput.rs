//! A small watcher, not a trial engine: batch evidence gates one wording call,
//! decisions retain proposals/results, and topology record history owns edits.
use c6_api::topology::{Batch, BatchDetail, BatchState, Topology, TopologyBatchStats};
use c6_api::watchers::WatcherDef;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{HeadState, bad_request, realms::Caller, store::SessionRow};

const WAIT_MS: u64 = 10 * 60 * 1000;
const DAY_MS: i64 = 86_400_000;

/// All thresholds are deterministic. Durations include unfinished batches;
/// first-pass and review checks need several samples before drawing a conclusion.
pub(crate) fn checks(stats: &TopologyBatchStats, details: &[BatchDetail]) -> Vec<String> {
    use BatchState::*;
    let mut found = Vec::new();
    let waiting = |state| {
        details
            .iter()
            .filter(|d| {
                d.batch.topology_id.as_deref() == Some(stats.topology_id.as_str())
                    && d.batch.topology_revision == Some(stats.topology_revision)
                    && d.batch.state == state
                    && d.as_of.saturating_sub(d.batch.updated_at) >= WAIT_MS as i64
            })
            .count()
    };
    if waiting(Accepted) > 0 && !details.iter().any(|d| d.batch.state == Integrating) {
        found.push(format!("Integrator idle: {} accepted batches waiting at least {WAIT_MS}ms", waiting(Accepted)));
    }
    if waiting(Submitted) >= 2 {
        found.push(format!("Lead review queue: {} submitted batches waiting at least {WAIT_MS}ms", waiting(Submitted)));
    }
    if stats.finished_batches >= 3 && stats.first_pass_green_rate.is_some_and(|r| r < 0.7) {
        found.push(format!("Low first-pass green: {}/{}", stats.first_pass_green_batches, stats.finished_batches));
    }
    if stats.batches >= 3 && stats.review_rounds_per_batch.is_some_and(|r| r > 2.0) {
        found.push(format!("Many review rounds: {:.2} per batch", stats.review_rounds_per_batch.unwrap_or(0.0)));
    }
    if waiting(ChangesRequested) > 0 {
        found.push(format!(
            "Implementers waiting on findings: {} changes-requested batches waiting at least {WAIT_MS}ms",
            waiting(ChangesRequested)
        ));
    }
    found
}

fn due(finished: usize, last: Option<(usize, i64)>, n: usize, now: i64) -> bool {
    let (seen, at) = last.unwrap_or((0, now));
    finished.saturating_sub(seen) >= n || now.saturating_sub(at) >= DAY_MS
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Evidence {
    topology: Topology,
    current: TopologyBatchStats,
    previous: Option<TopologyBatchStats>,
    details: Vec<BatchDetail>,
    checks: Vec<String>,
}

/// Shared with the tests: a healthy board cannot invoke even the wording model.
async fn word<F, Fut>(evidence: &Evidence, model: F) -> anyhow::Result<Option<Value>>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Value>>,
{
    if evidence.checks.is_empty() {
        return Ok(None);
    }
    Ok(Some(model(serde_json::to_string_pretty(evidence)?).await?))
}

pub(crate) async fn run(st: &HeadState, def: &WatcherDef, lead: &SessionRow, now: i64) -> anyhow::Result<()> {
    if lead.archived != 0 || !def.enabled {
        return Ok(());
    }
    // Read all revisions on relevant boards, just as topologies.stats does, so
    // overlapping integration on an older revision is not mistaken for idle.
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT b.data FROM topology_batches b JOIN sessions s ON s.id=b.lead WHERE s.realm=? ORDER BY b.lead,b.id")
            .bind(&lead.realm)
            .fetch_all(&st.store.pool)
            .await?;
    let batches = rows.iter().map(|s| serde_json::from_str(s)).collect::<Result<Vec<Batch>, _>>()?;
    let Some(latest) = batches.iter().filter(|b| b.lead == lead.id).max_by_key(|b| b.created_at) else { return Ok(()) };
    let Some(topology_id) = latest.topology_id.as_deref() else { return Ok(()) };
    let topology = crate::topologies::get(st, &lead.realm, topology_id).await?;
    let n = usize::try_from(def.threshold.max(1)).unwrap_or(5);
    measure(st, &topology, &lead.realm, &batches, n, now).await?;
    let finished = batches.iter().filter(|b| b.lead == lead.id && matches!(b.state, BatchState::Green | BatchState::Red)).count();
    let cursor = format!("topology.throughput.look.{}", lead.id);
    let last = st.store.setting(&cursor).await?.and_then(|s| serde_json::from_str::<(usize, i64)>(&s).ok());
    if !due(finished, last, n, now) {
        // Start the daily clock even on a new, quiet board; no watcher session
        // or model call is needed to remember the first observation.
        if last.is_none() {
            st.store.set_setting(&cursor, &serde_json::to_string(&(0usize, now))?).await?;
        }
        return Ok(());
    }
    st.store.set_setting(&cursor, &serde_json::to_string(&(finished, now))?).await?;
    if proposals(st, &lead.realm, &topology.id).await?.iter().any(|d| {
        let p = &d.context["topology_proposal"];
        matches!(d.state.as_str(), "open" | "snoozed")
            || (p["applied_revision"].as_u64() == Some(topology.revision) && p["measurement"].is_null())
    }) {
        return Ok(());
    }
    let current = crate::batches::batch_stats(&topology.id, topology.revision, &lead.realm, &batches, now);
    let previous =
        (topology.revision > 1).then(|| crate::batches::batch_stats(&topology.id, topology.revision - 1, &lead.realm, &batches, now));
    // Detect queue problems on this board only, not across unrelated leads.
    let board: Vec<_> = batches.iter().filter(|b| b.lead == lead.id).cloned().map(|b| crate::batches::batch_detail(b, now)).collect();
    let detected = checks(&current, &board);
    // Include the samples underlying both aggregate revisions, not just the
    // waking lead's samples. Integration masking still uses every revision.
    let details = batches
        .iter()
        .filter(|b| {
            b.topology_id.as_deref() == Some(topology.id.as_str())
                && b.topology_revision.is_some_and(|r| r == topology.revision || r.checked_add(1) == Some(topology.revision))
        })
        .cloned()
        .map(|b| crate::batches::batch_detail(b, now))
        .collect();
    let evidence = Evidence { checks: detected, topology, current, previous, details };
    let answer = word(&evidence, |data| async move {
        if def.daily_tokens > 0 && crate::watchers::spent(st, &def.name).await >= def.daily_tokens as i64 {
            return Err(bad_request("throughput watcher is over its daily budget"));
        }
        let (connection, model) = crate::watchers::model_for(st, def, &lead.realm, Some(lead)).await?;
        let prompt = crate::prompts::get(st, &def.agenda, &lead.realm).await.replace("{{evidence}}", &data);
        let (answer, usage) =
            crate::watchers::ask_json(st, &lead.realm, "topology throughput", &lead.id, &connection, &model, prompt).await?;
        crate::watchers::spend(st, &def.name, (usage.input_tokens + usage.output_tokens) as i64).await;
        Ok(answer)
    })
    .await?;
    if let Some(answer) = answer {
        let after: Topology = serde_json::from_value(answer["topology"].clone())?;
        open(st, &lead.realm, &evidence, after, answer["effect"].as_str().unwrap_or(""), None).await?;
    }
    Ok(())
}

fn validate_edit(before: &Topology, after: &Topology) -> anyhow::Result<()> {
    after.validate().map_err(bad_request)?;
    if before.id != after.id || before.revision != after.revision || before.name != after.name || before.kind != after.kind {
        return Err(bad_request("a throughput proposal may edit only the playbook and roles"));
    }
    if before == after {
        return Err(bad_request("the proposal does not change the topology"));
    }
    Ok(())
}

fn diff(before: &Topology, after: &Topology) -> anyhow::Result<String> {
    // JSON preserves every role/capability and escapes embedded line fences.
    let before = serde_json::to_string_pretty(&json!({"playbook": before.playbook, "roles": before.roles}))?;
    let after = serde_json::to_string_pretty(&json!({"playbook": after.playbook, "roles": after.roles}))?;
    Ok(format!(
        "```diff\n{}\n{}\n```",
        before.lines().map(|s| format!("-{s}")).collect::<Vec<_>>().join("\n"),
        after.lines().map(|s| format!("+{s}")).collect::<Vec<_>>().join("\n")
    ))
}

async fn open(
    st: &HeadState,
    realm: &str,
    evidence: &Evidence,
    after: Topology,
    effect: &str,
    reverting: Option<i64>,
) -> anyhow::Result<c6_api::Decision> {
    validate_edit(&evidence.topology, &after)?;
    if effect.trim().is_empty() {
        return Err(bad_request("a proposal needs its expected effect"));
    }
    let card = c6_api::DecisionIn {
        kind: "approve".into(),
        title: if reverting.is_some() {
            format!("Revert throughput edit: {}", after.name)
        } else {
            format!("Improve topology: {}", after.name)
        },
        document: format!(
            "{}\n\nExpected effect: {effect}\n\n{}\n\nBatch evidence:\n```json\n{}\n```",
            evidence.checks.join("\n"),
            diff(&evidence.topology, &after)?,
            serde_json::to_string_pretty(&json!({"current": evidence.current, "previous": evidence.previous}))?
        ),
        context: json!({"topology_proposal": {"before": evidence.topology, "after": after, "baseline": evidence.current, "checks": evidence.checks, "reverting": reverting}}),
        source: "topology-throughput".into(),
        options: vec![
            c6_api::DecisionOption { label: "Accept".into(), does: "Apply this edit as a new topology record revision.".into() },
            c6_api::DecisionOption { label: "Reject".into(), does: "Keep the topology unchanged.".into() },
        ],
        ..Default::default()
    };
    let reference = match reverting {
        Some(id) => format!("topology:{}:revert-{id}", after.id),
        None => format!("topology:{}:{}", after.id, uuid::Uuid::now_v7()),
    };
    crate::decisions::open(st, &card, realm, &reference).await
}

pub(crate) async fn proposals(st: &HeadState, realm: &str, id: &str) -> anyhow::Result<Vec<c6_api::Decision>> {
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM decisions WHERE realm=? AND ref LIKE 'topology:%' AND json_extract(context,'$.topology_proposal.before.id')=? ORDER BY id DESC")
        .bind(realm).bind(id).fetch_all(&st.store.pool).await?;
    let mut cards = Vec::new();
    for id in ids {
        if let Some(card) = crate::decisions::get(st, id).await? {
            cards.push(card);
        }
    }
    Ok(cards)
}

pub(crate) async fn decided(st: &HeadState, d: &c6_api::Decision, option: Option<&str>, caller: Option<&Caller>) -> anyhow::Result<()> {
    let caller = caller
        .filter(|c| c.human_origin(st.auth.required) && c.sees(&d.realm))
        .ok_or_else(|| crate::forbidden("only the user may accept topology edits"))?;
    if option == Some("Accept") {
        let p = &d.context["topology_proposal"];
        // An edit and its attribution commit together. If recording the
        // answer failed afterwards, retrying settles the card, not the edit.
        if p["applied_revision"].as_u64().is_some() {
            return Ok(());
        }
        let before: Topology = serde_json::from_value(p["before"].clone())?;
        let after: Topology = serde_json::from_value(p["after"].clone())?;
        validate_edit(&before, &after)?;
        crate::topologies::accept_proposal(st, &d.realm, &after, caller, d.id).await?;
    }
    Ok(())
}

/// Compare the same five metrics, with a 10% noise band. Any material
/// regression wins over an improvement elsewhere; absent samples are neutral.
fn comparison(before: &TopologyBatchStats, after: &TopologyBatchStats) -> (&'static str, Value) {
    use BatchState::*;
    let idle = |s: &TopologyBatchStats| {
        (s.accepted_wait_board_ms > 0).then(|| s.accepted_wait_without_integration_board_ms as f64 / s.accepted_wait_board_ms as f64)
    };
    let pairs = [
        ("idle accepted wait share", idle(before), idle(after), false),
        (
            "submitted median ms",
            before.median_duration_ms_by_state.get(&Submitted).copied(),
            after.median_duration_ms_by_state.get(&Submitted).copied(),
            false,
        ),
        ("first-pass green", before.first_pass_green_rate, after.first_pass_green_rate, true),
        ("review rounds", before.review_rounds_per_batch, after.review_rounds_per_batch, false),
        (
            "findings wait median ms",
            before.median_duration_ms_by_state.get(&ChangesRequested).copied(),
            after.median_duration_ms_by_state.get(&ChangesRequested).copied(),
            false,
        ),
    ];
    let mut better = false;
    let mut worse = false;
    for (_, old, new, higher_is_better) in &pairs {
        if let (Some(old), Some(new)) = (old, new) {
            let change = new - old;
            if change.abs() > (old.abs() * 0.1).max(0.01) {
                let improved = (change > 0.0) == *higher_is_better;
                better |= improved;
                worse |= !improved;
            }
        }
    }
    let result = if worse {
        "worse"
    } else if better {
        "improved"
    } else {
        "no change"
    };
    (
        result,
        json!({"result": result, "metrics": pairs.iter().map(|(name, old, new, _)| json!({"metric":name,"before":old,"after":new})).collect::<Vec<_>>(), "before_batches": before.finished_batches, "after_batches": after.finished_batches}),
    )
}

async fn measure(st: &HeadState, topology: &Topology, realm: &str, batches: &[Batch], n: usize, now: i64) -> anyhow::Result<()> {
    for d in proposals(st, realm, &topology.id).await? {
        let _guard = crate::card_chat::lock(st, d.id).await;
        let Some(d) = crate::decisions::get(st, d.id).await? else { continue };
        let p = &d.context["topology_proposal"];
        let Some(revision) = p["applied_revision"].as_u64() else { continue };
        if !p["measurement"].is_null() {
            continue;
        }
        let after = crate::batches::batch_stats(&topology.id, revision, realm, batches, now);
        if after.finished_batches < n {
            continue;
        }
        let before: TopologyBatchStats = serde_json::from_value(p["baseline"].clone())?;
        let (result, numbers) = comparison(&before, &after);
        // A revert is another ordinary decision, never an automatic edit.
        // Do not overwrite later, unrelated human changes with a stale revert.
        if result == "worse" && topology.revision == revision {
            let mut revert: Topology = serde_json::from_value(p["before"].clone())?;
            revert.revision = revision;
            let evidence = Evidence {
                topology: topology.clone(),
                current: after.clone(),
                previous: Some(before),
                details: vec![],
                checks: vec![format!("Revision {revision} measured worse: {numbers}")],
            };
            open(st, realm, &evidence, revert, "Restore the previous playbook and roles after a measured regression.", Some(d.id)).await?;
        }
        let text = format!("Throughput outcome: {result}\n\n```json\n{}\n```", serde_json::to_string_pretty(&numbers)?);
        let mut tx = st.store.pool.begin().await?;
        sqlx::query("INSERT INTO decision_discussion_messages (decision_id,role,text,created_at) VALUES (?,'assistant',?,?)")
            .bind(d.id)
            .bind(&text)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE decisions SET context=json_set(context,'$.topology_proposal.measurement',json(?)), document=document || ?, updated_at=? WHERE id=?")
            .bind(numbers.to_string()).bind(format!("\n\n{text}")).bind(now).bind(d.id).execute(&mut *tx).await?;
        tx.commit().await?;
        st.registry.bump();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realms::HOME;
    use c6_api::topology::{BatchChange, Role, RoleCapabilities};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn topology() -> Topology {
        Topology {
            id: "widget".into(),
            revision: 1,
            name: "Widget".into(),
            kind: "development".into(),
            playbook: "Review complete batches.".into(),
            roles: vec![Role {
                name: "lead".into(),
                count: 1,
                prompt: "Review batches.".into(),
                capabilities: RoleCapabilities::default(),
            }],
        }
    }

    fn batch(id: usize, topology: &Topology, visits: &[(BatchState, i64)]) -> Batch {
        Batch {
            id: format!("batch-{id}"),
            lead: "session".into(),
            owner: "producer".into(),
            topology_id: Some(topology.id.clone()),
            topology_revision: Some(topology.revision),
            title: "Widget batch".into(),
            branch: None,
            commits: vec![],
            state: visits.last().unwrap().0,
            note: String::new(),
            evidence: vec![],
            created_at: visits[0].1,
            updated_at: visits.last().unwrap().1,
            history: visits.iter().map(|&(state, at)| BatchChange { state, at, note: String::new(), evidence: vec![] }).collect(),
            findings: vec![],
        }
    }

    fn finished(topology: &Topology, n: usize, review_ms: i64, green: bool) -> Vec<Batch> {
        use BatchState::*;
        (0..n)
            .map(|i| {
                batch(
                    i,
                    topology,
                    &[
                        (Writing, 0),
                        (Submitted, 10),
                        (Accepted, 10 + review_ms),
                        (Integrating, 20 + review_ms),
                        (if green { Green } else { Red }, 30 + review_ms),
                    ],
                )
            })
            .collect()
    }

    fn stats(topology: &Topology, batches: &[Batch], now: i64) -> TopologyBatchStats {
        crate::batches::batch_stats(&topology.id, topology.revision, HOME, batches, now)
    }

    fn evidence(topology: Topology, batches: &[Batch], now: i64) -> Evidence {
        let current = stats(&topology, batches, now);
        let details = batches.iter().cloned().map(|b| crate::batches::batch_detail(b, now)).collect::<Vec<_>>();
        Evidence { checks: checks(&current, &details), topology, current, previous: None, details }
    }

    #[test]
    fn deterministic_patterns_and_healthy_boards() {
        use BatchState::*;
        let topology = topology();
        let healthy = finished(&topology, 5, 100, true);
        assert!(evidence(topology.clone(), &healthy, 1000).checks.is_empty());
        let now = WAIT_MS as i64 + 1;
        for (state, count, expected) in
            [(Accepted, 1, "Integrator idle"), (Submitted, 2, "Lead review queue"), (ChangesRequested, 1, "waiting on findings")]
        {
            let batches: Vec<_> = (0..count).map(|i| batch(i, &topology, &[(state, 0)])).collect();
            let e = evidence(topology.clone(), &batches, now);
            assert!(e.checks.iter().any(|s| s.contains(expected)), "{state:?}");
            assert!(evidence(topology.clone(), &batches, 100).checks.is_empty());
        }
        let mut busy = vec![batch(0, &topology, &[(Accepted, 0)]), batch(1, &topology, &[(Integrating, 0)])];
        // Active integration on a previous revision still masks idleness.
        busy[1].topology_revision = Some(0);
        assert!(evidence(topology.clone(), &busy, now).checks.is_empty());
        let red = finished(&topology, 5, 100, false);
        assert!(evidence(topology.clone(), &red, now).checks.iter().any(|s| s.contains("Low first-pass")));
        let repeated: Vec<_> = (0..3)
            .map(|i| {
                batch(
                    i,
                    &topology,
                    &[
                        (Writing, 0),
                        (Submitted, 1),
                        (ChangesRequested, 2),
                        (Writing, 3),
                        (Submitted, 4),
                        (ChangesRequested, 5),
                        (Writing, 6),
                        (Submitted, 7),
                        (Accepted, 8),
                        (Integrating, 9),
                        (Green, 10),
                    ],
                )
            })
            .collect();
        assert!(evidence(topology.clone(), &repeated, now).checks.iter().any(|s| s.contains("Many review rounds")));
        assert!(evidence(topology.clone(), &red[..2], now).checks.is_empty());
    }

    #[test]
    fn cadence_uses_injected_clock_and_completed_batch_count() {
        assert!(!due(4, None, 5, 100));
        assert!(due(5, None, 5, 100));
        assert!(!due(9, Some((5, 100)), 5, 101));
        assert!(due(10, Some((5, 100)), 5, 101));
        assert!(due(5, Some((5, 100)), 5, 100 + DAY_MS));
        assert!(!due(5, Some((5, 100)), 5, 99));
    }

    #[tokio::test]
    async fn healthy_evidence_never_calls_model_triggered_evidence_calls_once() {
        let calls = AtomicUsize::new(0);
        let topology = topology();
        let mut e = evidence(topology.clone(), &finished(&topology, 5, 100, true), 1000);
        assert!(
            word(&e, |_| async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({}))
            })
            .await
            .unwrap()
            .is_none()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        e.checks.push("Lead review queue: 2 submitted batches".into());
        let calls_ref = &calls;
        let topology_ref = &topology;
        let answer = word(&e, |input| async move {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            assert!(input.contains("first_pass_green_rate"));
            let mut after = topology_ref.clone();
            after.playbook.push_str(" Review waiting work first.");
            Ok(json!({"topology": after, "effect": "Reduce the submitted queue."}))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(answer["effect"].as_str().unwrap().contains("queue"));
    }

    #[tokio::test]
    async fn watcher_cadence_gates_a_real_mock_model_call() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let human = Caller { browser: true, authenticated_browser: true, ..Caller::in_realm(HOME) };
        let topology = crate::topologies::save(st, HOME, None, &topology(), &human).await.unwrap();
        let mut def = c6_api::watchers::preinstalled().into_iter().find(|d| d.name == "throughput").unwrap();
        def.enabled = true;
        sqlx::query("UPDATE sessions SET connection_id='api',model='wording-model' WHERE id='session'")
            .execute(&st.store.pool)
            .await
            .unwrap();
        let lead = st.store.session("session").await.unwrap().unwrap();
        for batch in finished(&topology, 5, 100, true) {
            sqlx::query("INSERT INTO topology_batches(lead,id,data) VALUES (?,?,?)")
                .bind(&lead.id)
                .bind(&batch.id)
                .bind(serde_json::to_string(&batch).unwrap())
                .execute(&st.store.pool)
                .await
                .unwrap();
        }
        run(st, &def, &lead, 1000).await.unwrap();
        assert!(mock.requests().is_empty(), "N healthy batches must not ask a model");
        for i in 5..7 {
            let batch = batch(i, &topology, &[(BatchState::Submitted, 1000)]);
            sqlx::query("INSERT INTO topology_batches(lead,id,data) VALUES (?,?,?)")
                .bind(&lead.id)
                .bind(&batch.id)
                .bind(serde_json::to_string(&batch).unwrap())
                .execute(&st.store.pool)
                .await
                .unwrap();
        }
        let mut after = topology.clone();
        after.playbook.push_str(" Review the oldest submitted batch first.");
        mock.push(c6_testkit::Reply::Text(json!({"topology":after,"effect":"Reduce submitted queue wait."}).to_string()));
        run(st, &def, &lead, 1000 + DAY_MS).await.unwrap();
        assert_eq!(mock.requests().len(), 1);
        let cards = proposals(st, HOME, &topology.id).await.unwrap();
        assert_eq!(cards.len(), 1);
        assert!(cards[0].document.contains("Lead review queue: 2"));
        run(st, &def, &lead, 1001 + DAY_MS).await.unwrap();
        assert_eq!(mock.requests().len(), 1, "one call per triggered look, not per tick");
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn proposal_has_diff_and_evidence_acceptance_uses_human_record_history() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let human = Caller { browser: true, authenticated_browser: true, ..Caller::in_realm(HOME) };
        let before = crate::topologies::save(st, HOME, None, &topology(), &human).await.unwrap();
        let e = evidence(before.clone(), &finished(&before, 5, 100, true), 1000);
        let mut after = before.clone();
        after.playbook = "Review waiting batches before starting new work.".into();
        let d = open(st, HOME, &e, after.clone(), "Reduce review queue wait.", None).await.unwrap();
        assert!(d.document.contains("```diff"));
        assert!(d.document.contains("+  \"playbook\""));
        assert!(d.document.contains("first_pass_green_rate"));
        assert_eq!(d.context["topology_proposal"]["after"], json!(after));
        let answer = c6_api::DecisionAnswer { option: Some("Accept".into()), ..Default::default() };
        assert!(crate::decisions::answer(st, d.id, &answer, "token").await.is_err());
        let token = Caller { api_token_name: Some("widget-agent".into()), ..human.clone() };
        assert!(crate::decisions::answer_as(st, d.id, &answer, "token", Some(&token)).await.is_err());
        assert_eq!(crate::topologies::get(st, HOME, &before.id).await.unwrap(), before);
        let accepted = crate::decisions::answer_as(st, d.id, &answer, "browser", Some(&human)).await.unwrap();
        assert_eq!(accepted.context["topology_proposal"]["applied_revision"], 2);
        let current = crate::topologies::get(st, HOME, &before.id).await.unwrap();
        assert_eq!(current.revision, 2);
        assert_eq!(current.playbook, after.playbook);
        let history: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM record_history h JOIN records r ON r.id=h.record_id WHERE r.collection='topologies' AND json_extract(r.fields,'$.id')=?")
            .bind(&before.id).fetch_one(&st.store.pool).await.unwrap();
        assert_eq!(history, 2);
        assert!(crate::decisions::answer_as(st, d.id, &answer, "browser", Some(&human)).await.is_err());
        // A proposal based on the old revision cannot overwrite the accepted edit.
        let stale = open(st, HOME, &e, after, "Reduce review queue wait.", None).await.unwrap();
        assert!(crate::decisions::answer_as(st, stale.id, &answer, "browser", Some(&human)).await.is_err());
        assert_eq!(crate::decisions::get(st, stale.id).await.unwrap().unwrap().state, "open");
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn measurement_posts_each_outcome_once_and_regression_only_proposes_revert() {
        for (review_ms, green, expected) in [(50, true, "improved"), (100, true, "no change"), (200, false, "worse")] {
            let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
            let st = &head.state;
            let human = Caller { browser: true, authenticated_browser: true, ..Caller::in_realm(HOME) };
            let before = crate::topologies::save(st, HOME, None, &topology(), &human).await.unwrap();
            let e = evidence(before.clone(), &finished(&before, 5, 100, true), 1000);
            let mut edited = before.clone();
            edited.playbook.push_str(" Review waiting work first.");
            let d = open(st, HOME, &e, edited, "Reduce queue wait.", None).await.unwrap();
            crate::decisions::answer_as(
                st,
                d.id,
                &c6_api::DecisionAnswer { option: Some("Accept".into()), ..Default::default() },
                "browser",
                Some(&human),
            )
            .await
            .unwrap();
            let current = crate::topologies::get(st, HOME, &before.id).await.unwrap();
            let batches = finished(&current, 5, review_ms, green);
            measure(st, &current, HOME, &batches[..4], 5, 1000).await.unwrap();
            assert!(crate::decisions::get(st, d.id).await.unwrap().unwrap().context["topology_proposal"]["measurement"].is_null());
            measure(st, &current, HOME, &batches, 5, 1000).await.unwrap();
            measure(st, &current, HOME, &batches, 5, 2000).await.unwrap();
            let measured = crate::decisions::get(st, d.id).await.unwrap().unwrap();
            assert_eq!(measured.context["topology_proposal"]["measurement"]["result"], expected);
            let thread = crate::card_chat::get(st, d.id).await.unwrap();
            assert_eq!(thread.messages.len(), 1);
            assert!(thread.messages[0].text.contains(expected));
            assert!(thread.messages[0].text.contains("before"));
            assert_eq!(crate::topologies::get(st, HOME, &current.id).await.unwrap(), current);
            let cards = proposals(st, HOME, &current.id).await.unwrap();
            assert_eq!(cards.len(), if expected == "worse" { 2 } else { 1 });
            if expected == "worse" {
                let revert = cards.iter().find(|c| c.id != d.id).unwrap();
                assert_eq!(revert.state, "open");
                assert_eq!(revert.context["topology_proposal"]["after"]["playbook"], before.playbook);
                assert_eq!(revert.context["topology_proposal"]["after"]["revision"], 2);
            }
            head.shutdown().await.unwrap();
        }
    }
}
