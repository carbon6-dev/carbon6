//! Deterministic comparisons from board records and bounded excerpts of durable role events.

use std::{cmp::Reverse, collections::BTreeMap};

use c6_api::topology::{BatchCycle, BatchDetail, BatchState, BuildKind, CycleBuild};
use c6_proto::{ModelSpec, SessionEvent, content_block, session_event};
use prost::Message as _;
use serde::Serialize;
use serde_json::{Value, json};

use super::{HeadState, WAIT_MS};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Pair {
    pub(super) good: String,
    pub(super) bad: String,
    pub(super) good_lead: String,
    pub(super) bad_lead: String,
}

type DetailIndex<'a> = BTreeMap<(&'a str, &'a str), &'a BatchDetail>;

fn index(details: &[BatchDetail]) -> DetailIndex<'_> {
    details.iter().map(|d| ((d.batch.lead.as_str(), d.batch.id.as_str()), d)).collect()
}

#[derive(Clone, Copy, Default, Serialize)]
struct Signals {
    red: bool,
    review: bool,
    excess_builds: bool,
    wait: bool,
}

impl Signals {
    fn count(self) -> u8 {
        u8::from(self.red) + u8::from(self.review) + u8::from(self.excess_builds) + u8::from(self.wait)
    }
}

struct Side<'a> {
    cycle: &'a BatchCycle,
    batches: Vec<&'a BatchDetail>,
    signals: Signals,
    started_builds: usize,
    complete: bool,
    all_green: bool,
}

fn accepted_wait(cycle: &BatchCycle, d: &BatchDetail) -> Option<u64> {
    let at = d.batch.history.iter().find(|c| c.state == BatchState::Accepted)?.at;
    Some(cycle.created_at.min(d.as_of).saturating_sub(at).max(0) as u64)
}

impl<'a> Side<'a> {
    fn new(cycle: &'a BatchCycle, details: &DetailIndex<'a>) -> Option<Self> {
        if cycle.batches.is_empty() {
            return None;
        }
        let batches = cycle
            .batches
            .iter()
            .map(|id| {
                details
                    .get(&(cycle.lead.as_str(), id.as_str()))
                    .copied()
                    .filter(|d| d.batch.cycle.as_deref() == Some(cycle.id.as_str()) || d.batch.cycle.is_none())
            })
            .collect::<Option<Vec<_>>>()?;
        let started_builds = cycle.builds.iter().filter(|b| b.started_at.is_some()).count();
        let signals = Signals {
            // Red builds can intentionally fail (e.g. verifying a regression test).
            red: batches.iter().any(|d| d.red)
                || cycle.builds.iter().any(|b| b.kind != BuildKind::Red && b.exit.is_some_and(|exit| exit != 0)),
            review: batches.iter().any(|d| d.review_rounds > 1 || d.changes_requested_rounds > 0),
            // Match the watcher's build budget; drop rebuilds still appear in evidence.
            excess_builds: cycle.builds.iter().filter(|b| b.started_at.is_some() && b.dropped_batches.is_empty()).count() > 2,
            wait: batches.iter().any(|d| {
                let duration = |state| d.duration_ms_by_state.get(&state).copied().unwrap_or(0);
                duration(BatchState::Submitted) >= WAIT_MS
                    || duration(BatchState::ChangesRequested) >= WAIT_MS
                    || accepted_wait(cycle, d).is_some_and(|ms| ms >= WAIT_MS)
                    || (d.batch.state == BatchState::Accepted && duration(BatchState::Accepted) >= WAIT_MS)
            }),
        };
        let complete =
            batches.iter().all(|d| d.green || d.red) && cycle.builds.iter().all(|b| b.started_at.is_none() || b.ended_at.is_some());
        let all_green = complete && batches.iter().all(|d| d.green);
        Some(Self { cycle, batches, signals, started_builds, complete, all_green })
    }
}

