//! Event-driven background observations and one-shot waits. No model calls.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{Concurrency, TaskEvent, TaskSink, TaskState, Tool, ToolCtx, ToolOutput};

pub const WAIT_GUIDANCE: &str = "Don't poll background work. Use wait_for with a task or capability_run id, a condition and a timeout; it ends this turn and delivers one notice when the condition holds or the timeout expires. Continue independent work before waiting.";
pub const POLLING_NOTE: &str = "This looks like repeated status polling. Don't spend turns or run a sleep loop waiting: start the observer in the background, then use wait_for. If no observer exists, report observer unavailable instead of silently polling.";
pub const WAIT_ACCEPTED: &str = "Subscribed. End this turn now;";

/// Literal, case-insensitive output patterns. Projects supply their own rules;
/// these defaults describe output, not a particular command or provider.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhasePattern {
    pub pattern: String,
    pub phase: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ProgressSettings {
    pub phases: Vec<PhasePattern>,
    /// Zero disables silence detection; silence never implies failure.
    pub stall_seconds: u64,
}

impl Default for ProgressSettings {
    fn default() -> Self {
        Self {
            phases: vec![
                PhasePattern { pattern: "compiling".into(), phase: "compile".into() },
                PhasePattern { pattern: "running tests".into(), phase: "test".into() },
                PhasePattern { pattern: "blocking waiting for file lock".into(), phase: "lock-wait".into() },
                PhasePattern { pattern: "test result:".into(), phase: "test-summary".into() },
            ],
            stall_seconds: 300,
        }
    }
}

struct Observation {
    event: TaskEvent,
    phase: Option<String>,
    // A bounded suffix also catches patterns split across pipe reads.
    pending: String,
    last_output: Instant,
    stalled: bool,
    changed: Arc<tokio::sync::Notify>,
}

struct Wait {
    id: u64,
    command_id: String,
    target: String,
    until: String,
}

#[derive(Default)]
struct State {
    tasks: HashMap<String, Observation>,
    wait: Option<Wait>,
    next: u64,
}

/// Shared by pipe readers, native-task observations and the tool caller.
/// All publication and condition checks happen under one lock: a completion
/// concurrent with registration or a timeout cannot be lost or delivered twice.
#[derive(Default)]
pub struct Subscriptions {
    state: Mutex<State>,
    sink: Mutex<Option<TaskSink>>,
    settings: Mutex<ProgressSettings>,
    yield_turn: std::sync::atomic::AtomicBool,
}

fn terminal(state: TaskState) -> bool {
    matches!(state, TaskState::Finished | TaskState::Failed | TaskState::Lost | TaskState::Stopped | TaskState::StoppedByUser)
}

fn matches(wait: &Wait, task: &Observation) -> bool {
    match wait.until.as_str() {
        "finished" => terminal(task.event.state),
        "failure" => {
            matches!(task.event.state, TaskState::Failed | TaskState::Lost)
                || (terminal(task.event.state) && task.event.exit_code.is_some_and(|c| c != 0))
        }
        phase => phase.strip_prefix("phase:").is_some_and(|p| task.phase.as_deref() == Some(p)),
    }
}

impl Subscriptions {
    pub fn configure(&self, mut settings: ProgressSettings) {
        // A user-supplied duration must not overflow an Instant on a worker.
        settings.stall_seconds = settings.stall_seconds.min(365 * 86400);
        *self.settings.lock().unwrap() = settings;
        for task in self.state.lock().unwrap().tasks.values() {
            task.changed.notify_one();
        }
    }

    pub fn set_sink(&self, sink: Option<TaskSink>) {
        *self.sink.lock().unwrap() = sink;
    }

    fn publish(&self, event: TaskEvent) {
        if let Some(sink) = self.sink.lock().unwrap().as_ref() {
            let _ = sink.send(event);
        }
    }

