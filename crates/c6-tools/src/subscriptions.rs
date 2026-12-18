//! Event-driven background observations and one-shot waits. No model calls.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use c6_llm::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{Concurrency, TaskEvent, TaskSink, TaskState, Tool, ToolCtx, ToolOutput};

pub const WAIT_GUIDANCE: &str = "Don't poll background work. Use wait_for with a task or capability_run id, a condition and a timeout; it ends this turn and delivers one notice when the condition holds, the timeout expires, or a message wakes the wait. For CI watches and long builds, declare expected_seconds on the background shell launch or wait_for to raise the wait budget; timeout is separate. Use until=progress to opt in to the next substantive subagent update. Continue independent work before waiting. Do not use wait_for to schedule periodic updates for the user.";
pub const POLLING_NOTE: &str = "This looks like repeated status polling. Don't spend turns or run a sleep loop waiting: start the observer in the background, then use wait_for. If no observer exists, report observer unavailable instead of silently polling.";
pub const WAIT_ACCEPTED: &str = "Subscribed. End this turn now;";
pub const WAIT_ALREADY: &str = "already waiting for this task and condition";
pub(crate) const OBSERVER_UNAVAILABLE: &str = "Observer unavailable: no such task or capability run is being observed in this session. Reattach to the task or capability observer, then register wait_for with its observed ID. Until then, do not retry or poll.";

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
    /// Limit only the declared contribution to a local shell wait budget.
    pub max_expected_seconds: u64,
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
            max_expected_seconds: 6 * 60 * 60,
        }
    }
}

struct Observation {
    event: TaskEvent,
    progress_generation: u64,
    phase: Option<String>,
    // A bounded suffix also catches patterns split across pipe reads.
    pending: String,
    last_output: Instant,
    stalled: bool,
    changed: Arc<tokio::sync::Notify>,
}

struct Wait {
    expected_seconds: Option<u64>,
    id: String,
    command_id: String,
    target: String,
    until: String,
    progress_generation: u64,
    started: Instant,
    deadline: Instant,
    expires_at_ms: i64,
    cancelled: tokio_util::sync::CancellationToken,
}

/// Worker-local evidence carried through the existing task relay. An empty
/// outcome attaches an observer; a nonempty outcome settles only this wait.
#[derive(Clone, Debug)]
pub struct SubscriptionEvidence {
    pub registration_id: String,
    pub command_id: String,
    pub target: String,
    pub condition: String,
    pub expires_at_ms: i64,
    pub outcome: String,
}

impl Wait {
    fn evidence(&self, outcome: &str) -> SubscriptionEvidence {
        SubscriptionEvidence {
            registration_id: self.id.clone(),
            command_id: self.command_id.clone(),
            target: self.target.clone(),
            condition: self.until.clone(),
            expires_at_ms: self.expires_at_ms,
            outcome: outcome.into(),
        }
    }
}

pub(crate) struct ActiveWait {
    pub expected_seconds: Option<u64>,
    pub max_expected_seconds: u64,
    pub id: String,
    pub command_id: String,
    pub task_id: String,
    pub elapsed: Duration,
    pub remaining: Duration,
}

