//! A small watcher, not a trial engine: batch evidence gates one wording call,
//! decisions retain proposals/results, and topology record history owns edits.
use c6_api::machines::{MachineSample, MachineSamplesQuery};
use c6_api::topology::{Batch, BatchCycle, BatchDetail, BatchState, CycleBuild, Topology, TopologyBatchStats};
use c6_api::watchers::WatcherDef;
use c6_core::now_ms;
use c6_proto::{SessionEvent, session_event};
use prost::Message as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{HeadState, bad_request, realms::Caller, store::SessionRow};

mod contrast;
mod scope;
mod settings;
pub(crate) mod settings_guard;

const WAIT_MS: u64 = 10 * 60 * 1000;
const DAY_MS: i64 = 86_400_000;

/// All thresholds are deterministic. Durations include unfinished batches;
/// first-pass and review checks need several samples before drawing a conclusion.
fn checks(
    stats: &TopologyBatchStats,
    details: &[BatchDetail],
    cycles: &[BatchCycle],
    roles: &RoleActivity,
    utilization: &[BuildUtilization],
    now: i64,
) -> Vec<String> {
    use BatchState::*;
    let mut found = Vec::new();
    let waiting = |state: BatchState, outside_cycle: bool| {
        details
            .iter()
            .filter(|d| {
                d.batch.topology_id.as_deref() == Some(stats.topology_id.as_str())
                    && d.batch.topology_revision == Some(stats.topology_revision)
                    && d.batch.state == state
                    && (!outside_cycle || d.batch.cycle.is_none())
                    && now.saturating_sub(d.batch.updated_at) >= WAIT_MS as i64
            })
            .count()
    };
    let (submitted, accepted) = (waiting(Submitted, false), waiting(Accepted, false));
    let unplanned_submitted = waiting(Submitted, true);
    // Activity on any revision of this lead's board masks apparent idleness.
    let integrating = !roles.running_integrators.is_empty()
        || details.iter().any(|d| d.batch.state == Integrating)
        || cycles.iter().flat_map(|c| &c.builds).any(|b| b.started_at.is_some_and(|at| at <= now) && b.ended_at.is_none_or(|at| at > now));
    if unplanned_submitted + accepted > 0 && !integrating {
        found
            .push(format!("Integrator idle: {unplanned_submitted} submitted and {accepted} accepted batches waiting at least {WAIT_MS}ms"));
    }
    if submitted >= 2 {
        found.push(format!("Lead review queue: {submitted} submitted batches waiting at least {WAIT_MS}ms"));
    }
    let unplanned_accepted = waiting(Accepted, true);
    if unplanned_submitted + unplanned_accepted > 0
        && (!roles.idle_implementers.is_empty() || roles.running_implementers.len() < roles.implementer_default as usize)
    {
        found.push(format!(
            "Implementer capacity available: {}/{} running, {} idle; {unplanned_submitted} submitted and {unplanned_accepted} accepted fixes waiting outside a cycle for at least {WAIT_MS}ms",
            roles.running_implementers.len(), roles.implementer_default, roles.idle_implementers.len()
        ));
    }
    for cycle in cycles.iter().filter(|c| c.topology_id == stats.topology_id && c.topology_revision == stats.topology_revision) {
        let started = cycle.builds.iter().filter(|b| b.dropped_batches.is_empty() && b.started_at.is_some_and(|at| at <= now)).count();
        if started > 2 {
            found.push(format!("Cycle {}: {started} builds started (more than 2, excluding rebuilds after dropping a batch)", cycle.id));
        }
    }
    for u in utilization {
        if u.is_low() {
            found.push(format!(
                "Possible serial build chain: cycle {}, build {} on {} averaged {:.1}% of machine CPU capacity; observed below 25% for {} of {}ms elapsed",
                u.cycle, u.build, u.machine, u.average_cpu_percent, u.low_ms, u.elapsed_ms
            ));
        }
    }
    if stats.finished_batches >= 3 && stats.first_pass_green_rate.is_some_and(|r| r < 0.7) {
        found.push(format!("Low first-pass green: {}/{}", stats.first_pass_green_batches, stats.finished_batches));
    }
    if stats.batches >= 3 && stats.review_rounds_per_batch.is_some_and(|r| r > 2.0) {
        found.push(format!("Many review rounds: {:.2} per batch", stats.review_rounds_per_batch.unwrap_or(0.0)));
    }
    if waiting(ChangesRequested, false) > 0 {
        found.push(format!(
            "Implementers waiting on findings: {} changes-requested batches waiting at least {WAIT_MS}ms",
            waiting(ChangesRequested, false)
        ));
    }
    found
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RoleActivity {
    implementer_default: u32,
    running_implementers: Vec<String>,
    idle_implementers: Vec<String>,
    running_integrators: Vec<String>,
}

impl RoleActivity {
    fn observe(&mut self, id: String, status: &str, started: &[u8]) -> anyhow::Result<()> {
        if let Some(session_event::Kind::Started(event)) = SessionEvent::decode(started)?.kind {
            match (event.topology_role.as_str(), status) {
                ("implementer", "running") => self.running_implementers.push(id),
                ("implementer", "idle") => self.idle_implementers.push(id),
                ("integrator", "running") => self.running_integrators.push(id),
                _ => (),
            }
        }
        Ok(())
    }
}

async fn role_activity(st: &HeadState, lead: &SessionRow, topology: &Topology) -> anyhow::Result<RoleActivity> {
    // Find candidate descendants even when the lead is nested, then use the
    // same ownership check as the board to exclude independent nested leads.
    let mut conn = st.store.pool.acquire().await?;
    let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
        "WITH RECURSIVE roles(id) AS (
             SELECT ?1 UNION
             SELECT s.id FROM sessions s JOIN roles r ON s.parent_id=r.id
             WHERE s.realm=?2 AND s.observed=0
         ) SELECT s.id,s.status,e.data FROM roles r JOIN sessions s ON s.id=r.id
           JOIN events e ON e.session_id=s.id AND e.seq=1
           WHERE s.id<>?1 AND s.parent_call_id IS NOT NULL AND s.archived=0 AND s.status IN ('running','idle') ORDER BY s.id",
    )
    .bind(&lead.id)
    .bind(&lead.realm)
    .fetch_all(&mut *conn)
    .await?;
    let mut activity = RoleActivity { implementer_default: topology.role("implementer").map_or(0, |r| r.count), ..Default::default() };
    for (id, status, started) in rows {
        let Some(row) = sqlx::query_as("SELECT * FROM sessions WHERE id=?").bind(&id).fetch_optional(&mut *conn).await? else {
            continue;
        };
        match crate::batches::board(&mut conn, &row).await {
            Ok(owner) if owner.id == lead.id => activity.observe(id, &status, &started)?,
            Ok(_) => (),
            Err(error) if matches!(error.downcast_ref::<crate::UserError>(), Some(crate::UserError::Forbidden(_))) => (),
            Err(error) => return Err(error),
        }
    }
    Ok(activity)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BuildUtilization {
    cycle: String,
    build: String,
    machine: String,
    elapsed_ms: i64,
    covered_ms: i64,
    low_ms: i64,
    average_cpu_percent: f64,
}

