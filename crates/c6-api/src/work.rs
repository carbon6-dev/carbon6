//! Work: what you've left open (docs/work.md). A work item is something
//! you mean to finish, with the sessions, requests, conversations,
//! decisions and outside things that belong to it. Its state is worked
//! out from them; you close it.

use serde::{Deserialize, Serialize};

use crate::UnixMs;

/// A work item's fields, as its record in the `work` system collection
/// keeps them (`state` and `why` are worked out when read).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkFields {
    /// A few words: what you mean to get done.
    pub title: String,
    /// What finished looks like, one line.
    #[serde(default)]
    pub done_when: String,
    /// open, done or dropped (only you close it).
    #[serde(default = "open")]
    pub status: String,
    #[serde(default)]
    pub attached: Vec<Attached>,
    /// Where was I: what's done, what's left, the next step.
    #[serde(default)]
    pub note: Option<WorkNote>,
    /// An agent's "looks done", waiting for you to close it or not.
    #[serde(default)]
    pub offer: Option<WorkOffer>,
    /// Out of the way until then.
    #[serde(default)]
    pub snoozed_until: Option<UnixMs>,
    /// When something attached last moved.
    #[serde(default)]
    pub moved_at: UnixMs,
    /// When you were last nudged about it, and for which state.
    #[serde(default)]
    pub told: Option<Told>,
    #[serde(default)]
    pub closed_at: Option<UnixMs>,
    /// Its to-dos: a flat checklist, each one a session's worth of work
    /// you can start when you're ready.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<Todo>,
    /// The project it belongs to (docs/projects.md), and its phase there.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phase: String,
    /// The project is an agent's guess (one click changes it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_guess: bool,
    /// The template its sessions start with (docs/dev-starts.md §4); empty:
    /// its project's.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub start_with: String,
    /// Where its work lives: the worker, worktree and branch its first
    /// session made, until the work ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<crate::starts::WorkPlace>,
}

/// One step of a piece of work, to start as a session later.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Todo {
    pub id: String,
    /// One line: what's to do.
    pub text: String,
    /// What a session started on it is told (else the text).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt: String,
    /// Where it came from: `decision:<id>` for a task card.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from: String,
    /// The session that raised it, whose worker and folder a session
    /// started on it begins from.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub origin: String,
    /// The latest session started on it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    /// you, or session:<id>.
    #[serde(default)]
    pub by: String,
    #[serde(default)]
    pub at: UnixMs,
    #[serde(default)]
    pub done_at: Option<UnixMs>,
    /// Who ticked it off (you, or session:<id>), and an agent's evidence.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub done_by: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub evidence: String,
    /// What prompted it, in a session's transcript (docs/capture.md §5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<Quote>,
}

/// A piece of a session's transcript: the entry (`seq`) and the words
/// chosen in it (docs/capture.md §5).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Quote {
    pub session: String,
    pub seq: u64,
    #[serde(default)]
    pub text: String,
}

/// A thought about a session to send it later: a follow-up in its Up next
/// (docs/capture.md §4).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Followup {
    pub id: String,
    pub session: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<Quote>,
    pub at: UnixMs,
}

/// `POST /api/v1/sessions/{id}/followups` (and `PATCH …/{followup}`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FollowupNew {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<Quote>,
}

/// `POST /api/v1/sessions/{id}/followups/send`: these, as one message
/// (all of them when empty); `POST …/followups/{followup}/todo` moves one
/// to the session's work.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FollowupSend {
    #[serde(default)]
    pub ids: Vec<String>,
}

/// `POST /api/v1/sessions/{id}/todos`: a to-do on the session's work (new
/// work named after it if it has none), from its message box or
/// transcript (docs/capture.md §3).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SessionTodo {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<Quote>,
}

/// What `POST /api/v1/sessions/{id}/todos` did: the work it went to.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SessionTodoAdded {
    pub work: String,
    pub title: String,
}

/// `POST /api/v1/decisions/task-batch`: start task cards together
/// (docs/batch-starts.md §3), `how` "start" (one new session) or "here"
/// (the session that proposed them).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TaskBatch {
    pub ids: Vec<i64>,
    pub how: String,
}

/// What a task batch did: the new session, for "start".
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TaskBatchStarted {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// `POST /api/v1/work/{id}/todos/from-cards`: open task cards of the
/// work's sessions kept as its to-dos, for a batch (docs/batch-starts.md §2).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FromCards {
    pub ids: Vec<i64>,
}

/// The to-dos those cards became, in order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FromCardsKept {
    pub todos: Vec<String>,
}

/// `GET /api/v1/work/{id}/todos/start?todos=a,b,c`: several to-dos'
/// session, started together.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TodosStartQuery {
    /// The to-dos' ids, comma-separated, in order.
    pub todos: String,
}

/// `POST /api/v1/work/{id}/todos`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TodoNew {
    pub text: String,
    /// What a session started on it is told, if more than the text.
    #[serde(default)]
    pub prompt: String,
    /// What prompted it, in a session's transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<Quote>,
}

/// `PATCH /api/v1/work/{id}/todos/{todo}`: what changes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TodoPatch {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    /// Tick it off, or not.
    #[serde(default)]
    pub done: Option<bool>,
}

/// `GET /api/v1/work/{id}/todos/{todo}/start`: a session's first message
/// for it, and the session whose worker, folder and model it starts from.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TodoStart {
    pub text: String,
    #[serde(default)]
    pub seed: Option<String>,
}

fn open() -> String {
    "open".into()
}