    fn complete(&self, state: &mut State, timed_out: bool) {
        let Some(wait) = state.wait.take() else { return };
        let Some(task) = state.tasks.get(&wait.target) else { return };
        let mut event = task.event.clone();
        event.id = wait.command_id;
        event.description = format!("Wait for {} ({})", wait.target, wait.until);
        event.state = TaskState::Subscription;
        event.notify = true;
        event.output = if timed_out {
            format!(
                "Timed out waiting for {}: {}. The observer has not reported that condition; the task was not stopped.",
                wait.target, wait.until
            )
        } else {
            format!("{} reached {}.\n{}", wait.target, wait.until, task.event.output)
        };
        self.publish(event);
    }

    /// Called by every task producer, before the existing worker notice path.
    pub(crate) fn send(self: &Arc<Self>, event: TaskEvent) {
        self.send_observed(event, None);
    }

    pub(crate) fn send_observed(self: &Arc<Self>, event: TaskEvent, phase: Option<&str>) {
        self.observe(event, phase, true);
    }

    /// Reattach observation without inventing another task start in the journal.
    pub(crate) fn restore(self: &Arc<Self>, event: TaskEvent) {
        self.observe(event, None, false);
    }

    fn observe(self: &Arc<Self>, mut event: TaskEvent, phase: Option<&str>, announce: bool) {
        let mut state = self.state.lock().unwrap();
        let id = event.id.clone();
        let is_new = !state.tasks.contains_key(&id);
        if event.kind == crate::TaskKind::Capability
            && state.tasks.get(&id).is_some_and(|task| {
                terminal(task.event.state)
                    || (task.event.state == event.state && task.phase.as_deref() == phase && task.event.output == event.output)
            })
        {
            return;
        }
        let subscribed = state.wait.as_ref().is_some_and(|w| w.target == id);
        let observation = state.tasks.entry(id.clone()).or_insert_with(|| Observation {
            event: event.clone(),
            phase: None,
            pending: String::new(),
            last_output: Instant::now(),
            stalled: false,
            changed: Arc::default(),
        });
        // Repeated native starts update metadata, not lifecycle or silence.
        if !terminal(observation.event.state) || terminal(event.state) {
            observation.event = event.clone();
        }
        let changed_phase = phase.filter(|phase| observation.phase.as_deref() != Some(*phase));
        if let Some(phase) = changed_phase {
            observation.phase = Some(phase.into());
            observation.last_output = Instant::now();
            observation.stalled = false;
        }
        observation.changed.notify_one();
        if subscribed {
            event.notify = false;
        }
        if announce {
            self.publish(event.clone());
        }
        if let Some(phase) = changed_phase.filter(|_| !terminal(event.state)) {
            let mut progress = event;
            progress.state = TaskState::Progress;
            progress.output = format!("Phase: {phase}");
            self.publish(progress);
        }
        if state.wait.as_ref().is_some_and(|w| w.target == id && matches(w, &state.tasks[&id])) {
            self.complete(&mut state, false);
        }
        drop(state);
        if is_new && event_kind_observed(&self.state.lock().unwrap().tasks[&id].event) && tokio::runtime::Handle::try_current().is_ok() {
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                loop {
                    // No owning reference is retained while the timer sleeps.
                    let Some(this) = weak.upgrade() else { return };
                    let seconds = this.settings.lock().unwrap().stall_seconds;
                    let (deadline, changed, stalled) = {
                        let state = this.state.lock().unwrap();
                        let Some(task) = state.tasks.get(&id).filter(|t| !terminal(t.event.state)) else { return };
                        (task.last_output + Duration::from_secs(seconds.max(1)), task.changed.clone(), task.stalled)
                    };
                    drop(this);
                    if stalled || seconds == 0 {
                        changed.notified().await;
                    } else {
                        tokio::select! {
                            _ = changed.notified() => {},
                            _ = tokio::time::sleep_until(deadline) => {
                                let Some(this) = weak.upgrade() else { return };
                                this.check_stall(&id, Instant::now());
                            }
                        }
                    }
                }
            });
        }
    }

    pub(crate) fn output(&self, id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        let settings = self.settings.lock().unwrap().clone();
        let mut state = self.state.lock().unwrap();
        let Some(task) = state.tasks.get_mut(id).filter(|t| !terminal(t.event.state)) else { return };
        task.last_output = Instant::now();
        task.stalled = false;
        task.changed.notify_one();
        let previous = task.pending.len();
        task.pending.push_str(&text.to_lowercase());
        let mut phases = Vec::new();
        for rule in settings.phases.iter().filter(|p| !p.pattern.is_empty()) {
            let pattern = rule.pattern.to_lowercase();
            for (at, _) in task.pending.match_indices(&pattern) {
                if at + pattern.len() > previous {
                    phases.push((at, rule.phase.clone()));
                }
            }
        }
        phases.sort_by_key(|(at, _)| *at);
        let keep = settings.phases.iter().map(|p| p.pattern.to_lowercase().len()).max().unwrap_or(1).saturating_sub(1).min(8192);
        if task.pending.len() > keep {
            let mut start = task.pending.len() - keep;
            while !task.pending.is_char_boundary(start) {
                start += 1;
            }
            task.pending.drain(..start);
        }
        // Do not skip a transient phase just because several lines arrived in
        // one pipe read: a subscriber may be waiting specifically for it.
        for (_, phase) in phases {
            let subscribed = state.wait.as_ref().is_some_and(|w| w.target == id);
            let task = state.tasks.get_mut(id).unwrap();
            if task.phase.as_ref() != Some(&phase) {
                task.phase = Some(phase.clone());
                let mut event = task.event.clone();
                event.state = TaskState::Progress;
                event.output = format!("Phase: {phase}");
                event.notify =
                    !subscribed && !task.event.foreground && (task.event.notify || task.event.kind == crate::TaskKind::ClaudeCode);
                self.publish(event);
            }
            if state.wait.as_ref().is_some_and(|w| w.target == id && matches(w, &state.tasks[id])) {
                self.complete(&mut state, false);
            }
        }
    }

    pub(crate) fn capabilities(&self) -> Vec<crate::TaskInfo> {
        self.state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .filter(|(_, t)| t.event.kind == crate::TaskKind::Capability)
            .map(|(id, t)| crate::TaskInfo {
                id: id.clone(),
                kind: t.event.kind,
                description: t.event.description.clone(),
                running: !terminal(t.event.state),
                notify: t.event.notify,
            })
            .collect()
    }

    fn check_stall(&self, id: &str, now: Instant) {
        let seconds = self.settings.lock().unwrap().stall_seconds;
        if seconds == 0 {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let subscribed = state.wait.as_ref().is_some_and(|w| w.target == id);
        let Some(task) = state.tasks.get_mut(id) else { return };
        if terminal(task.event.state) || task.stalled || now.duration_since(task.last_output) < Duration::from_secs(seconds) {
            return;
        }
        task.stalled = true;
        let mut event = task.event.clone();
        event.state = TaskState::Stalled;
        event.output =
            format!("No output for {seconds} seconds while the observer still reports this task running. Silence is not proof of failure.");
        event.notify = !subscribed && !event.foreground && (event.notify || event.kind == crate::TaskKind::ClaudeCode);
        self.publish(event);
    }

    pub fn contains(&self, target: &str) -> bool {
        self.state.lock().unwrap().tasks.contains_key(target)
    }

    pub fn waiting(&self) -> bool {
        self.state.lock().unwrap().wait.is_some()
    }

    pub fn take_yield(&self) -> bool {
        self.yield_turn.swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    pub fn yielding(&self) -> bool {
        self.yield_turn.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn subscribe(self: &Arc<Self>, target: &str, until: &str, timeout: Duration) -> Result<(), String> {
        self.subscribe_as(target, until, timeout, None)
    }

    fn subscribe_as(self: &Arc<Self>, target: &str, until: &str, timeout: Duration, call_id: Option<&str>) -> Result<(), String> {
        if !matches!(until, "finished" | "failure") && !until.strip_prefix("phase:").is_some_and(|s| !s.is_empty()) {
            return Err("until must be finished, failure or phase:<name>".into());
        }
        let mut state = self.state.lock().unwrap();
        if !state.tasks.contains_key(target) {
            return Err("Observer unavailable: no such task or capability run is being observed in this session.".into());
        }
        if state.wait.is_some() {
            return Err("This session already has a wait subscription.".into());
        }
        state.next += 1;
        let id = state.next;
        let command_id = call_id.map(|id| format!("subscription:{id}")).unwrap_or_else(|| format!("wait-{id}"));
        state.wait = Some(Wait { id, command_id, target: target.into(), until: until.into() });
        self.yield_turn.store(true, std::sync::atomic::Ordering::Release);
        if matches(state.wait.as_ref().unwrap(), &state.tasks[target]) {
            self.complete(&mut state, false);
        }
        drop(state);
        let weak = Arc::downgrade(self);
        let deadline = Instant::now() + timeout;
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let Some(this) = weak.upgrade() else { return };
            let mut state = this.state.lock().unwrap();
            if state.wait.as_ref().is_some_and(|w| w.id == id) {
                this.complete(&mut state, true);
            }
        });
        Ok(())
    }
}