/// The board lead is a project proxy, not proof of shared project ownership.
/// Each bad cycle gets at most one comparator; a strong baseline may be reused.
pub(super) fn pairs(details: &[BatchDetail], cycles: &[BatchCycle], limit: usize) -> Vec<Pair> {
    if limit == 0 {
        return Vec::new();
    }
    let index = index(details);
    let sides: Vec<_> = cycles.iter().filter_map(|c| Side::new(c, &index)).collect();
    let good: Vec<_> = sides.iter().filter(|s| s.all_green && s.signals.count() == 0).collect();
    let mut bad: Vec<_> = sides.iter().filter(|s| s.signals.count() != 0).collect();
    bad.sort_unstable_by_key(|s| {
        (Reverse(s.signals.red), Reverse(s.signals.count()), Reverse(s.cycle.updated_at), s.cycle.lead.as_str(), s.cycle.id.as_str())
    });

    let mut selected = Vec::new();
    for bad in bad {
        let n = bad.batches.len();
        let best = good
            .iter()
            .filter(|g| {
                let m = g.batches.len();
                g.cycle.topology_id == bad.cycle.topology_id && n.max(m) <= n.min(m).saturating_mul(2)
            })
            .min_by_key(|g| {
                (
                    g.cycle.lead != bad.cycle.lead,
                    n.abs_diff(g.batches.len()),
                    g.cycle.topology_revision != bad.cycle.topology_revision,
                    g.cycle.created_at.abs_diff(bad.cycle.created_at),
                    g.cycle.lead.as_str(),
                    g.cycle.id.as_str(),
                )
            });
        if let Some(good) = best {
            selected.push(Pair {
                good: good.cycle.id.clone(),
                bad: bad.cycle.id.clone(),
                good_lead: good.cycle.lead.clone(),
                bad_lead: bad.cycle.lead.clone(),
            });
            if selected.len() == limit {
                break;
            }
        }
    }
    selected
}

const MAX_RECORDS: usize = 12;
const MAX_OWNERS: usize = 4;
const EVENT_SCAN: i64 = 96;
const MAX_EVENT_BYTES: i64 = 64 * 1024;
const EVENTS_PER_SESSION: usize = 6;

#[derive(Default)]
struct Clip {
    truncated: bool,
}

impl Clip {
    fn text(&mut self, s: &str, max: usize) -> String {
        let s = s.trim();
        if s.len() <= max {
            return s.into();
        }
        self.truncated = true;
        // Reserve room for the ellipsis and cut only at a UTF-8 boundary.
        let end = s.floor_char_boundary(max - '…'.len_utf8());
        format!("{}…", s[..end].trim_end())
    }

    fn strings(&mut self, data: &[String], limit: usize, bytes: usize) -> Vec<String> {
        self.truncated |= data.len() > limit;
        data.iter().take(limit).map(|s| self.text(s, bytes)).collect()
    }

    /// Keep both handoff and outcome when a history or build plan is long.
    fn edges<'a, T>(&mut self, data: &'a [T], max: usize) -> impl Iterator<Item = &'a T> + use<'a, T> {
        let split = if data.len() > max { max / 2 } else { data.len() };
        self.truncated |= data.len() > max;
        let tail = data.len().saturating_sub(max - split).max(split);
        data[..split].iter().chain(&data[tail..])
    }
}

fn header(side: &Side<'_>, clip: &mut Clip) -> Value {
    let c = side.cycle;
    json!({
        "cycle": clip.text(&c.id, 100), "lead": clip.text(&c.lead, 100), "integrator": clip.text(&c.integrator, 100),
        "topology": clip.text(&c.topology_id, 100), "topology_revision": c.topology_revision,
        "created_at": c.created_at, "updated_at": c.updated_at, "complete": side.complete,
        "batch_count": side.batches.len(), "planned_builds": c.builds.len(), "started_builds": side.started_builds,
        "signals": side.signals, "records": [],
    })
}