impl BuildUtilization {
    fn is_low(&self) -> bool {
        self.low_ms > self.elapsed_ms / 2 && self.average_cpu_percent < 25.0
    }
}

fn build_utilization(
    cycle: &BatchCycle,
    build: &CycleBuild,
    machine: &str,
    points: &[MachineSample],
    max_gap_ms: i64,
    now: i64,
) -> Option<BuildUtilization> {
    let start = build.started_at?;
    let end = build.ended_at.unwrap_or(now).min(now);
    let elapsed_ms = end.saturating_sub(start);
    if elapsed_ms <= 0 || build.command.is_empty() {
        return None;
    }
    let lease = |p: &MachineSample| {
        let mut matches = p.build_leases.iter().filter(|l| !l.queued && l.session_id == cycle.integrator && l.command == build.command);
        let first = matches.next()?;
        // Multiple identical leases in one sample cannot be distinguished.
        matches.next().is_none().then(|| (first.since_ms, first.namespace.clone()))
    };
    let (mut covered_ms, mut low_ms, mut weighted_cpu) = (0i64, 0i64, 0.0);
    for pair in points.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let gap = b.at_ms.saturating_sub(a.at_ms);
        if a.at_ms < start || b.at_ms > end || gap <= 0 || gap > max_gap_ms || a.cpu_count == 0 || b.cpu_count == 0 {
            continue;
        }
        let Some(key) = lease(a) else { continue };
        if lease(b).as_ref() != Some(&key) || ![a.cpu_percent, b.cpu_percent].iter().all(|cpu| (0.0..=100.0).contains(cpu)) {
            continue;
        }
        // Global CPU is already normalized to all cores, and bounds lease
        // utilization from above. The sampler has no per-lease CPU counter.
        let cpu = a.cpu_percent.max(b.cpu_percent);
        covered_ms += gap;
        weighted_cpu += cpu * gap as f64;
        if cpu < 25.0 {
            low_ms += gap;
        }
    }
    (covered_ms > 0).then(|| BuildUtilization {
        cycle: cycle.id.clone(),
        build: build.name.clone(),
        machine: machine.into(),
        elapsed_ms,
        covered_ms,
        low_ms,
        average_cpu_percent: weighted_cpu / covered_ms as f64,
    })
}

async fn observed_builds(
    st: &HeadState,
    lead: &SessionRow,
    topology: &Topology,
    cycles: &[BatchCycle],
    now: i64,
) -> anyhow::Result<Vec<BuildUtilization>> {
    let config = &st.machines.config;
    let oldest =
        now.saturating_sub(config.raw_retention_secs.min(config.hourly_retention_secs).saturating_mul(1000).min(i64::MAX as u64) as i64);
    // Tier zero groups observations into fifteen-second buckets; tolerate
    // normal jitter, but do not credit long gaps or extrapolate endpoints.
    let max_gap = config.sample_secs.max(15).saturating_mul(2000).min(i64::MAX as u64) as i64;
    let mut observed = Vec::new();
    for cycle in cycles.iter().filter(|c| c.topology_id == topology.id && c.topology_revision == topology.revision) {
        let Some(integrator) = st.store.session(&cycle.integrator).await?.filter(|s| s.realm == lead.realm && !s.worker_id.is_empty())
        else {
            continue;
        };
        for build in &cycle.builds {
            let Some(start) = build.started_at else { continue };
            let end = build.ended_at.unwrap_or(now).min(now);
            let from = start.max(oldest);
            if end <= from || end.saturating_sub(from) <= end.saturating_sub(start) / 2 {
                continue;
            }
            let query = MachineSamplesQuery { from_ms: Some(from), to_ms: Some(end), limit: Some(2000) };
            match st.machines.samples(&integrator.worker_id, query, now).await {
                Ok(points) => observed.extend(build_utilization(cycle, build, &integrator.worker_id, &points, max_gap, now)),
                Err(error) => tracing::debug!(%error, cycle = %cycle.id, build = %build.name, "build telemetry unavailable"),
            }
        }
    }
    Ok(observed)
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
    cycles: Vec<BatchCycle>,
    roles: RoleActivity,
    utilization: Vec<BuildUtilization>,
    checks: Vec<String>,
    lessons: Vec<Value>,
    project: Option<Value>,
    contrast: Option<Value>,
}

/// Decisions are the lesson store: retain both successful and failed trials,
/// without a second mutable copy of their evidence or acceptance history.
fn lessons(cards: &[c6_api::Decision], project: Option<&str>) -> Vec<Value> {
    let relevant = cards
        .iter()
        .filter(|d| {
            let p = &d.context["topology_proposal"];
            (p["scope"] != "project" || p["project"].as_str() == project)
                && (p["applied_revision"].is_number()
                    || p["applied_contract_version"].is_number()
                    || !p["applied_setting_version"].is_null())
        })
        .collect::<Vec<_>>();
    let mut selected = relevant.iter().take(10).copied().collect::<Vec<_>>();
    // A run of recent successes must not evict the latest cautionary lesson,
    // nor a run of failures the latest successful change.
    for result in ["worse", "improved"] {
        if let Some(d) = relevant.iter().find(|d| d.context["topology_proposal"]["measurement"]["result"] == result)
            && !selected.iter().any(|s| s.id == d.id)
        {
            selected.push(d);
        }
    }
    selected.sort_by_key(|d| std::cmp::Reverse(d.id));
    selected.into_iter().map(|d| {
        let p = &d.context["topology_proposal"];
        json!({"decision":d.id,"scope":p["scope"],"diff":p["edit_diff"].as_str().unwrap_or("").chars().take(2000).collect::<String>(),"evidence":p["checks"].to_string().chars().take(2000).collect::<String>(),
            "outcome":p["measurement"],"reverting":p["reverting"]})
    }).collect()
}