pub struct WaitFor(pub String);

impl Default for WaitFor {
    fn default() -> Self {
        Self(WAIT_GUIDANCE.into())
    }
}

#[async_trait]
impl Tool for WaitFor {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "wait_for".into(),
            description: self.0.clone(),
            parameters: json!({"type":"object", "properties": {
                "task":{"type":"string"}, "capability_run":{"type":"string"},
                "until":{"type":"string", "description":"finished, failure, or phase:<name>"},
                "timeout":{"type":"integer", "minimum":1, "maximum":86400, "description":"Seconds before one timeout notice (does not stop the task)"}
            }, "required":["until","timeout"], "additionalProperties":false}),
        }
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    async fn call(&self, ctx: &ToolCtx, input: Value) -> ToolOutput {
        let target = match (input["task"].as_str(), input["capability_run"].as_str()) {
            (Some(t), None) => t.to_owned(),
            (None, Some(t)) => format!("capability:{t}"),
            _ => return ToolOutput::err("Supply exactly one of task or capability_run."),
        };
        let Some(timeout) = input["timeout"].as_u64().filter(|t| (1..=86400).contains(t)) else {
            return ToolOutput::err("timeout must be 1–86400 seconds");
        };
        let target = match ctx.session.background.subscription_target(&target) {
            Ok(target) => target,
            Err(error) => return ToolOutput::err(error),
        };
        match ctx.session.background.subscriptions().subscribe_as(
            &target,
            input["until"].as_str().unwrap_or(""),
            Duration::from_secs(timeout),
            Some(&ctx.call_id),
        ) {
            Ok(()) => ToolOutput::ok(format!("{WAIT_ACCEPTED} the condition or timeout will arrive as one notice. Do not poll.")),
            Err(e) => ToolOutput::err(e),
        }
    }
}