/// Something that belongs to a work item, by reference:
/// `session:<id>`, `request:<id>`, `thread:<account>:<thread>`,
/// `chat:<workspace>:<channel>[:<ts>]`, `decision:<id>`, or a URL.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Attached {
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(default)]
    pub title: String,
    /// you, guess, or session:<id>.
    #[serde(default)]
    pub by: String,
    #[serde(default)]
    pub at: UnixMs,
    /// For outside things, as a session last saw them: running, waiting,
    /// done or failed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkNote {
    #[serde(default)]
    pub done: String,
    #[serde(default)]
    pub left: String,
    #[serde(default)]
    pub next: String,
    #[serde(default)]
    pub at: UnixMs,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkOffer {
    /// Why it looks done.
    pub evidence: String,
    #[serde(default)]
    pub at: UnixMs,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Told {
    pub state: String,
    pub at: UnixMs,
}

/// A work item as the API gives it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WorkItem {
    pub id: String,
    pub realm: String,
    pub version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_state: Option<crate::lines::WorkLineState>,
    #[serde(flatten)]
    pub fields: WorkFields,
    /// needs_you, moving, waiting, quiet, open, snoozed, done or dropped.
    pub state: String,
    /// Why it's in that state, one line.
    #[serde(default)]
    pub why: String,
    /// What's attached, as it is now.
    #[serde(default)]
    pub live: Vec<LiveAttached>,
    pub labels: Vec<String>,
    pub created_at: UnixMs,
    pub updated_at: UnixMs,
    /// Its project's title (empty: none).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_title: String,
    /// The session whose agent made it (empty: you, or something else).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub made_by: String,
}

/// An attached thing as it is now.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LiveAttached {
    #[serde(rename = "ref")]
    pub reference: String,
    pub title: String,
    /// What it's doing: a session's running, idle, needs_you or failed; a
    /// request's open, snoozed, done or dropped; a decision's open or
    /// answered; an outside thing's status as last seen.
    pub state: String,
    /// When it last moved (0: unknown).
    #[serde(default)]
    pub at: UnixMs,
    /// A session that finished its turn (or failed) and that you've seen
    /// since: you opened it, sent it a message or marked its work seen. It
    /// no longer makes its work need you, until its next turn ends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub seen: bool,
}

/// `POST /api/v1/work`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WorkNew {
    pub title: String,
    #[serde(default)]
    pub done_when: String,
    /// Things to attach at once.
    #[serde(default)]
    pub attach: Vec<WorkRef>,
    #[serde(default)]
    pub labels: Vec<String>,
}

/// `PATCH /api/v1/work/{id}`: what changes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WorkPatch {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub done_when: Option<String>,
    /// open (reopen), done or dropped.
    #[serde(default)]
    pub status: Option<String>,
    /// Snooze until then; 0 wakes it.
    #[serde(default)]
    pub snooze_until: Option<UnixMs>,
    /// Not done after all: forget the agent's "looks done".
    #[serde(default)]
    pub dismiss_offer: bool,
    #[serde(default)]
    pub labels: Option<Vec<String>>,
    /// Move it into a project (its id), or out ("").
    #[serde(default)]
    pub project: Option<String>,
    /// Its phase in the project ("" for none).
    #[serde(default)]
    pub phase: Option<String>,
    /// The template its sessions start with ("" for its project's).
    #[serde(default)]
    pub start_with: Option<String>,
    /// Forget where its work lives (nothing is removed).
    #[serde(default)]
    pub forget_place: bool,
}

/// A session's open work, as the live list names it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WorkTag {
    pub id: String,
    pub title: String,
    /// Its project (docs/projects.md), if it is in one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_title: String,
}

/// A thing to attach (`POST /api/v1/work/{id}/attach`), or to detach.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WorkRef {
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(default)]
    pub title: String,
}

/// `POST /api/v1/work/{id}/merge`: `from` joins this one and is gone.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WorkMerge {
    pub from: String,
}

/// A piece of work an agent found in what's open (the one-time offer,
/// docs/work.md §9): yours to accept or skip.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WorkProposal {
    pub title: String,
    #[serde(default)]
    pub done_when: String,
    pub attach: Vec<WorkRef>,
}

/// How work behaves in a realm (`/api/v1/settings/work`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WorkSettings {
    /// An agent picks the work each new session belongs to.
    #[serde(default = "yes")]
    pub guess: bool,
    /// An agent keeps "where was I" and offers "looks done".
    #[serde(default = "yes")]
    pub notes: bool,
    /// Days without movement before work has gone quiet.
    #[serde(default = "quiet_days")]
    pub quiet_days: u32,
    /// Notifications when work goes quiet, or has needed you this long.
    #[serde(default = "yes")]
    pub nudge: bool,
    #[serde(default = "needs_hours")]
    pub needs_hours: u32,
    /// A session started in work that is in a project is told the
    /// project's purpose, phase, note and documents (`project.context`).
    #[serde(default = "yes")]
    pub project_context: bool,
}

fn yes() -> bool {
    true
}

fn quiet_days() -> u32 {
    3
}

fn needs_hours() -> u32 {
    4
}

impl Default for WorkSettings {
    fn default() -> Self {
        Self { guess: true, notes: true, quiet_days: quiet_days(), nudge: true, needs_hours: needs_hours(), project_context: true }
    }
}

/// The order work is listed in, by state: what needs you first.
pub const STATES: [&str; 8] = ["needs_you", "quiet", "moving", "waiting", "open", "snoozed", "done", "dropped"];

/// The state's name as you read it.
pub fn state_label(state: &str) -> &'static str {
    match state {
        "needs_you" => "Needs you",
        "quiet" => "Gone quiet",
        "moving" => "Moving",
        "waiting" => "Waiting on others",
        "open" => "Open",
        "snoozed" => "Snoozed",
        "done" => "Done",
        "dropped" => "Dropped",
        _ => "Open",
    }
}