fn repeated(cards: &[c6_api::Decision], edit: &str, evidence: &Value, project: Option<&str>, now: i64) -> bool {
    cards.iter().any(|d| {
        let p = &d.context["topology_proposal"];
        p["edit_diff"].as_str() == Some(edit)
            && p["project"].as_str() == project
            && p["measurement"]["result"] == "worse"
            && now.saturating_sub(d.updated_at) <= 30 * DAY_MS
            && p["evidence_key"] == *evidence
    })
}

fn evidence_key(e: &Evidence) -> Value {
    // New ledger records or a changed result are new evidence. Wall-clock
    // passage alone must not revive an identical failed recommendation.
    let contrast = e.contrast.as_ref().map(|pack| {
        ["good", "bad"].map(|side| {
            let events = pack[side]["records"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|r| r["kind"] == "event")
                .map(|r| json!([r["session"], r["seq"]]))
                .collect::<Vec<_>>();
            json!({"cycle":pack[side]["cycle"],"lead":pack[side]["lead"],"events":events})
        })
    });
    json!({"batches":e.details.iter().map(|d| (&d.batch.lead,&d.batch.id,d.batch.updated_at)).collect::<Vec<_>>(),
        "cycles":e.cycles.iter().map(|c| (&c.lead,&c.id,c.updated_at)).collect::<Vec<_>>(),"contrast":contrast})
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
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT c.data FROM topology_cycles c JOIN sessions s ON s.id=c.lead WHERE s.realm=? ORDER BY c.lead,c.id")
            .bind(&lead.realm)
            .fetch_all(&st.store.pool)
            .await?;
    let cycles = rows.iter().map(|s| serde_json::from_str(s)).collect::<Result<Vec<BatchCycle>, _>>()?;
    let n = usize::try_from(def.threshold.max(1)).unwrap_or(5);
    measure(st, &topology, &lead.realm, &batches, &cycles, n, now).await?;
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
    let project = crate::project_contract::for_session(st, &lead.id).await?;
    let scope_project = crate::sessions::session_project(st, lead, None).await?.0;
    let cards = proposals(st, &lead.realm, &topology.id).await?;
    if cards.iter().any(|d| {
        let p = &d.context["topology_proposal"];
        if p["scope"] == "project" && p["project"].as_str() != scope_project.as_deref() {
            return false;
        }
        matches!(d.state.as_str(), "open" | "snoozed")
            || ((p["applied_revision"].as_u64() == Some(topology.revision)
                || p["applied_contract_version"].is_number()
                || !p["applied_setting_version"].is_null())
                && p["measurement"].is_null())
    }) {
        return Ok(());
    }
    let stats = |revision| {
        let mut stats = crate::batches::batch_stats(&topology.id, revision, &lead.realm, &batches, now);
        crate::batches::add_cycle_stats(&mut stats, &batches, &cycles, now);
        stats
    };
    let current = stats(topology.revision);
    let previous = (topology.revision > 1).then(|| stats(topology.revision - 1));
    // Detect queue problems on this board only, not across unrelated leads.
    let board: Vec<_> = batches.iter().filter(|b| b.lead == lead.id).cloned().map(|b| crate::batches::batch_detail(b, now)).collect();
    let board_cycles: Vec<_> = cycles.into_iter().filter(|c| c.lead == lead.id).collect();
    let roles = role_activity(st, lead, &topology).await?;
    let utilization = observed_builds(st, lead, &topology, &board_cycles, now).await?;
    let detected = checks(&current, &board, &board_cycles, &roles, &utilization, now);
    // Include the samples underlying both aggregate revisions, not just the
    // waking lead's samples. Integration masking still uses every revision.
    let details = batches
        .iter()
        .filter(|b| b.topology_id.as_deref() == Some(topology.id.as_str()))
        .cloned()
        .map(|b| crate::batches::batch_detail(b, now))
        .collect();
    let cycles = board_cycles.into_iter().filter(|c| c.topology_id == topology.id).collect();
    let learned = lessons(&cards, scope_project.as_deref());
    let mut evidence = Evidence {
        checks: detected,
        topology,
        current,
        previous,
        details,
        cycles,
        roles,
        utilization,
        lessons: learned,
        project: project.map(|(id, contract)| json!({"id":id,"contract":contract})),
        contrast: None,
    };
    let limit = def.contrast_pairs.min(8) as usize;
    let pairs = contrast::pairs(&evidence.details, &evidence.cycles, limit);
    if pairs.is_empty() {
        let evidence_ref = &evidence;
        let answer = word(&evidence, |data| async move {
            let mut data: Value = serde_json::from_str(&data)?;
            data["settings"] = settings::context(st, lead, &evidence_ref.topology).await?;
            let answer = wording(st, def, lead, &def.agenda, serde_json::to_string(&data)?).await?;
            Ok(json!({"answer":answer,"settings":data["settings"]}))
        })
        .await?;
        if let Some(answer) = answer {
            propose(st, lead, &evidence, &answer["answer"], &answer["settings"], &cards, now).await?;
        }
    } else {
        for pair in pairs {
            evidence.contrast = Some(contrast::evidence(st, &pair, &evidence.details, &evidence.cycles, 16_000).await?);
            let available_settings = settings::context(st, lead, &evidence.topology).await?;
            let data =
                serde_json::to_string(&json!({"topology":evidence.topology,"project":evidence.project,"settings":available_settings,
                "lessons":evidence.lessons,"contrast":evidence.contrast}))?;
            let answer = wording(st, def, lead, "topology.throughput.contrast", data).await?;
            propose(st, lead, &evidence, &answer, &available_settings, &cards, now).await?;
        }
    }
    Ok(())
}