/// Conservative feedback, not a shell security parser. A single read-only
/// check is allowed; only a loop or an adjacent repeated status read warns.
#[derive(Default)]
pub struct PollingDetector {
    previous: String,
    warned: bool,
}

pub fn polling_loop(command: &str) -> bool {
    let words: Vec<_> = command.split(|c: char| c.is_whitespace() || ";|&(){}".contains(c)).filter(|s| !s.is_empty()).collect();
    words.iter().any(|w| matches!(*w, "while" | "until" | "for"))
        && words.contains(&"do")
        && words.contains(&"done")
        && words.contains(&"sleep")
        && words.iter().any(|w| matches!(*w, "status" | "check" | "checks" | "show" | "list" | "inspect" | "ps" | "kill"))
}

impl PollingDetector {
    pub fn turn_started(&mut self) {
        self.warned = false;
    }

    pub fn check(&mut self, command: &str) -> bool {
        let normalized = command.split_whitespace().collect::<Vec<_>>().join(" ");
        let read_only = !command.contains([';', '|', '&', '>', '\n'])
            && !command
                .split_whitespace()
                .any(|w| matches!(w, "set" | "create" | "delete" | "remove" | "restart" | "run" | "apply" | "update"))
            && command.split_whitespace().any(|w| matches!(w, "status" | "check" | "checks" | "show" | "list" | "inspect" | "ps"));
        let repeated = read_only && self.previous == normalized;
        self.previous = if read_only { normalized } else { String::new() };
        if !self.warned && (polling_loop(command) || repeated) {
            self.warned = true;
            true
        } else {
            false
        }
    }
}

