//! One charge per dispatched batch. User + TurnStarted are already an atomic
//! journal append, so replay is the durable ledger (including worker moves).
use super::{Inbox, PendingInput, SessionEvent, session_event::Kind, task_completion};
use c6_api::AutomaticTurns;

use c6_core::TurnBucket as Bucket;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
enum Source {
    #[default]
    Other,
    Result,
    User,
}

fn source(id: &str, command: &str, sender: &str, delegated: &str, human: bool, notice: Option<&c6_proto::TaskNotice>) -> Source {
    if human {
        Source::User
    } else if !sender.is_empty()
        || !delegated.is_empty()
        || task_completion(id).is_some()
        || id.starts_with("task:claude-wake:")
        || notice.is_some_and(|n| matches!(n.status.as_str(), "completed" | "failed" | "finished" | "lost" | "message" | "stopped_by_user"))
    {
        Source::Result
    } else if notice.is_some()
        || matches!(command, "task-notification" | "stop-hook" | "machine-reclaim")
        || id.starts_with("idle-compact:")
        || id.starts_with("resume-after-")
    {
        Source::Other
    } else {
        // Legacy direct messages have no human-origin bit.
        Source::User
    }
}

pub(super) fn direct(input: &PendingInput) -> bool {
    classify(input) == Source::User
}

fn classify(i: &PendingInput) -> Source {
    source(&i.command_id, &i.command, &i.from_session_id, &i.delegated_by, i.human_origin, i.task_notice.as_ref())
}

#[derive(Default)]
pub(super) struct Budget {
    results: Bucket,
    others: Bucket,
}

impl Budget {
    fn charge(&mut self, source: Source, limits: AutomaticTurns, now: i64) -> Option<u64> {
        match source {
            Source::User => None,
            Source::Result => self.results.charge(now, limits.result_capacity, limits.results_per_hour),
            Source::Other => self.others.charge(now, limits.other_capacity, limits.others_per_hour),
        }
    }

    pub(super) fn replay(events: &[SessionEvent], limits: AutomaticTurns) -> Self {
        let mut budget = Self::default();
        let mut batch = None;
        for event in events {
            match &event.kind {
                Some(Kind::User(i)) => {
                    let s = source(&i.command_id, &i.command, &i.from_session_id, &i.delegated_by, i.human_origin, i.task_notice.as_ref());
                    batch = Some(s.max(batch.unwrap_or_default()));
                }
                Some(Kind::TurnStarted(_)) => {
                    if let Some(s) = batch.take() {
                        budget.charge(s, limits, event.ts_ms);
                    }
                }
                _ => batch = None, // mid-turn deliveries do not buy another turn
            }
        }
        budget
    }

    pub(super) fn admit(&mut self, inbox: &mut Inbox, limits: AutomaticTurns, now: i64) -> Option<u64> {
        // A switch or /compact can split the batch. Don't let a throttled
        // prefix strand a direct message behind that boundary.
        let count = inbox.queue.iter().enumerate().take_while(|(j, (i, m))| *j == 0 || (m.is_none() && !i.is_compact())).count();
        let source = inbox.queue.iter().take(count).map(|(i, _)| classify(i)).max()?;
        let delay = self.charge(source, limits, now)?;
        if let Some(index) = inbox.queue.iter().position(|(i, _)| classify(i) == Source::User) {
            let user = inbox.queue.remove(index).unwrap();
            inbox.queue.push_front(user);
            return None;
        }
        Some(delay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Duration, Instant, advance};

    #[tokio::test(start_paused = true)]
    async fn queued_until_refill_and_direct_messages_bypass_both_buckets() {
        let start = Instant::now();
        let now = || start.elapsed().as_millis() as i64;
        let mut budget = Budget::default();
        let limits = AutomaticTurns::default();
        for _ in 0..80 {
            assert_eq!(budget.charge(Source::Result, limits, now()), None);
        }
        for _ in 0..40 {
            assert_eq!(budget.charge(Source::Other, limits, now()), None);
        }
        let mut inbox = Inbox::default();
        inbox.push(PendingInput { command_id: "task:one:finished".into(), ..Default::default() }, None);
        assert_eq!(budget.admit(&mut inbox, limits, now()), Some(180_000));
        advance(Duration::from_millis(179_999)).await;
        assert_eq!(budget.admit(&mut inbox, limits, now()), Some(1));
        advance(Duration::from_millis(1)).await;
        assert_eq!(budget.admit(&mut inbox, limits, now()), None);
        assert_eq!(inbox.drain()[0].command_id, "task:one:finished");
        inbox.push(PendingInput { command_id: "watch".into(), command: "task-notification".into(), ..Default::default() }, None);
        assert_eq!(budget.admit(&mut inbox, limits, now()), Some(120_000));
        inbox.push(PendingInput { command_id: "direct".into(), human_origin: true, ..Default::default() }, None);
        assert_eq!(budget.admit(&mut inbox, limits, now()), None);
        assert_eq!(inbox.drain().len(), 2);
        assert_eq!(budget.charge(Source::Other, limits, now()), Some(120_000));
    }

    #[test]
    fn restart_replays_only_committed_turns_in_this_session() {
        let limits = AutomaticTurns { result_capacity: 1, ..Default::default() };
        let input = PendingInput { from_session_id: "child".into(), ..Default::default() };
        let events = [input.event(), Kind::TurnStarted(Default::default())].map(|kind| SessionEvent {
            kind: Some(kind),
            ts_ms: 100,
            ..Default::default()
        });
        let mut parent = Budget::replay(&events, limits);
        assert_eq!(parent.charge(Source::Result, limits, 60_100), Some(120_000));
        assert_eq!(Budget::replay(&events[..1], limits).charge(Source::Result, limits, 100), None);
        assert_eq!(Budget::replay(&[], limits).charge(Source::Result, limits, 100), None);
    }
}