async fn wording(st: &HeadState, def: &WatcherDef, lead: &SessionRow, agenda: &str, data: String) -> anyhow::Result<Value> {
    if def.daily_tokens > 0 && crate::watchers::spent(st, &def.name).await >= def.daily_tokens as i64 {
        return Err(bad_request("throughput watcher is over its daily budget"));
    }
    let fallback = crate::watchers::model_for(st, def, &lead.realm, Some(lead)).await;
    let (connection, model) =
        match crate::work::model_for_route(st, &lead.realm, "task:throughput", fallback.as_ref().ok().cloned()).await? {
            Some(route) => route,
            None => fallback?,
        };
    let prompt = crate::prompts::get(st, agenda, &lead.realm).await.replace("{{evidence}}", &data);
    // Bytes are a conservative token bound, including escaped JSON, lessons,
    // the current setting and the editable prompt. Never silently drop policy.
    if prompt.len() > 64 * 1024 {
        return Err(bad_request("throughput evidence exceeds the 64KiB wording input cap"));
    }
    let (answer, usage) = crate::watchers::ask_json(st, &lead.realm, "topology throughput", &lead.id, &connection, &model, prompt).await?;
    crate::watchers::spend(st, &def.name, (usage.input_tokens + usage.output_tokens) as i64).await;
    Ok(answer)
}