fn event_kind_observed(event: &TaskEvent) -> bool {
    matches!(event.kind, crate::TaskKind::Shell | crate::TaskKind::ClaudeCode | crate::TaskKind::Capability)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TaskKind;

    fn event(id: &str, task_state: TaskState) -> TaskEvent {
        TaskEvent {
            id: id.into(),
            kind: TaskKind::Shell,
            description: "widget validation".into(),
            state: task_state,
            notify: true,
            exit_code: (task_state == TaskState::Finished).then_some(0),
            elapsed: Duration::ZERO,
            output: String::new(),
            pgid: None,
            native_type: String::new(),
            foreground: false,
        }
    }

    fn observer() -> (Arc<Subscriptions>, tokio::sync::mpsc::UnboundedReceiver<TaskEvent>) {
        let observer = Arc::new(Subscriptions::default());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        observer.set_sink(Some(tx));
        (observer, rx)
    }

    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<TaskEvent>) -> Vec<TaskEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn phases_are_notices_not_log_tails_and_split_patterns_are_retained() {
        let (observer, mut rx) = observer();
        observer.send(event("bg1", TaskState::Started));
        observer.output("bg1", "Compi");
        observer.output("bg1", "ling widget\n");
        observer.output("bg1", "Compiling helper\n");
        observer.output("bg1", "Blocking waiting for file lock\nRunning tests\ntest result: ok\n");
        let events = drain(&mut rx);
        assert_eq!(
            events.iter().map(|e| e.output.as_str()).collect::<Vec<_>>(),
            ["", "Phase: compile", "Phase: lock-wait", "Phase: test", "Phase: test-summary"]
        );
        assert!(events.iter().all(|e| e.notify));
        assert_eq!(events[1].state, TaskState::Progress);
        // All state changes survive a shared pipe read; notice scheduling,
        // not output chunk boundaries, decides how to batch the agent's wakes.
    }

    #[tokio::test(start_paused = true)]
    async fn silence_stalls_once_and_continuing_output_restarts_the_deadline() {
        let (observer, mut rx) = observer();
        observer.configure(ProgressSettings { stall_seconds: 60, ..Default::default() });
        observer.send(event("bg1", TaskState::Started));
        drain(&mut rx);
        let start = Instant::now();
        observer.check_stall("bg1", start + Duration::from_secs(59));
        assert!(drain(&mut rx).is_empty());
        observer.check_stall("bg1", start + Duration::from_secs(60));
        observer.check_stall("bg1", start + Duration::from_secs(600));
        let events = drain(&mut rx);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].state, TaskState::Stalled);
        assert!(events[0].output.contains("Silence is not proof of failure"));
        // Inject output and its observation time, without a wall-clock sleep.
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(40)).await;
            observer.output("bg1", "still working\n");
            observer.check_stall("bg1", Instant::now() + Duration::from_secs(59));
            assert!(drain(&mut rx).iter().all(|e| e.state != TaskState::Stalled));
        }
        observer.send(event("bg1", TaskState::Finished));
        drain(&mut rx);
        observer.check_stall("bg1", Instant::now() + Duration::from_secs(600));
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_yields_then_completes_once_without_progress_or_terminal_double_wakes() {
        let (observer, mut rx) = observer();
        observer.send(event("bg1", TaskState::Started));
        drain(&mut rx);
        observer.subscribe("bg1", "finished", Duration::from_secs(20)).unwrap();
        assert!(observer.take_yield());
        assert!(!observer.take_yield());
        observer.output("bg1", "Compiling widget\n");
        observer.send(event("bg1", TaskState::Finished));
        let events = drain(&mut rx);
        assert_eq!(events.iter().filter(|e| e.notify).count(), 1);
        let wake = events.iter().find(|e| e.notify).unwrap();
        assert_eq!(wake.state, TaskState::Subscription);
        assert!(wake.output.contains("bg1 reached finished"));
        assert!(!observer.waiting());
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::task::yield_now().await;
        assert!(drain(&mut rx).is_empty(), "the old timeout cannot wake a completed wait");
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_wakes_once_and_does_not_stop_the_target() {
        let (observer, mut rx) = observer();
        observer.send(event("bg1", TaskState::Started));
        drain(&mut rx);
        observer.subscribe("bg1", "failure", Duration::from_secs(10)).unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        let events = drain(&mut rx);
        assert_eq!(events.iter().filter(|e| e.state == TaskState::Subscription).count(), 1);
        assert!(events[0].output.contains("Timed out"));
        assert_eq!(observer.state.lock().unwrap().tasks["bg1"].event.state, TaskState::Started);
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn late_subscription_and_structured_capability_phases_cannot_lose_a_condition() {
        let (observer, mut rx) = observer();
        observer.send(event("bg1", TaskState::Finished));
        drain(&mut rx);
        observer.subscribe("bg1", "finished", Duration::from_secs(10)).unwrap();
        assert_eq!(drain(&mut rx).iter().filter(|e| e.state == TaskState::Subscription).count(), 1);
        let mut capability = event("capability:run-a", TaskState::Started);
        capability.kind = TaskKind::Capability;
        observer.send(capability.clone());
        observer.subscribe("capability:run-a", "phase:validate", Duration::from_secs(20)).unwrap();
        observer.send_observed(capability.clone(), Some("validate"));
        observer.send_observed(capability, Some("validate"));
        let events = drain(&mut rx);
        assert_eq!(events.iter().filter(|e| e.state == TaskState::Subscription).count(), 1);
        assert!(observer.subscribe("missing", "finished", Duration::from_secs(1)).unwrap_err().contains("Observer unavailable"));
    }

    #[test]
    fn polling_feedback_is_conservative_and_once_per_turn() {
        let mut detector = PollingDetector::default();
        assert!(!detector.check("widget status run-a"));
        assert!(detector.check("widget  status run-a"));
        assert!(!detector.check("widget status run-a"));
        detector.turn_started();
        assert!(detector.check("widget status run-a"), "adjacent wake turns retain the last status read");
        detector.turn_started();
        assert!(!detector.check("widget set status ready"));
        assert!(!detector.check("widget set status ready"));
        assert!(detector.check("until widget status run-a; do sleep 30; done"));
        assert!(!polling_loop("for item in a b; do echo $item; done"));
        assert!(!polling_loop("while [ ! -f gate ]; do sleep 0.05; done; compile-widget"), "file gates are not status-service polling");
        assert!(!polling_loop("until test -p gate; do sleep 0.05; done"), "ordinary shell synchronization remains allowed");
        assert!(!polling_loop("echo 'sleep 30'"));
        assert!(!polling_loop("widget status run-a"));
    }

    #[test]
    fn native_task_ids_resolve_without_guessing_between_conversations() {
        let background = crate::Background::default();
        let first = background.start_native("conversation-a", "task-a", Some("run-a"), "widget validation", "local_bash", false);
        assert_eq!(background.subscription_target("task-a").unwrap(), first);
        assert_eq!(background.subscription_target(&first).unwrap(), first);
        background.start_native("conversation-b", "task-a", Some("run-a"), "widget validation", "local_bash", false);
        assert!(background.subscription_target("task-a").unwrap_err().contains("Ambiguous"));
        assert!(background.subscription_target("missing").unwrap_err().contains("Observer unavailable"));
    }
}
