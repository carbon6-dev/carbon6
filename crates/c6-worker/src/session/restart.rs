//! Decide from the interrupted turn only. No actor (and hence no automatic
//! notice) may start before the decision is durable.
use super::*;
use c6_agent::unfinished::{Disposition, Observation, classify_unfinished};
use c6_proto::{Failure, FailureCode, FailureEffect, ToolUse, session_event::Kind};

pub(super) const BRAKE: &str = "Three worker restarts interrupted turns within ten minutes. Automatic continuation is paused until 30 quiet minutes pass. Check the worker, then continue.";

// A switch or compact can split a batch. Never let a prefix of automatic
// inputs spend the user's release without the accompanying warning.
pub(super) fn prioritize_user(inbox: &mut Inbox) -> bool {
    let Some(at) = inbox.queue.iter().position(|(i, _)| automatic::direct(i) && !i.is_compact()) else { return false };
    if at > 0 {
        let input = inbox.queue.remove(at).unwrap();
        inbox.queue.push_front(input);
    }
    true
}

fn current(events: &[SessionEvent]) -> &[SessionEvent] {
    &events[events.iter().rposition(|e| matches!(e.kind, Some(Kind::TurnStarted(_)))).unwrap_or(0)..]
}

fn call<'a>(events: &'a [SessionEvent], id: &str) -> Option<&'a ToolUse> {
    events.iter().rev().find_map(|e| match &e.kind {
        Some(Kind::Assistant(a)) => a.blocks.iter().find_map(|b| match &b.block {
            Some(c6_proto::content_block::Block::ToolUse(u)) if u.id == id => Some(u),
            _ => None,
        }),
        _ => None,
    })
}

fn label(events: &[SessionEvent], id: &str) -> String {
    let Some(u) = call(events, id) else {
        return events
            .iter()
            .find_map(|e| match &e.kind {
                Some(Kind::ToolDispatched(d)) if d.call_id == id => Some(format!("{} ({id})", d.tool)),
                _ => None,
            })
            .unwrap_or_else(|| id.to_owned());
    };
    let value = serde_json::from_str::<serde_json::Value>(&u.input_json).unwrap_or_default();
    let command = value["command"].as_str().unwrap_or(&u.name);
    format!("`{}`", command.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect::<String>())
}

// User receipts and TurnStarted commit together. Count only the uninterrupted
// chain of restart notices; an actual new user turn has its own allowance.
fn continuations(events: &[SessionEvent]) -> usize {
    let mut n = 0;
    for e in events.iter().rev() {
        match &e.kind {
            Some(Kind::User(u)) if u.command_id.starts_with("resume-after-restart-") => n += 1,
            Some(Kind::User(u)) if u.command != "task-notification" => break,
            Some(Kind::Rewound(_)) => break,
            Some(Kind::TurnEnded(t)) if t.reason != TurnEndReason::WorkerRestarted as i32 => break,
            _ => {}
        }
    }
    n
}

fn stop(events: &[SessionEvent], decisions: &[(String, Disposition)], brake: bool) -> Option<Failure> {
    let names: Vec<_> = decisions.iter().filter(|(_, d)| *d == Disposition::InDoubt).map(|(id, _)| label(current(events), id)).collect();
    if !names.is_empty() {
        let mut detail = format!("{} may have run before the restart. Check, then continue.", names.join(", "));
        if brake {
            detail.push(' ');
            detail.push_str(BRAKE);
        }
        Some(Failure::new(FailureCode::WorkerRestarted, FailureEffect::MayHaveRun, detail))
    } else if brake || continuations(events) >= 3 {
        Some(Failure::new(
            FailureCode::Limit,
            FailureEffect::Unknown,
            if brake { BRAKE } else { "Three automatic continuations interrupted. Check the worker, then continue." }.into(),
        ))
    } else {
        None
    }
}

pub(super) fn decide(events: &[SessionEvent], root: &std::path::Path, brake: bool) -> (Vec<Kind>, Option<Failure>) {
    with_evidence(events, brake, |id| c6_tools::Background::held_call(root, id))
}

fn with_evidence(
    events: &[SessionEvent],
    brake: bool,
    held: impl Fn(&str) -> Option<(String, Option<i32>, String, bool, i32)>,
) -> (Vec<Kind>, Option<Failure>) {
    let slice = current(events);
    let mut saved = Vec::new();
    let mut evidence = Vec::new();
    for e in slice {
        let Some(Kind::ToolDispatched(d)) = &e.kind else { continue };
        if slice.iter().any(|e| matches!(&e.kind,Some(Kind::ToolResult(r)) if r.call_id==d.call_id)) {
            continue;
        }
        if events.iter().filter(|e| matches!(&e.kind,Some(Kind::ToolDispatched(other)) if other.call_id==d.call_id)).count() != 1 {
            continue;
        }
        let Some((task_id, exit, command, notify, pgid)) = held(&d.call_id) else { continue };
        evidence.push(if exit.is_some() { Observation::ExitRecorded(&d.call_id) } else { Observation::HeldRunning(&d.call_id) });
        // A crash can precede the actor's TaskStarted append. Restore its
        // identity so the usual adopter follows the files and delivers output.
        if !events.iter().any(|e| matches!(&e.kind,Some(Kind::BackgroundTask(t)) if t.task_id==task_id)) {
            saved.push(Kind::BackgroundTask(BackgroundTask {
                task_id: task_id.clone(),
                kind: "shell".into(),
                description: command,
                state: "started".into(),
                notify,
                pgid,
                ..Default::default()
            }));
        }
        saved.push(Kind::ToolResult(c6_proto::ToolResult {
            call_id: d.call_id.clone(),
            tool: d.tool.clone(),
            exit_code: exit,
            is_error: exit.is_some_and(|c| c != 0),
            output: exit.map_or_else(
                || format!("Running in the background as {task_id}."),
                |code| format!("Background task {task_id} exited with code {code}."),
            ),
            ..Default::default()
        }));
    }
    let decisions = classify_unfinished(slice.iter().map(Observation::Event).chain(evidence));
    (saved, stop(events, &decisions, brake))
}