fn batch_record(cycle: &BatchCycle, d: &BatchDetail, clip: &mut Clip) -> Value {
    let b = &d.batch;
    let history: Vec<_> = clip
        .edges(&b.history, 8)
        .map(|c| {
            json!({
                "state": c.state, "at": c.at, "note": clip.text(&c.note, 160), "refs": clip.strings(&c.evidence, 3, 140),
            })
        })
        .collect();
    let findings: Vec<_> = clip
        .edges(&b.findings, 4)
        .map(|f| {
            json!({
                "at": f.at, "note": clip.text(&f.note, 220), "refs": clip.strings(&f.evidence, 3, 140),
            })
        })
        .collect();
    json!({
        "kind": "batch", "id": clip.text(&b.id, 100), "owner": clip.text(&b.owner, 100), "title": clip.text(&b.title, 140),
        "topology": b.topology_id.as_deref().map(|s| clip.text(s, 100)), "topology_revision": b.topology_revision,
        "state": b.state, "created_at": b.created_at, "updated_at": b.updated_at, "as_of": d.as_of,
        "duration_ms_by_state": d.duration_ms_by_state, "accepted_wait_for_cycle_ms": accepted_wait(cycle, d),
        "review_rounds": d.review_rounds, "changes_requested_rounds": d.changes_requested_rounds,
        "findings_count": d.findings_count, "history": history, "findings": findings,
    })
}

fn build_record(b: &CycleBuild, clip: &mut Clip) -> Value {
    json!({
        "kind": "build", "name": clip.text(&b.name, 100), "build_kind": b.kind,
        "batches": clip.strings(&b.batches, 8, 100), "dropped_batches": clip.strings(&b.dropped_batches, 8, 100),
        "tests": clip.strings(&b.tests, 8, 140), "command": clip.text(&b.command, 320),
        "started_at": b.started_at, "ended_at": b.ended_at, "exit": b.exit, "refs": clip.strings(&b.evidence, 4, 140),
    })
}

fn shell_tool(name: &str) -> bool {
    matches!(name, "bash" | "Bash" | "shell")
}

fn model_record(model: &ModelSpec, clip: &mut Clip) -> Value {
    json!({
        "model": clip.text(&model.model, 140), "effort": clip.text(&model.effort, 60),
        "connection_id": clip.text(&model.connection_id, 100), "connection_kind": clip.text(&model.connection_kind, 60),
    })
}