fn registration_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("{}-{now}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

impl Drop for Wait {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

enum Outcome {
    Reached,
    TaskEnded,
    TimedOut,
    Message,
    Superseded,
}

#[derive(Debug, PartialEq, Eq)]
enum Registration {
    New,
    Already,
    Replaced,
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
        "progress" => task.progress_generation != wait.progress_generation,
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
        settings.max_expected_seconds = settings.max_expected_seconds.min(6 * 60 * 60);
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

    fn take_result(state: &mut State, outcome: Outcome) -> Option<TaskEvent> {
        let wait = state.wait.take()?;
        let task = state.tasks.get(&wait.target)?;
        let mut event = task.event.clone();
        event.subscription = Some(wait.evidence(match outcome {
            Outcome::Reached => "matched",
            Outcome::TaskEnded => "task_ended",
            Outcome::TimedOut => "expired",
            Outcome::Message => "interrupted",
            Outcome::Superseded => "superseded",
        }));
        if event.kind == crate::TaskKind::Agent && terminal(event.state) && matches!(outcome, Outcome::Reached | Outcome::TaskEnded) {
            event.settled_agent = Some((wait.target.clone(), event.state));
        }
        event.id = wait.command_id.clone();
        event.description = format!("Wait for {} ({})", wait.target, wait.until);
        event.state = TaskState::Subscription;
        event.notify = !matches!(outcome, Outcome::Superseded);
        event.output = match outcome {
            Outcome::TimedOut => format!(
                "Timed out waiting for {}: {}. The observer has not reported that condition; the task was not stopped.",
                wait.target, wait.until
            ),
            Outcome::Reached => format!("{} reached {}.\n{}", wait.target, wait.until, task.event.output),
            Outcome::TaskEnded => format!("{} ended without reaching {}.\n{}", wait.target, wait.until, task.event.output),
            Outcome::Message => {
                format!("A message woke the wait for {} ({}). The task continues; this did not stop it.", wait.target, wait.until)
            }
            Outcome::Superseded => {
                format!("The wait for {} ({}) was replaced by a new registration. Its task was not stopped.", wait.target, wait.until)
            }
        };
        Some(event)
    }

    fn complete(&self, state: &mut State, outcome: Outcome) {
        if let Some(event) = Self::take_result(state, outcome) {
            self.publish(event);
        }
    }

    fn expire(&self, state: &mut State) {
        if state.wait.as_ref().is_some_and(|w| w.deadline <= Instant::now()) {
            self.complete(state, Outcome::TimedOut);
        }
    }

    fn resolve(&self, state: &mut State, id: &str) {
        if let Some(wait) = state.wait.as_ref().filter(|w| w.target == id) {
            let task = &state.tasks[id];
            if matches(wait, task) {
                self.complete(state, Outcome::Reached);
            } else if terminal(task.event.state) {
                self.complete(state, Outcome::TaskEnded);
            }
        }
    }

    /// The mailbox owns delivery of this result, alongside the incoming message.
    /// Resolving only the wait leaves the observed task alone.
    pub fn wake_for_message(&self) -> Option<TaskEvent> {
        let mut state = self.state.lock().unwrap();
        self.expire(&mut state);
        Self::take_result(&mut state, Outcome::Message)
    }

    /// Capture the exact registration alongside the durable notice. An
    /// ancestor escalation is an independent wake, like a message.
    pub fn wait_command_for_liveness(&self, target: Option<&str>) -> Option<String> {
        let state = self.state.lock().unwrap();
        state.wait.as_ref().filter(|w| target.is_none_or(|target| w.target == target)).map(|w| w.command_id.clone())
    }

    /// The durable liveness notice is itself the wake and result. Cancel
    /// only that registration's timer, not the process or its observer.
    pub fn wake_for_liveness(&self, command_id: &str) {
        let mut state = self.state.lock().unwrap();
        if state.wait.as_ref().is_some_and(|w| w.command_id == command_id) {
            state.wait.take();
        }
    }

    pub fn waiting_on_background(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.wait.as_ref().is_some_and(|w| {
            w.deadline > Instant::now() && state.tasks.get(&w.target).is_some_and(|t| t.event.kind != crate::TaskKind::Agent)
        })
    }

    /// Read the actual one-shot registration, not the turn's yield flag or
    /// tool history. Do not settle an overdue wait from this observation.
    pub(crate) fn active_wait(&self) -> Option<ActiveWait> {
        let state = self.state.lock().unwrap();
        let now = Instant::now();
        let wait = state.wait.as_ref().filter(|w| w.deadline > now)?;
        Some(ActiveWait {
            expected_seconds: wait.expected_seconds,
            max_expected_seconds: self.settings.lock().unwrap().max_expected_seconds,
            id: wait.id.clone(),
            command_id: wait.command_id.clone(),
            task_id: wait.target.clone(),
            elapsed: now.duration_since(wait.started),
            remaining: wait.deadline.duration_since(now),
        })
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
        self.expire(&mut state);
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
            progress_generation: 0,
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
        self.resolve(&mut state, &id);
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

    /// Record a substantive child progress update against an observed background task ID.
    /// The only notice this update can trigger is the result of a matching `progress`
    /// wait. Unknown and terminal tasks are ignored; no task lifecycle event is emitted.
    /// Returns whether this update resolved that one-shot wait.
    pub fn child_progress(&self, task_id: &str, output: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        self.expire(&mut state);
        let waiting = state.wait.as_ref().is_some_and(|w| w.target == task_id && w.until == "progress");
        let Some(task) = state.tasks.get_mut(task_id).filter(|t| !terminal(t.event.state)) else { return false };
        task.event.output = output.to_owned();
        task.progress_generation = task.progress_generation.wrapping_add(1);
        self.resolve(&mut state, task_id);
        waiting && state.wait.is_none()
    }

    pub(crate) fn output(&self, id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        let settings = self.settings.lock().unwrap().clone();
        let mut state = self.state.lock().unwrap();
        self.expire(&mut state);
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
            self.resolve(&mut state, id);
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
        self.expire(&mut state);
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
        let mut state = self.state.lock().unwrap();
        self.expire(&mut state);
        state.wait.is_some()
    }

    pub fn take_yield(&self) -> bool {
        self.yield_turn.swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    pub fn yielding(&self) -> bool {
        self.yield_turn.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn subscribe(self: &Arc<Self>, target: &str, until: &str, timeout: Duration) -> Result<(), String> {
        self.subscribe_as(target, until, timeout, None).map(|_| ())
    }

    fn subscribe_as(self: &Arc<Self>, target: &str, until: &str, timeout: Duration, call_id: Option<&str>) -> Result<Registration, String> {
        self.subscribe_expected(target, until, timeout, call_id, None)
    }

    fn subscribe_expected(
        self: &Arc<Self>,
        target: &str,
        until: &str,
        timeout: Duration,
        call_id: Option<&str>,
        expected_seconds: Option<u64>,
    ) -> Result<Registration, String> {
        let mut state = self.state.lock().unwrap();
        self.expire(&mut state);
        if !matches!(until, "finished" | "failure" | "progress") && !until.strip_prefix("phase:").is_some_and(|s| !s.is_empty()) {
            return Err("until must be finished, failure, progress or phase:<name>".into());
        }
        let Some(task) = state.tasks.get(target) else {
            return Err(OBSERVER_UNAVAILABLE.into());
        };
        // Progress waits are edge-triggered, never satisfied by stored output.
        let progress_generation = task.progress_generation;
        self.yield_turn.store(true, std::sync::atomic::Ordering::Release);
        let registration = match state.wait.as_ref() {
            Some(wait) if wait.target == target && wait.until == until => return Ok(Registration::Already),
            Some(_) => Registration::Replaced,
            None => Registration::New,
        };
        if registration == Registration::Replaced {
            self.complete(&mut state, Outcome::Superseded);
        }
        state.next += 1;
        let command_id = call_id.map(|id| format!("subscription:{id}")).unwrap_or_else(|| format!("wait-{}", state.next));
        let id = registration_id();
        let started = Instant::now();
        let deadline = started + timeout.min(Duration::from_secs(86400));
        let cancelled = tokio_util::sync::CancellationToken::new();
        state.wait = Some(Wait {
            expected_seconds,
            id: id.clone(),
            command_id,
            target: target.into(),
            until: until.into(),
            progress_generation,
            started,
            deadline,
            expires_at_ms: chrono::Utc::now().timestamp_millis() + timeout.min(Duration::from_secs(86400)).as_millis() as i64,
            cancelled: cancelled.clone(),
        });
        let mut attached = state.tasks[target].event.clone();
        let wait = state.wait.as_ref().expect("new registration");
        attached.id = wait.command_id.clone();
        attached.state = TaskState::Subscription;
        attached.notify = false;
        attached.output.clear();
        attached.subscription = Some(wait.evidence(""));
        self.publish(attached);
        self.resolve(&mut state, target);
        if state.wait.is_none() {
            return Ok(registration);
        }
        drop(state);
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::select! {
                _ = cancelled.cancelled() => return,
                _ = tokio::time::sleep_until(deadline) => {}
            }
            let Some(this) = weak.upgrade() else { return };
            let mut state = this.state.lock().unwrap();
            if state.wait.as_ref().is_some_and(|w| w.id == id) {
                this.expire(&mut state);
            }
        });
        Ok(registration)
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
                "task":{"type":"string", "description":"Observed task ID (for a subagent, use its background task ID)"},
                "capability_run":{"type":"string"},
                "until":{"type":"string", "description":"finished, failure, progress (opt in to the next substantive subagent update), or phase:<name>"},
                "expected_seconds":{"type":"integer", "minimum":1, "description":"Expected local shell wait in seconds for CI watches or long builds. Raises the liveness budget, not the timeout."},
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
        let expected_seconds = match input.get("expected_seconds") {
            None => None,
            Some(value) => match value.as_u64() {
                Some(seconds @ 1..) => Some(seconds),
                _ => return ToolOutput::err("expected_seconds must be a positive integer"),
            },
        };
        match ctx.session.background.subscriptions().subscribe_expected(
            &target,
            input["until"].as_str().unwrap_or(""),
            Duration::from_secs(timeout),
            Some(&ctx.call_id),
            expected_seconds,
        ) {
            Ok(Registration::New) => ToolOutput::ok(format!("{WAIT_ACCEPTED} the outcome will arrive as one notice. Do not poll.")),
            Ok(Registration::Already) => {
                ToolOutput::ok(format!("{WAIT_ACCEPTED} {WAIT_ALREADY}. The original timeout and notice still apply. Do not poll."))
            }
            Ok(Registration::Replaced) => ToolOutput::ok(format!(
                "{WAIT_ACCEPTED} this replaced the previous wait without stopping its task. The new outcome will arrive as one notice. Do not poll."
            )),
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
            subscription: None,
            settled_agent: None,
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
        // Existing tests below assert wakes/observations, not quiet ledger
        // callbacks. The raw relay contract is checked separately below.
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|e| e.subscription.as_ref().is_none_or(|s| !s.outcome.is_empty() && s.outcome != "superseded"))
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn typed_registration_precedes_result_and_replacement_retains_both_identities() {
        let (observer, mut rx) = observer();
        observer.send(event("bg1", TaskState::Started));
        drain(&mut rx);
        observer.subscribe_as("bg1", "progress", Duration::from_secs(20), Some("first")).unwrap();
        let attached = rx.try_recv().unwrap();
        assert!(!attached.notify);
        let first = attached.subscription.unwrap();
        assert_eq!((&first.command_id[..], &first.target[..], &first.condition[..]), ("subscription:first", "bg1", "progress"));
        assert!(first.outcome.is_empty());
        assert!(first.expires_at_ms > 0);
        observer.subscribe_as("bg1", "progress", Duration::from_secs(1), Some("duplicate")).unwrap();
        assert!(rx.try_recv().is_err(), "a duplicate cannot invent a registration or replace its expiry");
        observer.subscribe_as("bg1", "finished", Duration::from_secs(30), Some("second")).unwrap();
        let replaced = rx.try_recv().unwrap();
        assert!(!replaced.notify, "replacement supplies no independent wake");
        let replaced = replaced.subscription.unwrap();
        assert_eq!(replaced.registration_id, first.registration_id);
        assert_eq!(replaced.expires_at_ms, first.expires_at_ms);
        assert_eq!(replaced.outcome, "superseded");
        let second = rx.try_recv().unwrap().subscription.unwrap();
        assert_ne!(second.registration_id, first.registration_id);
        let interrupted = observer.wake_for_message().unwrap().subscription.unwrap();
        assert_eq!(interrupted.registration_id, second.registration_id);
        assert_eq!(interrupted.outcome, "interrupted");
        assert!(observer.contains("bg1"));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_liveness_notice_settles_only_the_wait_and_cancels_its_timeout() {
        let (observer, mut rx) = observer();
        observer.send(event("bg1", TaskState::Started));
        drain(&mut rx);
        observer.subscribe_as("bg1", "finished", Duration::from_secs(28_000), Some("call")).unwrap();
        assert!(observer.waiting_on_background());
        assert!(observer.wait_command_for_liveness(Some("other")).is_none());
        let receipt = observer.wait_command_for_liveness(Some("bg1")).unwrap();
        assert_eq!(receipt, "subscription:call");
        observer.wake_for_liveness(&receipt);
        assert!(!observer.waiting());
        assert!(observer.contains("bg1"), "the task remains observed");
        tokio::time::advance(Duration::from_secs(28_001)).await;
        assert!(drain(&mut rx).iter().all(|event| event.state != TaskState::Subscription));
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
    async fn child_progress_is_quiet_until_the_next_update_resolves_a_wait_once() {
        let (observer, mut rx) = observer();
        let mut started = event("bg1", TaskState::Started);
        started.kind = TaskKind::Agent;
        observer.send(started);
        drain(&mut rx);

        observer.child_progress("bg1", "Earlier update");
        let timeout = Duration::from_secs(20);
        observer.subscribe_as("bg1", "progress", timeout, Some("first")).unwrap();
        assert!(observer.waiting());
        assert!(drain(&mut rx).is_empty(), "stored progress must not publish or resolve a new wait");

        observer.child_progress("unknown", "Unrelated update");
        assert!(!observer.contains("unknown"));
        assert!(observer.waiting());
        observer.child_progress("bg1", "New update");
        observer.child_progress("bg1", "Latest update");
        let notices = drain(&mut rx);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].state, TaskState::Subscription);
        assert_eq!(notices[0].id, "subscription:first");
        assert_eq!(notices[0].output, "bg1 reached progress.\nNew update");
        assert!(!observer.waiting());
        {
            let state = observer.state.lock().unwrap();
            assert_eq!(state.tasks["bg1"].event.output, "Latest update");
            assert_eq!(state.tasks["bg1"].event.state, TaskState::Started);
        }
        tokio::time::advance(timeout).await;
        tokio::task::yield_now().await;
        assert!(drain(&mut rx).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn child_progress_does_not_wake_a_finished_wait_or_replace_the_final_report() {
        let (observer, mut rx) = observer();
        let mut started = event("bg1", TaskState::Started);
        started.kind = TaskKind::Agent;
        observer.send(started);
        drain(&mut rx);

        observer.subscribe("bg1", "finished", Duration::from_secs(20)).unwrap();
        observer.child_progress("bg1", "Still working");
        assert!(observer.waiting());
        assert!(drain(&mut rx).is_empty());

        let mut finished = event("bg1", TaskState::Finished);
        finished.kind = TaskKind::Agent;
        finished.output = "Final report".into();
        observer.send(finished);
        observer.child_progress("bg1", "Late update");
        assert!(!observer.waiting());
        let notices: Vec<_> = drain(&mut rx).into_iter().filter(|e| e.notify).collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].state, TaskState::Subscription);
        assert_eq!(notices[0].output, "bg1 reached finished.\nFinal report");
        assert_eq!(observer.state.lock().unwrap().tasks["bg1"].event.output, "Final report");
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
    async fn duplicate_keeps_original_deadline_and_changed_wait_replaces_it() {
        let (observer, mut rx) = observer();
        observer.send(event("bg1", TaskState::Started));
        observer.send(event("bg2", TaskState::Started));
        drain(&mut rx);

        let timeout = Duration::from_secs(10);
        assert_eq!(observer.subscribe_as("bg1", "finished", timeout, Some("original")).unwrap(), Registration::New);
        assert_eq!(observer.subscribe_as("bg1", "finished", timeout * 10, Some("duplicate")).unwrap(), Registration::Already);
        assert_eq!(observer.state.lock().unwrap().wait.as_ref().unwrap().command_id, "subscription:original");
        // Expiry clears the wait even before its timer future gets polled.
        tokio::time::advance(timeout).await;
        assert_eq!(observer.subscribe_as("bg1", "finished", timeout, Some("fresh")).unwrap(), Registration::New);
        let expired = drain(&mut rx);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].id, "subscription:original");
        assert!(expired[0].output.contains("Timed out"));

        assert_eq!(observer.subscribe_as("bg1", "failure", timeout, Some("condition")).unwrap(), Registration::Replaced);
        assert_eq!(observer.subscribe_as("bg2", "failure", timeout, Some("replacement")).unwrap(), Registration::Replaced);
        observer.send(event("bg1", TaskState::Failed));
        assert!(observer.waiting());
        observer.send(event("bg2", TaskState::Finished));
        assert!(!observer.waiting());
        tokio::time::advance(timeout).await;
        let notices: Vec<_> = drain(&mut rx).into_iter().filter(|e| e.state == TaskState::Subscription).collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].id, "subscription:replacement");
        assert!(notices[0].output.contains("ended without reaching failure"));
    }

    #[tokio::test(start_paused = true)]
    async fn message_results_are_taken_once_and_leave_command_running_and_observed() {
        let (observer, mut rx) = observer();
        observer.send(event("bg1", TaskState::Started));
        drain(&mut rx);
        let timeout = Duration::from_secs(10);
        assert_eq!(observer.subscribe_as("bg1", "finished", timeout, Some("first")).unwrap(), Registration::New);
        let wake = observer.wake_for_message().unwrap();
        assert_eq!(wake.id, "subscription:first");
        assert!(wake.output.contains("A message woke the wait"));
        assert!(wake.output.contains("The task continues"));
        assert!(observer.wake_for_message().is_none());
        assert!(!observer.waiting());
        assert_eq!(observer.state.lock().unwrap().tasks["bg1"].event.state, TaskState::Started);
        tokio::time::advance(timeout).await;
        assert!(drain(&mut rx).is_empty());
        observer.send(event("bg1", TaskState::Finished));
        let ordinary = drain(&mut rx);
        assert_eq!(ordinary.len(), 1);
        assert_eq!(ordinary[0].state, TaskState::Finished);
        assert!(ordinary[0].notify);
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

    #[tokio::test(start_paused = true)]
    async fn tool_reports_duplicates_replacements_and_how_to_reattach() {
        let session = Arc::new(crate::SessionTools::new(".".into()));
        for run in ["run-a", "run-b"] {
            session.background.observe_capability_result(run, "Check a widget", "running", "Still checking.");
        }
        let mut ctx =
            ToolCtx { session, cancel: tokio_util::sync::CancellationToken::new(), output: Arc::new(|_| {}), call_id: String::new() };
        let tool = WaitFor::default();
        for (call_id, run, expected) in [
            ("initial", "run-a", "the outcome will arrive"),
            ("duplicate", "run-a", WAIT_ALREADY),
            ("replacement", "run-b", "replaced the previous wait"),
        ] {
            ctx.call_id = call_id.into();
            let result = tool.call(&ctx, json!({"capability_run":run,"until":"finished","timeout":60})).await;
            assert!(!result.is_error);
            assert!(result.content.starts_with(WAIT_ACCEPTED));
            assert!(result.content.contains(expected));
        }
        let missing = tool.call(&ctx, json!({"capability_run":"missing","until":"finished","timeout":60})).await;
        assert!(missing.is_error);
        assert!(missing.content.contains("Reattach to the task or capability observer, then register wait_for"));
        assert!(missing.content.contains("do not retry or poll"));
        assert_eq!(ctx.session.background.subscriptions().wake_for_message().unwrap().id, "subscription:replacement");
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