pub(super) fn pending(events: &[SessionEvent]) -> (Option<Failure>, Vec<ToolUse>) {
    for e in events.iter().rev() {
        match &e.kind {
            Some(Kind::TurnEnded(t)) if t.reason == TurnEndReason::WorkerRestarted as i32 => {
                if let Some(f) = &t.failure
                    && (f.effect() == FailureEffect::MayHaveRun || f.code() == FailureCode::Limit)
                {
                    return (Some(f.clone()), vec![]);
                }
                let slice = current(events);
                let rerun = classify_unfinished(slice)
                    .into_iter()
                    .filter(|(_, d)| *d == Disposition::Rerun)
                    .filter_map(|(id, _)| call(slice, &id).cloned())
                    .collect();
                return (None, rerun);
            }
            Some(Kind::TurnStarted(_) | Kind::TurnEnded(_) | Kind::Rewound(_)) => break,
            _ => {}
        }
    }
    (None, vec![])
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_proto::{AssistantMessage, ContentBlock, ToolDispatched, ToolEffect, content_block::Block};
    fn ev(kind: Kind) -> SessionEvent {
        SessionEvent { kind: Some(kind), ..Default::default() }
    }

    #[test]
    fn interrupted_journal_replays_only_safe_work() {
        for (effect, held) in [
            (ToolEffect::Pure, None),
            (ToolEffect::Idempotent, None),
            (ToolEffect::Effectful, Some(None)),
            (ToolEffect::Effectful, Some(Some(7))),
            (ToolEffect::Effectful, None),
        ] {
            let tool = ToolUse { id: "call".into(), name: "shell".into(), input_json: r#"{"command":"git push origin main"}"#.into() };
            let mut events = vec![
                ev(Kind::TurnStarted(Default::default())),
                ev(Kind::Assistant(AssistantMessage {
                    blocks: vec![ContentBlock { block: Some(Block::ToolUse(tool.clone())), ..Default::default() }],
                    ..Default::default()
                })),
                ev(Kind::ToolDispatched(ToolDispatched { call_id: tool.id.clone(), tool: tool.name.clone(), effect: effect as i32 })),
            ];
            let (records, hold) = with_evidence(&events, false, |_| held.map(|code| ("bg1".into(), code, "cmd".into(), true, 100)));
            if let Some(code) = held {
                assert!(records.iter().any(|r| matches!(r,Kind::ToolResult(t) if t.exit_code==code && t.call_id=="call")));
            }
            events.extend(records.into_iter().map(ev));
            let mut end = TurnEnded::new(1, TurnEndReason::WorkerRestarted);
            if let Some(f) = hold {
                end.failure = Some(f);
            }
            events.push(ev(Kind::TurnEnded(end)));
            let (stop, rerun) = pending(&events);
            if effect == ToolEffect::Effectful && held.is_none() {
                let f = stop.unwrap();
                assert_eq!(f.effect(), FailureEffect::MayHaveRun);
                assert!(f.detail.contains("`git push origin main`"));
            } else {
                assert!(stop.is_none());
            }
            assert_eq!(rerun.len(), usize::from(effect != ToolEffect::Effectful));
        }
    }

    #[test]
    fn fourth_auto_continuation_is_refused() {
        let mut log = vec![];
        for n in 0..=3 {
            assert_eq!(stop(&log, &[], false).is_some(), n == 3);
            log.push(ev(Kind::TurnEnded(TurnEnded::new(n, TurnEndReason::WorkerRestarted))));
            log.push(ev(Kind::User(c6_proto::UserMessage {
                command_id: format!("resume-after-restart-{n}"),
                command: "task-notification".into(),
                ..Default::default()
            })));
            log.push(ev(Kind::TurnStarted(Default::default())));
        }
        log.push(ev(Kind::User(Default::default())));
        assert!(stop(&log, &[], false).is_none());
        assert!(stop(&log, &[], true).is_some());
    }

    #[tokio::test]
    async fn one_trip_across_reopens_until_thirty_quiet_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("journal.db");
        for (minute, cut, enabled, on, trip) in [
            (0, true, true, false, false),
            (1, false, true, false, false),
            (5, true, true, false, false),
            (10, true, true, true, true),
            (11, true, true, true, false),
            (40, false, true, true, false),
            (41, true, true, false, false),
            (42, true, true, false, false),
            (43, true, false, false, false),
            (44, true, true, false, false),
        ] {
            let j = crate::journal::Journal::open(&db).await.unwrap();
            assert_eq!(j.restart_brake(minute * 60_000, cut, enabled).await.unwrap(), (on, trip), "minute {minute}");
        }
    }
}