// Never include thinking, raw tool arguments/results, attachments, or assistant prose.
// Existing compaction is the durable summary; catch-up paragraphs are generated on demand.
fn event_record(event: SessionEvent, clip: &mut Clip) -> Option<(u8, Value)> {
    use session_event::Kind;
    Some(match event.kind? {
        Kind::ModelSwitched(m) => (0, json!({"type": "model_switched", "model_after": model_record(m.model.as_ref()?, clip)})),
        Kind::Compaction(c) if !c.summary.trim().is_empty() => (
            0,
            json!({
                "type": "summary", "text": clip.text(&c.summary, 360),
            }),
        ),
        Kind::Error(e) => (1, json!({"type": "error", "text": clip.text(&e.message, 220)})),
        Kind::ToolResult(r) if shell_tool(&r.tool) => (
            if r.is_error || r.exit_code.is_some_and(|code| code != 0) { 1 } else { 3 },
            json!({
                "type": "command_result", "call": clip.text(&r.call_id, 100), "error": r.is_error,
                "exit": r.exit_code, "duration_ms": r.duration_ms, "log": r.log_path.as_deref().map(|p| clip.text(p, 140)),
            }),
        ),
        Kind::Assistant(a) => {
            let mut commands = Vec::new();
            for block in a.blocks {
                let Some(content_block::Block::ToolUse(tool)) = block.block else { continue };
                if !shell_tool(&tool.name) {
                    continue;
                }
                if commands.len() == 3 {
                    clip.truncated = true;
                    break;
                }
                if let Ok(input) = serde_json::from_str::<Value>(&tool.input_json) {
                    let (command, argv) = match input.get("command") {
                        Some(Value::String(s)) => (Some(clip.text(s, 220)), None),
                        Some(Value::Array(a)) => {
                            clip.truncated |= a.len() > 6;
                            (None, Some(a.iter().take(6).filter_map(Value::as_str).map(|s| clip.text(s, 160)).collect::<Vec<_>>()))
                        }
                        _ => continue,
                    };
                    commands.push(json!({"call": clip.text(&tool.id, 100), "command": command, "argv": argv}));
                }
            }
            if commands.is_empty() {
                return None;
            }
            (3, json!({"type": "commands", "commands": commands}))
        }
        Kind::User(u) if !u.from_session_id.is_empty() || !u.delegated_by.is_empty() => (
            2,
            json!({
                "type": "handoff", "from": clip.text(&u.from_session_id, 100), "command_id": clip.text(&u.command_id, 100),
                "text": clip.text(&u.text, 240),
            }),
        ),
        Kind::SubagentReported(r) => (
            2,
            json!({
                "type": "report", "child": clip.text(&r.child_session_id, 100), "status": clip.text(&r.status, 60),
            }),
        ),
        Kind::Notice(n) if !n.quiet => (
            4,
            json!({
                "type": "notice", "title": clip.text(&n.title, 100), "text": clip.text(&n.message, 160),
            }),
        ),
        _ => return None,
    })
}

async fn role_records(st: &HeadState, side: &Side<'_>, clip: &mut Clip) -> anyhow::Result<Vec<Value>> {
    let c = side.cycle;
    let mut roles = Vec::<(&str, Vec<&str>)>::new();
    let mut add_role = |id, role| {
        if let Some((_, labels)) = roles.iter_mut().find(|(existing, _)| *existing == id) {
            if !labels.contains(&role) {
                labels.push(role);
            }
        } else {
            roles.push((id, vec![role]));
        }
    };
    add_role(c.lead.as_str(), "lead");
    add_role(c.integrator.as_str(), "integrator");
    let mut owners: Vec<_> = side.batches.iter().map(|d| d.batch.owner.as_str()).collect();
    owners.sort_unstable();
    owners.dedup();
    clip.truncated |= owners.len() > MAX_OWNERS;
    for id in owners.into_iter().take(MAX_OWNERS) {
        add_role(id, "owner");
    }
    let start = side.batches.iter().fold(c.created_at, |at, d| at.min(d.batch.created_at));
    let end = side.batches.iter().fold(c.updated_at.max(c.created_at), |at, d| {
        at.max(if d.green || d.red { d.batch.updated_at } else { d.as_of.max(d.batch.updated_at) })
    });
    let mut records = Vec::new();
    for (session, labels) in roles {
        // The startup model is historical and may differ from the mutable sessions.model.
        // Read seq 1 independently of the cycle window and the recent-event limit.
        let rows: Vec<(i64, i64, Option<Vec<u8>>)> = sqlx::query_as(
            "WITH role AS (
                 SELECT s.id FROM sessions s JOIN sessions lead ON lead.id=?2 AND lead.realm=s.realm WHERE s.id=?3
             ), recent AS (
                 SELECT e.seq,e.ts,CASE WHEN length(e.data)<=?1 THEN e.data END
                 FROM role r JOIN events e ON e.session_id=r.id
                 WHERE e.seq>1 AND e.ts BETWEEN ?4 AND ?5 ORDER BY e.seq DESC LIMIT ?6
             )
             SELECT e.seq,e.ts,CASE WHEN length(e.data)<=?1 THEN e.data END FROM role r JOIN events e ON e.session_id=r.id WHERE e.seq=1
             UNION ALL SELECT * FROM recent ORDER BY seq DESC",
        )
        .bind(MAX_EVENT_BYTES)
        .bind(&c.lead)
        .bind(session)
        .bind(start)
        .bind(end)
        .bind(EVENT_SCAN + 1)
        .fetch_all(&st.store.pool)
        .await?;
        let mut picked = Vec::new();
        let mut scanned = 0;
        let mut baseline = None;
        for (seq, at, data) in rows {
            if seq != 1 {
                scanned += 1;
                if scanned > EVENT_SCAN {
                    clip.truncated = true;
                    continue;
                }
            }
            let Some(event) = data.and_then(|data| SessionEvent::decode(data.as_slice()).ok()) else {
                clip.truncated = true;
                continue;
            };
            if seq == 1 {
                if let Some(session_event::Kind::Started(s)) = event.kind
                    && let Some(model) = s.model
                {
                    baseline = Some((at, json!({"type": "started", "model_at_start": model_record(&model, clip)})));
                }
                continue;
            }
            if let Some((priority, event)) = event_record(event, clip) {
                picked.push((priority, seq, at, event));
            }
        }
        picked.sort_unstable_by_key(|(priority, seq, ..)| (*priority, Reverse(*seq)));
        clip.truncated |= picked.len() > EVENTS_PER_SESSION;
        picked.truncate(EVENTS_PER_SESSION);
        picked.sort_unstable_by_key(|(_, seq, ..)| *seq);
        for (seq, at, event) in
            baseline.into_iter().map(|(at, event)| (1, at, event)).chain(picked.into_iter().map(|(_, seq, at, event)| (seq, at, event)))
        {
            records.push(json!({
                "kind": "event", "session": clip.text(session, 100), "roles": labels, "seq": seq, "at": at, "event": event,
            }));
        }
    }
    Ok(records)
}