async fn propose(
    st: &HeadState,
    lead: &SessionRow,
    evidence: &Evidence,
    answer: &Value,
    offered_settings: &Value,
    cards: &[c6_api::Decision],
    now: i64,
) -> anyhow::Result<()> {
    if answer["scope"].as_str().is_some_and(|s| !matches!(s, "topology" | "project"))
        || answer["kind"]
            .as_str()
            .is_some_and(|s| !matches!(s, "topology" | "project_contract" | "memory" | "policy" | "hook" | "skill" | "tool_guidance"))
    {
        return Err(bad_request("unknown throughput edit scope or kind"));
    }
    let effect = answer["effect"].as_str().unwrap_or("");
    if effect.trim().is_empty() {
        return Err(bad_request("a proposal needs its expected effect"));
    }
    if settings::propose(st, lead, evidence, answer, offered_settings, now).await? {
        return Ok(());
    }
    if scope::propose(st, lead, evidence, answer, now).await?.is_some() {
        return Ok(());
    }
    let after: Topology = serde_json::from_value(answer["topology"].clone())?;
    let edit = diff(&evidence.topology, &after)?;
    if proposals(st, &lead.realm, &evidence.topology.id).await?.iter().any(|d| {
        matches!(d.state.as_str(), "open" | "snoozed")
            && d.context["topology_proposal"]["scope"] == "topology"
            && d.context["topology_proposal"]["edit_diff"].as_str() == Some(edit.as_str())
    }) {
        return Ok(());
    }
    if !repeated(cards, &edit, &evidence_key(evidence), None, now) {
        open(st, &lead.realm, evidence, after, effect, None).await?;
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
            "{}\n\nExpected effect: {effect}\n\n{}\n\nThroughput evidence:\n```json\n{}\n```",
            evidence.checks.join("\n"),
            diff(&evidence.topology, &after)?,
            serde_json::to_string_pretty(&json!({
                "current": evidence.current,
                "previous": evidence.previous,
                "roles": evidence.roles,
                "utilization": evidence.utilization.iter().filter(|u| u.is_low()).collect::<Vec<_>>()
            }))?
        ),
        context: json!({"topology_proposal": {"before": evidence.topology, "after": after, "baseline": evidence.current, "checks": evidence.checks,
            "scope":"topology", "edit_diff":diff(&evidence.topology, &after)?, "evidence_key":evidence_key(evidence),
            "contrast":evidence.contrast,"reverting": reverting}}),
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
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM decisions WHERE realm=? AND ((ref LIKE 'topology:%' AND source='topology-throughput') OR (ref LIKE 'contract:%' AND source LIKE 'topology-throughput:%') OR (ref LIKE 'settings-proposal:%' AND source='topology-throughput-setting')) AND json_extract(context,'$.topology_proposal.before.id')=? ORDER BY id DESC",
    )
    .bind(realm)
    .bind(id)
    .fetch_all(&st.store.pool)
    .await?;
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
        .ok_or_else(|| crate::forbidden("only the user may accept throughput edits"))?;
    if option == Some("Accept") {
        let p = &d.context["topology_proposal"];
        if p["setting"].is_object() {
            return settings::decided(st, d, caller).await;
        }
        if p["scope"] == "project" {
            if p["applied_contract_version"].is_number() {
                return Ok(());
            }
            let id = p["project"].as_str().ok_or_else(|| bad_request("missing trial project"))?;
            if d.context["project"].as_str() != Some(id) {
                return Err(bad_request("trial project does not match contract destination"));
            }
            let history = crate::project_contract::history(st, id, caller).await?;
            // Recover attribution if the accepted setting was durable but the
            // following decision update was interrupted. Never apply twice.
            let already = history.last().is_some_and(|c| c.provenance.suggested_by.as_deref() == d.context["suggested_by"].as_str());
            if !already {
                crate::project_contract::decided(st, d, option).await?;
            }
            let change: c6_api::project_contract::ContractSet = serde_json::from_value(d.context["contract_change"].clone())?;
            let applied_at = if already { history.last().map_or(now_ms(), |c| c.provenance.at) } else { now_ms() };
            sqlx::query("UPDATE decisions SET context=json_set(context,'$.topology_proposal.applied_contract_version',?,'$.topology_proposal.applied_at',?) WHERE id=?")
                .bind((change.expected_version + 1) as i64).bind(applied_at).bind(d.id).execute(&st.store.pool).await?;
            return Ok(());
        }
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

/// Compare batch and cycle metrics with a 10% noise band. Any material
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
        ("builds per cycle", before.builds_per_cycle, after.builds_per_cycle, false),
        ("batches per cycle", before.batches_per_cycle, after.batches_per_cycle, true),
        ("accepted wait for cycle ms", before.accepted_wait_for_cycle_ms, after.accepted_wait_for_cycle_ms, false),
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

async fn measure(
    st: &HeadState,
    topology: &Topology,
    realm: &str,
    batches: &[Batch],
    cycles: &[BatchCycle],
    n: usize,
    now: i64,
) -> anyhow::Result<()> {
    for d in proposals(st, realm, &topology.id).await? {
        let _guard = crate::card_chat::lock(st, d.id).await;
        let Some(d) = crate::decisions::get(st, d.id).await? else { continue };
        let p = &d.context["topology_proposal"];
        let project_trial = p["scope"] == "project";
        let setting_trial = p["setting"].is_object();
        let revision = if setting_trial {
            if p["applied_setting_version"].is_null() {
                continue;
            }
            p["before"]["revision"].as_u64().unwrap_or(topology.revision)
        } else if project_trial {
            if !p["applied_contract_version"].is_number() {
                continue;
            }
            p["before"]["revision"].as_u64().unwrap_or(topology.revision)
        } else {
            let Some(revision) = p["applied_revision"].as_u64() else { continue };
            revision
        };
        if !p["measurement"].is_null() {
            continue;
        }
        let mut trial_batches = Vec::new();
        let mut trial_end = i64::MAX;
        let mut setting_current = !setting_trial || (topology.revision == revision && settings::current_matches(st, &d).await?);
        if setting_trial {
            let project_matches = if project_trial {
                match st.store.session(p["board_lead"].as_str().unwrap_or("")).await? {
                    Some(lead) => crate::sessions::session_project(st, &lead, None).await?.0.as_deref() == p["project"].as_str(),
                    None => false,
                }
            } else {
                true
            };
            setting_current &= project_matches;
            for b in batches.iter().filter(|b| b.created_at >= p["applied_at"].as_i64().unwrap_or(i64::MAX)) {
                if !project_trial || (p["board_lead"].as_str() == Some(b.lead.as_str()) && project_matches) {
                    trial_batches.push(b.clone());
                }
            }
        } else if project_trial {
            let id = p["project"].as_str().ok_or_else(|| bad_request("missing trial project"))?;
            let history = crate::project_contract::history(st, id, &Caller::in_realm(realm)).await?;
            trial_end = history
                .iter()
                .find(|c| c.version > p["applied_contract_version"].as_u64().unwrap_or(u64::MAX))
                .map_or(i64::MAX, |c| c.provenance.at);
            for b in batches.iter().filter(|b| b.created_at >= p["applied_at"].as_i64().unwrap_or(i64::MAX) && b.updated_at < trial_end) {
                let version = p["applied_contract_version"].as_u64().unwrap_or(0);
                if scope::observed_contract(st, &b.lead, &d.source, version, b.created_at).await?
                    && (b.owner == b.lead || scope::observed_contract(st, &b.owner, &d.source, version, b.created_at).await?)
                {
                    trial_batches.push(b.clone());
                }
            }
        }
        let batches = if project_trial || setting_trial { trial_batches.as_slice() } else { batches };
        let mut trial_cycles = Vec::new();
        for c in cycles {
            if (!project_trial && !setting_trial)
                || (c.created_at >= p["applied_at"].as_i64().unwrap_or(i64::MAX)
                    && c.updated_at < trial_end
                    && !c.batches.is_empty()
                    && c.batches.iter().all(|id| batches.iter().any(|b| b.lead == c.lead && b.id == *id))
                    && (setting_trial
                        || scope::observed_contract(
                            st,
                            &c.integrator,
                            &d.source,
                            p["applied_contract_version"].as_u64().unwrap_or(0),
                            c.created_at,
                        )
                        .await?))
            {
                trial_cycles.push(c.clone());
            }
        }
        let mut after = crate::batches::batch_stats(&topology.id, revision, realm, batches, now);
        if after.finished_batches < n && trial_end == i64::MAX && setting_current {
            continue;
        }
        crate::batches::add_cycle_stats(&mut after, batches, &trial_cycles, now);
        let before: TopologyBatchStats = serde_json::from_value(p["baseline"].clone())?;
        let (result, numbers) = if !setting_current {
            (
                "superseded",
                json!({"result":"superseded","before_batches":before.finished_batches,
                "after_batches":after.finished_batches,"note":"The setting, project membership, or topology revision changed; this trial cannot attribute subsequent outcomes."}),
            )
        } else if after.finished_batches < n {
            (
                "superseded",
                json!({"result":"superseded","before_batches":before.finished_batches,
                "after_batches":after.finished_batches,"note":"A later contract revision ended the trial before enough batches completed."}),
            )
        } else {
            comparison(&before, &after)
        };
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
                cycles: vec![],
                roles: RoleActivity::default(),
                utilization: vec![],
                checks: vec![format!("Revision {revision} measured worse: {numbers}")],
                lessons: vec![],
                project: None,
                contrast: None,
            };
            if setting_trial {
                settings::revert(st, &d, &evidence, now).await?;
            } else if project_trial {
                scope::revert(st, &d, &evidence, now).await?;
            } else {
                open(st, realm, &evidence, revert, "Restore the previous playbook and roles after a measured regression.", Some(d.id))
                    .await?;
            }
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
            cycle: None,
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
        let roles = RoleActivity::default();
        Evidence {
            checks: checks(&current, &details, &[], &roles, &[], now),
            topology,
            current,
            previous: None,
            details,
            cycles: vec![],
            roles,
            utilization: vec![],
            lessons: vec![],
            project: None,
            contrast: None,
        }
    }

    #[tokio::test]
    async fn lessons_are_in_wording_and_keep_successes_and_failures() {
        let mut cards = (1..=16)
            .rev()
            .map(|id| c6_api::Decision {
                id,
                context: json!({"topology_proposal": {"scope":"topology","applied_revision":id,
                "edit_diff":format!("edit {id}"), "checks":["Synthetic queue evidence"],
                "measurement":{"result":if id == 1 {"worse"} else {"improved"}}}}),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        cards.insert(
            0,
            c6_api::Decision {
                id: 17,
                context: json!({"topology_proposal":{
            "scope":"project","project":"other-project","applied_contract_version":2}}),
                ..Default::default()
            },
        );
        let learned = lessons(&cards, Some("widget-project"));
        assert!(learned.len() <= 12);
        assert_eq!(learned[0]["decision"], 16);
        assert!(learned.iter().any(|l| l["outcome"]["result"] == "worse"));
        assert!(!learned.iter().any(|l| l["decision"] == 17));
        let mut e = evidence(topology(), &[], 1000);
        e.checks.push("Synthetic queue wait".into());
        e.lessons = learned;
        let calls = AtomicUsize::new(0);
        let calls_ref = &calls;
        word(&e, |input| async move {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            let data: Value = serde_json::from_str(&input).unwrap();
            assert!(data["lessons"].as_array().unwrap().iter().any(|l| l["outcome"]["result"] == "worse"));
            Ok(json!({"scope":"topology"}))
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reverted_diff_requires_new_ledger_evidence_within_window() {
        let key = json!({"batches":[["session","batch-0",100]],"cycles":[]});
        let cards = vec![c6_api::Decision {
            updated_at: 1000,
            context: json!({"topology_proposal":{
                "scope":"topology","edit_diff":"same edit","evidence_key":key,"measurement":{"result":"worse"}
            }}),
            ..Default::default()
        }];
        assert!(repeated(&cards, "same edit", &key, None, 2000));
        assert!(!repeated(&cards, "different edit", &key, None, 2000));
        assert!(!repeated(&cards, "same edit", &json!({"batches":[["session","batch-0",101]],"cycles":[]}), None, 2000));
        assert!(!repeated(&cards, "same edit", &key, None, 1001 + 30 * DAY_MS));
        assert!(!repeated(&cards, "same edit", &key, Some("widget-project"), 2000));
    }

    #[test]
    fn contrast_cooldown_key_ignores_render_clock_but_tracks_event_ids() {
        let mut e = evidence(topology(), &finished(&topology(), 1, 100, true), 1000);
        e.contrast = Some(json!({"good":{"cycle":"good","lead":"session","records":[{"kind":"batch","as_of":1000},
            {"kind":"event","session":"session","seq":2}]},"bad":{"cycle":"bad","lead":"session","records":[]}}));
        let key = evidence_key(&e);
        e.contrast.as_mut().unwrap()["good"]["records"][0]["as_of"] = json!(2000);
        assert_eq!(evidence_key(&e), key);
        e.contrast.as_mut().unwrap()["good"]["records"][1]["seq"] = json!(3);
        assert_ne!(evidence_key(&e), key);
    }

    #[tokio::test]
    async fn caller_context_cannot_select_throughput_policy_handler_or_lesson_store() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let human = Caller { browser: true, authenticated_browser: true, ..Caller::in_realm(HOME) };
        let before = crate::topologies::save(st, HOME, None, &topology(), &human).await.unwrap();
        let mut after = before.clone();
        after.playbook.push_str(" Untrusted edit.");
        let card = c6_api::DecisionIn {
            kind: "confirm".into(),
            title: "Synthetic choice".into(),
            source: "session:session".into(),
            context: json!({"topology_proposal":{"before":before,"after":after,"scope":"topology"}}),
            options: vec![c6_api::DecisionOption { label: "Accept".into(), ..Default::default() }],
            ..Default::default()
        };
        let d = crate::decisions::open(st, &card, HOME, "").await.unwrap();
        assert!(proposals(st, HOME, &before.id).await.unwrap().is_empty());
        crate::decisions::answer_as(
            st,
            d.id,
            &c6_api::DecisionAnswer { option: Some("Accept".into()), ..Default::default() },
            "browser",
            Some(&human),
        )
        .await
        .unwrap();
        assert_eq!(crate::topologies::get(st, HOME, &before.id).await.unwrap(), before);
        head.shutdown().await.unwrap();
    }

    fn cycle(topology: &Topology) -> BatchCycle {
        use c6_api::topology::BuildKind;
        let builds = [BuildKind::Red, BuildKind::Green, BuildKind::Gate]
            .into_iter()
            .enumerate()
            .map(|(i, kind)| CycleBuild {
                name: format!("build-{i}"),
                kind,
                batches: vec!["batch-0".into()],
                tests: vec!["widget".into()],
                command: format!("compile-widget {i}"),
                dropped_batches: vec![],
                started_at: None,
                ended_at: None,
                exit: None,
                evidence: vec![],
            })
            .collect();
        BatchCycle {
            id: "cycle-0".into(),
            lead: "session".into(),
            topology_id: topology.id.clone(),
            topology_revision: topology.revision,
            integrator: "integrator-task".into(),
            batches: vec!["batch-0".into()],
            builds,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn only_actual_started_builds_count_and_drop_rebuilds_are_excluded() {
        let topology = topology();
        let current = stats(&topology, &[], 100);
        let mut cycle = cycle(&topology);
        for (i, build) in cycle.builds.iter_mut().take(2).enumerate() {
            build.started_at = Some(i as i64);
        }
        let check = |cycle: &BatchCycle, now| checks(&current, &[], std::slice::from_ref(cycle), &RoleActivity::default(), &[], now);
        assert!(check(&cycle, 100).is_empty()); // Last build only planned.
        cycle.builds[2].started_at = Some(200);
        assert!(check(&cycle, 199).is_empty());
        assert!(check(&cycle, 200)[0].contains("3 builds started"));
        cycle.builds[2].dropped_batches.push("batch-0".into());
        assert!(check(&cycle, 200).is_empty());
    }

    fn started_role(role: &str) -> Vec<u8> {
        SessionEvent {
            kind: Some(session_event::Kind::Started(c6_proto::SessionStarted { topology_role: role.into(), ..Default::default() })),
            ..Default::default()
        }
        .encode_to_vec()
    }

    #[test]
    fn waiting_submitted_or_accepted_is_masked_by_old_revision_or_runtime_integrator() {
        let topology = topology();
        let now = WAIT_MS as i64;
        for state in [BatchState::Submitted, BatchState::Accepted] {
            let e = evidence(topology.clone(), &[batch(0, &topology, &[(state, 0)])], now);
            let check = |cycles: &[BatchCycle], roles: &RoleActivity, at| checks(&e.current, &e.details, cycles, roles, &[], at);
            let mut roles = RoleActivity::default();
            let role = started_role("integrator");
            roles.observe("task".into(), "idle", &role).unwrap();
            assert!(check(&[], &roles, now - 1).is_empty());
            assert!(check(&[], &roles, now)[0].contains("Integrator idle"));
            let mut old = cycle(&topology);
            old.topology_revision -= 1;
            old.builds[0].started_at = Some(now - 1);
            assert!(check(std::slice::from_ref(&old), &roles, now).is_empty());
            old.builds[0].ended_at = Some(now);
            assert!(check(&[old], &roles, now)[0].contains("Integrator idle"));
            roles.observe("task".into(), "running", &role).unwrap();
            assert!(check(&[], &roles, now).is_empty());
            let mut enrolled = e.details.clone();
            enrolled[0].batch.cycle = Some("planned-cycle".into());
            let checks = checks(&e.current, &enrolled, &[], &RoleActivity::default(), &[], now);
            assert_eq!(checks.iter().any(|s| s.contains("Integrator idle")), state == BatchState::Accepted);
        }
    }

    #[test]
    fn uncycled_fixes_demonstrate_idle_or_below_default_implementers() {
        let topology = topology();
        let now = WAIT_MS as i64;
        let mut roles = RoleActivity { implementer_default: 2, ..Default::default() };
        let role = started_role("implementer");
        let mut batches = [batch(0, &topology, &[(BatchState::Submitted, 0)]), batch(1, &topology, &[(BatchState::Accepted, 0)])];
        let check = |batches: &[Batch], roles: &RoleActivity, at| {
            let e = evidence(topology.clone(), batches, at);
            checks(&e.current, &e.details, &[], roles, &[], at).into_iter().find(|s| s.contains("Implementer capacity"))
        };
        assert!(check(&batches, &roles, now - 1).is_none());
        assert!(check(&batches, &roles, now).unwrap().contains("0/2 running, 0 idle; 1 submitted and 1 accepted"));
        batches[1].cycle = Some("cycle-0".into());
        roles.observe("first".into(), "running", &role).unwrap();
        assert!(check(&batches, &roles, now).unwrap().contains("1/2 running, 0 idle; 1 submitted and 0 accepted"));
        roles.observe("second".into(), "running", &role).unwrap();
        assert!(check(&batches, &roles, now).is_none());
        roles.observe("idle".into(), "idle", &role).unwrap();
        assert!(check(&batches, &roles, now).unwrap().contains("2/2 running, 1 idle"));
        assert!(check(&batches[1..], &RoleActivity { implementer_default: 2, ..Default::default() }, now).is_none());
    }

    #[tokio::test]
    async fn runtime_role_activity_is_scoped_to_the_nearest_board() {
        let (_dir, head, _mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let topology = topology();
        for (id, parent, status, role) in [
            ("producer", "session", "running", "implementer"),
            ("idle-producer", "session", "idle", "implementer"),
            ("nested-lead", "session", "idle", "lead"),
            ("nested-integrator", "nested-lead", "running", "integrator"),
        ] {
            sqlx::query(
                "INSERT INTO sessions (id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm,parent_id,parent_call_id) \
                 VALUES (?, '', 'Widget', '', 'cc', 'opus', ?, 1, 1, ?, ?, 'task')",
            )
            .bind(id)
            .bind(status)
            .bind(HOME)
            .bind(parent)
            .execute(&st.store.pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO events (session_id,seq,ts,data) VALUES (?,1,1,?)")
                .bind(id)
                .bind(started_role(role))
                .execute(&st.store.pool)
                .await
                .unwrap();
        }
        for id in ["session", "nested-lead"] {
            let command = c6_proto::SessionCommand {
                session_id: id.into(),
                kind: Some(c6_proto::session_command::Kind::Create(c6_proto::CreateSession {
                    topology_json: Some(serde_json::to_string(&topology).unwrap()),
                    ..Default::default()
                })),
                ..Default::default()
            };
            sqlx::query("INSERT INTO commands (id,session_id,worker_id,data,created_at) VALUES (?,?, '',?,1)")
                .bind(format!("create-{id}"))
                .bind(id)
                .bind(command.encode_to_vec())
                .execute(&st.store.pool)
                .await
                .unwrap();
        }
        let lead = st.store.session("session").await.unwrap().unwrap();
        let actual = role_activity(st, &lead, &topology).await.unwrap();
        assert_eq!(actual.running_implementers, ["producer"]);
        assert_eq!(actual.idle_implementers, ["idle-producer"]);
        assert!(actual.running_integrators.is_empty());
        let nested = st.store.session("nested-lead").await.unwrap().unwrap();
        let actual = role_activity(st, &nested, &topology).await.unwrap();
        assert_eq!(actual.running_integrators, ["nested-integrator"]);
        assert!(actual.running_implementers.is_empty());
        head.shutdown().await.unwrap();
    }

    #[test]
    fn serial_build_chain_requires_matching_lease_and_observed_low_cpu_majority() {
        use c6_api::machines::MachineBuildLease;
        let topology = topology();
        let mut cycle = cycle(&topology);
        cycle.builds[0].started_at = Some(0);
        let build = &cycle.builds[0];
        let sample = |at_ms, cpu_percent, queued| MachineSample {
            at_ms,
            cpu_percent,
            cpu_count: 8,
            build_leases: vec![MachineBuildLease {
                session_id: cycle.integrator.clone(),
                command: build.command.clone(),
                namespace: "/workspace/output".into(),
                queued,
                ..Default::default()
            }],
            ..Default::default()
        };
        let points: Vec<_> = [10, 20, 30, 40, 50, 60, 70].into_iter().map(|t| sample(t, 20.0, false)).collect();
        let check = |p: &[MachineSample], now| build_utilization(&cycle, build, "worker-a", p, 20, now);
        let evidence = check(&points, 100).unwrap();
        assert_eq!((evidence.covered_ms, evidence.low_ms, evidence.elapsed_ms), (60, 60, 100));
        assert_eq!(evidence.average_cpu_percent, 20.0);
        let current = stats(&topology, &[], 100);
        let found = checks(&current, &[], &[cycle.clone()], &RoleActivity::default(), &[evidence], 100);
        assert!(found[0].contains("serial build chain"));
        assert!(!check(&points, 120).unwrap().is_low()); // Exactly half.
        assert!(check(&[], 100).is_none());
        assert!(check(&[sample(10, 1.0, false), sample(70, 1.0, false)], 100).is_none()); // Gap.
        assert!(check(&[sample(10, 1.0, true), sample(20, 1.0, true)], 100).is_none()); // Queued.
        let mut wrong = sample(20, 1.0, false);
        wrong.build_leases[0].command = "other-widget".into();
        assert!(check(&[sample(10, 1.0, false), wrong], 100).is_none());
        let busy: Vec<_> = [10, 20, 30, 40, 50, 60, 70].into_iter().map(|t| sample(t, 25.0, false)).collect();
        assert!(!check(&busy, 100).unwrap().is_low());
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

    #[test]
    fn cycle_measurement_compares_direction_and_ignores_missing_samples() {
        let topology = topology();
        let mut before = stats(&topology, &[], 1000);
        let mut after = before.clone();
        after.builds_per_cycle = Some(2.0);
        after.batches_per_cycle = Some(4.0);
        after.accepted_wait_for_cycle_ms = Some(200.0);
        assert_eq!(comparison(&before, &after).0, "no change");
        before.builds_per_cycle = Some(3.0);
        before.batches_per_cycle = Some(2.0);
        before.accepted_wait_for_cycle_ms = Some(300.0);
        assert_eq!(comparison(&before, &after).0, "improved");
        assert_eq!(comparison(&after, &before).0, "worse");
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
    async fn oversized_wording_input_never_reaches_the_mock_provider() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        sqlx::query("UPDATE sessions SET connection_id='api',model='wording-model' WHERE id='session'")
            .execute(&st.store.pool)
            .await
            .unwrap();
        let lead = st.store.session("session").await.unwrap().unwrap();
        let def = c6_api::watchers::preinstalled().into_iter().find(|d| d.name == "throughput").unwrap();
        let error = wording(st, &def, &lead, "topology.throughput.contrast", "x".repeat(64 * 1024)).await.unwrap_err();
        assert!(error.to_string().contains("64KiB"));
        assert!(mock.requests().is_empty());
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn contrast_tick_calls_mock_once_per_pair_up_to_configured_limit() {
        for limit in [1u32, 2] {
            let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
            let st = &head.state;
            let human = Caller { browser: true, authenticated_browser: true, ..Caller::in_realm(HOME) };
            let topology = crate::topologies::save(st, HOME, None, &topology(), &human).await.unwrap();
            sqlx::query("UPDATE sessions SET connection_id='api',model='wording-model' WHERE id='session'")
                .execute(&st.store.pool)
                .await
                .unwrap();
            let lead = st.store.session("session").await.unwrap().unwrap();
            for i in 0..4 {
                let mut b = finished(&topology, 1, 100, i == 0).remove(0);
                b.id = format!("batch-{i}");
                b.cycle = Some(format!("cycle-{i}"));
                let mut c = cycle(&topology);
                c.id = format!("cycle-{i}");
                c.batches = vec![b.id.clone()];
                c.builds.truncate(1);
                c.builds[0].kind = c6_api::topology::BuildKind::Green;
                c.builds[0].batches = vec![b.id.clone()];
                c.builds[0].started_at = Some(120);
                c.builds[0].ended_at = Some(130);
                c.builds[0].exit = Some(if i == 0 { 0 } else { 1 });
                sqlx::query("INSERT INTO topology_batches(lead,id,data) VALUES (?,?,?)")
                    .bind(&lead.id)
                    .bind(&b.id)
                    .bind(serde_json::to_string(&b).unwrap())
                    .execute(&st.store.pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO topology_cycles(lead,id,data) VALUES (?,?,?)")
                    .bind(&lead.id)
                    .bind(&c.id)
                    .bind(serde_json::to_string(&c).unwrap())
                    .execute(&st.store.pool)
                    .await
                    .unwrap();
            }
            let mut def = c6_api::watchers::preinstalled().into_iter().find(|d| d.name == "throughput").unwrap();
            def.enabled = true;
            def.threshold = 1;
            def.contrast_pairs = limit;
            let mut after = topology.clone();
            after.playbook.push_str(" Pass findings to the owner before the next cycle.");
            for _ in 0..limit {
                mock.push(c6_testkit::Reply::Text(
                    json!({"scope":"topology","topology":after,"effect":"Reduce repeat build failures."}).to_string(),
                ));
            }
            run(st, &def, &lead, 1000).await.unwrap();
            assert_eq!(mock.requests().len(), limit as usize, "three bad cycles, but the configured pair cap bounds calls");
            assert_eq!(proposals(st, HOME, &topology.id).await.unwrap().len(), 1, "identical edits coalesce into one actionable card");
            run(st, &def, &lead, 1001).await.unwrap();
            assert_eq!(mock.requests().len(), limit as usize, "no repeated calls between looks");
            head.shutdown().await.unwrap();
        }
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
        let mut cycle = cycle(&topology);
        for build in &mut cycle.builds {
            build.started_at = Some(200);
            build.ended_at = Some(300);
            build.exit = Some(0);
        }
        cycle.builds[2].dropped_batches.push("batch-0".into());
        sqlx::query("INSERT INTO topology_cycles(lead,id,data) VALUES (?,?,?)")
            .bind(&lead.id)
            .bind(&cycle.id)
            .bind(serde_json::to_string(&cycle).unwrap())
            .execute(&st.store.pool)
            .await
            .unwrap();
        run(st, &def, &lead, 1000).await.unwrap();
        assert!(mock.requests().is_empty(), "healthy batches and cycles must not ask a model");
        cycle.builds[2].dropped_batches.clear();
        sqlx::query("UPDATE topology_cycles SET data=? WHERE lead=? AND id=?")
            .bind(serde_json::to_string(&cycle).unwrap())
            .bind(&lead.id)
            .bind(&cycle.id)
            .execute(&st.store.pool)
            .await
            .unwrap();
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
        assert!(cards[0].document.contains("cycle-0: 3 builds started"));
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
            measure(st, &current, HOME, &batches[..4], &[], 5, 1000).await.unwrap();
            assert!(crate::decisions::get(st, d.id).await.unwrap().unwrap().context["topology_proposal"]["measurement"].is_null());
            measure(st, &current, HOME, &batches, &[], 5, 1000).await.unwrap();
            measure(st, &current, HOME, &batches, &[], 5, 2000).await.unwrap();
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