async fn records(st: &HeadState, side: &Side<'_>, clip: &mut Clip) -> anyhow::Result<Vec<Value>> {
    // Interleave sources so a long board history does not crowd out every event.
    let mut builds = clip.edges(&side.cycle.builds, MAX_RECORDS).peekable();
    let mut batches = clip.edges(&side.batches, MAX_RECORDS).peekable();
    let mut events = role_records(st, side, clip).await?.into_iter();
    let mut out = Vec::new();
    while builds.peek().is_some() || batches.peek().is_some() {
        if let Some(build) = builds.next() {
            out.push(build_record(build, clip));
        }
        if let Some(batch) = batches.next() {
            out.push(batch_record(side.cycle, batch, clip));
        }
        if let Some(event) = events.next() {
            out.push(event);
        }
    }
    out.extend(events);
    Ok(out)
}

fn size(value: &Value) -> anyhow::Result<usize> {
    Ok(serde_json::to_vec(value)?.len())
}

fn marker(cap: usize) -> anyhow::Result<Value> {
    let object = json!({"truncated": true});
    if size(&object)? <= cap {
        return Ok(object);
    }
    // Below the object marker's size, this standalone JSON boolean means truncated.
    anyhow::ensure!(cap >= 4, "contrast evidence cap must be at least four bytes");
    Ok(Value::Bool(true))
}

fn assemble(mut out: Value, good: Vec<Value>, bad: Vec<Value>, cap: usize, mut truncated: bool) -> anyhow::Result<Value> {
    let mut used = size(&out)?;
    if used > cap {
        // `false` occupies one more byte than the truncated marker.
        out["truncated"] = Value::Bool(true);
        return if size(&out)? <= cap { Ok(out) } else { marker(cap) };
    }
    let mut sides = [("good", good.into_iter()), ("bad", bad.into_iter())];
    loop {
        let mut advanced = false;
        for (key, rows) in &mut sides {
            if let Some(row) = rows.next() {
                advanced = true;
                let target = out[*key]["records"].as_array_mut().expect("contrast records array");
                // Empty-array brackets are already counted. Nested arrays/escaping are counted by serde.
                let cost = size(&row)?.saturating_add(usize::from(!target.is_empty()));
                if cost <= cap - used {
                    used += cost;
                    target.push(row);
                } else {
                    truncated = true;
                }
            }
        }
        if !advanced {
            break;
        }
    }
    out["truncated"] = Value::Bool(truncated);
    Ok(out)
}

/// Read-only evidence. A successful return always fits `cap` when serialized with
/// compact serde JSON. A cap below four bytes cannot represent the truncation sentinel.
pub(super) async fn evidence(
    st: &HeadState,
    pair: &Pair,
    details: &[BatchDetail],
    cycles: &[BatchCycle],
    cap: usize,
) -> anyhow::Result<Value> {
    let index = index(details);
    let side = |lead: &str, id: &str| {
        cycles
            .iter()
            .find(|c| c.lead == lead && c.id == id)
            .and_then(|c| Side::new(c, &index))
            .ok_or_else(|| anyhow::anyhow!("missing contrast cycle or incomplete batch details: {lead}/{id}"))
    };
    let (good, bad) = (side(&pair.good_lead, &pair.good)?, side(&pair.bad_lead, &pair.bad)?);
    anyhow::ensure!(good.cycle.topology_id == bad.cycle.topology_id, "different topologies in contrast pair");
    let mut clip = Clip::default();
    let out = json!({
        "good": header(&good, &mut clip), "bad": header(&bad, &mut clip),
        "same_lead": good.cycle.lead == bad.cycle.lead, "truncated": false,
    });
    if size(&out)? >= cap {
        return assemble(out, Vec::new(), Vec::new(), cap, true);
    }
    let good = records(st, &good, &mut clip).await?;
    let bad = records(st, &bad, &mut clip).await?;
    assemble(out, good, bad, cap, clip.truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_api::topology::{Batch, BatchChange};

    fn fixture(id: &str, lead: &str, topology: &str, count: usize, state: BatchState) -> (BatchCycle, Vec<BatchDetail>) {
        let mut cycle = BatchCycle {
            id: id.into(),
            lead: lead.into(),
            topology_id: topology.into(),
            topology_revision: 1,
            integrator: format!("{lead}-integrator"),
            batches: Vec::new(),
            builds: Vec::new(),
            created_at: 30,
            updated_at: 60,
        };
        let mut details = Vec::new();
        for i in 0..count {
            let batch_id = format!("{id}-{i}");
            cycle.batches.push(batch_id.clone());
            let history = [
                (BatchState::Writing, 0),
                (BatchState::Submitted, 10),
                (BatchState::Accepted, 20),
                (BatchState::Integrating, 40),
                (state, 60),
            ]
            .into_iter()
            .map(|(state, at)| BatchChange { state, at, note: String::new(), evidence: Vec::new() })
            .collect();
            details.push(crate::batches::batch_detail(
                Batch {
                    id: batch_id,
                    lead: lead.into(),
                    owner: format!("{lead}-owner"),
                    topology_id: Some(topology.into()),
                    topology_revision: Some(1),
                    cycle: Some(id.into()),
                    title: "synthetic".into(),
                    branch: None,
                    commits: Vec::new(),
                    state,
                    note: String::new(),
                    evidence: Vec::new(),
                    created_at: 0,
                    updated_at: 60,
                    history,
                    findings: Vec::new(),
                },
                60,
            ));
        }
        (cycle, details)
    }

    #[test]
    fn prefers_same_lead_but_requires_same_topology_and_at_most_double_size() {
        let (cycles, details): (Vec<_>, Vec<_>) = [
            fixture("red", "lead", "topology", 2, BatchState::Red),
            fixture("wrong-topology", "lead", "other", 2, BatchState::Green),
            fixture("too-large", "lead", "topology", 5, BatchState::Green),
            fixture("exact-size", "other-board", "topology", 2, BatchState::Green),
            fixture("b-same-lead", "lead", "topology", 4, BatchState::Green),
            fixture("a-same-lead", "lead", "topology", 4, BatchState::Green),
        ]
        .into_iter()
        .unzip();
        let details: Vec<_> = details.into_iter().flatten().collect();
        let selected = pairs(&details, &cycles, 1);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].good, "a-same-lead");
        assert_eq!(selected[0].bad, "red");
        let mut reversed_cycles = cycles.clone();
        reversed_cycles.reverse();
        let mut reversed_details = details.clone();
        reversed_details.reverse();
        assert_eq!(pairs(&reversed_details, &reversed_cycles, 1), selected);
        assert_eq!(pairs(&details, &cycles[..4], 1)[0].good, "exact-size");
        assert!(pairs(&details, &cycles[..3], 1).is_empty());
        assert!(pairs(&details, &cycles[1..], 2).is_empty(), "healthy cycles alone supply no behavioural contrast");
        assert!(pairs(&details, &cycles, 0).is_empty());
    }

    #[test]
    fn derives_review_wait_and_build_signals_without_treating_plans_or_expected_red_as_failures() {
        let (mut cycle, mut details) = fixture("sample", "lead", "topology", 1, BatchState::Green);
        let mut build = CycleBuild {
            name: "red check".into(),
            kind: BuildKind::Red,
            batches: cycle.batches.clone(),
            tests: Vec::new(),
            command: "test".into(),
            dropped_batches: Vec::new(),
            started_at: Some(35),
            ended_at: Some(45),
            exit: Some(1),
            evidence: Vec::new(),
        };
        let planned = CycleBuild { started_at: None, ended_at: None, exit: None, ..build.clone() };
        cycle.builds = vec![build.clone(), planned.clone(), planned];
        let clean = Side::new(&cycle, &index(&details)).unwrap();
        assert!(clean.all_green);
        assert_eq!(clean.signals.count(), 0);
        assert_eq!(clean.started_builds, 1);

        details[0].review_rounds = 2;
        details[0].duration_ms_by_state.insert(BatchState::Submitted, WAIT_MS);
        build.dropped_batches = vec!["dropped".into()];
        cycle.builds.extend([build.clone(), build.clone()]);
        let troubled = Side::new(&cycle, &index(&details)).unwrap();
        assert!(troubled.signals.review && troubled.signals.wait);
        assert!(!troubled.signals.red && !troubled.signals.excess_builds);
        build.dropped_batches.clear();
        cycle.builds.extend([build.clone(), build]);
        assert!(Side::new(&cycle, &index(&details)).unwrap().signals.excess_builds);
        assert!(Side::new(&cycle, &index(&[])).is_none());
    }

    #[test]
    fn enforces_serialized_bytes_with_unicode_escapes_and_explicit_truncation() {
        let mut clip = Clip::default();
        assert_eq!(clip.text("雪雪雪雪雪", 8), "雪…");
        assert!(clip.truncated);
        let out = json!({"good": {"records": []}, "bad": {"records": []}, "truncated": false});
        let row = json!({"note": "雪\"\n\\"});
        let good = vec![row.clone(), row.clone()];
        let bad = vec![row.clone(), row];
        let full = assemble(out.clone(), good.clone(), bad.clone(), 1000, false).unwrap();
        assert_eq!(full["truncated"], false);
        assert_eq!(full["good"]["records"].as_array().unwrap().len(), 2);
        for cap in 4..size(&full).unwrap() {
            let value = assemble(out.clone(), good.clone(), bad.clone(), cap, false).unwrap();
            let encoded = serde_json::to_vec(&value).unwrap();
            assert!(encoded.len() <= cap);
            assert_eq!(serde_json::from_slice::<Value>(&encoded).unwrap(), value);
            assert!(value == true || value["truncated"] == true);
        }
        assert!(marker(3).is_err());
    }

    #[test]
    fn keeps_durable_summary_but_not_raw_command_output() {
        let mut clip = Clip::default();
        let event = |kind| SessionEvent { kind: Some(kind), ..Default::default() };
        let (priority, summary) = event_record(
            event(session_event::Kind::Compaction(c6_proto::Compaction {
                summary: "Test failed before the handoff".into(),
                ..Default::default()
            })),
            &mut clip,
        )
        .unwrap();
        assert_eq!(priority, 0);
        assert_eq!(summary["type"], "summary");
        let (_, result) = event_record(
            event(session_event::Kind::ToolResult(c6_proto::ToolResult {
                tool: "bash".into(),
                exit_code: Some(2),
                output: "omitted stdout".into(),
                ..Default::default()
            })),
            &mut clip,
        )
        .unwrap();
        assert_eq!(result["exit"], 2);
        assert!(!result.to_string().contains("omitted stdout"));
    }

    #[tokio::test]
    async fn evidence_reads_model_baseline_and_in_window_switch_from_sql_with_a_hard_cap() {
        let (_dir, head, mock, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let model = |name: &str| ModelSpec { model: name.into(), connection_id: "api".into(), ..Default::default() };
        for (seq, at, kind) in [
            (1, -10, session_event::Kind::Started(c6_proto::SessionStarted { model: Some(model("initial-model")), ..Default::default() })),
            (
                2,
                15,
                session_event::Kind::ModelSwitched(c6_proto::ModelSwitched { model: Some(model("cycle-model")), ..Default::default() }),
            ),
            (3, 25, session_event::Kind::Compaction(c6_proto::Compaction { summary: "Cycle handoff".into(), ..Default::default() })),
            (
                4,
                70,
                session_event::Kind::ModelSwitched(c6_proto::ModelSwitched { model: Some(model("later-model")), ..Default::default() }),
            ),
        ] {
            let event = SessionEvent { seq, ts_ms: at, kind: Some(kind) };
            sqlx::query("INSERT INTO events (session_id,seq,ts,data) VALUES ('session',?,?,?)")
                .bind(seq as i64)
                .bind(at)
                .bind(event.encode_to_vec())
                .execute(&st.store.pool)
                .await
                .unwrap();
        }
        // The mutable session row records a post-cycle model, not the model at start.
        sqlx::query("UPDATE sessions SET model='later-model' WHERE id='session'").execute(&st.store.pool).await.unwrap();

        let (good, mut details) = fixture("good", "session", "topology", 1, BatchState::Green);
        let (bad, bad_details) = fixture("bad", "session", "topology", 1, BatchState::Red);
        details.extend(bad_details);
        let cycles = [good, bad];
        let pair = pairs(&details, &cycles, 1).pop().unwrap();
        let full = evidence(st, &pair, &details, &cycles, 16_000).await.unwrap();
        assert_eq!(full["truncated"], false);
        for side in ["good", "bad"] {
            let events: Vec<_> = full[side]["records"].as_array().unwrap().iter().filter(|r| r["kind"] == "event").collect();
            assert_eq!(events.len(), 3);
            assert_eq!(events[0]["seq"], 1);
            assert_eq!(events[0]["at"], -10);
            assert_eq!(events[0]["event"]["model_at_start"]["model"], "initial-model");
            assert_eq!(events[1]["event"]["type"], "model_switched");
            assert_eq!(events[1]["event"]["model_after"]["model"], "cycle-model");
            assert_eq!(events[2]["event"]["text"], "Cycle handoff");
        }
        assert!(!full.to_string().contains("later-model"));

        let cap = size(&full).unwrap() - 1;
        let limited = evidence(st, &pair, &details, &cycles, cap).await.unwrap();
        assert!(size(&limited).unwrap() <= cap);
        assert_eq!(limited["truncated"], true);
        assert!(mock.requests().is_empty());
        head.shutdown().await.unwrap();
    }
}
