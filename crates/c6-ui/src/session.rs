//! A session: streaming transcript, queued input, composer.

use std::collections::{HashMap, HashSet};

use c6_api::{ContentBlock, Event, EventKind, QueuedInput, Session, SessionRecovery, SessionStatus, StreamMsg, TurnEndReason};
use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::components::Switch;
use crate::details::GLANCE_WIDTH;
use crate::icons::{Icon, Size, icon};
use crate::models::ModelInput;
use crate::panes::Pane;
use crate::util::{BUTTON, BUTTON_QUIET, ErrorBox, INPUT, now_ms, storage_get, storage_set};
use crate::workspace::{ColumnCtx, Go, ScrollBox, Target, View, below, use_column};
use crate::{api, markdown, sessions};

/// Small bordered controls outside the quiet message-action row.
const UBTN: &str = "rounded-md border border-zinc-200 bg-white px-1.5 py-0.5 text-[11px] text-muted shadow-sm hover:text-zinc-900 dark:border-zinc-700 dark:bg-zinc-900 dark:hover:text-zinc-100";

/// Live-only state, replaced by durable events as they arrive.
#[derive(Clone, Default)]
pub(crate) struct Streaming {
    pub(crate) text: String,
    thinking: String,
    tool_output: HashMap<String, String>,
    /// Waiting to try a failed model call again, and why; or what the
    /// runtime says it is doing (compacting, running a hook or a tool).
    status: String,
    /// Tool calls being written, in order: (id, tool, arguments so far).
    calls: Vec<(String, String, String)>,
}

#[derive(Clone, PartialEq)]
struct ToolResultView {
    output: String,
    is_error: bool,
    truncated: bool,
    duration_ms: u64,
    /// The images the tool showed the model.
    images: Vec<String>,
}

/// Token usage summed over model calls.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Tokens {
    pub(crate) calls: u64,
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
}

impl Tokens {
    fn merge(&mut self, other: &Tokens) {
        self.calls += other.calls;
        self.input += other.input;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.output += other.output;
        self.reasoning += other.reasoning;
    }

    fn add(&mut self, kind: &EventKind) {
        if let EventKind::Usage { input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, .. } = kind {
            self.calls += 1;
            self.input += input_tokens;
            self.cache_read += cache_read_tokens;
            self.cache_write += cache_write_tokens;
            self.output += output_tokens;
            self.reasoning += reasoning_tokens;
        }
    }

    /// All prompt tokens, cached or not.
    pub(crate) fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    /// "12.3k in (85% cached, 1.2k written) · 950 out (300 reasoning)"
    pub(crate) fn summary(&self) -> String {
        let mut cache = vec![format!("{}% cached", (self.cache_read * 100).checked_div(self.prompt()).unwrap_or(0))];
        if self.cache_write > 0 {
            cache.push(format!("{} written", tokens(self.cache_write)));
        }
        let reasoning = if self.reasoning > 0 { format!(" ({} reasoning)", tokens(self.reasoning)) } else { String::new() };
        format!("{} in ({}) · {} out{reasoning}", tokens(self.prompt()), cache.join(", "), tokens(self.output))
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct TurnStats {
    tokens: Tokens,
    started: i64,
    ended: Option<i64>,
    /// Context size at the turn's last model call.
    context: Option<u64>,
    /// Distinct alias routes observed in this turn, in order of first use.
    routes: Vec<String>,
}

/// Per-turn usage plus the session's totals and current context size.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct UsageStats {
    pub(crate) turns: HashMap<u64, TurnStats>,
    current_turn: Option<u64>,
    pub(crate) total: Tokens,
    /// Prompt plus output of the last model call since the last compaction:
    /// what the next request starts from.
    pub(crate) context: Option<u64>,
    pub(crate) context_window: u64,
}

impl UsageStats {
    fn current_line(&self, now: i64) -> Option<String> {
        self.turns.get(&self.current_turn?).map(|t| turn_line(t, Some(now)))
    }

    fn from_events(evs: &[Event]) -> Self {
        let mut st = Self::default();
        for e in evs {
            match &e.kind {
                EventKind::Started { context_window, .. } => st.context_window = *context_window,
                EventKind::TurnStarted { turn, context_window } => {
                    if *context_window > 0 {
                        st.context_window = *context_window;
                    }
                    st.current_turn = Some(*turn);
                    st.turns.insert(*turn, TurnStats { started: e.ts, ..Default::default() });
                }
                EventKind::TurnEnded { turn, .. } => {
                    if let Some(t) = st.turns.get_mut(turn) {
                        t.ended = Some(e.ts);
                    }
                    st.current_turn = None;
                }
                EventKind::Compaction { .. } => st.context = None,
                EventKind::ModelSwitched { context_window, .. } => st.context_window = *context_window,
                EventKind::Usage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    context_window,
                    alias_connection_name,
                    resolved_connection_name,
                    resolved_connection_id,
                    ..
                } => {
                    // The model that made the call says its window (Claude Code's
                    // aliases don't).
                    if *context_window > 0 {
                        st.context_window = *context_window;
                    }
                    st.total.add(&e.kind);
                    let ctx = input_tokens + cache_read_tokens + cache_write_tokens + output_tokens;
                    st.context = Some(ctx);
                    if let Some(t) = st.current_turn.and_then(|n| st.turns.get_mut(&n)) {
                        t.tokens.add(&e.kind);
                        t.context = Some(ctx);
                        let account = if resolved_connection_name.is_empty() { resolved_connection_id } else { resolved_connection_name };
                        if !alias_connection_name.is_empty() && !account.is_empty() {
                            let route = format!("{alias_connection_name} → {account}");
                            if !t.routes.contains(&route) {
                                t.routes.push(route);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        st
    }
}

/// A pause between entries long enough to mark (30 minutes).
const PAUSE_MS: i64 = 30 * 60_000;

/// A pause as it's marked: "45 min", "2 h", "3 h 20 min".
fn pause(ms: i64) -> String {
    let m = ms.max(0) / 60_000;
    match (m / 60, m % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

fn duration(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    if s >= 60 { format!("{}m {:02}s", s / 60, s % 60) } else { format!("{s}s") }
}

/// One line of a turn's usage; `now` is used for a turn still running.
fn turn_line(t: &TurnStats, now: Option<i64>) -> String {
    let mut parts = Vec::new();
    if let Some(end) = t.ended.or(now) {
        parts.push(duration(end - t.started));
    }
    if !t.routes.is_empty() {
        parts.push(t.routes.join(", "));
    }
    if t.tokens.calls > 0 {
        parts.push(format!("{} model call{}", t.tokens.calls, if t.tokens.calls == 1 { "" } else { "s" }));
        parts.push(t.tokens.summary());
    }
    if let Some(c) = t.context {
        parts.push(format!("context {}", tokens(c)));
    }
    parts.join(" · ")
}

#[derive(Default)]
struct ReturnedDrafts {
    next: u64,
    revision: u64,
    base: String,
    files: Vec<c6_api::AttachmentUpload>,
    parts: Vec<(u64, String, Vec<c6_api::AttachmentUpload>)>,
}

impl ReturnedDrafts {
    fn value(&self) -> (String, Vec<c6_api::AttachmentUpload>, u32) {
        let mut text = self.parts.iter().map(|(_, text, _)| text.as_str()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n");
        let caret = text.encode_utf16().count() as u32;
        if !self.base.is_empty() {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&self.base);
        }
        let files = self.parts.iter().flat_map(|(_, _, files)| files.iter()).chain(&self.files).cloned().collect();
        (text, files, caret)
    }

    fn unchanged(&self, text: &str, files: &[c6_api::AttachmentUpload], revision: u64) -> bool {
        let (expected, uploads, _) = self.value();
        self.revision == revision && text == expected && files == uploads
    }

    fn insert(
        &mut self,
        text: String,
        files: Vec<c6_api::AttachmentUpload>,
        current: String,
        uploads: Vec<c6_api::AttachmentUpload>,
        revision: u64,
    ) -> u64 {
        if !self.unchanged(&current, &uploads, revision) {
            self.base = current;
            self.files = uploads;
            self.parts.clear();
        }
        self.revision = revision;
        self.next += 1;
        self.parts.push((self.next, text, files));
        self.next
    }
}

/// The live composer owns its ordinary persisted draft, not a second editor.
/// Tickets let independent background confirmations undo only their own part,
/// and only while no user edit (even edit-and-revert) has occurred.
#[derive(Clone, Copy)]
struct ComposerDraft {
    text: RwSignal<String>,
    files: RwSignal<Vec<c6_api::AttachmentUpload>>,
    area: NodeRef<leptos::html::Textarea>,
    revision: RwSignal<u64>,
    loading: RwSignal<usize>,
    note: RwSignal<Option<String>>,
    returned: StoredValue<ReturnedDrafts>,
}

impl ComposerDraft {
    fn write(self, focus: bool) {
        let (text, files, caret) = self.returned.with_value(ReturnedDrafts::value);
        self.text.set(text.clone());
        self.files.set(files);
        if focus && let Some(area) = self.area.get_untracked() {
            // Set the DOM value before selection, including in a touch gesture.
            area.set_value(&text);
            let _ = area.focus();
            let _ = area.set_selection_range(caret, caret);
            crate::util::fit(&area);
        }
    }

    fn insert(self, text: String, files: Vec<c6_api::AttachmentUpload>) -> u64 {
        let mut ticket = 0;
        self.returned.update_value(|r| {
            ticket = r.insert(text, files, self.text.get_untracked(), self.files.get_untracked(), self.revision.get_untracked());
        });
        self.write(true);
        ticket
    }

    fn unchanged(self) -> bool {
        self.returned.with_value(|r| r.unchanged(&self.text.get_untracked(), &self.files.get_untracked(), self.revision.get_untracked()))
    }

    fn attachments(self, ticket: u64, files: Vec<c6_api::AttachmentUpload>) {
        if self.unchanged() {
            self.returned.update_value(|r| {
                if let Some((_, _, uploads)) = r.parts.iter_mut().find(|(id, _, _)| *id == ticket) {
                    *uploads = files;
                } else {
                    // An edit followed by another retraction can make this
                    // ticket part of the new base draft. Its files still return.
                    r.files.extend(files);
                }
            });
            self.write(false);
        } else {
            // Typing during recovery must not prevent the files coming back.
            self.files.update(|uploads| uploads.extend(files));
        }
    }

    fn rollback(self, ticket: u64) {
        if self.unchanged() {
            self.returned.update_value(|r| r.parts.retain(|(id, _, _)| *id != ticket));
            self.write(false);
        }
    }

    fn failed_send(self, text: &str, files: Vec<c6_api::AttachmentUpload>) {
        if self.unchanged() {
            self.returned.update_value(|r| {
                append_draft(&mut r.base, text);
                r.files.extend(files);
            });
            self.write(false);
        } else {
            self.text.update(|current| append_draft(current, text));
            self.files.update(|uploads| uploads.extend(files));
        }
    }
}

fn append_draft(current: &mut String, text: &str) {
    if !current.is_empty() && !text.is_empty() {
        current.push_str("\n\n");
    }
    current.push_str(text);
}

type MessageFiles = futures::future::Shared<futures::future::LocalBoxFuture<'static, Result<Vec<c6_api::AttachmentUpload>, String>>>;

mod indexed;

/// Live state of one session's log, fed by its stream.
#[derive(Clone, Copy)]
pub(crate) struct Feed {
    index: indexed::Index,
    pub(crate) events: RwSignal<Vec<Event>>,
    /// Shared by the header, details and transcript; scan the log only once.
    usage: Memo<UsageStats>,
    /// Model calls trimmed from `events`, still counted in `usage`.
    folded: RwSignal<Tokens>,
    /// Only a new child changes the tree's membership, not every tool result.
    spawns: Memo<usize>,
    pub(crate) streaming: RwSignal<Streaming>,
    queued: RwSignal<Vec<QueuedInput>>,
    /// Authoritative pending notices, independent of the transcript window.
    notices: RwSignal<Option<Vec<Event>>>,
    /// Catch-up arrives as a batch. Placements already received here also
    /// win over queue snapshots and in-flight withdrawal responses.
    replay: StoredValue<Vec<Event>>,
    composer: RwSignal<Option<ComposerDraft>>,
    activity: RwSignal<Option<bool>>,
    recovery: RwSignal<Option<SessionRecovery>>,
    /// Secrets the assistant's operations returned, for you (shown while
    /// this page is open; never logged).
    secrets: RwSignal<Vec<SecretCard>>,
    /// The log has been replayed up to where the session was when opened.
    pub(crate) synced: RwSignal<bool>,
    /// The stream disconnected; cleared once its retry finishes replaying.
    stream_failed: RwSignal<bool>,
    /// The first event shown: before it, `events` has only the summary's
    /// (`EventKind::summary`). 1 (or 0): all of it.
    pub(crate) from: RwSignal<u64>,
    /// The first event not drawn, after a jump back (to a search hit):
    /// later ones as you scroll down. None: to the end.
    pub(crate) to: RwSignal<Option<u64>>,
    loading: RwSignal<bool>,
    /// Model calls at or before this seq are counted in `folded`: a page
    /// fetched again must not count them twice.
    folded_through: StoredValue<u64>,
    /// Events after the window were dropped to keep the feed bounded: the
    /// head has them, Later messages and Latest fetch them again.
    ahead: RwSignal<bool>,
    /// The newest event seen live.
    newest: StoredValue<u64>,
    /// Latest cancels historical paging and reveals still in flight.
    navigation: RwSignal<u64>,
    id: StoredValue<String>,
}

/// How much of a log to open with.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Window {
    /// About the last [`TAIL`] events; earlier ones as you scroll up.
    Tail,
    /// The tail, and back to this event.
    At(u64),
    /// All of it.
    All,
}

/// How far the log has come, for streamed text that arrives after the
/// message it streamed (catching up, the stream sends what the log has
/// before what was live meanwhile): drawn again, it doubles the reply.
#[derive(Clone, Default)]
struct Logged {
    /// The last turn the log says ended.
    ended: u64,
    /// The last reply, or start or end of a turn: what streamed before it
    /// is in it (or was dropped).
    settled: u64,
    /// The calls whose results are in: their output is.
    results: std::collections::HashSet<String>,
}

impl Logged {
    /// `e` is in the log, replayed or live.
    fn note(&mut self, e: &Event) {
        match e.kind {
            EventKind::TurnEnded { turn, .. } => {
                self.ended = self.ended.max(turn);
                self.settled = self.settled.max(e.seq);
            }
            EventKind::Assistant { .. } | EventKind::TurnStarted { .. } => self.settled = self.settled.max(e.seq),
            EventKind::ToolResult { ref call_id, .. } => {
                self.results.insert(call_id.clone());
            }
            _ => {}
        }
    }

    /// A live event: noted, and what streamed for it leaves `s`.
    fn event(&mut self, s: &mut Streaming, e: &Event) {
        self.note(e);
        match &e.kind {
            EventKind::Assistant { .. } => {
                s.text.clear();
                s.thinking.clear();
                s.calls.clear();
                s.status.clear();
            }
            EventKind::ToolResult { call_id, .. } => {
                s.tool_output.remove(call_id);
                s.status.clear();
            }
            // A new turn shows only what it streams.
            EventKind::TurnEnded { .. } | EventKind::TurnStarted { .. } => *s = Streaming::default(),
            _ => {}
        }
    }

    /// Text streamed in `turn` when the log's next event was `seq` is
    /// already in a message: its turn ended, or a reply (or turn's start or
    /// end) from `seq` on is in. 0: not said.
    fn has(&self, turn: u64, seq: u64) -> bool {
        (turn != 0 && turn <= self.ended) || (seq != 0 && seq <= self.settled)
    }

    /// Streamed text, thinking or tool output: added to `s` unless the log
    /// has it. Whether it was.
    fn stream(&self, s: &mut Streaming, msg: StreamMsg) -> bool {
        match msg {
            StreamMsg::Text { turn, text, seq } if !self.has(turn, seq) => s.text.push_str(&text),
            StreamMsg::Thinking { turn, text, seq } if !self.has(turn, seq) => s.thinking.push_str(&text),
            StreamMsg::ToolOutput { call_id, text } if !self.results.contains(&call_id) => {
                s.tool_output.entry(call_id).or_default().push_str(&text)
            }
            StreamMsg::ToolCall { turn, call_id, name, args, seq } if !self.has(turn, seq) && !self.results.contains(&call_id) => {
                match s.calls.iter_mut().find(|c| c.0 == call_id) {
                    Some(c) => {
                        if c.1.is_empty() {
                            c.1 = name;
                        }
                        c.2.push_str(&args);
                    }
                    None => s.calls.push((call_id, name, args)),
                }
            }
            _ => return false,
        }
        true
    }
}

/// A line for a tool call still being written: the first telling argument
/// (a path, a command, a query) as far as it is written, else how much is.
fn call_preview(args: &str) -> String {
    const KEYS: [&str; 10] = ["file_path", "path", "command", "cmd", "pattern", "url", "query", "description", "prompt", "content"];
    for key in KEYS {
        let Some(at) = args.find(&format!("\"{key}\"")) else { continue };
        let rest = args[at + key.len() + 2..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else { continue };
        let rest = rest.trim_start();
        let (value, mut escaped) = (rest.strip_prefix('"').unwrap_or(rest), false);
        let mut out = String::new();
        for ch in value.chars() {
            match (escaped, ch) {
                (true, 'n') => out.push(' '),
                (true, c) => out.push(c),
                (false, '\\') => {
                    escaped = true;
                    continue;
                }
                (false, '"') => break,
                (false, c) => out.push(c),
            }
            escaped = false;
            if out.chars().count() >= 160 {
                out.push('…');
                break;
            }
        }
        if !out.trim().is_empty() {
            return out;
        }
    }
    if args.is_empty() { "starting…".into() } else { format!("writing… {} characters", args.len()) }
}

fn input_is_placed(command_id: &str, replay: &[Event], events: &[Event]) -> bool {
    !command_id.is_empty()
        && replay
            .iter()
            .rev()
            .chain(events.iter().rev())
            .any(|e| matches!(&e.kind, EventKind::User { command_id: id, .. } if id == command_id))
}

/// A confirmed User supersedes any waiting row with the same command ID.
fn prune_placed_inputs(queued: &mut Vec<QueuedInput>, replay: &[Event], events: &[Event]) -> bool {
    let before = queued.len();
    queued.retain(|input| !input_is_placed(&input.command_id, replay, events));
    queued.len() != before
}

/// Events in a window, and loaded at a time before it.
const TAIL: u64 = 300;

#[derive(Clone, Debug, PartialEq)]
struct SecretCard {
    call_id: String,
    title: String,
    value: String,
    note: String,
}

impl Feed {
    /// Follows the session's stream until the calling scope is cleaned up.
    pub(crate) fn open(id: String, window: Window) -> Self {
        Self::connect(id, window, false)
    }

    fn connect(id: String, window: Window, indexed: bool) -> Self {
        let events = RwSignal::new(Vec::<Event>::new());
        let folded = RwSignal::new(Tokens::default());
        let feed = Feed {
            index: indexed::Index::new(),
            events,
            usage: Memo::new(move |_| {
                let mut usage = events.with(|evs| UsageStats::from_events(evs));
                folded.with(|f| usage.total.merge(f));
                usage
            }),
            folded,
            spawns: child_spawns(events),
            streaming: RwSignal::new(Streaming::default()),
            queued: RwSignal::new(Vec::new()),
            notices: RwSignal::new(None),
            replay: StoredValue::new(Vec::new()),
            composer: RwSignal::new(None),
            activity: RwSignal::new(None),
            recovery: RwSignal::new(None),
            secrets: RwSignal::new(Vec::new()),
            synced: RwSignal::new(false),
            stream_failed: RwSignal::new(false),
            from: RwSignal::new(0),
            to: RwSignal::new(None),
            loading: RwSignal::new(false),
            folded_through: StoredValue::new(0),
            ahead: RwSignal::new(false),
            newest: StoredValue::new(0),
            navigation: RwSignal::new(0),
            id: StoredValue::new(id.clone()),
        };
        let Feed { events, streaming, queued, replay, activity, recovery, secrets, synced, stream_failed, from, to, .. } = feed;
        let again = StoredValue::new(false);
        // How far the log has come: streamed text that arrives late is
        // already in its messages.
        let logged = StoredValue::new(Logged::default());
        // Durable placement wins even if the queue broadcast is delayed or
        // lost during catch-up. InputDelivered is not a transcript event.
        let placed = move |event: &Event| {
            if matches!(&event.kind, EventKind::User { command_id, .. } if !command_id.is_empty()) {
                queued.maybe_update(|rows| prune_placed_inputs(rows, &[], std::slice::from_ref(event)));
            }
        };
        let receive = move |msg| match msg {
            // Replayed turns don't start and stop it again (the log says
            // whether one is running).
            StreamMsg::Event { event } if !synced.get_untracked() || again.get_value() => {
                placed(&event);
                logged.update_value(|l| l.note(&event));
                let last = replay.with_value(|r| r.last().map(|e| e.seq)).or_else(|| events.with_untracked(|e| e.last().map(|e| e.seq)));
                if last.is_none_or(|l| l < event.seq) {
                    replay.update_value(|r| r.push(event));
                }
            }
            StreamMsg::Event { event } => {
                placed(&event);
                let kind = event.clone();
                // Draw the durable row before the live one it replaces goes:
                // removing first lets WebKit clamp a following transcript's
                // scroll to the briefly shorter content, and nothing resizes
                // afterwards to bring it back to the end.
                feed.newest.update_value(|n| *n = (*n).max(event.seq));
                events.update(|evs| {
                    if evs.last().is_none_or(|l| l.seq < event.seq) {
                        evs.push(event)
                    }
                });
                // Every feed stays bounded, on screen or not.
                feed.bound();
                streaming.update(|s| logged.update_value(|l| l.event(s, &kind)));
                if let EventKind::TurnEnded { .. } = kind.kind {
                    activity.set(Some(false));
                }
                if let EventKind::TurnStarted { .. } = kind.kind {
                    activity.set(Some(true));
                }
            }
            StreamMsg::Window { from: f } => {
                if !feed.index.active() {
                    from.set(f);
                }
            }
            msg @ (StreamMsg::Text { .. } | StreamMsg::Thinking { .. } | StreamMsg::ToolOutput { .. } | StreamMsg::ToolCall { .. }) => {
                streaming.maybe_update(|s| logged.with_value(|l| l.stream(s, msg)))
            }
            StreamMsg::Status { text } => streaming.maybe_update(|s| {
                let changed = s.status != text;
                s.status = text;
                changed
            }),
            StreamMsg::Activity { running, status } => {
                activity.set(Some(running));
                // A retry starts the response over: drop what the failed call streamed.
                if !status.is_empty() {
                    streaming.set(Streaming { status, ..Default::default() });
                } else {
                    streaming.update(|s| s.status.clear());
                }
            }
            StreamMsg::Recovery { status } => recovery.set(status),
            StreamMsg::Notices { notices } => feed.notices.set(Some(notices)),
            StreamMsg::Queue { queued: mut q } => {
                if !q.is_empty() {
                    // Initial catch-up and concurrent publishers can leave a
                    // snapshot behind a User we've already seen.
                    events.with_untracked(|events| {
                        replay.with_value(|replay| prune_placed_inputs(&mut q, replay, events));
                    });
                }
                queued.set(q);
            }
            StreamMsg::Synced => {
                let r = replay.try_update_value(std::mem::take).unwrap_or_default();
                // Opened at a place: drawn from there, not to the end.
                if !synced.get_untracked()
                    && !feed.index.active()
                    && feed.navigation.get_untracked() == 0
                    && let Window::At(at) = window
                {
                    to.set(bound(&r, at));
                }
                // Missed while away: what streamed for it goes, and
                // whether a turn runs is as its last start or end says.
                if again.get_value() && !r.is_empty() {
                    streaming.update(|s| logged.update_value(|l| r.iter().for_each(|e| l.event(s, e))));
                    let running = r.iter().rev().find_map(|e| match e.kind {
                        EventKind::TurnStarted { .. } => Some(true),
                        EventKind::TurnEnded { .. } => Some(false),
                        _ => None,
                    });
                    if let Some(running) = running {
                        activity.set(Some(running));
                    }
                }
                if !r.is_empty() {
                    // The head sends every summary record from the session's
                    // start (a busy coordinator: tens of thousands). Keep
                    // them compact from the outset, not only once trimmed.
                    let start = from.get_untracked();
                    let mut trimmed = Tokens::default();
                    events.update(|evs| {
                        evs.extend(r);
                        if start > 1 {
                            trimmed = compact_before(evs, start);
                        }
                    });
                    folded.update(|f| f.merge(&trimmed));
                    if start > 1 {
                        feed.folded_through.update_value(|t| *t = (*t).max(start - 1));
                    }
                    if let Some(last) = events.with_untracked(|evs| evs.last().map(|e| e.seq)) {
                        feed.newest.update_value(|n| *n = (*n).max(last));
                    }
                }
                again.set_value(false);
                synced.set(true);
                feed.bound();
                stream_failed.set(false);
            }
            StreamMsg::Secret { call_id, title, value, note } => secrets.update(|s| s.push(SecretCard { call_id, title, value, note })),
        };
        // WS frames in one burst are one presentation update, in wire order.
        // In particular a streamed reply, its durable replacement, usage and
        // turn end must not each paint an intermediate transcript layout.
        let pending = StoredValue::new(Vec::<StreamMsg>::new());
        let frame = StoredValue::new(None::<leptos::leptos_dom::helpers::AnimationFrameRequestHandle>);
        let flush = move || {
            if let Some(frame) = frame.try_update_value(Option::take).flatten() {
                frame.cancel();
            }
            if let Some(messages) = pending.try_update_value(std::mem::take) {
                leptos::reactive::effect::batch(|| {
                    for message in messages {
                        receive(message);
                    }
                });
            }
        };
        let handle = api::stream_session(
            id,
            async move {
                if indexed && feed.bootstrap(window).await {
                    events.with_untracked(|evs| logged.update_value(|l| evs.iter().for_each(|e| l.note(e))));
                }
            },
            move |msg| {
                pending.update_value(|p| p.push(msg));
                // Hidden tabs pause animation frames but can keep receiving
                // WS data. Keep the model current instead of buffering it
                // until the tab is shown again.
                if document().hidden() {
                    flush();
                    return;
                }
                if frame.with_value(Option::is_none) {
                    match leptos::leptos_dom::helpers::request_animation_frame_with_handle(flush) {
                        Ok(next) => frame.set_value(Some(next)),
                        Err(_) => flush(),
                    }
                }
            },
            move || {
                // Connecting again (a phone waking, the network back): what
                // was missed arrives all at once too, not drawn and scrolled
                // to an event at a time (it stuttered).
                if synced.try_get_untracked() == Some(true) {
                    again.set_value(true);
                }
                let last = replay.with_value(|r| r.last().map(|e| e.seq)).or_else(|| events.with_untracked(|e| e.last().map(|e| e.seq)));
                // Events may have been dropped to keep the feed bounded:
                // resume after the newest seen, not the newest still held.
                let last = last.map(|l| l.max(feed.newest.get_value()));
                if feed.index.active() {
                    return format!("window=1&after={}", last.unwrap_or_else(|| feed.newest.get_value()));
                }
                match (last, window) {
                    (Some(n), _) => format!("after={n}"),
                    (None, Window::All) => "after=0".into(),
                    (None, Window::Tail) => format!("after=0&tail={TAIL}"),
                    (None, Window::At(at)) => format!("after=0&tail={TAIL}&at={at}"),
                }
            },
            move || {
                // Do not misclassify the final live messages as replay when
                // the socket closes before the scheduled presentation frame.
                flush();
                stream_failed.try_set(true);
            },
        );
        on_cleanup(move || {
            handle.abort();
            if let Some(frame) = frame.try_update_value(Option::take).flatten() {
                frame.cancel();
            }
        });
        feed
    }

    /// Whether events before the window are left to load.
    pub(crate) fn more(&self) -> bool {
        self.index.first.get().map_or_else(|| self.from.get() > 1, |row| row > 1)
    }

    /// The window starts earlier: about [`TAIL`] events, or back to `at`.
    /// `then`: once that's drawn.
    pub(crate) fn older(self, at: Option<u64>, then: impl FnOnce() + 'static) {
        let before = self.from.get_untracked();
        if before <= 1 || self.loading.get_untracked() {
            return;
        }
        self.loading.set(true);
        let navigation = self.navigation.get_untracked();
        spawn_local(async move {
            let page = api::session_events_before(self.id.get_value(), before, TAIL, at).await;
            if self.navigation.try_get_untracked() != Some(navigation) {
                self.loading.try_set(false);
                return;
            }
            let Ok(page) = page else {
                self.loading.set(false);
                return;
            };
            let start = page.first().map_or(1, |e| e.seq);
            // In place of the summary's events from there. A model call
            // already folded into the totals isn't counted again, unless it
            // was still held (and so goes with the range being replaced).
            let through = self.folded_through.get_value();
            self.events.update(|evs| {
                let (a, b) = (evs.partition_point(|e| e.seq < start), evs.partition_point(|e| e.seq < before));
                let held: HashSet<u64> = evs[a..b].iter().filter(|e| matches!(e.kind, EventKind::Usage { .. })).map(|e| e.seq).collect();
                let page =
                    page.into_iter().filter(|e| !matches!(e.kind, EventKind::Usage { .. }) || e.seq > through || held.contains(&e.seq));
                evs.splice(a..b, page);
            });
            // A jump: drawn from there (not if the session has gone meanwhile).
            if let Some(at) = at
                && let Some(to) = self.events.try_with_untracked(|evs| bound(evs, at))
            {
                self.to.set(to);
            }
            self.from.set(start);
            self.loading.set(false);
            request_animation_frame(move || {
                if self.navigation.try_get_untracked() == Some(navigation) {
                    then();
                    // After the caller's scroll correction: only rows below
                    // you stop being drawn, so nothing you see moves.
                    self.keep_from_start();
                }
            });
        });
    }

    /// Drawn further down: about [`TAIL`] more events, dropping as many from
    /// the top so the page keeps about twice that.
    pub(crate) fn later(self) {
        if self.index.active() {
            self.page_rows(false);
            return;
        }
        let Some(to) = self.to.get_untracked() else { return };
        if !self.ahead.get_untracked() {
            self.to.set(self.events.with_untracked(|evs| bound(evs, to)));
            self.keep_from_end();
            return;
        }
        if self.loading.get_untracked() {
            return;
        }
        // Dropped while you read above: fetch what follows the window.
        self.loading.set(true);
        let navigation = self.navigation.get_untracked();
        spawn_local(async move {
            let page = api::session_events_after(self.id.get_value(), to.saturating_sub(1)).await;
            self.loading.try_set(false);
            let Ok(page) = page else { return };
            if self.navigation.try_get_untracked() != Some(navigation) {
                return;
            }
            let reached = page.last().is_none_or(|e| e.seq >= self.newest.get_value());
            let through = self.folded_through.get_value();
            self.events.update(|evs| merge_page(evs, page, through));
            if reached {
                self.ahead.set(false);
            }
            self.to.set(self.events.with_untracked(|evs| bound(evs, to)));
            self.keep_from_end();
            self.bound();
        });
    }

    /// While you read well above the end, what arrives is held, not drawn:
    /// the window keeps its end (Later messages and Latest reach it), so a
    /// transcript you've scrolled up in stops growing.
    pub(crate) fn hold(self) {
        if self.index.active() {
            return;
        }
        if self.to.get_untracked().is_none()
            && self.synced.get_untracked()
            && let Some(last) = self.events.with_untracked(|evs| evs.last().map(|e| e.seq))
        {
            self.to.set(Some(last + 1));
        }
    }

    /// The drawn window, as indexes into `events`.
    fn drawn(self) -> (usize, usize) {
        let (from, to) = (self.from.get_untracked(), self.to.get_untracked());
        self.events.with_untracked(|evs| {
            (evs.partition_point(|e| e.seq < from.max(1)), to.map_or(evs.len(), |t| evs.partition_point(|e| e.seq < t)))
        })
    }

    /// At most about twice [`TAIL`] drawn, keeping the end: the top goes
    /// (from a message boundary); scrolling up loads it again.
    fn keep_from_end(self) {
        let (start, end) = self.drawn();
        if end - start <= 2 * TAIL as usize {
            return;
        }
        let cut = self.events.with_untracked(|evs| evs[end - 2 * TAIL as usize..end].iter().find(|e| boundary(&e.kind)).map(|e| e.seq));
        if let Some(cut) = cut.filter(|&c| c > self.from.get_untracked()) {
            self.drop_before(cut);
        }
    }

    /// At most about twice [`TAIL`] drawn, keeping the start: the bottom
    /// stops being drawn (Later messages and Latest reach it again).
    fn keep_from_start(self) {
        let (start, end) = self.drawn();
        if end - start <= 2 * TAIL as usize {
            return;
        }
        let to = self.events.with_untracked(|evs| evs[start + 2 * TAIL as usize..end].iter().find(|e| boundary(&e.kind)).map(|e| e.seq));
        if to.is_some() {
            self.to.set(to);
        }
    }

    /// Events before `cut` leave the window: only what totals and the model
    /// need stays (compactly), the rest loads again from the head.
    fn drop_before(self, cut: u64) {
        let mut folded = Tokens::default();
        self.events.update(|evs| folded = compact_before(evs, cut));
        self.folded.update(|f| f.merge(&folded));
        self.folded_through.update_value(|t| *t = (*t).max(cut.saturating_sub(1)));
        self.from.set(cut);
    }

    /// No feed holds more than about twice [`TAIL`] events beyond its
    /// window's start: while it follows the end the top goes; while you read
    /// above the end, what arrives below the window is dropped (keeping the
    /// summary records) and fetched again from the head when you go on.
    pub(crate) fn bound(self) {
        if self.index.active()
            && let Some(to) = self.to.get_untracked()
        {
            // Historical pages resume at the socket's high water mark, not
            // the displayed end. Later/Latest fetch the gap from the index.
            self.events.maybe_update(|events| {
                let end = events.partition_point(|e| e.seq < to);
                let changed = events.len() > end;
                events.truncate(end);
                changed
            });
            return;
        }
        match self.to.get_untracked() {
            None => self.trim(),
            Some(to) => {
                let held = self.events.with_untracked(|evs| evs.len() - evs.partition_point(|e| e.seq < to));
                if held > 2 * TAIL as usize {
                    // Keep only the summary records, compactly; model calls
                    // fold into the totals (and are skipped when fetched).
                    let mut folded = Tokens::default();
                    self.events.update(|evs| {
                        evs.retain(|e| e.seq < to || e.kind.summary());
                        folded = compact_range(evs, to, u64::MAX);
                    });
                    self.folded.update(|f| f.merge(&folded));
                    self.folded_through.update_value(|t| *t = (*t).max(self.newest.get_value()));
                    self.ahead.set(true);
                }
            }
        }
    }

    /// Back to the end: the last [`TAIL`] events or so.
    pub(crate) fn latest(self) {
        self.navigation.update(|n| *n = n.wrapping_add(1));
        if self.index.active() {
            self.loading.set(false);
            if self.to.get_untracked().is_some() || self.index.end.get_value() < self.newest.get_value() {
                self.to.set(None);
                self.fetch_rows("tail".into(), false);
            }
            return;
        }
        if !self.ahead.get_untracked() {
            self.cut(0);
            self.to.set(None);
            return;
        }
        // The end was dropped while you read above: fetch its last page.
        // Draw to the end at once, so following starts now (a window end
        // still set would stop it) and takes the page in when it arrives.
        self.to.set(None);
        let navigation = self.navigation.get_untracked();
        let newest = self.newest.get_value();
        spawn_local(async move {
            let Ok(page) = api::session_events_before(self.id.get_value(), newest + 1, TAIL, None).await else { return };
            if self.navigation.try_get_untracked() != Some(navigation) {
                return;
            }
            let start = page.first().map_or(newest, |e| e.seq);
            let through = self.folded_through.get_value();
            self.events.update(|evs| {
                evs.retain(|e| e.seq >= start || e.kind.summary());
                merge_page(evs, page, through);
            });
            self.ahead.set(false);
            self.from.set(start);
            self.to.set(None);
            self.cut(0);
        });
    }

    /// Back to the last [`TAIL`] events or so (from one of your messages,
    /// else an assistant message), once the window has grown to twice that.
    pub(crate) fn trim(self) {
        if self.index.active() {
            self.trim_rows();
            return;
        }
        if self.to.get_untracked().is_none() {
            self.cut(2 * TAIL);
        }
    }

    fn cut(self, over: u64) {
        let from = self.from.get_untracked();
        let cut = self.events.with_untracked(|evs| {
            let shown = &evs[evs.partition_point(|e| e.seq < from.max(1))..];
            if (shown.len() as u64) < over.max(TAIL + 1) {
                return None;
            }
            let at = shown.len() - TAIL as usize;
            let before = &shown[..=at];
            let latest = |boundary: fn(&EventKind) -> bool| before.iter().rposition(|e| e.seq > from && boundary(&e.kind));
            // Prefer one of your messages; a long autonomous turn has none
            // within reach, so cut before an assistant message instead (its
            // tool calls stay with their results). The head's own window
            // starts mid-turn the same way when it finds no message.
            let user = latest(|k| matches!(k, EventKind::User { .. })).filter(|&i| at - i <= TAIL as usize);
            user.or_else(|| latest(|k| matches!(k, EventKind::Assistant { .. }))).map(|i| before[i].seq)
        });
        let Some(cut) = cut else { return };
        self.drop_before(cut);
    }

    /// A turn is in progress (live activity, or an unclosed turn in the log).
    fn running(&self) -> bool {
        self.activity.get().unwrap_or_else(|| {
            self.events.with(|evs| {
                evs.iter().rev().find_map(|e| match e.kind {
                    EventKind::TurnStarted { .. } => Some(true),
                    EventKind::TurnEnded { .. } => Some(false),
                    _ => None,
                }) == Some(true)
            })
        })
    }
}

/// A session in a workspace column. `target`: a place to reveal once it
/// loads (from search).
#[component]
pub fn SessionView(id: String, target: Option<Target>) -> impl IntoView {
    let live = api::live();
    let col = use_column();
    // Keyboard shortcuts only act in the active column.
    let active = move || col.is_none_or(|c| c.active.try_get_untracked() == Some(true));
    let root = col.map(|c| c.root_id()).unwrap_or_default();
    let pane_data = crate::resources::session(id.clone());
    let detail = pane_data.detail;
    // Reopening a transcript still checks its detail; simultaneous panes
    // share the pending request instead of starting another one.
    if detail.get_untracked().is_some() {
        detail.refetch();
    }
    Effect::new(move || {
        if let Some(Ok(d)) = detail.get()
            && live.resolved_sessions.with_untracked(|ss| !ss.contains_key(&d.session.id))
        {
            // A direct link's successful detail read is also enough for
            // its tile header, even if the workspace's read failed.
            live.remember_session(d.session);
        }
    });
    let target = target.unwrap_or_default();
    // Where it was found: a window reaching back to there, if that's known.
    let window = match target.at.or_else(|| target.anchor.as_deref().and_then(|a| anchor_seq(a, &id))) {
        Some(seq) => Window::At(seq),
        // Decision cards come from their own resource, not the event log.
        None if target.anchor.as_deref().is_some_and(|a| a.starts_with("decision-")) => Window::Tail,
        None if target.anchor.is_some() => Window::All,
        None => Window::Tail,
    };
    let feed = Feed::connect(id.clone(), window, true);
    if let Some(crate::workspace::InitialDraw(ready)) = use_context() {
        Effect::new(move || {
            if detail.get().is_some_and(|d| d.is_err() || feed.synced.get() || feed.stream_failed.get()) {
                ready.set(true);
            }
        });
    }
    let Feed { events, queued, activity, recovery, .. } = feed;
    let error = RwSignal::new(None::<String>);

    let own_session = {
        let id = id.clone();
        Memo::new(move |_| live.session(&id).or_else(|| detail.get().and_then(Result::ok).map(|d| d.session)))
    };
    let status = Memo::new(move |_| own_session.get().map_or(SessionStatus::Starting, |s| s.status));
    let top_level = Memo::new(move |_| {
        own_session.with(|s| s.as_ref().is_some_and(|s| s.parent_id.is_none() && s.parent_call_id.is_none() && s.fork_seq.is_none()))
    });
    let liveness_loss = Memo::new(move |_| own_session.with(|s| s.as_ref().and_then(|s| s.liveness_loss.clone())));
    // Memos, not derived signals: the session row changes with every stored
    // event, and anything reading these must only rerun when they change.
    let archived: Signal<bool> = Memo::new(move |_| own_session.with(|s| s.as_ref().is_some_and(|s| s.archived))).into();
    let incognito: Signal<bool> = Memo::new(move |_| own_session.with(|s| s.as_ref().is_some_and(|s| s.incognito))).into();
    // (observed Claude Code subagent, a subagent, over SSH, on the head): see
    // the composer below. Claude Code runs on the worker itself, not over SSH;
    // Ask runs it on the head's machine, if it has it.
    let composer_shape = Memo::new(move |_| {
        detail.get().and_then(Result::ok).map(|d| {
            let s = d.session;
            (s.observed, s.parent_call_id.is_some(), s.ssh.is_some(), s.on_head)
        })
    });
    let running = move || {
        liveness_loss.with(Option::is_none)
            && recovery.with(|s| s.as_ref().is_none_or(|s| s.automatic))
            && (status.get() == SessionStatus::Running || activity.get() == Some(true))
    };

    // Follow the bottom of the transcript unless the user scrolled up, or
    // came for a particular place (from search).
    let scroller = NodeRef::<leptos::html::Div>::new();
    let stick = RwSignal::new(target.anchor.is_none());
    // Scrolled more than a screen above the end, and how many events there
    // were when you left the end (to count what came since).
    let far = RwSignal::new(false);
    let left_at = RwSignal::new(0usize);
    Effect::new(move |was: Option<bool>| {
        let now = stick.get();
        if was == Some(true) && !now {
            left_at.set(events.with_untracked(Vec::len));
        }
        now
    });
    let force_open = ForceOpen(RwSignal::new(target.open.clone()));
    provide_context(force_open);
    // How it shows itself (a catch-up card, its finished turns folded), the
    // same on every device.
    let view_settings = RwSignal::new(None::<c6_api::SessionViewSettings>);
    {
        let id = id.clone();
        spawn_local(async move {
            if let Ok(v) = api::session_view(id).await {
                let _ = view_settings.try_set(Some(v));
            }
        });
    }
    // Its turns: the glance's outline, and which finished turns fold.
    let timeline = crate::timeline::Timeline::new(
        id.clone(),
        events,
        Signal::derive(move || crate::timeline::SHOWN && view_settings.with(|v| v.as_ref().is_some_and(|v| v.fold))),
    );
    provide_context(timeline);
    let reach = RwSignal::new(HashMap::new());
    provide_context(Reach(reach));
    provide_context(Follow(stick));
    provide_context(FeedNavigation(feed.navigation));
    let find_open = RwSignal::new(!target.q.trim().is_empty());
    let go_latest = Callback::new(move |()| {
        // Find/outline requests are one-shot jumps, not a standing constraint
        // on the drawing window. Nor may a pending older page undo Latest.
        reach.update(HashMap::clear);
        find_open.set(false);
        feed.latest();
        stick.set(true);
        far.set(false);
        if let Some(col) = col {
            col.replace(View::session(feed.id.get_value()));
        }
        request_animation_frame(move || {
            if stick.try_get_untracked() == Some(true)
                && let Some(el) = scroller.try_get_untracked().flatten()
            {
                crate::workspace::stop_glide_to_end(&el);
                el.set_scroll_top(el.scroll_height());
            }
        });
    });
    // Drawn only part way (after a jump back): its last event isn't the
    // end, so it isn't followed.
    Effect::new(move || {
        if feed.to.get().is_some() && stick.get() {
            stick.set(false);
        }
    });
    // Find in session: open when arriving from search (or via Find).
    let find_q = target.q.clone();
    if let Some(anchor) = target.anchor.clone() {
        let terms = serde_json::to_string(&crate::search::terms(&target.q)).unwrap_or_else(|_| "[]".into());
        let root = root.clone();
        match anchor_seq(&anchor, &id) {
            // `e<seq>` or `<session>-e<seq>`: an event of this session.
            Some(seq) => {
                let session = id.clone();
                let done = RwSignal::new(false);
                Effect::new(move || {
                    if done.get_untracked() || feed.navigation.get() != 0 {
                        return;
                    }
                    // A tool result shows in its call's card.
                    let el = events.with(|evs| {
                        evs.iter().find(|e| e.seq == seq).map(|e| match &e.kind {
                            EventKind::ToolResult { call_id, .. } => format!("call-{call_id}"),
                            _ => format!("{session}-e{seq}"),
                        })
                    });
                    let Some(el) = el else { return };
                    done.set(true);
                    timeline.pin(seq);
                    reveal_when_rendered(root.clone(), el, terms.clone(), feed.navigation);
                });
            }
            None if anchor.starts_with(&format!("waiting-{id}-")) => {
                let call = anchor.strip_prefix(&format!("waiting-{id}-")).unwrap_or_default().to_owned();
                let done = RwSignal::new(false);
                Effect::new(move || {
                    if done.get_untracked() || feed.navigation.get() != 0 {
                        return;
                    }
                    let seq = events.with(|evs| waiting_call_seq(evs, &call));
                    let Some(seq) = seq else { return };
                    done.set(true);
                    timeline.pin(seq);
                    reveal_when_rendered(root.clone(), anchor.clone(), terms.clone(), feed.navigation);
                });
            }
            None => reveal_when_rendered(root, anchor, terms, feed.navigation),
        }
    }
    // The row you're reading, while you aren't following the end. When the
    // window's start moves (the feed keeps itself bounded), keep that row
    // where it was: Chromium anchors scrolling itself, WebKit does not.
    let reading = StoredValue::new_local(None::<(web_sys::Element, f64)>);
    Effect::new(move |was: Option<u64>| {
        let from = feed.from.get();
        if !feed.index.active()
            && was.is_some_and(|w| from > w)
            && !stick.get_untracked()
            && let (Some(sc), Some((row, top))) = (scroller.get_untracked(), reading.get_value())
        {
            request_animation_frame(move || {
                if row.is_connected() {
                    let moved = row.get_bounding_client_rect().top() - top;
                    if moved.abs() >= 1.0 {
                        sc.set_scroll_top(sc.scroll_top() + moved.round() as i32);
                    }
                }
            });
        }
        from
    });
    Effect::new(move || {
        events.track();
        if stick.get() {
            // Back at the end: what you scrolled back to goes again.
            feed.trim();
        } else if far.get_untracked() {
            // Reading well above the end: new events wait below the window.
            feed.hold();
        }
    });

    let usage = feed.usage;
    let choice = ModelChoice::follow(events, Default::default());
    let model_disclosure = RwSignal::new(None::<ChipDisclosure>);
    let model_label = Memo::new(move |_| {
        let (_, m, e) = choice.current.get();
        model_label(&m, &e)
    });
    let id_stored = StoredValue::new(id.clone());
    // Where the session really runs (its worktree, if it has one).
    let started = Memo::new(move |_| {
        events.with(|evs| {
            evs.iter().rev().find_map(|e| match &e.kind {
                EventKind::PlaceChanged { to, .. } => {
                    Some(Started { cwd: to.cwd.clone(), branch: to.worktree_branch.clone(), repo: to.repo_root.clone() })
                }
                EventKind::Started { cwd, worktree_branch, repo_root, .. } => {
                    Some(Started { cwd: cwd.clone(), branch: worktree_branch.clone(), repo: repo_root.clone() })
                }
                _ => None,
            })
        })
    });
    Effect::new(move || {
        if let Some(s) = started.get()
            && pane_data.folder.get_untracked().as_ref() != Some(&s.cwd)
        {
            pane_data.folder.set(Some(s.cwd));
        }
    });
    // Its folder's git state, for the Changes count and the branch: not
    // over SSH, and while its worker is online.
    let git_at = Memo::new(move |_| {
        let s = detail.get().and_then(Result::ok)?.session;
        let cwd = started.get()?.cwd;
        (s.ssh.is_none() && live.workers.with(|ws| !worker_offline(&s, ws))).then(|| (s.worker_id.to_string(), cwd))
    });
    let git = crate::details::git_state(git_at, events);
    let meta_root = StoredValue::new(root.clone());
    let subagents = SubagentTree::new(id_stored, detail, feed, force_open, meta_root, timeline);
    // Unlike the live session list, this includes approvals/questions in
    // subagents, even when their threads (or this session's old turns)
    // aren't drawn. Keep the last answer while a ping reloads it.
    let waiting_list = LocalResource::new({
        // The fetcher can outlive the view's arena values.
        let id = id.clone();
        move || {
            live.attention.track();
            live.connected.track();
            api::session_waiting(id.clone())
        }
    });
    let waiting_shown = RwSignal::new(Vec::new());
    Effect::new(move || {
        if let Some(Ok(items)) = waiting_list.get() {
            waiting_shown.set(items);
        }
    });
    let waiting = Memo::new(move |_| waiting_shown.with(|items| events.with(|evs| waiting_on_you(&id_stored.get_value(), evs, items))));
    let decision_list = crate::decisions::session_decision_list(id.clone());
    let find_root = root.clone();
    // "New like this": a popup with the new-session form, filled in from
    // this session as it is now (its labels, its current model).
    let like_this = RwSignal::new(None::<sessions::SessionSeed>);
    let open_like_this = move || {
        let id = id_stored.get_value();
        let Some(d) = detail.get_untracked().and_then(Result::ok) else { return };
        let s = live.sessions.with_untracked(|ss| ss.iter().find(|s| s.id == id).cloned()).unwrap_or(d.session);
        let mut seed = sessions::SessionSeed::from_session(&s);
        let (c, m, e) = choice.current.get_untracked();
        if !c.is_empty() {
            (seed.connection_id, seed.model, seed.effort) = (c, m, e);
        }
        seed.worktree = started.get_untracked().is_some_and(|s| !s.branch.is_empty());
        like_this.set(Some(seed));
    };
    // "Save as template": its place and model, for agents or you to start
    // sessions like it (docs/remote-subagents.md §4).
    let as_template = RwSignal::new(None::<sessions::SessionSeed>);
    let open_as_template = move || {
        let id = id_stored.get_value();
        let Some(d) = detail.get_untracked().and_then(Result::ok) else { return };
        let s = live.sessions.with_untracked(|ss| ss.iter().find(|s| s.id == id).cloned()).unwrap_or(d.session);
        let mut seed = sessions::SessionSeed::from_session(&s);
        let (c, m, e) = choice.current.get_untracked();
        if !c.is_empty() {
            (seed.connection_id, seed.model, seed.effort) = (c, m, e);
        }
        // The session's folder is the repository a worktree was made of.
        seed.worktree = started.get_untracked().is_some_and(|s| !s.branch.is_empty());
        as_template.set(Some(seed));
    };
    // The glance: a column beside the transcript while the session's
    // column is wide, else a popover from the context ring (a sheet from
    // the bottom on a phone).
    let pane_el = NodeRef::<leptos::html::Div>::new();
    let wide = RwSignal::new(false);
    watch_width(pane_el, wide);
    provide_context(GlanceBeside(wide));
    let glance_at = RwSignal::new(None::<(f64, f64)>);
    let sheet = RwSignal::new(false);
    let output_return_sheet = RwSignal::new(false);
    let output_return_popover = RwSignal::new(None::<(f64, f64)>);
    let sheet_panel = NodeRef::<leptos::html::Div>::new();
    crate::util::modal(sheet, sheet_panel);
    let sheet_present = crate::util::presence(move || sheet.get());
    let glance_present = crate::util::presence(move || wide.get());
    let catchup_size = NodeRef::<leptos::html::Div>::new();
    crate::util::flip_resize(catchup_size);
    Effect::new(move || {
        if wide.get() {
            glance_at.set(None);
            sheet.set(false);
        }
    });
    let details = RwSignal::new(false);
    let inspect = RwSignal::new(false);
    // What runs in its background (◌ N): a popover, a sheet on a phone.
    // To a place in the transcript: loaded back to there, and its turn open
    // if finished turns fold.
    let reach_to = Callback::new(move |seq: u64| {
        stick.set(false);
        if seq > 0 {
            timeline.pin(seq);
            reach.update(|r| {
                r.insert(id_stored.get_value(), seq);
            });
        }
    });
    let jump = Callback::new(move |(seq, el): (u64, String)| {
        reach_to.run(seq);
        reveal_when_rendered(meta_root.get_value(), el, "[]".into(), feed.navigation);
    });
    let history = crate::session_history::History::new(
        id.clone(),
        Signal::derive(move || (own_session.get().map_or(0, |s| s.last_seq), queued.get(), feed.synced.get())),
        jump,
    );
    let history_sheet = RwSignal::new(false);
    let history_panel = NodeRef::<leptos::html::Div>::new();
    crate::util::modal(history_sheet, history_panel);
    let history_present = crate::util::presence(move || history_sheet.get());
    // Its catch-up, where it isn't the glance column's first section: a
    // popover from the pill over the transcript, or a phone's sheet.
    let cards = crate::catchup::cards();
    let card_open = Memo::new(move |_| cards.and_then(|c| c.with(|m| m.get(&id_stored.get_value()).filter(|c| c.open).map(|c| c.c.steps))));
    let catch_at = RwSignal::new(None::<(f64, f64)>);
    let catch_sheet = RwSignal::new(false);
    let catch_present = crate::util::presence(move || catch_sheet.get());
    let catch_sheet_size = NodeRef::<leptos::html::Div>::new();
    crate::util::flip_resize(catch_sheet_size);
    let catch_pop_size = NodeRef::<leptos::html::Div>::new();
    crate::util::flip_resize(catch_pop_size);
    Effect::new(move || {
        if wide.get() || card_open.get().is_none() {
            catch_at.set(None);
            catch_sheet.set(false);
        }
    });
    let jobs = Memo::new(move |_| {
        let rows = subagents.rows().into_iter().map(|(s, _)| s).collect::<Vec<_>>();
        events.with(|evs| crate::tasks::jobs(evs, &rows))
    });
    let background = Memo::new(move |_| jobs.with(|list| crate::tasks::background_count(list)));
    let chrome = SessionChrome {
        token: SessionChrome::next_token(),
        owner: StoredValue::new(Owner::current().expect("session owner").downgrade()),
        id: id_stored,
        detail,
        find_open,
        like_this: Callback::new(move |()| open_like_this()),
        as_template: Callback::new(move |()| open_as_template()),
        col,
        events,
        queued,
        notices: feed.notices,
        recovery,
        loss: liveness_loss,
        notice_current: Signal::derive(move || feed.synced.get() && !feed.stream_failed.get()),
        from: feed.from,
        latest: Signal::derive(move || feed.to.get().is_none()),
        usage,
        started,
        model_label,
        model_disclosure,
        connection: Signal::derive(move || choice.current.with(|(c, _, _)| c.clone())),
        git,
        subagents,
        jobs,
        background,
        running: Signal::derive(running),
        waiting,
        decision_list,
        root: meta_root,
        wide,
        glance_at,
        sheet,
        reveal_background: RwSignal::new(0),
        output_return_sheet,
        output_return_popover,
        details,
        inspect,
        view_settings,
        timeline,
        history,
        reach_to,
        go_latest,
        navigation: feed.navigation,
    };
    let output_seen = StoredValue::new(false);
    Effect::new(move || {
        if !output_return_sheet.get() && output_return_popover.get().is_none() {
            return;
        }
        if chrome.pane_open(Pane::Outputs) {
            output_seen.set_value(true);
        } else if output_seen.get_value() {
            // Returning to this transcript restores its drill-in. Switching
            // tiles or navigating elsewhere must not reopen its global modal.
            if !col.is_some_and(|c| c.visible.get() && c.active.get()) {
                return;
            }
            chrome.focus_ring();
            sheet.set(output_return_sheet.get_untracked());
            glance_at.set(output_return_popover.get_untracked());
            output_return_sheet.set(false);
            output_return_popover.set(None);
            output_seen.set_value(false);
        }
    });
    // Esc closes the session's details or its glance; pressed twice within
    // 1.5s it stops a running turn, from the message box too (once only
    // arms it, and Stop reads "Esc", so a stray Esc doesn't stop the
    // agent); ⌘I opens and closes
    // the glance where it isn't a column, ⌘F finds in the session.
    let esc_id = id.clone();
    let esc_armed = RwSignal::new(None::<i64>);
    provide_context(EscArmed(esc_armed));
    // Claude Code's own background agents stop with the turn: Stop and Esc
    // ask first while any run.
    let guard =
        StopGuard { agents: Memo::new(move |_| events.with(|e| crate::tasks::background_agents(e))), confirm: RwSignal::new(false) };
    provide_context(guard);
    // Removed when the session goes: left behind, it read its disposed
    // signals on every key, a panic each, until the app ran out of stack.
    let keys = window_event_listener(leptos::ev::keydown, move |ev| {
        if !active() {
            return;
        }
        let in_field = ev
            .target()
            .and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok())
            .is_some_and(|el| matches!(el.tag_name().as_str(), "TEXTAREA" | "INPUT"));
        // Taken already (⌘I is italic in a chat's composer).
        let command = (ev.meta_key() || ev.ctrl_key()) && !ev.alt_key() && !ev.shift_key() && !ev.default_prevented();
        match ev.key().as_str() {
            "Escape" if decision_list.open.get_untracked() => decision_list.open.set(false),
            "Escape" if guard.confirm.get_untracked() => guard.confirm.set(false),
            "Escape" if details.get_untracked() => details.set(false),
            "Escape" if !in_field && (glance_at.get_untracked().is_some() || sheet.get_untracked()) => chrome.close_glance(),
            // Taken already: a menu, a mention list or a suggestion put away.
            "Escape" if running() && !ev.default_prevented() => {
                let now = now_ms();
                if esc_armed.get_untracked().is_some_and(|at| now - at < 1500) {
                    esc_armed.set(None);
                    if guard.agents.get_untracked() > 0 {
                        guard.confirm.set(true);
                    } else {
                        let id = esc_id.clone();
                        spawn_local(async move {
                            let _ = api::interrupt(id).await;
                        });
                    }
                } else {
                    esc_armed.set(Some(now));
                    set_timeout(
                        move || {
                            // Not if the session has gone meanwhile.
                            if esc_armed.try_get_untracked() == Some(Some(now)) {
                                esc_armed.set(None)
                            }
                        },
                        std::time::Duration::from_millis(1500),
                    );
                }
            }
            // Not in a field, where it may be italic.
            "i" | "I" if command && !in_field => {
                ev.prevent_default();
                chrome.toggle_glance(None);
            }
            "f" | "F" if command => {
                ev.prevent_default();
                find_open.set(true);
            }
            _ => {}
        }
    });
    on_cleanup(move || keys.remove());
    // The tile's bar offers this session's panes and actions, wherever you
    // are in the transcript.
    if let Some(c) = col {
        let ws = c.ws;
        ws.chrome.update(|m| {
            m.insert(c.col, chrome);
        });
        on_cleanup(move || {
            if ws.chrome.with_untracked(|m| m.get(&c.col).is_some_and(|x| x.token == chrome.token)) {
                ws.chrome.update(|m| {
                    m.remove(&c.col);
                });
            }
        });
    }
    // Its panes and actions are in the tile's bar while that bar is this
    // session's; with another view beside it (a doc), in a strip of its own.
    let own_strip = move || col.is_none_or(|c| !c.in_bar());
    view! {
        // Measured: the glance is a column only when the session is wide.
        <div node_ref=pane_el data-feed-size=move || feed.events.with(Vec::len) class="@container relative flex min-h-0 flex-1 flex-col">
        {move || like_this.get().map(|seed| view! { <sessions::NewSessionDialog seed on_close=move |()| like_this.set(None) /> })}
        {move || as_template.get().map(|seed| view! { <sessions::SaveTemplateDialog seed on_close=move |()| as_template.set(None) /> })}
        {move || details.get().then(|| view! { <crate::details::SessionDetails session=id_stored.get_value() usage on_close=move |()| details.set(false) /> })}
        {move || inspect.get().then(|| view! { <crate::inspect::Inspect session=id_stored.get_value() on_close=move |()| inspect.set(false) /> })}
        <Show when=own_strip>
            <SessionStrip chrome />
        </Show>
        <Show when=move || incognito.get()>
            <p class="shrink-0 border-b border-violet-500/30 px-3 py-1 text-xs text-soft">
                <strong>"Incognito"</strong> " · Carbon6 doesn’t keep this transcript. Providers and tools may keep their own records."
            </p>
        </Show>
        <div class="relative flex min-h-0 min-w-0 flex-1 flex-col">
        <div class="relative flex min-h-0 flex-1 flex-col">
        // This overlay is outside ScrollBox: refreshing history cannot change
        // transcript scroll height, following state, or the drawing window.
        <div class=format!("pointer-events-none absolute inset-x-0 inset-y-6 z-20 {READING_ROW}")>
            <div class=format!("relative {READING}")>
                <crate::session_history::Scrubber history open_sheet=history_sheet />
            </div>
            {glance_room(wide)}
        </div>
        // At the transcript's right edge, not the column's.
        {move || find_open.get().then(|| view! {
            <div class=format!("pointer-events-none absolute inset-x-0 top-0 z-30 {READING_ROW}")>
                <div class=format!("relative {READING} [&>*]:pointer-events-auto")>
                    <FindBar session=id_stored.get_value() initial=find_q.clone() open=find_open force_open root=find_root.clone() />
                </div>
                {glance_room(wide)}
            </div>
        })}
        // Only up and down: what's wider (code, a table) scrolls within itself.
        <ScrollBox node_ref=scroller follow=stick class="overflow-x-hidden" on_scroll=Callback::new(move |()| {
            if let Some(el) = scroller.get_untracked() {
                far.set(el.scroll_height() - el.scroll_top() - el.client_height() > el.client_height());
                if !stick.get_untracked() {
                    reading.set_value(first_visible_row(&el));
                }
            }
        })>
        // The transcript at its reading width and, when the session is wide,
        // the glance beside it, the two centred together; the glance stays
        // in sight as the transcript scrolls.
        <div class=format!("relative {READING_ROW} items-start overflow-clip")>
        // Native scrollbars must also clear the coarse-pointer target's 8px halo.
        <div class=format!("relative {READING} px-4 pr-8 md:pr-6 pb-8 pt-4") data-follow-content="true">
            <Show when=move || feed.stream_failed.get()>
                <p class="mb-3 text-sm text-muted" role="status">"Session stream disconnected. Reconnecting…"</p>
            </Show>
            // Its catch-up, where the glance isn't a column: a pill that
            // stays at the top as the transcript scrolls.
            {move || card_open.get().filter(|_| !wide.get()).map(|steps| view! {
                <div class="pointer-events-none sticky top-2 z-20 mb-3 flex justify-center">
                    <button class="pointer-events-auto rounded-full border border-sky-300 bg-sky-50/95 px-3 py-1 text-xs font-medium text-sky-800 shadow-md hover:bg-sky-100 dark:border-sky-800 dark:bg-sky-950/95 dark:text-sky-200 dark:hover:bg-sky-900"
                        title="What it did since you looked"
                        on:click=move |ev| if crate::util::phone() { catch_sheet.set(true) } else { catch_at.set(Some(below(&ev, 384.0))) }>
                        {format!("Catch up · {steps} new")}
                    </button>
                </div>
            })}
            {move || liveness_loss.get().map(|cause| view! { <ErrorBox message=format!("Work lost: {cause}") /> })}
            <Suspense fallback=|| ()>
                {move || detail.get().map(|r| match r {
                    Err(e) => view! { <ErrorBox message=e /> }.into_any(),
                    Ok(d) => {
                        let s = d.session.clone();
                        let on = s.clone();
                        let online = move || live.workers.with(|ws| !worker_offline(&on, ws));
                        view! {
                            {s.error.clone().map(|e| view! { <ErrorBox message=format!("The session failed to start: {e}") /> })}
                            {move || (!online() && liveness_loss.with(Option::is_none) && (status.get() == SessionStatus::Running || !queued.with(Vec::is_empty))).then(|| view! {
                                <p class="mb-3 rounded-md border border-amber-300 bg-amber-50 px-3 py-2 text-sm text-amber-800 dark:border-amber-900 dark:bg-amber-950 dark:text-amber-200">
                                    "The worker is offline. A running turn continues there and syncs back; queued messages are delivered when it reconnects."
                                </p>
                            })}
                            {s.parent_id.clone().map(|p| if s.parent_call_id.is_some() {
                                view! { <Lineage session=d.session.clone() /> }.into_any()
                            } else {
                                view! { <p class="mb-3 text-sm text-muted">"Side chat · branched from "<Go to=View::session(p) class="underline">"its parent session"</Go></p> }.into_any()
                            })}
                        }.into_any()
                    }
                })}
            </Suspense>
            {move || detail.get().and_then(Result::ok).map(|d| view! {
                <Transcript session=d.session feed running=Signal::derive(running) timeline chrome=chrome />
            })}
        </div>
        <Show when=move || glance_present.get()>
            <aside class=format!("c6-pane c6-presence sticky top-0 max-h-[calc(100dvh-8rem)] overflow-y-auto pb-4 pt-4 {GLANCE_COLUMN}")
                data-open=move || wide.get().to_string() inert=move || !wide.get()
                style=move || if wide.get() { "" } else { "position:absolute;right:0" }>
                <div node_ref=catchup_size>
                <crate::catchup::CatchupBody session=id_stored.get_value() jump caps=true
                    class="mb-2 border-b border-zinc-200 px-1.5 pb-3 dark:border-zinc-800" />
                </div>
                <SessionOverview chrome wide=true visible=Signal::derive(move || wide.get()) on_done=move |()| () />
            </aside>
        </Show>
        </div>
        // Scrolled up a screen or more: back to the end in one click, with
        // what came in meanwhile counted. It stays at the box's lower edge.
        {move || far.get().then(|| {
            let fresh = events.with(|evs| evs.len()).saturating_sub(left_at.get());
            view! {
                <div class=format!("pointer-events-none sticky bottom-3 {READING_ROW}")>
                    <div class=format!("flex justify-center px-4 {READING}")>
                    <button class="pointer-events-auto rounded-full border border-zinc-300 bg-white/95 px-3 py-1 text-xs font-medium shadow-md hover:bg-zinc-100 dark:border-zinc-700 dark:bg-zinc-900/95 dark:hover:bg-zinc-800"
                        title="To the latest (End)"
                        on:click=move |_| go_latest.run(())>
                        {if fresh > 0 { format!("{fresh} newer") } else { "Latest".to_owned() }}" "{icon(Icon::ArrowDownToLine, Size::S14)}
                    </button>
                    </div>
                    {glance_room(wide)}
                </div>
            }
        })}
        </ScrollBox>
        </div>
            <div class="hidden md:contents"><SubagentWaiting chrome /></div>
            <PhoneStatus chrome streaming=feed.streaming latest=Signal::derive(move || feed.to.get().is_none()) />
            <Show when=move || own_session.with(Option::is_some) fallback=|| view! { <p class="px-3 py-2 text-xs text-muted">"Loading session…"</p> }>
            {move || {
                // Only what decides the composer's shape. Rebuilding it on
                // every session update remounts the panel and the composer,
                // which resets the panel's scroll and moves the transcript.
                let shape = composer_shape.get();
                let (observed, subagent, no_claude_code, ask) = shape.unwrap_or_default();
                // Claude Code's own subagents take no messages.
                if observed {
                    return view! { <div class="relative"><SuggestionChip list=decision_list feed running=Signal::derive(running) session=id_stored.get_value() /></div> }.into_any();
                }
                // A subagent's reply box can wake the agent that started it.
                let wake = subagent.then(|| RwSignal::new(false));
                let files = Signal::derive(move || {
                    // @-completion lists the worker's files: not for SSH sessions.
                    let s = detail.get().and_then(|d| d.ok())?.session;
                    let cwd = started.get()?.cwd;
                    s.ssh.is_none().then_some((s.worker_id.to_string(), cwd))
                });
                match wake {
                    Some(w) => view! {
                        <Composer id=id_stored.get_value() suggestions=decision_list feed running=Signal::derive(running) disabled=Signal::derive(move || status.get() == SessionStatus::Failed) archived incognito=incognito.get() error files wake=w recovery=feed.composer />
                    }.into_any(),
                    None => {
                        let row = shape.and_then(|_| detail.get_untracked().and_then(|d| d.ok()).map(|d| d.session));
                        let subagents = row.map(|s| {
                            let start = (s.subagent_connection_id, s.subagent_model, s.subagent_effort);
                            (SubagentChoice::follow(events, start), own_session)
                        });
                        view! {
                            <Composer id=id_stored.get_value() suggestions=decision_list feed running=Signal::derive(running) disabled=Signal::derive(move || status.get() == SessionStatus::Failed) archived error model=choice files subagents=subagents no_claude_code ask recovery=feed.composer header_model=model_disclosure
                                top_level=top_level.get() incognito=incognito.get() />
                        }.into_any()
                    }
                }
            }}
            </Show>
        </div>
        <SessionPopover at=glance_at class="w-80" tile=col keep=Signal::derive(move || output_return_popover.with(Option::is_some))>
            <SessionOverview chrome visible=Signal::derive(move || glance_at.with(Option::is_some)) on_done=move |()| glance_at.set(None) />
        </SessionPopover>
        <Show when=move || sheet_present.get() || output_return_sheet.get()>
            <leptos::portal::Portal>
                <BottomSheet open=sheet label="Session" close_icon=false panel=sheet_panel><SessionOverview chrome phone=true visible=Signal::derive(move || sheet.get()) on_done=move |()| sheet.set(false) /></BottomSheet>
            </leptos::portal::Portal>
        </Show>
        <SessionPopover at=catch_at class="w-[min(24rem,calc(100vw-1rem))] p-3">
            <div node_ref=catch_pop_size>
            <crate::catchup::CatchupBody session=id_stored.get_value() jump on_done=move |()| catch_at.set(None) />
            </div>
        </SessionPopover>
        <Show when=move || catch_present.get()>
            <leptos::portal::Portal>
            <BottomSheet open=catch_sheet label="Catch up">
                <div node_ref=catch_sheet_size>
                    <crate::catchup::CatchupBody session=id_stored.get_value() jump on_done=move |()| catch_sheet.set(false) />
                </div>
            </BottomSheet>
            </leptos::portal::Portal>
        </Show>
        <Show when=move || history_present.get()>
            <leptos::portal::Portal>
                <BottomSheet open=history_sheet label="Your prompts" panel=history_panel>
                    <crate::session_history::PromptList history on_go=move |()| history_sheet.set(false) />
                </BottomSheet>
            </leptos::portal::Portal>
        </Show>
        </div>
    }
}

/// The transcript's reading column (and what lines up with it: the message
/// box, the find bar): at most 56rem, centred.
/// Wider in focus mode, where the tile has the screen.
const READING: &str = "w-full min-w-0 max-w-4xl focus-mode:max-w-7xl";
/// A row centring the reading column and, when the glance is beside it,
/// the gap and the glance (or the room they take), as one group.
const READING_ROW: &str = "flex justify-center gap-6";

/// How wide the session's column must be for the glance to be a column
/// beside the transcript: the reading column (896px), the gap (24px), the
/// glance and a 16px margin on either side.
const GLANCE_COLUMN_MIN: i32 = 896 + 24 + GLANCE_WIDTH as i32 + 2 * 16;

/// The glance as a column: 288px where it starts, growing to 380px with
/// what the session's column has left after the reading column (56rem),
/// the gap (1.5rem) and the margins (1rem each): 100% − 59.5rem.
const GLANCE_COLUMN: &str = "w-[clamp(18rem,calc(100%_-_59.5rem),23.75rem)] shrink-0";

/// Where the glance is beside the transcript: the room it and the gap
/// take, so what lines up with the transcript keeps its left edge.
fn glance_room(beside: RwSignal<bool>) -> impl IntoView {
    move || beside.get().then(|| view! { <div class=GLANCE_COLUMN aria-hidden="true"></div> })
}

/// The glance is beside the transcript (for the message box, to line up
/// with it).
#[derive(Clone, Copy)]
struct GlanceBeside(RwSignal<bool>);

/// Keeps `wide` saying whether the element is wide enough for the glance
/// beside it, as it resizes (its tile, a pane beside it, the window).
fn watch_width(el: NodeRef<leptos::html::Div>, wide: RwSignal<bool>) {
    type ResizeWatch = (web_sys::ResizeObserver, wasm_bindgen::closure::Closure<dyn Fn(js_sys::Array)>);
    let observer = StoredValue::new_local(None::<ResizeWatch>);
    Effect::new(move || {
        let Some(node) = el.get() else { return };
        // One at a time: an element drawn anew isn't watched twice.
        observer.update_value(|o| {
            if let Some((ro, _)) = o.take() {
                ro.disconnect();
            }
        });
        let measure = wasm_bindgen::closure::Closure::<dyn Fn(js_sys::Array)>::new(move |_: js_sys::Array| {
            // A last resize may come after the pane has gone; hidden (a
            // phone's other pane), it keeps what it was.
            if let Some(n) = el.try_get_untracked().flatten()
                && n.client_width() > 0
            {
                let w = n.client_width() >= GLANCE_COLUMN_MIN;
                if wide.try_get_untracked() != Some(w) {
                    wide.set(w);
                }
            }
        });
        if let Ok(obs) = web_sys::ResizeObserver::new(wasm_bindgen::JsCast::unchecked_ref(measure.as_ref())) {
            obs.observe(&node);
            observer.set_value(Some((obs, measure)));
        }
    });
    on_cleanup(move || {
        observer.update_value(|o| {
            if let Some((ro, _)) = o.take() {
                ro.disconnect();
            }
        });
    });
}

/// Where a session works, from its first event: its folder (its worktree,
/// if it has one), the worktree's branch, and the repository it's of.
#[derive(Clone, PartialEq)]
pub(crate) struct Started {
    pub(crate) cwd: String,
    pub(crate) branch: String,
    pub(crate) repo: String,
}

#[derive(Clone, Copy)]
struct ChipDisclosure {
    toggle: Callback<()>,
    open: RwSignal<bool>,
    pop: StoredValue<String>,
    dialog: bool,
}

/// What a session pane offers its tile's bar (its panes, what runs in it,
/// its context ring and its ⋯), and its glance.
#[derive(Clone, Copy)]
pub struct SessionChrome {
    /// Which pane registered it (a pane's view can be replaced in place).
    pub(crate) token: u64,
    owner: StoredValue<WeakOwner>,
    pub(crate) id: StoredValue<String>,
    pub(crate) detail: LocalResource<Result<c6_api::SessionDetail, String>>,
    find_open: RwSignal<bool>,
    like_this: Callback<()>,
    as_template: Callback<()>,
    pub(crate) col: Option<ColumnCtx>,
    pub(crate) events: RwSignal<Vec<Event>>,
    queued: RwSignal<Vec<QueuedInput>>,
    notices: RwSignal<Option<Vec<Event>>>,
    recovery: RwSignal<Option<SessionRecovery>>,
    loss: Memo<Option<String>>,
    notice_current: Signal<bool>,
    /// The first event its transcript shows (see [`Feed::from`]).
    from: RwSignal<u64>,
    /// Whether this event window includes the latest turn.
    latest: Signal<bool>,
    pub(crate) usage: Memo<UsageStats>,
    pub(crate) started: Memo<Option<Started>>,
    pub(crate) model_label: Memo<String>,
    model_disclosure: RwSignal<Option<ChipDisclosure>>,
    /// The connection it uses now.
    pub(crate) connection: Signal<String>,
    pub(crate) git: LocalResource<Option<(usize, String)>>,
    pub(crate) subagents: SubagentTree,
    /// One job history shared by every surface in the pane.
    pub(crate) jobs: Memo<Vec<crate::tasks::Job>>,
    /// One background-job count shared by the pane's status consumers.
    background: Memo<usize>,
    /// A turn is running.
    pub(crate) running: Signal<bool>,
    /// Its decisions/cards and approvals/questions throughout its subagents.
    pub(crate) waiting: Memo<Vec<Waiting>>,
    decision_list: crate::decisions::SessionDecisionList,
    /// Its pane's root, where its transcript's events are found.
    root: StoredValue<String>,
    /// The glance is a column beside the transcript.
    wide: RwSignal<bool>,
    /// The glance as a popover, while open.
    glance_at: RwSignal<Option<(f64, f64)>>,
    /// The glance as a phone's bottom sheet, while open.
    sheet: RwSignal<bool>,
    /// A wide status-link click returns the overview to its live list.
    reveal_background: RwSignal<u64>,
    pub(crate) output_return_sheet: RwSignal<bool>,
    pub(crate) output_return_popover: RwSignal<Option<(f64, f64)>>,
    /// The session's details dialog is open.
    details: RwSignal<bool>,
    inspect: RwSignal<bool>,
    /// Whether it shows a catch-up card and folds its finished turns (None
    /// until read).
    view_settings: RwSignal<Option<c6_api::SessionViewSettings>>,
    /// Its turns (the glance's outline), and which finished turns fold.
    pub(crate) timeline: crate::timeline::Timeline,
    pub(crate) history: crate::session_history::History,
    /// To an event in the transcript: loaded back to it, its turn open.
    reach_to: Callback<u64>,
    pub(crate) go_latest: Callback<()>,
    navigation: RwSignal<u64>,
}

impl SessionChrome {
    /// The bar is outside the transcript's owner. Stop its borrowed render
    /// effects synchronously when the transcript goes, before its arena is
    /// disposed; the keyed bar removes their DOM on its next reactive turn.
    pub(crate) fn borrow<T: IntoView>(self, view: impl FnOnce() -> T) -> impl IntoView {
        let transcript = self.owner.get_value().upgrade().expect("registered session owner");
        let owner = borrowed_chrome_owner(&transcript);
        let view = owner.with(view);
        leptos::tachys::reactive_graph::OwnedView::new_with_owner(view.into_view(), owner)
    }

    fn next_token() -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn background_stale(&self) -> bool {
        let live = api::live();
        let detail = self.detail.get().and_then(Result::ok);
        live.workers.with(|workers| crate::tasks::stop_unavailable(live.connected.get(), detail.as_ref().map(|d| &d.session), workers))
    }

    /// It works over SSH: no Changes or Files (the worker can't look at
    /// that machine's files).
    fn ssh(&self) -> bool {
        self.detail.get().and_then(Result::ok).is_some_and(|d| d.session.ssh.is_some())
    }

    /// Whether its pane is on screen (tracked, from the layout).
    fn pane_open(&self, pane: Pane) -> bool {
        // A layout change can queue this header effect just before the
        // transcript owner is replaced. It is no longer an open pane then.
        let Some(id) = self.id.try_get_value() else { return false };
        self.col.is_some_and(|c| crate::panes::shown(c.ws, pane, &id).is_some_and(|(_, _, on)| on))
    }

    /// Its pane opened, or closed if it's open; ⌘/Ctrl-click: in a new tile.
    fn toggle_pane(&self, pane: Pane, ev: &web_sys::MouseEvent) {
        if let Some(c) = self.col {
            crate::panes::toggle(c, pane, &self.id.get_value(), ev.meta_key() || ev.ctrl_key());
        }
    }

    /// Its pane opened, unless it is already.
    fn show_pane(&self, pane: Pane, ev: &web_sys::MouseEvent) {
        if let Some(c) = self.col {
            crate::panes::show(c, pane, &self.id.get_value(), ev.meta_key() || ev.ctrl_key());
        }
    }

    fn ring_id(&self) -> String {
        format!("ring-{}", self.token)
    }

    /// Opens or closes the glance where it isn't a column: under `anchor`
    /// (by default the context ring), its right edge with the anchor's, or
    /// on a phone as a sheet from the bottom.
    fn toggle_glance(&self, anchor: Option<web_sys::Element>) {
        if self.wide.get_untracked() && !crate::util::phone() {
            self.reveal_background.update(|n| *n += 1);
            return;
        }
        if self.glance_at.get_untracked().is_some() || self.sheet.get_untracked() {
            return self.close_glance();
        }
        if crate::util::phone() {
            self.focus_ring();
            return self.sheet.set(true);
        }
        let rect = anchor.or_else(|| document().get_element_by_id(&self.ring_id())).map(|el| el.get_bounding_client_rect());
        self.glance_at.set(Some(match rect {
            Some(r) => ((r.right() - GLANCE_WIDTH).max(8.0), r.bottom() + 4.0),
            None => (8.0, 48.0),
        }));
    }

    fn close_glance(&self) {
        self.glance_at.set(None);
        self.sheet.set(false);
    }

    /// Safari does not focus tapped buttons. Give modal dismissal a stable
    /// opener, including when Outputs Back reopens the retained sheet.
    fn focus_ring(&self) {
        if let Some(el) =
            document().get_element_by_id(&self.ring_id()).and_then(|el| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(el).ok())
        {
            let options = web_sys::FocusOptions::new();
            options.set_prevent_scroll(true);
            let _ = el.focus_with_options(&options);
        }
    }

    /// Preserve the Details drill-in while its existing Outputs pane is in
    /// front. The pane's Back restores this body, not a fresh landing view.
    pub(crate) fn remember_output_return(&self) {
        self.output_return_sheet.set(self.sheet.get_untracked());
        self.output_return_popover.set(self.glance_at.get_untracked());
    }

    /// Goes to the answerable card: here, in a drawn subagent thread, or
    /// in its own session if that thread isn't drawn.
    pub(crate) fn go_waiting(&self, waiting: Waiting) {
        match waiting.target {
            WaitingTarget::Decision(id) => {
                self.go_latest.run(());
                self.decision_list.open.set(true);
                reveal_when_rendered(self.root.get_value(), crate::decisions::card_id(id), "[]".into(), self.navigation);
            }
            WaitingTarget::Call { session, call, seq } => {
                let anchor = waiting_card_id(&session, &call);
                let view = View::Session {
                    id: session.clone(),
                    target: Some(Target { anchor: Some(anchor.clone()), at: seq, ..Default::default() }),
                };
                let col = self.col;
                let elsewhere = move || {
                    if let Some(c) = col {
                        c.open(view, crate::workspace::How::Beside);
                    }
                };
                if session == self.id.get_value() {
                    if let Some(seq) = seq {
                        self.timeline.pin(seq);
                    }
                    reveal_or(self.root.get_value(), vec![anchor], self.navigation, elsewhere);
                } else {
                    self.subagents.go_to(session, Some(anchor), elsewhere);
                }
            }
        }
    }

    /// Goes to a turn in the transcript (loaded back to it, if it starts
    /// before what's loaded), and flashes it: its row while finished turns
    /// fold (opened), else its first message, or its first reply when
    /// nothing was said.
    pub(crate) fn go_turn(&self, t: &c6_api::TimelineTurn) {
        let (id, start, finished) = (self.id.get_value(), t.start_seq, t.end_seq > 0);
        let end = if finished { t.end_seq } else { u64::MAX };
        self.reach_to.run(start);
        let (events, from, timeline) = (self.events, self.from, self.timeline);
        // Its row first (a turn that was rewound has none).
        let row = (finished && timeline.fold.get_untracked()).then(|| format!("{id}-t{start}"));
        reveal_picked(
            self.root.get_value(),
            move || {
                // Not until it's loaded back to its start.
                if from.try_get_untracked().is_none_or(|f| f > start) {
                    return Vec::new();
                }
                let first = events.try_with_untracked(|evs| {
                    let these = &evs[evs.partition_point(|e| e.seq < start)..evs.partition_point(|e| e.seq <= end)];
                    these.iter().find(|e| matches!(e.kind, EventKind::User { .. } | EventKind::Assistant { .. })).map(|e| e.seq)
                });
                row.clone().into_iter().chain(first.flatten().map(|seq| format!("{id}-e{seq}"))).collect()
            },
            self.navigation,
        );
    }
}

fn borrowed_chrome_owner(transcript: &Owner) -> Owner {
    let owner = Owner::new();
    let borrowed = owner.downgrade();
    transcript.with(|| {
        on_cleanup(move || {
            if let Some(owner) = borrowed.upgrade() {
                owner.pause();
            }
        })
    });
    owner
}

/// A text box to give a session a new name: Enter saves, Escape (or the
/// Cancel button) leaves it as it was. `on_done` runs after either.
/// Suggest fills it with a name a model makes from how the session
/// started, to start from.
#[component]
pub fn RenameForm(session: String, title: String, #[prop(into)] on_done: Callback<()>) -> impl IntoView {
    let id = StoredValue::new(session);
    let draft = RwSignal::new(title.clone());
    let error = RwSignal::new(None::<String>);
    let suggesting = RwSignal::new(false);
    let input = NodeRef::<leptos::html::Input>::new();
    let suggest = move |_| {
        suggesting.set(true);
        error.set(None);
        spawn_local(async move {
            let got = api::suggest_name(id.get_value()).await;
            let _ = suggesting.try_set(false);
            match got {
                Ok(name) => {
                    let _ = draft.try_set(name);
                    if let Some(el) = input.get_untracked() {
                        let _ = el.focus();
                        el.select();
                    }
                }
                Err(e) => {
                    let _ = error.try_set(Some(e));
                }
            }
        });
    };
    let save = Callback::new(move |()| {
        let name = draft.get_untracked().trim().to_owned();
        if name.is_empty() || name == title.trim() {
            return on_done.run(());
        }
        spawn_local(async move {
            match api::rename(id.get_value(), name).await {
                Ok(()) => on_done.run(()),
                Err(e) => error.set(Some(e)),
            }
        });
    });
    view! {
        <div class="space-y-1" on:click=|ev| ev.stop_propagation()>
            <div class="flex items-center gap-1.5">
                <input node_ref=input class=format!("{INPUT} min-w-0 flex-1 py-1") prop:value=move || draft.get() autofocus maxlength="120" placeholder="Session name"
                    on:input=move |ev| draft.set(event_target_value(&ev))
                    on:keydown=move |ev| match ev.key().as_str() {
                        "Enter" => save.run(()),
                        "Escape" => { ev.stop_propagation(); on_done.run(()) }
                        _ => {}
                    } />
                <button class=format!("{BUTTON} py-1 text-xs") on:click=move |_| save.run(())>"Save"</button>
                <button class=format!("{BUTTON_QUIET} py-1 text-xs text-muted") on:click=move |_| on_done.run(())>"Cancel"</button>
            </div>
            <button class=format!("{BUTTON_QUIET} flex items-center gap-1 px-1.5 py-1 text-xs text-muted") disabled=move || suggesting.get() on:click=suggest>
                {crate::icons::sparkles()}{move || if suggesting.get() { "Suggesting…" } else { "Suggest" }}
            </button>
            {move || error.get().map(|e| view! { <p class="text-[11px] text-red-600">{e}</p> })}
        </div>
    }
}

/// The tile bar's ⋯ for a session: what you can do with it. `on_rename`
/// opens the tile's rename box; `on_done` closes the menu, after any
/// choice.
#[component]
pub fn SessionMenu(chrome: SessionChrome, #[prop(into)] on_rename: Callback<()>, #[prop(into)] on_done: Callback<()>) -> impl IntoView {
    let SessionChrome { id, detail, find_open, like_this, as_template, details, view_settings, .. } = chrome;
    let live = api::live();
    let session = move || live.session(&id.get_value()).or_else(|| detail.get().and_then(Result::ok).map(|d| d.session));
    let archive_error = RwSignal::new(None::<String>);
    let archiver = crate::session_archive::SessionArchive::get();
    let ws = crate::workspace::use_workspace();
    let ordinary = move || session().is_some_and(|s| !s.incognito);
    // Its catch-up card and folding its finished turns, on or off (kept on
    // the head). The switch moves once the head has it.
    let cards = crate::catchup::cards();
    let set_view = move |change: fn(&mut c6_api::SessionViewSettings, bool), on: bool| {
        let Some(mut v) = view_settings.get_untracked() else { return };
        change(&mut v, on);
        let id = id.get_value();
        spawn_local(async move {
            if api::set_session_view(id.clone(), v.clone()).await.is_err() {
                return;
            }
            if !v.catchup
                && let Some(c) = cards
            {
                c.update(|m| {
                    m.remove(&id);
                });
            }
            let _ = view_settings.try_set(Some(v));
        });
    };
    let flag = move |f: fn(&c6_api::SessionViewSettings) -> bool| Signal::derive(move || view_settings.with(|v| v.as_ref().is_some_and(f)));
    // Your own sessions are renamed; subagents and observed ones aren't.
    let renamable = move || session().is_some_and(|s| !s.incognito && s.parent_id.is_none() && !s.observed);
    let seeds = move || session().is_some_and(|s| !s.incognito && !s.observed && s.instance.is_empty());
    view! {
        <div class="flex flex-col">
            <Show when=renamable>
                <button class=MENU_ITEM on:click=move |_| { on_rename.run(()); on_done.run(()) }>
                    "Rename…"<span class=MENU_HINT>"double-click the title"</span>
                </button>
            </Show>
            <button class=MENU_ITEM on:click=move |_| {
                find_open.set(true);
                on_done.run(());
            }>"Find in session"<span class="ml-auto"><crate::components::Kbd text="⌘F" /></span></button>
            <div class=MENU_RULE></div>
            <div class="hidden flex-col md:flex md:@min-[30rem]/tile:hidden">
                <button class=MENU_ITEM disabled=move || chrome.ssh() on:click=move |ev| { chrome.toggle_pane(Pane::Changes, &ev); on_done.run(()); }>{crate::icons::file_diff()}"Changes"</button>
                <button class=MENU_ITEM on:click=move |ev| { chrome.toggle_pane(Pane::Terminal, &ev); on_done.run(()); }>{crate::icons::square_terminal()}"Terminal"</button>
            </div>
            <Show when=move || !chrome.ssh()>
                <button class=MENU_ITEM title="Its folder, beside the transcript (⌘-click: a new tile)"
                    on:click=move |ev| { chrome.show_pane(Pane::Files, &ev); on_done.run(()) }>
                    {crate::icons::folder()}"Files"
                </button>
            </Show>
            <button class=MENU_ITEM on:click=move |_| { details.set(true); on_done.run(()) }>
                "Session details…"<span class=MENU_HINT>"usage, config"</span>
            </button>
            <Show when=ordinary>
                <button class=MENU_ITEM on:click=move |_| { chrome.inspect.set(true); on_done.run(()) }>"Inspect context"</button>
                <button class=MENU_ITEM on:click=move |_| {
                    let session=id.get_value();
                    spawn_local(async move { match crate::api::apply_prompts(Some(session)).await {
                        Ok(())=>on_done.run(()), Err(e)=>archive_error.set(Some(e)),
                    }});
                }>"Apply now — prompts"</button>
            </Show>
            <Show when=ordinary>
                <crate::details::CopySession session=id.get_value() />
                <crate::details::CopySession session=id.get_value() link=true />
            </Show>
            <Show when=seeds>
                <div class=MENU_RULE></div>
                <button class=MENU_ITEM
                    title="Start a new, empty session with this one's worker, folder, model and labels (you can change them first)"
                    on:click=move |_| { like_this.run(()); on_done.run(()) }>"New like this…"</button>
                <button class=MENU_ITEM
                    title="Save this session's worker, folder, model and labels as a template, which agents can start as a remote subagent"
                    on:click=move |_| { as_template.run(()); on_done.run(()) }>"Save as template…"</button>
            </Show>
            <Show when=move || ordinary() && view_settings.with(Option::is_some)>
                <div class=MENU_RULE></div>
                <Switch on=flag(|v| v.catchup) label="Catch-up" hint="a card when you come back"
                    on_change=move |on| set_view(|v, on| v.catchup = on, on) />
                {crate::timeline::SHOWN.then(|| view! {
                    <Switch on=flag(|v| v.fold) label="Fold finished turns" hint="one row per finished turn"
                        on_change=move |on| set_view(|v, on| v.fold = on, on) />
                })}
            </Show>
            <Show when=move || session().is_some_and(|s| s.is_user_session() && s.incognito)>
                <button class=format!("{MENU_ITEM} text-red-600 dark:text-red-400") on:click=move |_| {
                    ws.erase_incognito(id.get_value());
                    on_done.run(());
                }>"Close and erase"</button>
            </Show>
            <Show when=move || session().is_some_and(|s| s.is_user_session() && !s.incognito)>
                <div class=MENU_RULE></div>
                {move || archive_error.get().map(|message| view! { <ErrorBox message /> })}
                <button class=format!("{MENU_ITEM} text-red-600 dark:text-red-400") title="Archive or unarchive the session without closing this tile" on:click=move |_| {
                    let archived = session().is_some_and(|s| s.archived);
                    let sid = id.get_value();
                    if !archived {
                        archiver.start(sid);
                        on_done.run(());
                        return;
                    }
                    spawn_local(async move {
                        match api::set_archived(sid.clone(), false).await {
                            Ok(()) => {
                                if let Ok(d) = api::session(sid).await { live.remember_session(d.session); }
                                on_done.try_run(());
                            }
                            Err(e) => archive_error.set(Some(e)),
                        }
                    });
                }>{move || if session().is_some_and(|s| s.archived) { "Unarchive" } else { "Archive" }}</button>
            </Show>
        </div>
    }
}

/// Context and state are independent inputs to the shared phone/desktop ring.
/// The phone's separate prompt status row remains independent too.
impl SessionChrome {
    fn ring_state(&self) -> crate::session_ring::AgentState {
        use crate::session_ring::AgentState;
        let live = api::live();
        let session = live
            .sessions
            .with(|ss| ss.iter().find(|s| s.id == self.id.get_value()).cloned())
            .or_else(|| self.detail.get().and_then(Result::ok).map(|d| d.session));
        if session.as_ref().is_some_and(|s| s.liveness_loss.is_some()) {
            AgentState::Failed
        } else if !self.waiting.with(Vec::is_empty) || session.as_ref().is_some_and(|s| s.needs_you()) {
            AgentState::Waiting
        } else if !self.running.get()
            && (session.as_ref().is_some_and(|s| s.status == SessionStatus::Failed)
                || self
                    .events
                    .with(|evs| last_turn_failure(if self.latest.get() { evs } else { &[] }, session.as_ref().and_then(|s| s.end_reason)))
                    .is_some())
        {
            AgentState::Failed
        } else if self.running.get()
            || session.as_ref().is_some_and(|s| matches!(s.display_status(), SessionStatus::Starting | SessionStatus::Running))
        {
            AgentState::Working
        } else {
            AgentState::Idle
        }
    }

    fn context_percent(&self) -> Option<u64> {
        self.usage.with(|u| u.context.and_then(|used| used.saturating_mul(100).checked_div(u.context_window)))
    }

    fn ring_description(&self) -> String {
        crate::session_ring::description(self.ring_state(), self.context_percent(), phone_background_count(*self))
    }
}

/// One ring route to the session sheet, followed by fixed desktop pane slots.
#[component]
pub fn SessionControls(chrome: SessionChrome) -> impl IntoView {
    let changed = move || chrome.git.get().flatten().map(|g| g.0).filter(|n| *n > 0);
    let glance_open = move || chrome.wide.get() || chrome.glance_at.get().is_some() || chrome.sheet.get();
    view! {
        <SessionWaiting chrome />
        <button id=chrome.ring_id() class=SESSION_SLOT
            aria-label=move || format!("{} Open session sheet", chrome.ring_description())
            title=move || format!("{} Open session sheet (⌘I)", chrome.ring_description())
            aria-haspopup="dialog" aria-expanded=move || glance_open().to_string()
            on:click=move |ev| chrome.toggle_glance(ev.current_target().and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok()))>
            <crate::session_ring::SessionRing state=Signal::derive(move || chrome.ring_state())
                context=Signal::derive(move || chrome.context_percent()) background=Signal::derive(move || phone_background_count(chrome)) />
        </button>
        <div class="hidden shrink-0 items-center md:@min-[30rem]/tile:flex">
            <button class=move || format!("{} md:pointer-fine:min-w-(--tile-bar-slot) md:pointer-fine:w-auto md:pointer-fine:px-1 {}", SESSION_SLOT, if chrome.pane_open(Pane::Changes) { "bg-zinc-200 dark:bg-zinc-700" } else { "" })
                aria-label="Changes" disabled=move || chrome.ssh() aria-pressed=move || chrome.pane_open(Pane::Changes).to_string()
                title=move || changed().map_or_else(|| "Changes (⌘-click: a new tile)".to_owned(), |n| format!("Changes: {n} files (⌘-click: a new tile)"))
                on:click=move |ev| chrome.toggle_pane(Pane::Changes, &ev)>
                {crate::icons::file_diff()}
                <Show when=move || changed().is_some()>
                    <span class="text-[10px] leading-none tabular-nums"><crate::util::MotionCount value=Signal::derive(move || changed().unwrap_or(0)) /></span>
                </Show>
            </button>
            <button class=move || format!("{} {}", SESSION_SLOT, if chrome.pane_open(Pane::Terminal) { "bg-zinc-200 dark:bg-zinc-700" } else { "" })
                aria-label="Terminal" title="Terminal (⌘-click: a new tile)" aria-pressed=move || chrome.pane_open(Pane::Terminal).to_string()
                on:click=move |ev| chrome.toggle_pane(Pane::Terminal, &ev)>{crate::icons::square_terminal()}</button>
        </div>
    }
}

/// Display worker evidence, not a second client-side task/wake tracker.
fn session_waiting_text(waiting_on: &str, keep_warm_next_ms: Option<i64>, now: i64) -> Option<String> {
    let waiting = match waiting_on {
        "background" => Some("waiting on background"),
        "schedule" => Some("waiting on schedule"),
        "user" => Some("waiting on you"),
        "nothing" => Some("waiting on nothing"),
        _ => None,
    };
    let warm = keep_warm_next_ms.filter(|at| *at > 0).map(|at| {
        let remaining = at.saturating_sub(now).max(0);
        let next = if remaining == 0 {
            "due now".into()
        } else if remaining < 60_000 {
            "in less than a minute".into()
        } else {
            format!("in {} min", remaining / 60_000 + i64::from(remaining % 60_000 != 0))
        };
        format!("keeping cache warm · next {next}")
    });
    match (waiting, warm) {
        // Nothing is an idle state, not an extra dependency to emphasize.
        (Some(waiting), Some(warm)) if waiting_on != "nothing" => Some(format!("{waiting} · {warm}")),
        (_, Some(warm)) => Some(warm),
        (Some(waiting), None) => Some(waiting.into()),
        (None, None) => None,
    }
}

#[component]
fn SessionWaiting(chrome: SessionChrome) -> impl IntoView {
    let live = api::live();
    let now = RwSignal::new(now_ms());
    let ticker = set_interval_with_handle(move || now.set(now_ms()), std::time::Duration::from_secs(30)).ok();
    on_cleanup(move || {
        if let Some(t) = ticker {
            t.clear();
        }
    });
    move || {
        let session = live.session(&chrome.id.get_value()).or_else(|| chrome.detail.get().and_then(Result::ok).map(|d| d.session));
        let text = session.and_then(|s| session_waiting_text(&s.waiting_on, s.keep_warm_next_ms, now.get()));
        text.map(|text| view! {
            <span role="status" data-session-waiting="true" class="mx-1 min-w-0 max-w-[min(28rem,40vw)] truncate rounded-full bg-zinc-100 px-2 py-1 text-[11px] text-muted dark:bg-zinc-800" title=text.clone()>{text.clone()}</span>
        })
    }
}

pub(crate) const SESSION_SLOT: &str = crate::components::SESSION_BAR_BUTTON;

fn session_place(s: &Session, started: Option<&Started>) -> (String, String, Option<(String, String)>) {
    let worktree = started.filter(|st| !st.branch.is_empty());
    // Once Started is mirrored, the head records the worker's resolved cwd.
    // The worker's scratch directories end in these exact path components.
    let cwd = started.filter(|st| !st.cwd.is_empty()).map_or(s.cwd.as_str(), |st| st.cwd.as_str());
    if worktree.is_none() && !s.on_head && s.ssh.is_none() && (cwd.is_empty() || scratch_place(&s.id, cwd)) {
        return ("Scratch workspace".into(), cwd.to_owned(), None);
    }
    let folder = if let Some(wt) = worktree.filter(|wt| !wt.repo.is_empty()) {
        wt.repo.clone()
    } else if !s.cwd.is_empty() {
        s.cwd.clone()
    } else if s.ssh.is_some() {
        "~".to_owned()
    } else if cwd.is_empty() {
        "No folder".to_owned()
    } else {
        cwd.to_owned()
    };
    let label = folder.trim_end_matches('/').rsplit('/').next().filter(|p| !p.is_empty()).unwrap_or(&folder).to_owned();
    (label, folder, worktree.map(|st| (st.branch.clone(), st.cwd.clone())))
}

fn scratch_place(id: &str, path: &str) -> bool {
    std::path::Path::new(path).ends_with(std::path::Path::new("scratch").join(id))
}

#[component]
fn LocationChip(
    label: &'static str,
    value: String,
    title: String,
    #[prop(optional_no_strip)] action: Option<ChipDisclosure>,
) -> impl IntoView {
    const CHIP: &str = "inline-flex min-w-0 max-w-full items-center gap-1 rounded-md border border-zinc-200 px-1.5 py-0.5 text-xs text-soft dark:border-zinc-700";
    let contents = || view! { <span class="shrink-0 text-muted">{label}</span><span class="min-w-0 truncate">{value}</span> };
    match action {
        Some(m) => view! {
            <button type="button" class=format!("{CHIP} hover:bg-zinc-100 pointer-coarse:min-h-8 dark:hover:bg-zinc-800")
                title=title aria-haspopup=m.dialog.then_some("dialog") aria-expanded=move || m.open.try_get().unwrap_or(false).to_string() data-pop=m.pop.get_value()
                on:click=move |ev| { ev.stop_propagation(); m.toggle.run(()); }>
                {contents()}<span class="shrink-0 text-muted" aria-hidden="true">{crate::icons::chevron_down()}</span>
            </button>
        }
        .into_any(),
        None => view! { <span class=CHIP title=title>{contents()}</span> }.into_any(),
    }
}

fn placement_chip(
    label: &'static str,
    value: String,
    title: String,
    eligible: Memo<(bool, bool)>,
    placement: ChipDisclosure,
) -> impl IntoView {
    move || {
        let (same, other) = eligible.get();
        let action = (same || other).then_some(placement);
        view! { <LocationChip label value=value.clone() title=title.clone() action /> }
    }
}

/// Place changes use the placement dialog; the model uses the composer.
#[component]
pub(crate) fn SessionLocation(chrome: SessionChrome) -> impl IntoView {
    let live = api::live();
    let connections = crate::resources::connections();
    let place_open = RwSignal::new(false);
    let picking_folder = RwSignal::new(false);
    let id = chrome.id.get_value();
    let place_pop = StoredValue::new(format!("session-placement-{}", chrome.token));
    let placement = ChipDisclosure {
        open: place_open,
        pop: place_pop,
        dialog: true,
        toggle: Callback::new(move |()| {
            picking_folder.set(false);
            place_open.update(|o| *o = !*o);
        }),
    };
    let eligible = Memo::new(move |_| {
        let Some(d) = chrome.detail.get().and_then(Result::ok) else { return (false, false) };
        let s = live.session(&d.session.id).unwrap_or(d.session);
        if !chrome.latest.get() || !can_change_place(&s) || chrome.running.get() || chrome.background.get() != 0 {
            return (false, false);
        }
        let connection = chrome.connection.get();
        let connection = if connection.is_empty() { s.connection_id.as_str() } else { &connection };
        let own_loop =
            connections.get().and_then(Result::ok).is_some_and(|cs| cs.iter().any(|c| c.id == connection && c.kind != "claude_code"));
        let external_mcp = chrome.events.with(|events| events.first().is_some_and(|e| {
            matches!(&e.kind, EventKind::Started { tools, .. } if tools.iter().any(|t| t.starts_with("mcp__") && !t.starts_with("mcp__carbon6__")))
        }));
        live.workers.with(|workers| {
            workers.iter().find(|w| w.id == s.worker_id && w.status == c6_api::WorkerStatus::Online).map_or((false, false), |w| {
                (
                    own_loop && !external_mcp && w.capabilities.iter().any(|c| c == "same_worker_placement_v1"),
                    move_worker_ready(w, &s.realm),
                )
            })
        })
    });
    view! {
        {move || chrome.detail.get().and_then(Result::ok).map(|d| {
            let s = d.session;
            let worker = if s.on_head { "Head".to_owned() } else if d.worker_name.is_empty() { s.worker_id.to_string() } else { d.worker_name };
            let worker = match &s.ssh { Some(host) => format!("{worker} via SSH: {host}"), None => worker };
            let (folder, path, worktree) = session_place(&s, chrome.started.get().as_ref());
            let model_fallback = if s.model.is_empty() { "Default model".to_owned() } else { s.model };
            view! {
                <div class="flex min-w-0 shrink-0 flex-wrap items-center gap-1 border-b border-zinc-200 px-2 py-1 dark:border-zinc-800" role="group" aria-label="Session location">
                    {placement_chip(if s.on_head { "Runs on" } else { "Worker" }, worker.clone(), worker, eligible, placement)}
                    {placement_chip("Folder", folder, path, eligible, placement)}
                    {worktree.map(|(branch, path)| placement_chip("Worktree", branch, path, eligible, placement))}
                    {move || {
                        let current = chrome.model_label.get();
                        let value = if current.is_empty() { model_fallback.clone() } else { current };
                        let title = if chrome.model_disclosure.with(Option::is_some) { format!("Change model: {value}") } else { value.clone() };
                        view! { <LocationChip label="Model" value title action=chrome.model_disclosure.get() /> }
                    }}
                </div>
            }
        })}
        <PlacementDialog chrome id open=place_open picking=picking_folder eligible pop=place_pop />
    }
}

fn move_worker_ready(w: &c6_api::Worker, realm: &str) -> bool {
    w.status == c6_api::WorkerStatus::Online
        && w.role != "memex"
        && w.role != "head"
        && (w.realms.is_empty() || w.realms.iter().any(|r| r == realm))
        && w.capabilities.iter().any(|c| c == "session_move_v1")
}

fn move_target_ready(w: &c6_api::Worker, realm: &str) -> bool {
    // Older session_move_v1 destinations ignore the explicit cwd/worktree.
    // Keep in sync with c6_proto::SESSION_MOVE_TARGET_CAPABILITY.
    move_worker_ready(w, realm) && w.capabilities.iter().any(|c| c == "session_move_target_v1")
}

fn can_change_place(s: &Session) -> bool {
    s.status == SessionStatus::Idle
        && !s.incognito
        && !s.archived
        && !s.on_head
        && !s.observed
        && s.ssh.is_none()
        && s.parent_id.is_none()
        && s.parent_call_id.is_none()
        && s.root_id.is_none()
        && s.fork_seq.is_none()
        && s.remote_template.is_empty()
        && s.subagents_running == 0
        && s.side_chats_running == 0
        && s.tasks_running == 0
        && s.servers_running == 0
}

#[derive(Clone)]
enum PendingPlacement {
    Submitting,
    Awaiting(String),
    Moved,
}

impl PendingPlacement {
    fn busy(p: &Option<Self>) -> bool {
        matches!(p, Some(Self::Submitting | Self::Awaiting(_)))
    }
}

fn placement_outcome(command: &str, events: &[Event], queued: &[QueuedInput]) -> Option<Result<(), String>> {
    if events.iter().rev().any(|e| matches!(&e.kind, EventKind::PlaceChanged { command_id, .. } if command_id == command)) {
        return Some(Ok(()));
    }
    queued.iter().find(|q| q.command_id == command).and_then(|q| q.rejected.clone()).map(Err)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PlacementWorktree {
    #[default]
    None,
    Existing,
    New,
}

/// The complete destination, independent of browser hooks for state tests.
#[derive(Clone, Debug, Default)]
struct PlacementDraft {
    worker: String,
    cwd: String,
    worktree: PlacementWorktree,
    branch: String,
    clone: bool,
    copy_scratch: bool,
    candidates: api::PlacementCandidates,
    loading: bool,
    candidate_error: Option<String>,
    generation: u64,
}

impl PlacementDraft {
    fn clone_destination(&self) -> Option<String> {
        let cwd = self.cwd.trim();
        if cwd.is_empty() || self.candidates.remote.as_deref().is_none_or(str::is_empty) {
            return None;
        }
        if self.candidates.folders.iter().any(|folder| {
            let folder = folder.trim_end_matches('/');
            cwd.trim_end_matches('/') == folder || cwd.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'))
        }) {
            return None;
        }
        // Only the selected worker can tell whether this is an empty/new
        // destination, a parent, or an undiscovered matching checkout.
        Some(cwd.to_owned())
    }

    fn select_worker(&mut self, worker: String) -> u64 {
        let generation = self.generation + 1;
        *self = Self { worker, generation, loading: true, ..Self::default() };
        generation
    }

    fn receive_candidates(&mut self, worker: &str, generation: u64, result: Result<api::PlacementCandidates, String>) {
        // Includes A -> B -> A switches and responses arriving after closing.
        if self.worker != worker || self.generation != generation {
            return;
        }
        self.loading = false;
        match result {
            Ok(candidates) => {
                // Do not overwrite a folder the user has already chosen.
                if self.cwd.is_empty() {
                    self.cwd = candidates.folders.first().cloned().unwrap_or_default();
                }
                self.candidates = candidates;
                self.candidate_error = None;
            }
            Err(error) => self.candidate_error = Some(error),
        }
    }

    fn request(&self) -> Option<api::PlacementAction> {
        if self.worker.is_empty() || self.cwd.trim().is_empty() {
            return None;
        }
        Some(api::PlacementAction::Target {
            worker: self.worker.clone(),
            cwd: self.cwd.trim().to_owned(),
            clone: self.clone,
            worktree: (self.worktree == PlacementWorktree::New)
                .then(|| c6_api::starts::WorktreeOptions { branch: self.branch.trim().to_owned(), ..Default::default() }),
            copy_scratch: self.copy_scratch,
        })
    }
}

#[component]
fn PlacementDialog(
    chrome: SessionChrome,
    id: String,
    open: RwSignal<bool>,
    picking: RwSignal<bool>,
    eligible: Memo<(bool, bool)>,
    pop: StoredValue<String>,
) -> impl IntoView {
    let id = StoredValue::new(id);
    let latest_place = Memo::new(move |_| {
        chrome.events.with(|events| events.iter().rev().find(|e| matches!(e.kind, EventKind::PlaceChanged { .. })).map(|e| e.seq))
    });
    Effect::new(move |last: Option<Option<u64>>| {
        let seq = latest_place.get();
        if seq.is_some() && last.flatten() != seq {
            chrome.detail.refetch();
        }
        seq
    });
    let places = LocalResource::new(move || {
        let open = open.get();
        latest_place.track();
        let id = id.get_value();
        async move { if open { api::placements(id).await } else { Ok(Vec::new()) } }
    });
    let draft = RwSignal::new(PlacementDraft::default());
    let initialized = RwSignal::new(None::<u64>);
    let select_worker = Callback::new(move |worker: String| {
        let mut generation = 0;
        draft.update(|d| generation = d.select_worker(worker.clone()));
        let id = id.get_value();
        spawn_local(async move {
            let result = api::placement_candidates(id, worker.clone()).await;
            draft.try_update(|d| d.receive_candidates(&worker, generation, result));
        });
    });
    Effect::new(move || {
        if !open.get() {
            initialized.set(None);
            draft.update(|d| d.generation += 1);
            return;
        }
        let Some(Ok(rows)) = places.get() else { return };
        let Some(current) = rows.first() else { return };
        if initialized.get_untracked() == Some(current.seq) {
            return;
        }
        initialized.set(Some(current.seq));
        select_worker.run(current.worker_id.clone());
        draft.update(|d| {
            if !scratch_place(&id.get_value(), &current.cwd) {
                d.cwd.clone_from(&current.cwd);
            }
            if !current.worktree_branch.is_empty() {
                d.worktree = PlacementWorktree::Existing;
            }
        });
    });
    let pending = RwSignal::new(None::<PendingPlacement>);
    let error = RwSignal::new(None::<String>);
    Effect::new(move || {
        let Some(PendingPlacement::Awaiting(command)) = pending.get() else { return };
        let outcome = chrome.events.with(|events| chrome.queued.with(|queued| placement_outcome(&command, events, queued)));
        // A fresh detail response also carries the rejected queue, for a
        // worker response that arrived while the transcript socket reconnected.
        let outcome =
            outcome.or_else(|| chrome.detail.get().and_then(Result::ok).and_then(|d| placement_outcome(&command, &[], &d.queued)));
        if let Some(result) = outcome {
            pending.set(None);
            match result {
                Ok(()) => {
                    pending.set(Some(PendingPlacement::Moved));
                }
                Err(reason) => {
                    error.set(Some(reason));
                    places.refetch();
                }
            }
        }
    });
    let submit = Callback::new(move |(seq, action, cross): (u64, api::PlacementAction, bool)| {
        let (same, other) = eligible.get_untracked();
        if pending.with_untracked(PendingPlacement::busy) || !(if cross { other } else { same }) {
            return;
        }
        if latest_place.get_untracked().is_some_and(|latest| seq < latest) {
            error.set(Some("The session's place has changed. Refreshing its placement history; please try again.".into()));
            places.refetch();
            return;
        }
        pending.set(Some(PendingPlacement::Submitting));
        error.set(None);
        let id = id.get_value();
        spawn_local(async move {
            match api::change_placement(&id, seq, action).await {
                Ok(command) => {
                    pending.try_set(Some(PendingPlacement::Awaiting(command.clone())));
                    if cross {
                        let awaiting = || {
                            pending.try_with_untracked(|p| matches!(p, Some(PendingPlacement::Awaiting(c)) if c == &command)) == Some(true)
                        };
                        let mut failures = 0;
                        while awaiting() {
                            gloo_timers::future::sleep(std::time::Duration::from_secs(1)).await;
                            if !awaiting() {
                                break;
                            }
                            let reason = match api::move_status(&id, &command).await {
                                Ok(status) => match status["state"].as_str() {
                                    Some("done") => break, // Only PlaceChanged confirms success.
                                    Some("failed" | "rolling_back") => status["error"].as_str().unwrap_or("The worker move failed.").into(),
                                    _ => {
                                        failures = 0;
                                        continue;
                                    }
                                },
                                Err(_) if failures < 4 => {
                                    failures += 1;
                                    continue;
                                }
                                Err(e) => format!("Could not check whether the session moved: {e}"),
                            };
                            if awaiting() {
                                error.set(Some(reason));
                                pending.set(None);
                                places.refetch();
                            }
                            break;
                        }
                    }
                }
                Err(reason) => {
                    pending.try_set(None);
                    error.try_set(Some(reason));
                    if open.try_get_untracked() == Some(true) {
                        places.refetch();
                    }
                }
            }
        });
    });
    view! {
        <Show when=move || open.get()>
            {move || if picking.get() {
                let worker = draft.with_untracked(|d| d.worker.clone());
                let start = draft.with_untracked(|d| d.cwd.clone());
                view! {
                    <crate::files::FolderPicker worker_id=worker.clone() start
                        on_select=Callback::new(move |folder| {
                            draft.update(|d| { if d.worker == worker { d.cwd = folder; } });
                            picking.set(false);
                        })
                        on_cancel=Callback::new(move |()| picking.set(false)) />
                }.into_any()
            } else {
                view! {
                    <PlacementFrame open pop>
                        {move || pending.with(|p| p.as_ref().map(|p| {
                            let text = match p {
                                PendingPlacement::Submitting => "Requesting placement change…",
                                PendingPlacement::Awaiting(_) => "Waiting for the worker to confirm the new place…",
                                PendingPlacement::Moved => "The session moved.",
                            };
                            view! { <p role="status" class="text-sm text-muted">{text}</p> }
                        }))}
                        {move || error.get().map(|reason| view! { <ErrorBox message=reason /> })}
                        <Suspense fallback=|| view! { <p role="status" class="text-sm text-muted">"Loading placement history…"</p> }>
                            {move || places.get().map(|result| match result {
                                Ok(rows) if rows.is_empty() => view! { <p class="text-sm text-muted">"The session's starting place is not available yet."</p> }.into_any(),
                                Ok(rows) => {
                                    view! { <PlacementDestination chrome rows draft pending eligible picking select_worker submit /> }.into_any()
                                }
                                Err(reason) => view! {
                                    <ErrorBox message=reason />
                                    <button type="button" class=BUTTON_QUIET on:click=move |_| places.refetch()>"Reload placement history"</button>
                                }.into_any(),
                            })}
                        </Suspense>
                    </PlacementFrame>
                }.into_any()
            }}
        </Show>
    }
}

#[component]
fn PlacementDestination(
    chrome: SessionChrome,
    rows: Vec<api::Placement>,
    draft: RwSignal<PlacementDraft>,
    pending: RwSignal<Option<PendingPlacement>>,
    eligible: Memo<(bool, bool)>,
    picking: RwSignal<bool>,
    select_worker: Callback<String>,
    submit: Callback<(u64, api::PlacementAction, bool)>,
) -> impl IntoView {
    let current = StoredValue::new(rows[0].clone());
    let scratch = current.with_value(|p| scratch_place(&chrome.id.get_value(), &p.cwd));
    let rows = StoredValue::new(rows);
    let live = api::live();
    let targets = Memo::new(move |_| {
        let Some(detail) = chrome.detail.get().and_then(Result::ok) else { return Vec::new() };
        let (same, cross) = eligible.get();
        live.workers.with(|ws| {
            ws.iter()
                .filter_map(|w| {
                    let id = w.id.to_string();
                    let source = current.with_value(|p| p.worker_id == id);
                    let allowed = if source {
                        same && w.status == c6_api::WorkerStatus::Online
                    } else {
                        cross && move_target_ready(w, &detail.session.realm)
                    };
                    allowed.then(|| (id, w.name.clone()))
                })
                .collect::<Vec<_>>()
        })
    });
    let cross = move || draft.with(|d| current.with_value(|p| d.worker != p.worker_id));
    let request = move || {
        if pending.with(PendingPlacement::busy) {
            return None;
        }
        draft.with(|d| {
            if d.loading || !targets.with(|ws| ws.iter().any(|(id, _)| *id == d.worker)) {
                return None;
            }
            let same_place = current.with_value(|p| p.worker_id == d.worker && p.cwd == d.cwd.trim());
            if same_place && d.worktree != PlacementWorktree::New {
                return None;
            }
            d.request().map(|action| (action, cross()))
        })
    };
    view! {
        <div class="space-y-3">
            <p class="break-all text-xs text-muted">"Current place: " <span class="font-mono">{current.with_value(placed_at)}</span></p>
            <fieldset disabled=move || pending.with(PendingPlacement::busy) || eligible.get() == (false, false) class="space-y-3 disabled:opacity-60">
                <label class="block text-xs text-muted">"Worker"
                    <select class=INPUT prop:value=move || draft.with(|d| d.worker.clone())
                        on:change=move |ev| select_worker.run(event_target_value(&ev))>
                        <option value="">{move || if targets.with(Vec::is_empty) { "No eligible workers online" } else { "Choose a worker…" }}</option>
                        {move || targets.get().into_iter().map(|(id, name)| {
                            let selected = draft.with_untracked(|d| d.worker == id);
                            view! { <option value=id prop:selected=selected>{name}</option> }
                        }).collect_view()}
                    </select>
                </label>
                {move || draft.with(|d| d.loading).then(|| view! {
                    <p role="status" class="text-xs text-muted">"Looking for matching repositories on this worker…"</p>
                })}
                {move || draft.with(|d| d.candidate_error.clone()).map(|reason| view! {
                    <ErrorBox message=reason />
                    <button type="button" class=BUTTON_QUIET on:click=move |_| select_worker.run(draft.with_untracked(|d| d.worker.clone()))>"Retry folder search"</button>
                })}
                {move || (!draft.with(|d| d.candidates.folders.is_empty())).then(|| view! {
                    <label class="block text-xs text-muted">"Matching folders"
                        <select class=INPUT prop:value=move || draft.with(|d| d.cwd.clone())
                            on:change=move |ev| draft.update(|d| d.cwd = event_target_value(&ev))>
                            <option value="" disabled>"Choose a matching folder…"</option>
                            {move || draft.with(|d| d.candidates.folders.clone()).into_iter().map(|path| {
                                let selected = draft.with_untracked(|d| d.cwd == path);
                                view! { <option value=path.clone() prop:selected=selected>{path.clone()}</option> }
                            }).collect_view()}
                        </select>
                    </label>
                })}
                {move || (!draft.with(|d| d.loading) && draft.with(|d| d.candidate_error.is_none() && d.candidates.folders.is_empty())).then(|| view! {
                    <p class="text-xs text-muted">"No matching repository found on this worker. Choose a folder, or explicitly allow cloning into a new folder."</p>
                })}
                <div class="space-y-1">
                    <label class="block text-xs text-muted">"Folder on selected worker"
                        <input class=INPUT placeholder="/path/to/repository or worktree" prop:value=move || draft.with(|d| d.cwd.clone())
                            on:input=move |ev| draft.update(|d| d.cwd = event_target_value(&ev)) />
                    </label>
                    <button type="button" class=BUTTON_QUIET disabled=move || draft.with(|d| d.worker.is_empty())
                        on:click=move |_| picking.set(true)>"Choose folder…"</button>
                    {move || (cross() && draft.with(|d| d.clone_destination().is_some())).then(|| view! {
                        <button type="button" class=BUTTON_QUIET on:click=move |_| draft.update(|d| {
                            if let Some(destination) = d.clone_destination() {
                                d.cwd = destination;
                                d.clone = true;
                            }
                        })>"Clone here"</button>
                        <p class="text-xs text-muted">"An empty or new folder is used directly; a nonempty parent gets a repository-named subfolder. A matching checkout is used as-is."</p>
                    })}
                </div>
                {move || {
                    let previous = rows.with_value(|rows| rows.iter().filter(|p| draft.with(|d| d.worker == p.worker_id)).cloned().collect::<Vec<_>>());
                    (!previous.is_empty()).then(|| view! {
                        <label class="block text-xs text-muted">"Previously used folders and worktrees"
                            <select class=INPUT prop:value="" on:change=move |ev| {
                                let selected = event_target_value(&ev).parse::<u64>().ok();
                                if let Some(place) = rows.with_value(|rows| rows.iter().find(|p| Some(p.seq) == selected).cloned()) {
                                    draft.update(|d| {
                                        if d.worker == place.worker_id {
                                            d.cwd = place.cwd;
                                            d.worktree = if place.worktree_branch.is_empty() { PlacementWorktree::None } else { PlacementWorktree::Existing };
                                            d.branch.clear();
                                        }
                                    });
                                }
                            }>
                                <option value="">"Choose a previous folder…"</option>
                                {previous.into_iter().map(|p| view! { <option value=p.seq.to_string()>{placed_at(&p)}</option> }).collect_view()}
                            </select>
                        </label>
                    })
                }}
                <label class="block text-xs text-muted">"Worktree"
                    <select class=INPUT prop:value=move || draft.with(|d| match d.worktree {
                        PlacementWorktree::None => "none", PlacementWorktree::Existing => "existing", PlacementWorktree::New => "new",
                    }) on:change=move |ev| draft.update(|d| {
                        d.worktree = match event_target_value(&ev).as_str() {
                            "existing" => PlacementWorktree::Existing, "new" => PlacementWorktree::New, _ => PlacementWorktree::None,
                        };
                    })>
                        <option value="none">"None — use selected folder"</option>
                        <option value="existing">"Existing worktree — use its folder"</option>
                        <option value="new">"New worktree and branch"</option>
                    </select>
                </label>
                {move || (draft.with(|d| d.worktree == PlacementWorktree::Existing)).then(|| view! {
                    <p class="text-xs text-muted">"Select the existing worktree’s folder above. No worktree or branch will be created."</p>
                })}
                {move || (draft.with(|d| d.worktree == PlacementWorktree::New)).then(|| view! {
                    <label class="block text-xs text-muted">"New branch (optional)"
                        <input class=INPUT placeholder="Generated c6/… branch" prop:value=move || draft.with(|d| d.branch.clone())
                            on:input=move |ev| draft.update(|d| d.branch = event_target_value(&ev)) />
                        <span class="block pt-1">{move || if cross() {
                            "Create a separate checkout at the transferred source commit to preserve this session’s work. The original checkout stays intact."
                        } else {
                            "Create a separate checkout from the selected repository’s HEAD. The original checkout stays intact."
                        }}</span>
                    </label>
                })}
                {move || cross().then(|| view! {
                    <label class="block space-x-2 text-sm">
                        <input type="checkbox" class=crate::components::CHECKBOX prop:checked=move || draft.with(|d| d.clone)
                            on:change=move |ev| draft.update(|d| d.clone = event_target_checked(&ev)) />
                        <span>"Allow cloning the repository if needed"</span>
                        <span class="block text-xs text-muted">"A matching checkout is used as-is. An empty or new folder is the clone destination; otherwise clone into <Folder>/<repository name>."</span>
                        {move || draft.with(|d| d.candidates.remote.clone()).filter(|remote| !remote.is_empty()).map(|remote| view! {
                            <span class="block break-all text-xs text-muted">{remote}</span>
                        })}
                    </label>
                })}
                {move || (scratch && !cross()).then(|| view! {
                    <label class="block space-x-2 text-sm">
                        <input type="checkbox" class=crate::components::CHECKBOX prop:checked=move || draft.with(|d| d.copy_scratch)
                            on:change=move |ev| draft.update(|d| d.copy_scratch = event_target_checked(&ev)) />
                        <span>"Copy scratch files without overwriting (otherwise leave them in scratch)"</span>
                    </label>
                })}
                <p class="text-xs text-muted">"The destination is checked before moving. Existing folders are not backups."</p>
                <button type="button" class=BUTTON disabled=move || request().is_none()
                    on:click=move |_| { if let Some((action, cross)) = untrack(request) { submit.run((current.with_value(|p| p.seq), action, cross)); } }>"Move"</button>
            </fieldset>
        </div>
    }
}

fn placed_at(place: &api::Placement) -> String {
    untrack(|| {
        let name = api::live().worker_name(&place.worker_id);
        let worker = if name == "unknown" { &place.worker_id } else { &name };
        if place.worktree_branch.is_empty() {
            format!("{worker} · {}", place.cwd)
        } else {
            format!("{worker} · {} · {}", place.cwd, place.worktree_branch)
        }
    })
}

#[component]
fn PlacementFrame(open: RwSignal<bool>, pop: StoredValue<String>, children: ChildrenFn) -> impl IntoView {
    let panel = NodeRef::<leptos::html::Div>::new();
    crate::util::modal(open, panel);
    view! {
        <leptos::portal::Portal>
            <div class="fixed inset-0 z-50 flex items-center justify-center bg-black/40 p-4" on:click=move |_| open.set(false)>
                <div node_ref=panel data-pop=pop.get_value() role="dialog" aria-modal="true" aria-label="Change session place" tabindex="-1"
                    class="max-h-[85dvh] w-full max-w-xl space-y-3 overflow-y-auto rounded-lg bg-white p-4 text-sm shadow-xl outline-none dark:bg-zinc-900"
                    on:click=|ev| ev.stop_propagation()>
                    <div class="flex items-center justify-between gap-2">
                        <h2 class="font-medium">"Change session place"</h2>
                        <button type="button" class=BUTTON_QUIET aria-label="Close placement dialog" on:click=move |_| open.set(false)>{crate::icons::x()}</button>
                    </div>
                    {children()}
                </div>
            </div>
        </leptos::portal::Portal>
    }
}

/// The context ring's one destination: panes, what runs, and the unchanged glance.
#[component]
fn SessionOverview(
    chrome: SessionChrome,
    visible: Signal<bool>,
    #[prop(into)] on_done: Callback<()>,
    #[prop(default = false)] wide: bool,
    #[prop(default = false)] phone: bool,
) -> impl IntoView {
    view! {
        <BackgroundWork chrome on_done wide phone visible />
    }
}

/// A desktop session's own strip, when its tile's bar speaks for another view
/// beside it (a doc): its panes and its actions (⋯), at the right.
#[component]
fn SessionStrip(chrome: SessionChrome) -> impl IntoView {
    let live = api::live();
    let menu_at = RwSignal::new(None::<(f64, f64)>);
    let rename_at = RwSignal::new(None::<(f64, f64)>);
    // Renaming from here opens under this ⋯ (the tile's title is another
    // view's).
    let rename_from = StoredValue::new((8.0, 48.0));
    view! {
        <ArchivedSession id=chrome.id.get_value() show_title=true />
        <div data-session-strip class="hidden h-11 shrink-0 items-center justify-end gap-0.5 border-b border-zinc-200 bg-zinc-50 px-2 text-xs md:flex pointer-coarse:gap-0 dark:border-zinc-800 dark:bg-zinc-900/60">
            <SessionControls chrome />
            <span class="mx-1 h-4 w-px shrink-0 bg-zinc-200 dark:bg-zinc-700"></span>
            <button class=crate::icons::BAR_BUTTON aria-label="Actions"
                title="Actions: rename, find, files, outputs, details, new like this, save as template, catch-up, fold finished turns, archive"
                on:click=move |ev| {
                    rename_from.set_value(below(&ev, 320.0));
                    menu_at.set(if menu_at.get_untracked().is_some() { None } else { Some(below(&ev, 240.0)) });
                }>{crate::icons::ellipsis()}</button>
            <SessionPopover at=menu_at class="w-60">
                <SessionMenu chrome on_rename=move |()| rename_at.set(Some(rename_from.get_value())) on_done=move |()| menu_at.set(None) />
            </SessionPopover>
            <SessionPopover at=rename_at class="w-[min(22rem,calc(100vw-1rem))] p-3">
                // The name read untracked: a rebuilt form loses what was typed.
                {move || {
                    let id = chrome.id.get_value();
                    let title = live
                        .sessions
                        .with_untracked(|ss| ss.iter().find(|s| s.id == id).map(|s| s.title.clone()))
                        .or_else(|| chrome.detail.get_untracked().and_then(Result::ok).map(|d| d.session.title))
                        .unwrap_or_default();
                    view! { <RenameForm session=id title on_done=move |()| rename_at.set(None) /> }
                }}
            </SessionPopover>
        </div>
    }
}

/// Archiving changes visibility, not the lifetime of an open transcript.
#[component]
pub(crate) fn ArchivedSession(id: String, #[prop(optional)] show_title: bool) -> impl IntoView {
    let live = api::live();
    let id = StoredValue::new(id);
    let saving = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    view! {
        <Show when=move || live.session(&id.get_value()).is_some_and(|s| s.archived)>
            <div class="flex shrink-0 items-center gap-2 border-b border-zinc-200 px-3 py-1 text-xs dark:border-zinc-800">
            // Under a tile bar already showing this session, its title would repeat.
            <span class="min-w-0 flex-1 truncate" title=move || show_title.then(|| live.session(&id.get_value()).map(|s| s.title)).flatten()>
                {move || show_title.then(|| live.session(&id.get_value()).map(|s| s.title)).flatten()}
            </span>
            <span class="shrink-0 rounded bg-amber-100 px-1.5 py-0.5 text-[11px] text-amber-800 dark:bg-amber-950 dark:text-amber-300">"Archived"</span>
            <Show when=move || live.session(&id.get_value()).is_some_and(|s| s.is_user_session())>
            <button class=crate::icons::BAR_BUTTON aria-label="Unarchive" title="Unarchive this session to send messages again"
                prop:disabled=move || saving.get() on:click=move |_| {
                    saving.set(true);
                    let sid = id.get_value();
                    spawn_local(async move {
                        match api::set_archived(sid.clone(), false).await {
                            Ok(()) => {
                                if let Ok(d) = api::session(sid).await { live.remember_session(d.session); }
                                error.set(None);
                            }
                            Err(e) => error.set(Some(e)),
                        }
                        saving.set(false);
                    });
                }>{icon(Icon::ArchiveRestore, Size::S16)}</button>
            </Show>
            {move || live.session(&id.get_value()).filter(|s| !s.is_user_session()).and_then(|s| s.root_id.or(s.parent_id)).map(|root| view! {
                <Go to=View::Session { id: root, target: None } class="hover:underline">"Open root to unarchive"</Go>
            })}
            </div>
            {move || error.get().map(|e| view! { <p role="alert" class="px-3 py-1 text-xs text-red-600">{e}</p> })}
        </Show>
    }
}

/// The shared sheet and wide overview: live identities, a retained history
/// drill-in, and conditional session metadata. Each job owns its own actions.
#[component]
fn BackgroundWork(
    chrome: SessionChrome,
    visible: Signal<bool>,
    #[prop(into)] on_done: Callback<()>,
    #[prop(default = false)] wide: bool,
    #[prop(default = false)] phone: bool,
) -> impl IntoView {
    use crate::tasks::Page;
    let page = RwSignal::new(Page::Landing);
    let section = NodeRef::<leptos::html::Section>::new();
    let heading = NodeRef::<leptos::html::H2>::new();
    let stack = StoredValue::new(Vec::<(Page, i32, Option<send_wrapper::SendWrapper<web_sys::HtmlElement>>)>::new());
    let restore = Callback::new(move |(top, opener): (i32, Option<send_wrapper::SendWrapper<web_sys::HtmlElement>>)| {
        request_animation_frame(move || {
            let Some(section) = section.try_get_untracked().flatten().filter(|el| el.is_connected()) else { return };
            if let Some(parent) = scroll_parent(&section) {
                parent.set_scroll_top(top);
            }
            let options = web_sys::FocusOptions::new();
            options.set_prevent_scroll(true);
            if let Some(opener) = opener.filter(|el| el.is_connected()) {
                let _ = opener.focus_with_options(&options);
            } else if let Some(heading) = heading.try_get_untracked().flatten() {
                let _ = heading.focus_with_options(&options);
            }
        });
    });
    let navigate = Callback::new(move |(next, ev): (Page, web_sys::MouseEvent)| {
        let top = section.get().and_then(|el| scroll_parent(&el)).map_or(0, |el| el.scroll_top());
        let opener = ev
            .current_target()
            .and_then(|el| wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(el).ok())
            .map(send_wrapper::SendWrapper::new);
        stack.update_value(|s| s.push((page.get_untracked(), top, opener)));
        page.set(next);
        restore.run((0, None));
    });
    let history_visited = RwSignal::new(false);
    Effect::new(move || {
        if page.get() == Page::History {
            history_visited.set(true);
        }
    });
    let list = crate::tasks::job_list(chrome);
    let stop_unavailable = Signal::derive(move || chrome.background_stale());
    let now = crate::util::clock();
    let running_heading = NodeRef::<leptos::html::H3>::new();
    let highlighted = RwSignal::new(false);
    let highlight_timer = StoredValue::new_local(None::<leptos::leptos_dom::helpers::TimeoutHandle>);
    on_cleanup(move || {
        if let Some(timer) = highlight_timer.try_update_value(Option::take).flatten() {
            timer.clear();
        }
    });
    Effect::new(move || {
        if !wide || chrome.reveal_background.get() == 0 {
            return;
        }
        // A narrow-to-wide remount must not replay an old click or take focus
        // from the composer. The request belongs to this reveal, not the pane.
        chrome.reveal_background.set(0);
        page.set(Page::Landing);
        if let Some(timer) = highlight_timer.try_update_value(Option::take).flatten() {
            timer.clear();
        }
        highlighted.set(true);
        // Let the landing page unhide before scrolling its heading. This is
        // deliberately instant, with a static highlight, even in reduced/off.
        request_animation_frame(move || {
            if let Some(heading) = running_heading.try_get_untracked().flatten() {
                heading.scroll_into_view_with_bool(true);
                let options = web_sys::FocusOptions::new();
                options.set_prevent_scroll(true);
                let _ = heading.focus_with_options(&options);
            }
        });
        let timer = set_timeout_with_handle(
            move || {
                highlighted.try_set(false);
            },
            std::time::Duration::from_millis(1200),
        )
        .ok();
        highlight_timer.set_value(timer);
    });
    view! {
        <section node_ref=section class="space-y-2 p-1 text-sm" data-session-sheet=if wide { "wide" } else { "compact" }
            id=wide.then(|| format!("session-sheet-{}", chrome.token)) tabindex="-1">
            <div class="sticky top-0 z-10 flex min-h-11 items-center gap-2 bg-white dark:bg-zinc-900">
                <Show when=move || page.get() != Page::Landing>
                    <button class=SESSION_SLOT aria-label="Back" on:click=move |_| {
                        let (previous, top, opener) = stack.try_update_value(|s| s.pop()).flatten().unwrap_or((Page::Landing, 0, None));
                        page.set(previous);
                        restore.run((top, opener));
                    }>{icon(Icon::ArrowLeft, Size::S16)}</button>
                </Show>
                <h2 node_ref=heading tabindex="-1" class="font-semibold">{move || match page.get() {
                    Page::Landing => "Session", Page::Details => "Session details", Page::History => "History",
                    Page::Inspect(_) => "Inspect", Page::Actions(_) => list.with(|jobs| crate::tasks::actions_label(jobs, &page.get())),
                }}</h2>
            </div>
            <Show when=move || chrome.background_stale()>
                <p role="status" class="text-xs text-muted">"Session state unavailable or offline · known state may be stale. Inspect is read-only; Stop is disabled."</p>
            </Show>
            <div hidden=move || page.get() != Page::Landing>
                <div class="sticky top-11 z-10 mb-3 grid grid-cols-2 gap-2 bg-white md:hidden dark:bg-zinc-900">
                    {[Pane::Changes, Pane::Terminal].into_iter().map(|pane| view! {
                        <button class="flex min-h-11 items-center gap-2 rounded-md border border-zinc-200 px-3 text-left disabled:opacity-40 dark:border-zinc-700"
                            disabled=move || pane == Pane::Changes && chrome.ssh()
                            on:click=move |ev| { chrome.show_pane(pane, &ev); on_done.run(()); }>
                            {match pane { Pane::Changes => crate::icons::file_diff().into_any(), _ => crate::icons::square_terminal().into_any() }}{pane.name()}
                        </button>
                    }).collect_view()}
                </div>
                <div class=if wide { "flex flex-col gap-2" } else { "flex max-h-[60dvh] flex-col gap-2 overflow-y-auto" } data-session-landing="true">
                    {wide.then(|| view! { <crate::details::Glance chrome on_done /> })}
                    <h3 node_ref=running_heading tabindex="-1" class="text-xs font-semibold" class:c6-running-highlight=move || highlighted.get()
                        data-running-now="true">{move || match phone_background_count(chrome) { 0 => "Running now".into(), n => format!("Running now · {n}") }}</h3>
                    <crate::tasks::JobRows list navigate stop_unavailable />
                    {(!wide).then(|| view! {
                        <button class="order-2 flex min-h-11 w-full items-center gap-2 border-t border-zinc-200 text-left md:order-1 dark:border-zinc-700" on:click=move |ev| navigate.run((Page::Details, ev))>
                            <span class="min-w-0 flex-1">"Session details"<span class="block truncate text-xs text-muted">{move || chrome.detail.get().and_then(Result::ok).map(|d| d.worker_name)}{move || chrome.context_percent().map(|n| format!(" · Context {n}%"))}</span></span>{crate::icons::chevron_right()}
                        </button>
                    })}
                    <button class="order-1 flex min-h-11 w-full items-center gap-2 border-t border-zinc-200 text-left text-xs md:order-2 dark:border-zinc-700" on:click=move |ev| navigate.run((Page::History, ev))>
                        <span class="flex-1">{move || list.with(|jobs| crate::tasks::history_label(jobs))}</span>{crate::icons::chevron_right()}
                    </button>
                    {wide.then(|| view! {
                        <button class="order-3 flex min-h-11 w-full items-center gap-2 text-left text-xs text-muted" on:click=move |_| chrome.details.set(true)>"Usage & configuration"{crate::icons::chevron_right()}</button>
                    })}
                </div>
            </div>
            <Show when=move || page.get() == Page::Details>
                {phone.then(|| view! { <SessionLocation chrome /> })}
                <crate::details::Glance chrome on_done />
                <RecoveryBanner recovery=chrome.recovery session_id=chrome.id.get_value() />
                {move || chrome.loss.get().map(|cause| view! { <ErrorBox message=format!("Work lost: {cause}. Send a message to resume this session.") /> })}
                <Show when=move || !chrome.running.get()><WaitingNotices events=chrome.events now session_id=chrome.id.get_value()
                    snapshot=chrome.notices
                    blocked=Signal::derive(move || !chrome.notice_current.get() || chrome.recovery.with(|s| s.as_ref().is_some_and(|s| !s.automatic)) || chrome.loss.with(Option::is_some)) /></Show>
                <button class="flex min-h-11 w-full items-center gap-2 text-left text-xs" on:click=move |_| chrome.details.set(true)>"Usage & configuration"{crate::icons::chevron_right()}</button>
            </Show>
            <Show when=move || history_visited.get()>
                <div hidden=move || page.get() != Page::History inert=move || page.get() != Page::History>
                    <crate::tasks::JobRows list navigate stop_unavailable history=true />
                </div>
            </Show>
            <Show when=move || matches!(page.get(), Page::Inspect(_) | Page::Actions(_))><crate::tasks::JobDetail chrome list page navigate on_done visible /></Show>
        </section>
    }
}

/// Session chrome keeps a popover's position and body through its exit.
/// Reopening only changes attributes; drafts and expensive glance bodies do
/// not remount until presence ends. Dismissal/focus behavior matches Popover.
#[component]
fn SessionPopover(
    at: RwSignal<Option<(f64, f64)>>,
    #[prop(into)] class: String,
    #[prop(default = Signal::derive(|| false))] keep: Signal<bool>,
    #[prop(default = None)] tile: Option<ColumnCtx>,
    children: ChildrenFn,
) -> impl IntoView {
    let class = StoredValue::new(class);
    let children = StoredValue::new(children);
    let open = Memo::new(move |_| at.with(Option::is_some));
    let present = crate::util::presence(move || open.get());
    let position = Memo::new(move |previous: Option<&Option<(f64, f64)>>| at.get().or_else(|| previous.copied().flatten()));
    let pop = StoredValue::new(crate::util::escapable(
        move || open.get(),
        move || {
            at.try_set(None);
        },
    ));
    view! {
        <leptos::portal::Portal>
        <Show when=move || present.get() || keep.get()>
            <div class="c6-presence fixed inset-0 z-40" data-open=move || open.get().to_string() inert=move || !open.get()
                on:click=move |ev| { ev.stop_propagation(); at.set(None); }></div>
            <div data-pop=pop.get_value() data-open=move || open.get().to_string() inert=move || !open.get()
                class=format!("c6-pop c6-presence phone-popover fixed z-50 max-h-[75vh] overflow-y-auto rounded-lg border border-zinc-200 bg-white p-2 text-sm shadow-xl dark:border-zinc-700 dark:bg-zinc-900 {}", class.get_value())
                style=move || {
                    let (mut x, mut y) = position.get().unwrap_or_default();
                    let bounds = tile.and_then(|c| document().get_element_by_id(&c.root_id()))
                        .and_then(|el| el.closest("[data-tile-surface]").ok().flatten()).map(|el| el.get_bounding_client_rect());
                    let size = bounds.map(|r| {
                        let width = 320.0_f64.min((r.width() - 16.0).max(0.0));
                        x = x.clamp(r.left() + 8.0, (r.right() - width - 8.0).max(r.left() + 8.0));
                        y = y.clamp(r.top() + 8.0, (r.bottom() - 56.0).max(r.top() + 8.0));
                        format!(";width:{width}px;max-height:{}px", (r.bottom() - y - 8.0).max(44.0))
                    }).unwrap_or_default();
                    format!("left:{x}px;top:{y}px;--c6-pop-y:{y}px;--pop-origin:top left{size}")
                }>
                {children.with_value(|c| c())}
            </div>
        </Show>
        </leptos::portal::Portal>
    }
}

/// A sheet from the bottom on a phone (the glance, what runs in the
/// background), about half the screen, closed by a tap outside it, its ✕,
/// or pulling its handle down.
/// Callers portal the complete sheet, keeping its retained body mounted.
#[component]
pub(crate) fn BottomSheet(
    open: RwSignal<bool>,
    #[prop(default = "Session details")] label: &'static str,
    #[prop(default = true)] close_icon: bool,
    #[prop(optional)] panel: Option<NodeRef<leptos::html::Div>>,
    #[prop(optional)] pop: Option<String>,
    #[prop(default = "")] class: &'static str,
    #[prop(optional)] instant: bool,
    children: Children,
) -> impl IntoView {
    let close = move || open.set(false);
    let pulled_from = StoredValue::new(None::<i32>);
    let tabindex = panel.map(|_| "-1");
    let panel = panel.unwrap_or_default();
    view! {
        <div class="c6-scrim c6-presence fixed inset-0 z-40 bg-black/30" class:phone-instant-scrim=instant data-open=move || open.get().to_string() inert=move || !open.get()
            on:click=move |ev| { ev.stop_propagation(); close() }></div>
        <div node_ref=panel data-pop=pop role="dialog" aria-modal="true" aria-label=label tabindex=tabindex class=format!("c6-sheet c6-presence phone-sheet fixed inset-x-0 bottom-0 z-50 flex max-h-[80dvh] flex-col rounded-t-xl border-t border-zinc-200 bg-white text-sm shadow-xl dark:border-zinc-700 dark:bg-zinc-900 {class}")
            data-open=move || open.get().to_string() inert=move || !open.get()
            on:keydown=move |ev| if ev.key() == "Escape" { ev.stop_propagation(); close() }>
            <div class="relative flex h-9 shrink-0 touch-none items-center justify-center pointer-coarse:h-12"
                on:pointerdown=move |ev: web_sys::PointerEvent| pulled_from.set_value(Some(ev.client_y()))
                on:pointerup=move |ev: web_sys::PointerEvent| {
                    if pulled_from.get_value().is_some_and(|y| ev.client_y() - y > 40) {
                        close();
                    }
                    pulled_from.set_value(None);
                }>
                <button type="button" class=format!("{} h-full w-full rounded-none", crate::components::BTN_QUIET)
                    aria-label=format!("Close {label}") on:click=move |_| close()>
                    <span class="h-1 w-10 rounded-full bg-zinc-300 dark:bg-zinc-600"></span>
                </button>
                {close_icon.then(|| view! {
                    <button class=format!("{} absolute right-1 top-1", crate::icons::BAR_BUTTON) title="Close" aria-label="Close" on:click=move |_| close()>{crate::icons::x()}</button>
                })}
            </div>
            <div class="min-h-0 flex-1 overflow-y-auto px-2 pb-4">
                {children()}
            </div>
        </div>
    }
}

/// Where a subagent sits: the sessions above it, each linking to the call
/// that started the next.
#[component]
fn Lineage(session: Session) -> impl IntoView {
    let chain = LocalResource::new({
        let session = session.clone();
        move || {
            let session = session.clone();
            async move {
                // (id, title, the call in it that started the next one).
                let mut out: Vec<(String, String, String)> = Vec::new();
                let mut call = session.parent_call_id.clone().unwrap_or_default();
                let mut up = session.parent_id.clone();
                while let Some(p) = up.take().filter(|_| out.len() < 12) {
                    let Ok(d) = api::session(p.clone()).await else { break };
                    out.push((p, d.session.title.clone(), call.clone()));
                    call = d.session.parent_call_id.clone().unwrap_or_default();
                    up = d.session.parent_id.clone().filter(|_| d.session.parent_call_id.is_some());
                }
                out.reverse();
                out
            }
        }
    });
    let agent = (!session.agent.is_empty()).then(|| format!(" ({})", session.agent));
    view! {
        <p class="mb-3 flex flex-wrap items-center gap-1 text-sm text-muted">
            <span class="font-medium text-violet-700 dark:text-violet-400">"Subagent"</span>
            {agent}
            <span>"·"</span>
            {move || chain.get().unwrap_or_default().into_iter().map(|(id, title, call)| {
                let target = crate::workspace::Target { q: String::new(), anchor: Some(format!("call-{call}")), open: Vec::new(), at: None };
                view! {
                    <Go to=View::Session { id, target: Some(target) } class="max-w-60 truncate underline">{title}</Go>
                    <span>{icon(Icon::ChevronRight, Size::S14)}</span>
                }
            }).collect_view()}
            <span class="max-w-60 truncate text-zinc-700 dark:text-zinc-300">{session.title.clone()}</span>
        </p>
    }
}

/// Membership invalidation shared by the child list and descendants tree.
/// Running status/reports still refresh through the existing live-feed signals.
fn child_spawns(events: RwSignal<Vec<Event>>) -> Memo<usize> {
    Memo::new(move |_| events.with(|evs| evs.iter().filter(|e| matches!(e.kind, EventKind::SubagentSpawned { .. })).count()))
}

/// A session's subagents at any depth, each with its depth below it,
/// fetched again as they start, end or report back.
#[derive(Clone, Copy)]
pub(crate) struct SubagentTree {
    list: Memo<Vec<(Session, usize)>>,
    session: StoredValue<String>,
    /// The pane's root, where their threads are found.
    root: StoredValue<String>,
    force_open: ForceOpen,
    /// The session's events, and which of its finished turns are open (a
    /// thread under a folded turn's call opens it).
    events: RwSignal<Vec<Event>>,
    timeline: crate::timeline::Timeline,
    navigation: RwSignal<u64>,
}

impl SubagentTree {
    fn new(
        session: StoredValue<String>,
        detail: LocalResource<Result<c6_api::SessionDetail, String>>,
        feed: Feed,
        force_open: ForceOpen,
        root: StoredValue<String>,
        timeline: crate::timeline::Timeline,
    ) -> Self {
        let Feed { events, spawns, .. } = feed;
        let live = api::live();
        // How many work now in its whole tree (from the live session list).
        let top = Memo::new(move |_| detail.get().and_then(Result::ok).map(|d| d.session.root_id.unwrap_or(d.session.id)));
        let working = Memo::new(move |_| {
            let top = top.get();
            live.sessions.with(|ss| ss.iter().find(|s| Some(&s.id) == top.as_ref()).map_or(0, |s| s.subagents_running))
        });
        let tree = LocalResource::new({
            let session = session.get_value();
            move || {
                spawns.get();
                working.get();
                live.attention.track();
                live.connected.track();
                api::descendants(session.clone())
            }
        });
        let list = Memo::new(move |_| {
            let all = tree.get().and_then(Result::ok).unwrap_or_default();
            // Subagents, each with its depth below this session.
            let parent_of: HashMap<String, Option<String>> = all.iter().map(|s| (s.id.clone(), s.parent_id.clone())).collect();
            all.into_iter()
                .filter(|s| s.parent_call_id.is_some())
                .map(|s| {
                    let mut depth = 0;
                    let mut up = s.parent_id.clone();
                    let mut seen = std::collections::HashSet::new();
                    while let Some(p) = up.filter(|p| *p != session.get_value() && seen.insert(p.clone())) {
                        depth += 1;
                        up = parent_of.get(&p).cloned().flatten();
                    }
                    (s, depth)
                })
                .collect::<Vec<_>>()
        });
        Self { list, session, root, force_open, events, timeline, navigation: feed.navigation }
    }

    /// Its subagents, each with its depth below the session.
    pub(crate) fn rows(&self) -> Vec<(Session, usize)> {
        self.list.get()
    }

    /// Goes to a subagent's thread in the transcript, else the call it
    /// hangs from (a command Claude Code reports as a subagent has no
    /// thread), else `elsewhere` (its own session, say): never nothing.
    pub(crate) fn go(&self, id: String, elsewhere: impl FnOnce() + 'static) {
        self.go_to(id, None, elsewhere);
    }

    fn go_to(&self, id: String, card: Option<String>, elsewhere: impl FnOnce() + 'static) {
        // Open the threads on the way down, then the one itself.
        let mut chain = vec![id.clone()];
        let rows = self.list.get_untracked();
        let mut up = rows.iter().find(|(s, _)| s.id == id).and_then(|(s, _)| s.parent_id.clone());
        while let Some(p) = up.filter(|p| *p != self.session.get_value() && !chain.contains(p)) {
            chain.push(p.clone());
            up = rows.iter().find(|(s, _)| s.id == p).and_then(|(s, _)| s.parent_id.clone());
        }
        // The call it hangs from in this session's transcript: its turn opens.
        let call = chain.last().and_then(|top| rows.iter().find(|(s, _)| s.id == *top)).and_then(|(s, _)| s.parent_call_id.clone());
        let anchors = match card {
            Some(card) => vec![card],
            None => [Some(format!("sub-{id}")), call.clone().map(|c| format!("call-{c}"))].into_iter().flatten().collect(),
        };
        let seq = call.and_then(|call| {
            self.events.with_untracked(|evs| {
                evs.iter()
                    .rev()
                    .find(|e| match &e.kind {
                        EventKind::Assistant { blocks, .. } => {
                            blocks.iter().any(|b| matches!(b, c6_api::ContentBlock::ToolUse { id, .. } if *id == call))
                        }
                        _ => false,
                    })
                    .map(|e| e.seq)
            })
        });
        if let Some(seq) = seq {
            self.timeline.pin(seq);
        }
        self.force_open.0.update(|ids| ids.extend(chain));
        reveal_or(self.root.get_value(), anchors, self.navigation, elsewhere);
    }
}

/// Approvals answered (allowed, denied or expired), by call.
fn decided_calls(evs: &[Event]) -> std::collections::HashSet<String> {
    evs.iter()
        .filter_map(|e| match &e.kind {
            EventKind::Approval { call_id, state, .. } if state != "requested" => Some(call_id.clone()),
            _ => None,
        })
        .collect()
}

/// Tool calls' results, by call.
fn tool_results(session: &str, evs: &[Event]) -> HashMap<String, ToolResultView> {
    evs.iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolResult { call_id, output, is_error, truncated, duration_ms, images, .. } => Some((
                call_id.clone(),
                ToolResultView {
                    output: output.clone(),
                    is_error: *is_error,
                    truncated: *truncated,
                    duration_ms: *duration_ms,
                    images: (0..*images)
                        .map(|i| crate::api::url(&format!("/api/v1/sessions/{session}/attachments/{}/{i}", e.seq)))
                        .collect(),
                },
            )),
            _ => None,
        })
        .collect()
}

/// Keep every hidden entry's original rewind owner, but describe the fold in
/// conversation terms: your bubbles and nonempty text replies, not tool steps,
/// reasoning, notifications, turn bookkeeping or previous rewind markers.
fn rewound_events(evs: &[Event]) -> (HashMap<u64, u64>, HashMap<u64, (usize, usize)>) {
    let mut by = HashMap::<u64, u64>::new();
    let mut counts = HashMap::<u64, (usize, usize)>::new();
    for (i, e) in evs.iter().enumerate() {
        if let EventKind::Rewound { to_seq, .. } = e.kind {
            for x in &evs[..i] {
                if x.seq >= to_seq && !by.contains_key(&x.seq) && !matches!(x.kind, EventKind::Checkpoint { .. }) {
                    by.insert(x.seq, e.seq);
                    let count = counts.entry(e.seq).or_default();
                    match &x.kind {
                        EventKind::User { command, from_session_id, .. }
                            if command != "task-notification" && command != "stop-hook" && from_session_id.is_empty() =>
                        {
                            count.0 += 1
                        }
                        EventKind::Assistant { blocks, .. }
                            if blocks.iter().any(|b| matches!(b, ContentBlock::Text { text, .. } if !text.trim().is_empty())) =>
                        {
                            count.1 += 1
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    (by, counts)
}

fn rewind_count_label((messages, replies): (usize, usize)) -> String {
    if messages == 1 && replies == 1 {
        "1 message and its reply".into()
    } else {
        format!("{messages} message{}, {replies} repl{}", if messages == 1 { "" } else { "s" }, if replies == 1 { "y" } else { "ies" })
    }
}

/// A session's transcript, with the side chats branching from its messages
/// shown under them (recursively). `timeline` (a session's own
/// transcript): its turns, each finished one a row while they fold.
#[component]
fn Transcript(
    session: Session,
    feed: Feed,
    running: Signal<bool>,
    #[prop(optional)] timeline: Option<crate::timeline::Timeline>,
    #[prop(optional)] chrome: Option<SessionChrome>,
) -> impl IntoView {
    let Feed { events, usage, spawns, streaming, queued, from, to, .. } = feed;
    let id = StoredValue::new(session.id.clone());
    let paths = {
        let session_id = session.id.clone();
        let worker = session.worker_id.to_string();
        let allowed = session.ssh.is_none() && !session.on_head;
        Memo::new(move |_| allowed.then(|| markdown::Paths { session: session_id.clone(), worker: worker.clone() }))
    };
    // Find asking for an event before the window: load back to it.
    let reach = use_context::<Reach>();
    if let Some(Reach(reach)) = reach {
        Effect::new(move || {
            let Some(seq) = reach.with(|r| r.get(&id.get_value()).copied()) else { return };
            // Wait until replay/paging has made the requested place available.
            // Consume it once reached, so trimming the window cannot jump back.
            if !feed.synced.get() || feed.loading.get() {
                return;
            }
            reach.update(|r| {
                r.remove(&id.get_value());
            });
            if feed.index.active() {
                if seq < from.get_untracked() || to.get_untracked().is_some_and(|t| seq >= t) {
                    feed.fetch_rows(format!("seq:{seq}"), false);
                }
            } else if seq < from.get_untracked() {
                feed.older(Some(seq), || ());
            } else if to.get_untracked().is_some_and(|t| seq >= t) {
                to.set(events.with_untracked(|evs| bound(evs, seq)));
            }
        });
    }
    // Scrolled up to the start of the window: the turns before it, where
    // you are staying put.
    let top = NodeRef::<leptos::html::Div>::new();
    let earlier = move || {
        if feed.index.active() {
            feed.page_rows(true);
            return;
        }
        let sc = top.get_untracked().and_then(|el| scroll_parent(&el));
        let height = sc.as_ref().map_or(0, |s| s.scroll_height());
        feed.older(None, move || {
            if let Some(sc) = sc {
                sc.set_scroll_top(sc.scroll_top() + sc.scroll_height() - height);
            }
        });
    };
    // Only once you've scrolled up (not while it opens at the end).
    let follow = use_context::<Follow>();
    let bottom = NodeRef::<leptos::html::Div>::new();
    on_sight(top, move || {
        if follow.is_some_and(|Follow(f)| !f.get_untracked()) {
            earlier();
        }
    });
    on_sight(bottom, move || {
        if feed.index.active() {
            feed.page_rows(false);
            return;
        }
        // Later drops rows above you: keep the row you're reading where it
        // is (Chromium anchors scrolling itself; WebKit does not reliably).
        let sc = bottom.get_untracked().and_then(|el| scroll_parent(&el));
        let anchor = sc.as_ref().and_then(first_visible_row);
        feed.later();
        if let (Some(sc), Some((row, top))) = (sc, anchor) {
            request_animation_frame(move || {
                if row.is_connected() {
                    let moved = row.get_bounding_client_rect().top() - top;
                    if moved.abs() >= 1.0 {
                        sc.set_scroll_top(sc.scroll_top() + moved.round() as i32);
                    }
                }
            });
        }
    });
    let decided = Memo::new(move |_| events.with(|evs| decided_calls(evs)));
    let results = Memo::new(move |_| events.with(|evs| tool_results(&id.get_value(), evs)));
    // Where you left off, while you catch up.
    let cards = crate::catchup::cards();
    let here = Memo::new(move |_| {
        cards.and_then(|c| c.with(|m| m.get(&id.get_value()).map(|c| (c.c.since_seq, c.c.since_at)))).filter(|(s, _)| *s > 0)
    });
    // Ticks for a turn's elapsed time and, while idle, the notice grace.
    let now = RwSignal::new(js_sys::Date::now() as i64);
    let ticker = set_interval_with_handle(move || now.set(js_sys::Date::now() as i64), std::time::Duration::from_secs(1)).ok();
    on_cleanup(move || {
        if let Some(t) = ticker {
            t.clear();
        }
    });

    // Child sessions: subagents (threads under their calls) and side
    // chats. Membership refreshes on spawn/explicit creation; the live working
    // count still refreshes status as children start and end.
    let refresh = RwSignal::new(0u32);
    // And as subagents anywhere in the tree start or stop working (your own
    // messages to them leave no event here).
    let working = tree_working(session.root_id.clone().unwrap_or_else(|| session.id.clone()));
    let children = LocalResource::new({
        let id = session.id.clone();
        move || {
            spawns.get();
            refresh.track();
            working.get();
            api::children(id.clone())
        }
    });
    let child_list = Memo::new(move |_| children.get().and_then(Result::ok).unwrap_or_default());
    provide_context(Subagents::new(events, child_list));

    // Side chats branch off any session; subagents are not rewound.
    let can_branch = !session.incognito;
    let can_rewind = session.parent_call_id.is_none();
    let rewind_ready = Signal::derive(move || feed.synced.get() && !feed.stream_failed.get());
    // A side chat's setup (prompt, tools) is the parent's: not worth a line.
    let side = session.fork_seq.is_some();
    let asking = RwSignal::new(None::<u64>);
    let rewinding = RwSignal::new(None::<u64>);
    let withdrawn = RwSignal::new(HashSet::<String>::new());
    let withdrawal_notes = RwSignal::new(HashMap::<String, String>::new());
    // Kept outside disappearing rows, including the eagerly loaded files.
    let draft_files = StoredValue::new_local(HashMap::<String, MessageFiles>::new());
    Effect::new(move || {
        queued.with(|rows| draft_files.update_value(|files| files.retain(|id, _| rows.iter().any(|q| &q.command_id == id))));
    });
    let take_back = Callback::new(move |q: QueuedInput| {
        if withdrawn.with_untracked(|ids| ids.contains(&q.command_id)) {
            return;
        }
        let Some(draft) = feed.composer.get_untracked() else { return };
        let Some(files) = draft_files.with_value(|m| m.get(&q.command_id).cloned()) else { return };
        let ready_files = files.peek().and_then(|r| r.as_ref().ok()).cloned();
        let ticket = draft.insert(q.text.clone(), ready_files.clone().unwrap_or_default());
        withdrawn.update(|ids| {
            ids.insert(q.command_id.clone());
        });
        withdrawal_notes.update(|notes| {
            notes.remove(&q.command_id);
        });
        if ready_files.is_none() {
            draft.loading.update(|n| *n += 1);
        }
        spawn_local(async move {
            // Never retire the server's only copy before recovering its files.
            let recovered = files.await;
            if draft.text.is_disposed() {
                return;
            }
            if ready_files.is_none() {
                if let Ok(files) = &recovered {
                    draft.attachments(ticket, files.clone());
                }
                draft.loading.update(|n| *n -= 1);
            }
            let result = match recovered {
                Ok(_) => api::take_back(id.get_value(), q.command_id.clone()).await,
                Err(e) => Err((e, true)),
            };
            if draft.text.is_disposed() {
                return;
            }
            draft_files.update_value(|m| {
                m.remove(&q.command_id);
            });
            // A withdrawal response can race a reconnect's buffered replay:
            // never restore a waiting row (or roll back its recovered draft)
            // after the durable User has already arrived, even before Synced.
            let recorded = events.with_untracked(|evs| feed.replay.with_value(|replay| input_is_placed(&q.command_id, replay, evs)));
            if recorded || result.as_ref().is_err_and(|(e, _)| e == "The agent has this message") {
                withdrawal_notes.update(|notes| {
                    notes.insert(
                        q.command_id,
                        "The agent had already read this, so it wasn't taken back. Your text is still in the box.".into(),
                    );
                });
            } else if let Err((reason, refused)) = result {
                if refused {
                    draft.rollback(ticket);
                }
                withdrawal_notes.update(|notes| {
                    notes.insert(q.command_id.clone(), format!("This couldn't be taken back. {reason}"));
                });
                withdrawn.update(|ids| {
                    ids.remove(&q.command_id);
                });
                queued.update(|rows| {
                    if !rows.iter().any(|row| row.command_id == q.command_id) {
                        rows.push(q);
                    }
                });
            }
        });
    });
    // One phone picker for the transcript, not one modal/listener per message.
    // Selecting its context never changes the draft or starts an action.
    let message_actions = RwSignal::new(None::<u64>);
    let actions_open = RwSignal::new(false);
    let actions_present = crate::util::presence(move || actions_open.get());
    let actions_panel = NodeRef::<leptos::html::Div>::new();
    crate::util::modal(actions_open, actions_panel);
    let actions_pop = StoredValue::new(crate::util::escapable(
        move || actions_open.get(),
        move || {
            actions_open.try_set(false);
        },
    ));
    // Words you pick in the transcript, quoted into your message
    // (docs/capture.md §5).
    let quote_in = Callback::new(move |q: String| {
        if let Some(d) = feed.composer.get_untracked() {
            let quoted = q.lines().map(|l| format!("> {l}")).collect::<Vec<_>>().join("\n");
            d.text.update(|t| {
                if !t.is_empty() && !t.ends_with("\n\n") {
                    t.push_str(if t.ends_with('\n') { "\n" } else { "\n\n" });
                }
                t.push_str(&quoted);
                t.push_str("\n\n");
            });
            if let Some(a) = d.area.get_untracked() {
                let _ = a.focus();
            }
        }
    });
    let actions_context = Memo::new(move |_| {
        events.with(|evs| {
            evs.iter()
                .find(|e| Some(e.seq) == message_actions.get())
                .map(|e| message_action_context(&e.kind))
                .unwrap_or(("Message", String::new()))
        })
    });
    // Events no longer counting since a rewind: seq → the Rewound's seq;
    // and the human messages/text replies each rewind covers.
    let rewound = Memo::new(move |_| events.with(|evs| rewound_events(evs)));
    let actions_can_rewind = Memo::new(move |_| {
        can_rewind
            && message_actions.get().is_some_and(|seq| {
                events.with(|evs| evs.iter().any(|e| e.seq == seq && own_message(&e.kind)))
                    && rewound.with(|(by, _)| !by.contains_key(&seq))
            })
    });
    // What's drawn: the window (before it, only the summary's events), to
    // the end or where a jump stops it; while finished turns fold, each one
    // row (its events too when open), so a long session draws fewer.
    let pieces = Memo::new(move |_| {
        let (from, to) = (from.get(), to.get().unwrap_or(u64::MAX));
        events.with(|evs| {
            let shown = &evs[evs.partition_point(|e| e.seq < from)..evs.partition_point(|e| e.seq < to)];
            match timeline {
                Some(tl) if tl.fold.get() => rewound.with(|(by, _)| tl.pieces(shown, to == u64::MAX, |seq| by.contains_key(&seq))),
                _ => shown.iter().cloned().map(Box::new).map(crate::timeline::Piece::Event).collect::<Vec<_>>(),
            }
        })
    });
    // Rewinds whose events are shown.
    let shown = RwSignal::new(std::collections::HashSet::<u64>::new());
    // A side chat just started here opens expanded.
    let opened = RwSignal::new(None::<String>);
    let defaults = StoredValue::new((session.connection_id.clone(), session.model.clone(), session.effort.clone().unwrap_or_default()));
    let on_done = Callback::new(move |s: Option<Session>| {
        asking.set(None);
        if let Some(s) = s {
            opened.set(Some(s.id));
            refresh.update(|n| *n += 1);
        }
    });

    let stream_text = Memo::new(move |_| streaming.with(|s| s.text.clone()));
    const REPLY_SPACE: &str = "min-h-11 pr-12 md:min-h-0 md:pr-0 md:pb-7";
    let stream_thinking = Memo::new(move |_| streaming.with(|s| s.thinking.clone()));
    let stream_status = Memo::new(move |_| streaming.with(|s| s.status.clone()));
    let stream_calls = Memo::new(move |_| {
        streaming.with(|s| s.calls.iter().map(|(id, name, args)| (id.clone(), name.clone(), call_preview(args))).collect::<Vec<_>>())
    });
    // One subscriber per transcript on each application-wide setting. Rows
    // subscribe locally and keep their keyed DOM when a preference changes.
    let thinking_setting = crate::settings::show_thinking();
    let show_thinking = Memo::new(move |_| thinking_setting.get());
    // When each entry's previous one was: days and long pauses are marked
    // between entries.
    let time_setting = crate::settings::transcript_times();
    let times = Memo::new(move |_| time_setting.get());
    let display = EventDisplay { paths, show_thinking };
    let before = Memo::new(move |_| {
        events.with(|evs| {
            let mut m = HashMap::new();
            let mut prev = None;
            for e in evs {
                m.insert(e.seq, prev);
                prev = Some(e.ts);
            }
            m
        })
    });
    let has_text = Memo::new(move |_| stream_text.with(|t| !t.is_empty()));
    let has_thinking = Memo::new(move |_| show_thinking.get() && stream_thinking.with(|t| !t.is_empty()));
    // What arrives once the transcript is drawn fades in (not what it opens with).
    let arrived = Arrived(StoredValue::new(false));
    provide_context(arrived);
    Effect::new(move || {
        if feed.synced.get() {
            request_animation_frame(move || arrived.0.set_value(true));
        }
    });

    view! {
        // A long unbroken string (a path, a URL) wraps instead of widening it.
        <div node_ref=feed.index.root class="flex flex-col gap-4 [overflow-wrap:anywhere]">
            // Events are append-only: keyed by seq, each renders once, so
            // expanded cards stay open while the turn continues (a folded
            // turn's row too, as it opens and folds).
            {move || feed.more().then(|| view! {
                <div node_ref=top class="flex items-end justify-center" style:padding-top=move || format!("{}px",feed.index.above.get())>
                    <button class="text-xs text-muted underline" on:click=move |_| earlier()>
                        {move || if feed.loading.get() { "Loading earlier messages…" } else { "Earlier messages" }}
                    </button>
                </div>
            })}
            <For each=move || pieces.get() key=crate::timeline::Piece::key let:piece>
                {match piece {
                    crate::timeline::Piece::Turn(span) => match timeline {
                        Some(tl) => view! { <crate::timeline::TurnRow session=id.get_value() span timeline=tl /> }.into_any(),
                        None => ().into_any(),
                    },
                    crate::timeline::Piece::Event(e) => {
                        let seq = e.seq;
                        let command_id = StoredValue::new(match &e.kind { EventKind::User { command_id, .. } => Some(command_id.clone()), _ => None });
                        let only_thinking = thinking_only(&e.kind);
                        let anchorable = can_branch && can_anchor(&e.kind);
                        let task_notification = matches!(&e.kind, EventKind::User { command, .. } if command == "task-notification");
                        let is_user = own_message(&e.kind);
                        let by = move || rewound.with(|(by, _)| by.get(&seq).copied());
                        let hidden = move || by().is_some_and(|r| !shown.with(|s| s.contains(&r)));
                        let marker = match &e.kind {
                            EventKind::Rewound { to_seq, restored_files, restore_error, .. } => {
                                Some((*to_seq, *restored_files, restore_error.clone()))
                            }
                            _ => None,
                        };
                        // A reply's text was already showing as it streamed; its tool cards fade in themselves.
                        let arrive = if matches!(e.kind, EventKind::Assistant { .. }) { "" } else { Arrived::class() };
                        // Its time: under your messages and what arrives on its own
                        // (or every entry, as set), else when you point at it.
                        let ts = e.ts;
                        let arrives = matches!(&e.kind, EventKind::User { .. })
                            || matches!(&e.kind, EventKind::BackgroundTask { state, .. } if state != "started");
                        // Every entry: those that show something (not turn bookkeeping,
                        // usage, results drawn with their call, or hidden thinking).
                        let shows = matches!(
                            &e.kind,
                            EventKind::User { .. }
                                | EventKind::Assistant { .. }
                                | EventKind::Error { .. }
                                | EventKind::Notice { .. }
                                | EventKind::PlaceChanged { .. }
                                | EventKind::Question { .. }
                                | EventKind::Approval { .. }
                                | EventKind::Output { .. }
                                | EventKind::Memory { .. }
                                | EventKind::SubagentSpawned { .. }
                                | EventKind::ModelSwitched { .. }
                                | EventKind::Compaction { .. }
                        ) || arrives;
                        let captioned = move || match times.get() {
                            c6_api::TranscriptTimes::All => shows && !(only_thinking && !show_thinking.get()),
                            c6_api::TranscriptTimes::Exchanges => arrives,
                            c6_api::TranscriptTimes::Off => false,
                        };
                        // Hover time must not turn an otherwise empty bookkeeping
                        // row into a message. Keep the extra visible render_event
                        // cases without changing the caption settings above.
                        let hover_time = match &e.kind {
                            EventKind::Started { .. } => !side,
                            EventKind::Rewound { .. } => true,
                            EventKind::SubagentSpawned { .. } => false,
                            _ => shows,
                        };
                        let ended = match &e.kind {
                            EventKind::TurnEnded { reason, turn, .. } => {
                                Some((*turn, matches!(reason, TurnEndReason::Interrupted | TurnEndReason::WorkerRestarted)))
                            }
                            _ => None,
                        };
                        let hover_visible = move || {
                            !(only_thinking && !show_thinking.get())
                                && (hover_time || ended.is_some_and(|(turn, note)| note || usage.with(|u| u.turns.contains_key(&turn))))
                        };
                        let divider = move || {
                            if times.get() == c6_api::TranscriptTimes::Off || hidden() || (only_thinking && !show_thinking.get()) {
                                return None;
                            }
                            let label = match before.with(|m| m.get(&seq).copied().flatten()) {
                                Some(p) if crate::when::same_day(p, ts) && ts - p >= PAUSE_MS => format!("{} later", pause(ts - p)),
                                Some(p) if crate::when::same_day(p, ts) => return None,
                                _ => crate::when::heading(ts),
                            };
                            Some(view! {
                                <div class="my-1 flex items-center gap-2 text-[10px] text-muted">
                                    <span class="h-px flex-1 bg-zinc-200 dark:bg-zinc-800"></span>
                                    <span title=crate::when::full(ts)>{label}</span>
                                    <span class="h-px flex-1 bg-zinc-200 dark:bg-zinc-800"></span>
                                </div>
                            })
                        };
                        view! {
                            {divider}
                            <div
                                id=format!("{}-e{seq}", id.get_value())
                                class=move || format!("c6-transcript-row group relative {arrive} {} {} {}",
                                    if anchorable {
                                        if is_user { "" }
                                        else if task_notification { "min-h-11 pr-12 md:min-h-0 md:pr-0" }
                                        else { REPLY_SPACE }
                                    } else { "" },
                                    if hidden() || (only_thinking && !show_thinking.get()) { "hidden" } else { "" },
                                    if by().is_some() { "opacity-50" } else { "" })
                            >
                                {match marker {
                                    Some((to_seq, restored, err)) => {
                                        let what = events.with_untracked(|evs| evs.iter().find_map(|x| match &x.kind {
                                            EventKind::User { text, .. } if x.seq == to_seq => Some(text.chars().take(60).collect::<String>()),
                                            _ => None,
                                        })).unwrap_or_default();
                                        let files = if restored { " · files restored".to_owned() } else if err.is_empty() { String::new() } else { format!(" · files not restored: {err}") };
                                        view! {
                                            <div class="flex flex-wrap items-center gap-2 rounded-md border border-dashed border-zinc-300 px-3 py-1.5 text-xs text-muted dark:border-zinc-700">
                                                <span>{crate::icons::undo()}" "{format!("Rewound to before “{what}”{files}")}</span>
                                                <span class="flex-1"></span>
                                                <button class="underline" on:click=move |_| shown.update(|s| if !s.remove(&seq) { s.insert(seq); })>
                                                    {move || {
                                                        let count = rewind_count_label(rewound.with(|(_, c)| c.get(&seq).copied().unwrap_or_default()));
                                                        if shown.with(|s| s.contains(&seq)) { format!("hide {count}") } else { format!("show {count}") }
                                                    }}
                                                </button>
                                            </div>
                                        }.into_any()
                                    }
                                    None => (!(side && matches!(e.kind, EventKind::Started { .. }))).then(|| render_event(&id.get_value(), &e, results, decided, streaming, usage, display)).into_any(),
                                }}
                                {move || if captioned() {
                                    view! {
                                        <p class=format!("mt-0.5 text-[10px] text-muted {}", if is_user { "text-right" } else { "" }) title=crate::when::full(ts)>
                                            {crate::when::time(ts)}
                                        </p>
                                    }.into_any()
                                } else if hover_visible() {
                                    view! {
                                        <span class="pointer-events-none absolute right-0 top-0 z-10 rounded bg-white/90 px-1 text-[10px] text-muted opacity-0 shadow-sm transition group-hover:opacity-100 dark:bg-zinc-900/90">
                                            {crate::when::full(ts)}
                                        </span>
                                    }.into_any()
                                } else {
                                    ().into_any()
                                }}
                                {anchorable.then(|| view! {
                                    // Non-user transcript entries retain the phone picker.
                                    // Read messages expose their two quiet actions directly.
                                    <div class=if is_user { "hidden" } else { "absolute right-0 top-0 md:hidden" }>
                                    <button type="button" class="flex size-11 items-center justify-center rounded-md text-muted hover:bg-zinc-100 focus-visible:ring-2 focus-visible:ring-sky-500/60 dark:hover:bg-zinc-800"
                                        aria-label="Message actions" title="Message actions" aria-haspopup="dialog"
                                        aria-expanded=move || (actions_open.get() && message_actions.get() == Some(seq)).to_string()
                                        data-pop=move || if message_actions.get() == Some(seq) { actions_pop.get_value() } else { String::new() }
                                        on:click=move |ev| {
                                            use wasm_bindgen::JsCast;
                                            ev.stop_propagation();
                                            // Safari doesn't focus tapped buttons. Mark the real
                                            // opener before modal() captures where to return.
                                            if let Some(el) = ev.current_target().and_then(|t| t.dyn_into::<web_sys::HtmlElement>().ok()) {
                                                let options = web_sys::FocusOptions::new();
                                                options.set_prevent_scroll(true);
                                                let _ = el.focus_with_options(&options);
                                            }
                                            message_actions.set(Some(seq));
                                            actions_open.set(true);
                                        }>{crate::icons::ellipsis()}</button>
                                    </div>
                                    // A quiet notice may be narrower than its actions. Let
                                    // those wrap below it, never over its disclosure/icon.
                                    <div class=if is_user {
                                        "mt-1 flex justify-end gap-4 text-muted [@media(pointer:coarse)]:pr-2"
                                    } else if task_notification {
                                        "mt-1 hidden flex-wrap justify-end gap-1 opacity-0 transition group-hover:opacity-100 md:flex"
                                    } else {
                                        "absolute bottom-0 right-0 hidden gap-1 opacity-0 transition group-hover:opacity-100 md:flex"
                                    }>
                                        {move || (can_rewind && is_user && by().is_none()).then(|| view! {
                                            <button class="relative flex h-7 w-7 items-center justify-center rounded-md hover:bg-zinc-100 dark:hover:bg-zinc-800 [@media(pointer:coarse)]:after:absolute [@media(pointer:coarse)]:after:-inset-2"
                                                title="Rewind" aria-label="Rewind" prop:disabled=move || rewinding.with(Option::is_some)
                                                on:click=move |_| rewinding.set(Some(seq))>{crate::icons::undo()}</button>
                                        })}
                                        <button class=if is_user { "relative flex h-7 w-7 items-center justify-center rounded-md hover:bg-zinc-100 dark:hover:bg-zinc-800 [@media(pointer:coarse)]:after:absolute [@media(pointer:coarse)]:after:-inset-2" } else { UBTN }
                                            title=if is_user { "Ask" } else { "Ask about this in a side chat" } aria-label="Ask" on:click=move |_| asking.set(Some(seq))>{crate::icons::corner_down_right()}{(!is_user).then_some(" Ask")}</button>
                                    </div>
                                })}
                            </div>
                            {move || command_id.with_value(|id| id.as_ref().and_then(|id| withdrawal_notes.with(|notes| notes.get(id).cloned()))).map(|note| view! {
                                <p class="text-right text-xs text-muted" role="status">{note}</p>
                            })}
                            // Where you left off, while you catch up.
                            {move || here.get().filter(|(s, _)| *s == seq).map(|(_, at)| view! {
                                <crate::catchup::YouWereHere session=id.get_value() at />
                            })}
                            {move || rewinding.get().filter(|s| *s == seq).map(|_| view! {
                                <RewindPanel session=id.get_value() seq events ready=rewind_ready composer=feed.composer on_done=Callback::new(move |_| rewinding.set(None)) />
                            })}
                            <For
                                each=move || child_list.with(|cs| cs.iter().filter(|c| c.fork_seq == Some(seq)).cloned().collect::<Vec<_>>())
                                key=|c| c.id.clone()
                                let:c
                            >
                                {let open = opened.get_untracked().as_deref() == Some(c.id.as_str()); side_chat(c, open)}
                            </For>
                            {move || (asking.get() == Some(seq)).then(|| view! {
                                <NewSideChat parent=id.get_value() anchor_seq=seq defaults=defaults.get_value() on_done />
                            })}
                        }.into_any()
                    }
                }}
            </For>
            {move || to.get().is_some().then(|| view! {
                <div node_ref=bottom class="flex items-start justify-center gap-3" style:padding-bottom=move || format!("{}px",feed.index.below.get())>
                    <button class="text-xs text-muted underline" on:click=move |_| feed.later()>"Later messages"</button>
                    <button class="text-xs text-muted underline" on:click=move |_| {
                        if let Some(chrome) = chrome {
                            chrome.go_latest.run(());
                        } else {
                            if let Some(Reach(reach)) = reach { reach.update(|r| { r.remove(&id.get_value()); }); }
                            feed.latest();
                            if let Some(Follow(f)) = follow { f.set(true) }
                        }
                    }>"Latest "{icon(Icon::ArrowDownToLine, Size::S14)}</button>
                </div>
            })}
            // The next Assistant event replaces this row before the cards.
            // Tool calls as the model writes them sit in the same row and
            // spacing as the message that replaces them, drawn like a closed
            // ToolCard, so the swap changes no height.
            <Show when=move || to.get().is_none() && (has_thinking.get() || has_text.get() || stream_calls.with(|c| !c.is_empty()))>
                <div class=format!("c6-transcript-row group relative {}", if can_branch { REPLY_SPACE } else { "" })>
                    <div class="space-y-2">
                        {move || has_thinking.get().then(|| view! { <Thinking text=stream_thinking show=show_thinking /> })}
                        {move || has_text.get().then(|| streaming_reply(stream_text, paths))}
                        {move || stream_calls.get().into_iter().map(|(_, name, preview)| {
                            let label = if name.is_empty() { "Tool".to_owned() } else { tool_label(&name).0 };
                            view! {
                                <div class="rounded-md border border-zinc-200 text-sm dark:border-zinc-800" role="status" data-live-call="">
                                    <div class="flex items-center gap-2 px-3 py-1.5">
                                        <span class="shrink-0 animate-spin text-xs text-blue-500">{icon(Icon::LoaderCircle, Size::S14)}</span>
                                        <span class="shrink-0 whitespace-nowrap text-xs font-semibold">{label}</span>
                                        <span class="min-w-0 flex-1 truncate font-mono text-xs text-muted">{preview}</span>
                                    </div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                    {move || (times.get() == c6_api::TranscriptTimes::All).then(|| view! {
                        <p class="invisible mt-0.5 text-[10px]" aria-hidden="true">"00:00"</p>
                    })}
                </div>
            </Show>
            // Keep failed deliveries recoverable.
            {move || queued.get().into_iter().filter_map(|q| q.rejected.map(|reason| view! {
                <div class="min-w-0 space-y-2 rounded-md border border-red-300 bg-red-50 px-3 py-2 text-sm text-red-800 dark:border-red-900 dark:bg-red-950 dark:text-red-200" data-rejected-command=q.command_id>
                    <div class="whitespace-pre-wrap">{q.text}</div>
                    <div class="flex flex-wrap items-start gap-2">
                        <span class="min-w-0 flex-1">{format!("Not delivered: {reason}")}</span>
                        <button class=format!("{UBTN} shrink-0 pointer-coarse:min-h-11 pointer-coarse:min-w-11") on:click=move |_| {
                            let id = id.get_value();
                            spawn_local(async move { let _ = api::dismiss_rejected(id).await; });
                        }>"Dismiss"</button>
                    </div>
                </div>
            })).collect_view()}
            // Waiting input follows everything above, including the live reply,
            // in the transcript's own scroll and follow-latest flow.
            <div class="space-y-2" data-waiting-messages="true">
                <For each=move || queued.with(|rows| withdrawn.with(|ids| {
                    rows.iter().filter(|q| q.rejected.is_none() && !ids.contains(&q.command_id)).map(|q| {
                        use futures::FutureExt;
                        if !draft_files.with_value(|m| m.contains_key(&q.command_id)) {
                            let files = api::message_draft(id.get_value(), q.command_id.clone()).boxed_local().shared();
                            draft_files.update_value(|m| { m.insert(q.command_id.clone(), files.clone()); });
                            spawn_local(async move { let _ = files.await; });
                        }
                        q.command_id.clone()
                    }).collect::<Vec<_>>()
                })) key=|cid| cid.clone() let:cid>
                    {let command_id = StoredValue::new(cid);
                    view! {
                        <Queued command_id queued session_id=id.get_value() take_back />
                        {move || withdrawal_notes.with(|notes| notes.get(&command_id.get_value()).cloned()).map(|note| view! {
                            <p class="text-right text-xs text-muted" role="status">{note}</p>
                        })}
                    }}
                </For>
            </div>
            // One compact line in the reading column's existing bottom gutter:
            // status/usage/tasks never add height, even when they arrive apart.
            // Phones already combine their status outside the scroll box.
            <div class="absolute bottom-1 inset-x-4 hidden h-6 items-center gap-3 text-xs text-muted md:flex" data-transcript-status="true">
                <div class="flex min-w-0 flex-1 items-center gap-2">
                {move || stream_status.with(|s| s.starts_with("Waiting: automatic turn limit").then(|| s.clone()))}
                {move || running.get().then(|| view! {
                        <span class="h-2 w-2 shrink-0 animate-pulse rounded-full bg-blue-500"></span>
                        <span class="max-w-[60%] shrink-0 truncate" data-working-label="true" title=move || stream_status.get()>
                            {move || stream_status.with(|s| if s.is_empty() { "Working…".to_owned() } else { s.clone() })}
                        </span>
                        <span class="min-w-0 flex-1 truncate font-mono text-[11px]" data-turn-stats="true" tabindex="0"
                            aria-label=move || usage.with(|u| u.current_line(now.get())).map(|s| format!("This turn: {s}"))
                            title=move || usage.with(|u| u.current_line(now.get())).map(|s| format!("This turn: {s}"))>
                            {move || usage.with(|u| u.current_line(now.get()))}
                        </span>
                })}
                </div>
                {chrome.map(|chrome| view! {
                    <Show when=move || phone_background_count(chrome) != 0>
                        <button class="inline-flex shrink-0 items-center gap-1 whitespace-nowrap text-xs text-sky-700 dark:text-sky-400" data-status-tasks="true" on:click=move |ev| chrome.toggle_glance(ev.current_target().and_then(|t| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(t).ok()))>
                            {crate::icons::hourglass()}{move || crate::tasks::running_line(phone_background_count(chrome), 0)}{crate::icons::chevron_right()}
                        </button>
                    </Show>
                })}
            </div>
            <crate::capture::SelectionCapture session=id.get_value() on_quote=quote_in />
            <Show when=move || actions_present.get()>
                <leptos::portal::Portal>
                    <BottomSheet open=actions_open label="Message actions" panel=actions_panel pop=actions_pop.get_value() class="phone-message-actions" instant=true>
                        <div class="space-y-1 px-2 pb-3">
                            <h2 class="font-medium">"Message actions"</h2>
                            <p class="text-xs font-medium text-muted">{move || actions_context.get().0}</p>
                            <p class="line-clamp-2 break-words text-sm text-muted">{move || actions_context.get().1}</p>
                        </div>
                        <button type="button" class="flex min-h-12 w-full items-center gap-3 rounded-md px-3 text-left hover:bg-zinc-100 dark:hover:bg-zinc-800"
                            on:click=move |_| {
                                actions_open.set(false);
                                asking.set(message_actions.get_untracked());
                            }>{crate::icons::corner_down_right()}"Ask in a side chat"</button>
                        <crate::capture::EntryCapture session=id.get_value() seq=Signal::derive(move || message_actions.get())
                            text=Signal::derive(move || actions_context.get().1) on_quote=quote_in
                            done=Callback::new(move |()| actions_open.set(false)) />
                        {move || actions_can_rewind.get().then(|| view! {
                            <div class="mt-2 border-t border-zinc-200 pt-2 dark:border-zinc-700">
                                <button type="button" class="flex min-h-12 w-full items-center gap-3 rounded-md px-3 text-left hover:bg-zinc-100 dark:hover:bg-zinc-800"
                                    prop:disabled=move || rewinding.with(Option::is_some)
                                    on:click=move |_| {
                                        actions_open.set(false);
                                        if let Some(seq) = message_actions.get_untracked() { rewinding.set(Some(seq)); }
                                    }>{crate::icons::undo()}"Rewind…"</button>
                            </div>
                        })}
                    </BottomSheet>
                </leptos::portal::Portal>
            </Show>
        </div>
    }
}

/// Only truthful, local information belongs in the phone's conditional row.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PhoneStatusState {
    working: bool,
    waiting: usize,
    background: usize,
    failed: bool,
}

impl PhoneStatusState {
    fn visible(self) -> bool {
        self.working || self.waiting > 0 || self.background > 0 || self.failed
    }
}

/// Kept independent of browser hooks so the local states can be SSR-tested.
/// Only state changes replace the row; live text/stats retain its opener.
fn phone_status_row(state: PhoneStatusState, show: Callback<()>, status: Signal<String>, turn: Signal<Option<String>>) -> AnyView {
    if !state.visible() {
        return ().into_any();
    }
    let primary = if state.waiting > 0 {
        Some((format!("Waiting on you {}", state.waiting), "text-amber-700 dark:text-amber-300", crate::icons::triangle_alert()))
    } else if state.working {
        Some((
            "Working…".into(),
            "text-sky-700 dark:text-sky-400",
            view! {
                <span class="relative inline-flex shrink-0">
                    <span class="animate-spin inline-flex">{crate::icons::loader_circle()}</span>
                    <span class="absolute inset-1 animate-pulse rounded-full bg-blue-500"></span>
                </span>
            }
            .into_any(),
        ))
    } else if state.failed {
        Some(("Last turn failed".into(), "text-red-600 dark:text-red-400", crate::icons::circle_x()))
    } else {
        None
    };
    let background = (state.background > 0).then(|| crate::tasks::running_line(state.background, 0));
    let label = primary.iter().map(|(label, _, _)| label.as_str()).chain(background.as_deref()).collect::<Vec<_>>().join(". ");
    view! {
        <div class="relative flex h-11 items-center bg-zinc-50 pl-3 pr-7 text-[11px] min-[360px]:text-xs pointer-fine:hover:bg-zinc-100 dark:bg-zinc-900 dark:pointer-fine:hover:bg-zinc-800" data-phone-status="true">
            <div class="flex min-w-0 flex-1 items-center gap-2 overflow-hidden whitespace-nowrap">
                <span class="flex min-w-0 flex-1 items-center gap-1 leading-4 text-muted">
                {primary.map(|(label, tone, icon)| view! {
                    <span role="status" class=format!("flex max-w-[60%] shrink-0 items-center gap-1 {tone}")>
                        {icon}<span class="truncate" data-working-label="true">{move || {
                            let stream = status.get();
                            if state.working && state.waiting == 0 && !stream.is_empty() { stream } else { label.clone() }
                        }}</span>
                    </span>
                })}
                // The extra pixel keeps all of "12s…" despite fractional ch/layout rounding.
                {state.working.then(|| view! {
                    <span class={if state.background > 0 {
                        "min-w-0 flex-1 truncate font-mono text-[11px] max-[360px]:max-w-[calc(4ch+1px)]"
                    } else {
                        "min-w-0 flex-1 truncate font-mono text-[11px]"
                    }} data-turn-stats="true"
                        title=move || turn.get().map(|line| format!("This turn: {line}"))>{move || turn.get()}</span>
                })}
                </span>
                {background.map(|label| view! {
                    <span role="status" class="flex shrink-0 items-center gap-1 leading-4 text-sky-700 dark:text-sky-400" data-status-tasks="true">
                        {crate::icons::hourglass()}<span class="truncate">{label}</span>
                    </span>
                })}
            </div>
            <button type="button" class="absolute inset-0 flex w-full items-center justify-end border-t border-zinc-200 px-3 outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-sky-500 dark:border-zinc-800"
                aria-label=move || {
                    let stream = status.get();
                    let primary = if state.working && state.waiting == 0 && !stream.is_empty() { label.replacen("Working…", &stream, 1) } else { label.clone() };
                    let stats = if state.working { turn.get().map(|line| format!(". This turn: {line}")).unwrap_or_default() } else { String::new() };
                    format!("{primary}{stats}. Open session status details")
                }
                title=move || if state.working { turn.get().map(|line| format!("This turn: {line}")) } else { None }
                aria-haspopup="dialog" on:click=move |_| show.run(())>
                {crate::icons::chevron_right()}
            </button>
        </div>
    }.into_any()
}

fn phone_background_count(chrome: SessionChrome) -> usize {
    chrome.background.get()
}

/// The most recent turn, not the most recent error anywhere in the transcript.
/// A new turn or successful/interrupted finish clears the old failure. The
/// session row supplies the result when viewing an older window of events.
fn last_turn_failure(evs: &[Event], fallback: Option<TurnEndReason>) -> Option<String> {
    let last = evs.iter().rposition(|e| matches!(e.kind, EventKind::TurnStarted { .. } | EventKind::TurnEnded { .. }));
    let reason = match last.map(|i| &evs[i].kind) {
        Some(EventKind::TurnStarted { .. }) => return None,
        Some(EventKind::TurnEnded { reason: TurnEndReason::WorkerRestarted, failure: Some(f), .. }) if !f.detail.is_empty() => {
            return Some(f.detail.clone());
        }
        Some(EventKind::TurnEnded { reason, .. }) => Some(*reason),
        _ => fallback,
    };
    let default = match reason? {
        TurnEndReason::Error => "The last turn ended with an error.",
        TurnEndReason::WorkerRestarted => "The worker restarted during the last turn.",
        TurnEndReason::Unknown => "The last turn ended without a recorded result.",
        TurnEndReason::Completed | TurnEndReason::Interrupted => return None,
    };
    Some(
        last.and_then(|at| {
            evs[..at].iter().rev().take_while(|e| !matches!(e.kind, EventKind::TurnStarted { .. })).find_map(|e| match &e.kind {
                EventKind::Error { message, .. } => Some(message.clone()),
                _ => None,
            })
        })
        .unwrap_or_else(|| default.into()),
    )
}

/// A fixed 44px sibling of ScrollBox and Composer, never an overlay. Even
/// quiet/idle reserves the slot: status and task changes cannot resize the
/// transcript or compete with its single follow/scroll controller.
#[component]
fn PhoneStatus(chrome: SessionChrome, streaming: RwSignal<Streaming>, latest: Signal<bool>) -> impl IntoView {
    let row = NodeRef::<leptos::html::Div>::new();
    let open = RwSignal::new(false);
    let now = RwSignal::new(now_ms());
    let ticker = set_interval_with_handle(move || now.set(now_ms()), std::time::Duration::from_secs(1)).ok();
    on_cleanup(move || {
        if let Some(t) = ticker {
            t.clear();
        }
    });
    let status = Signal::derive(move || streaming.with(|s| s.status.clone()));
    let turn = Signal::derive(move || chrome.usage.with(|u| u.current_line(now.get())));
    let live = api::live();
    let failure = Memo::new(move |_| {
        if chrome.running.get() {
            return None;
        }
        let session = live
            .sessions
            .with(|ss| ss.iter().find(|s| s.id == chrome.id.get_value()).cloned())
            .or_else(|| chrome.detail.get().and_then(Result::ok).map(|d| d.session));
        session.as_ref().and_then(|s| s.liveness_loss.clone()).or_else(|| {
            chrome.events.with(|evs| last_turn_failure(if latest.get() { evs } else { &[] }, session.and_then(|s| s.end_reason)))
        })
    });
    let state = Memo::new(move |_| PhoneStatusState {
        working: chrome.running.get(),
        waiting: chrome.waiting.with(Vec::len)
            + usize::from(
                live.sessions.with(|ss| ss.iter().any(|s| s.id == chrome.id.get_value() && (s.notices_need_you || s.recovery_stuck))),
            ),
        background: phone_background_count(chrome),
        failed: failure.with(Option::is_some),
    });
    let visible = Memo::new(move |_| state.get().visible());
    let details_present = crate::util::presence(move || open.get());
    view! {
        <div node_ref=row class="relative h-11 shrink-0 md:hidden" data-phone-status-slot="true">
            <div class="absolute inset-x-0 bottom-0" data-open=move || visible.get().to_string() inert=move || !visible.get()>
                {move || phone_status_row(state.get(), Callback::new(move |_| open.set(true)), status, turn)}
            </div>
        </div>
        <Show when=move || details_present.get()>
            <PhoneStatusDetails chrome open failure />
        </Show>
    }
}

/// A portal avoids the tile's transform/overflow clipping. The same complete
/// waiting list drives this and the header; each Show uses the existing jump
/// (including folded/off-window cards and children). Held notices and the
/// existing task inspector live here, not in a second pinned waiting row.
#[component]
fn PhoneStatusDetails(chrome: SessionChrome, open: RwSignal<bool>, failure: Memo<Option<String>>) -> impl IntoView {
    let dialog = NodeRef::<leptos::html::Div>::new();
    let pop = crate::util::escapable(
        move || open.get(),
        move || {
            open.try_set(false);
        },
    );
    Effect::new(move || {
        if open.get()
            && let Some(el) = dialog.get()
        {
            let _ = el.focus();
        }
    });
    view! {
        <leptos::portal::Portal>
            <div class="c6-presence phone-dialog fixed inset-0 z-50 flex items-end justify-center p-2 md:items-center"
                data-open=move || open.get().to_string() inert=move || !open.get()>
                <div class="c6-scrim c6-presence absolute inset-0 bg-black/30" data-open=move || open.get().to_string() inert=move || !open.get() on:click=move |_| open.set(false)></div>
                <div node_ref=dialog data-pop=pop.clone() role="dialog" aria-modal="true" aria-label="Session status" tabindex="-1"
                    class="c6-sheet c6-pane c6-presence relative max-h-[80dvh] w-full max-w-lg space-y-3 overflow-y-auto rounded-lg bg-white p-4 text-sm shadow-xl dark:bg-zinc-900"
                    data-open=move || open.get().to_string() inert=move || !open.get()
                    on:click=|ev| ev.stop_propagation()>
                    <div class="flex items-center justify-between">
                        <h2 class="font-medium">"Session status"</h2>
                        <button class=format!("{BUTTON_QUIET} min-h-11") on:click=move |_| open.set(false)>{crate::icons::x()}"Close"</button>
                    </div>
                    {move || chrome.waiting.get().into_iter().map(|w| view! {
                        <div class="flex items-center gap-3 rounded-md bg-amber-50 p-2 dark:bg-amber-950">
                            <span class="min-w-0 flex-1 break-words text-amber-800 dark:text-amber-300">{w.what.clone()}</span>
                            <button class=format!("{BUTTON} min-h-11") on:click=move |_| { open.set(false); chrome.go_waiting(w.clone()); }>"Show"</button>
                        </div>
                    }).collect_view()}
                    {move || failure.get().map(|message| view! { <ErrorBox message /> })}
                    <Show when=move || chrome.running.get() && chrome.waiting.with(Vec::is_empty)>
                        <p class="text-muted">"The agent is working on this turn."</p>
                    </Show>
                    <BackgroundWork chrome visible=Signal::derive(move || open.get()) on_done=Callback::new(move |_| open.set(false)) />
                </div>
            </div>
        </leptos::portal::Portal>
    }
}

/// An answerable card, independent of whether its events are drawn.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Waiting {
    pub(crate) what: String,
    kind: String,
    title: String,
    target: WaitingTarget,
}

#[derive(Clone, Debug, PartialEq)]
enum WaitingTarget {
    Decision(i64),
    Call { session: String, call: String, seq: Option<u64> },
}

pub(crate) fn waiting_card_id(session: &str, call: &str) -> String {
    format!("waiting-{session}-{call}")
}

fn waiting_call_seq(evs: &[Event], call: &str) -> Option<u64> {
    evs.iter().find_map(|e| match &e.kind {
        EventKind::Approval { call_id, state, .. } if call_id == call && state == "requested" => Some(e.seq),
        EventKind::Question { call_id, state, .. } if call_id == call && state == "asked" => Some(e.seq),
        _ => None,
    })
}

/// The head's open decisions are authoritative, even outside the loaded
/// event window. A loaded event gives a more precise jump within this pane.
fn waiting_on_you(session: &str, evs: &[Event], items: &[c6_api::AttentionItem]) -> Vec<Waiting> {
    items
        .iter()
        .filter_map(|i| {
            let target = match (i.kind.as_str(), &i.session_id, &i.call_id) {
                ("approval" | "question", Some(s), Some(call)) => {
                    let seq = (s == session).then(|| waiting_call_seq(evs, call)).flatten();
                    WaitingTarget::Call { session: s.clone(), call: call.clone(), seq }
                }
                _ => WaitingTarget::Decision(i.decision_id?),
            };
            let child = matches!(&target, WaitingTarget::Call { session: s, .. } if s != session);
            Some(Waiting {
                what: format!("{}: {}{}", i.kind, i.title, if child { format!(" · {}", i.detail) } else { String::new() }),
                kind: i.kind.clone(),
                title: i.detail.clone(),
                target,
            })
        })
        .collect()
}

/// One line per waiting card, in the held-notices style, outside the
/// transcript's scroll area so an old/offscreen thread can't hide it.
#[component]
fn SubagentWaiting(chrome: SessionChrome) -> impl IntoView {
    move || {
        let id = chrome.id.get_value();
        let children = chrome.waiting.with(|ws| {
            ws.iter().filter(|w| matches!(&w.target, WaitingTarget::Call { session, .. } if *session != id)).cloned().collect::<Vec<_>>()
        });
        (!children.is_empty()).then(|| view! {
            <div class=format!("{READING_ROW} shrink-0 px-4 pt-2")>
                <div class=format!("{READING} space-y-1 rounded-md border border-amber-300 bg-amber-50 px-3 py-2 text-sm dark:border-amber-800 dark:bg-amber-950")>
                    {children.into_iter().map(|w| {
                        let line = format!("1 {} waiting in {}", w.kind, w.title);
                        view! {
                            <div class="flex items-center gap-3">
                                <span class="min-w-0 flex-1 truncate text-amber-800 dark:text-amber-300" title=w.what.clone()>{line}</span>
                                <button class=BUTTON on:click=move |_| chrome.go_waiting(w.clone())>"Show"</button>
                            </div>
                        }
                    }).collect_view()}
                </div>
                {glance_room(chrome.wide)}
            </div>
        })
    }
}

/// Don't flash the held-notices box while an idle agent takes its input.
const NOTICE_GRACE_MS: i64 = 3_000;

#[derive(Clone, Debug, PartialEq)]
struct WaitingNotice {
    from: String,
    line: String,
    deliver_at_ms: i64,
    reason: String,
    hold: c6_api::NoticeHoldReason,
}

fn notice_backoff_evidence(hold: c6_api::NoticeHoldReason, reason: &str) -> Option<&str> {
    // Slowed delivery remains an automatic hold, including for older clients.
    if hold == c6_api::NoticeHoldReason::Collecting {
        reason.strip_prefix("collecting reports; slowing automatic delivery after ")
    } else {
        None
    }
}

fn notice_waiting_line(hold: c6_api::NoticeHoldReason, reason: &str) -> String {
    match hold {
        c6_api::NoticeHoldReason::Collecting => notice_backoff_evidence(hold, reason)
            .map(|evidence| format!("Automatic delivery is slowed: {evidence}"))
            .unwrap_or_else(|| "Collecting reports; delivering automatically in a few seconds.".into()),
        c6_api::NoticeHoldReason::Group => {
            if reason.starts_with("The agent is waiting for its group ") {
                reason.into()
            } else if reason.starts_with("group ") {
                format!("The agent is waiting for its {reason}. It will continue automatically.")
            } else if let Some((threshold, rest)) = reason.strip_prefix("waiting for ").and_then(|s| s.split_once(" in group ")) {
                let counts = threshold.split_once(" of ");
                let progress = rest.split_once(" (");
                if let (Some((target, total)), Some((group, finished))) = (counts, progress)
                    && let (Ok(target), Ok(done)) = (target.parse::<usize>(), finished.trim_end_matches(" finished)").parse::<usize>())
                {
                    return format!(
                        "The agent is waiting for its group {group}: {done} of {total} finished; waiting for {}. It continues automatically when its group is ready.",
                        target.saturating_sub(done)
                    );
                }
                "The agent continues automatically when its group is ready.".into()
            } else {
                // Older journals did not retain pending descriptions.
                format!("{reason}. The agent continues automatically when its group is ready.")
            }
        }
        c6_api::NoticeHoldReason::NeedsYou => {
            if reason.is_empty() {
                "These notices need you to deliver them.".into()
            } else if let Some(reason) = reason.strip_prefix("paused:") {
                format!("Automatic delivery is paused: {}", reason.trim())
            } else {
                reason.trim().into()
            }
        }
    }
}

/// Pending notices, retaining first-queue order and grace time but using the
/// latest metadata. The worker can append an updated wait reason while a
/// notice is still pending without enqueuing another input.
fn waiting_notices(evs: &[Event], now: i64) -> Vec<WaitingNotice> {
    let (rewound, _) = rewound_events(evs);
    let taken: std::collections::HashSet<&str> = evs
        .iter()
        .filter(|e| !rewound.contains_key(&e.seq))
        .filter_map(|e| match &e.kind {
            EventKind::User { command_id, .. } => Some(command_id.as_str()),
            _ => None,
        })
        .collect();
    let mut indices = std::collections::HashMap::new();
    let mut pending: Vec<(i64, &EventKind)> = Vec::new();
    for e in evs {
        if rewound.contains_key(&e.seq) {
            continue;
        }
        let EventKind::NoticeQueued { command_id, .. } = &e.kind else { continue };
        if subagent_progress(&e.kind).is_some() || taken.contains(command_id.as_str()) {
            continue;
        }
        let next = pending.len();
        let index = *indices.entry(command_id.as_str()).or_insert(next);
        if index == next {
            pending.push((e.ts, &e.kind));
        } else {
            pending[index].1 = &e.kind;
        }
    }
    pending
        .into_iter()
        .filter(|(ts, _)| now.saturating_sub(*ts) >= NOTICE_GRACE_MS)
        .filter_map(|(_, kind)| {
            let EventKind::NoticeQueued { text, from_title, deliver_at_ms, reason, hold, .. } = kind else { return None };
            Some(WaitingNotice {
                from: from_title.clone(),
                line: text.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().to_owned(),
                deliver_at_ms: *deliver_at_ms,
                reason: reason.clone(),
                hold: *hold,
            })
        })
        .collect()
}

#[component]
fn RecoveryBanner(recovery: RwSignal<Option<SessionRecovery>>, session_id: String) -> impl IntoView {
    let sending = RwSignal::new(false);
    let result = RwSignal::new(String::new());
    let id = StoredValue::new(session_id);
    let action = move |action: &'static str| {
        let Some(status) = recovery.get_untracked() else { return };
        if status.automatic || sending.get_untracked() {
            return;
        }
        sending.set(true);
        result.set(String::new());
        spawn_local(async move {
            let message = match api::recover_session(id.get_value(), status.incident, action).await {
                Ok(()) => "Recovery requested.".into(),
                Err(error) => error,
            };
            let _ = result.try_set(message);
            let _ = sending.try_set(false);
        });
    };
    view! {
        <div role="status" hidden=move || recovery.with(Option::is_none)
            class=move || if recovery.with(|s| s.as_ref().is_some_and(|s| s.automatic)) {
                "space-y-2 rounded-md border border-zinc-200 bg-zinc-50 px-3 py-2 text-sm text-zinc-700 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-200"
            } else {
                "space-y-2 rounded-md border border-amber-300 bg-amber-50 px-3 py-2 text-sm text-amber-900 dark:border-amber-800 dark:bg-amber-950 dark:text-amber-200"
            }>
            <p class="font-medium">{move || if recovery.with(|s| s.as_ref().is_some_and(|s| s.automatic)) { "Waiting for disk space" } else { "Session recovery is stuck" }}</p>
            <p class="break-words">{move || recovery.with(|s| s.as_ref().map(|s| s.reason.clone()).unwrap_or_default())}</p>
            <Show when=move || recovery.with(|s| s.as_ref().is_some_and(|s| !s.automatic))>
            <p>"Queued messages and notices are held. Restart starts a fresh recovery cycle for this session only."</p>
            <div class="flex flex-wrap gap-2">
                <button class=UBTN disabled=move || sending.get() on:click=move |_| action("retry")>"Retry"</button>
                <button class=UBTN disabled=move || sending.get() on:click=move |_| action("restart")>"Restart this session agent"</button>
            </div>
            <p>{move || result.get()}</p>
            </Show>
        </div>
    }
}

/// A session's waiting items and suggestions share one overlay. Only the
/// button participates in layout; the transcript never measures the cards.
#[component]
fn SuggestionChip(list: crate::decisions::SessionDecisionList, session: String, feed: Feed, running: Signal<bool>) -> impl IntoView {
    use crate::decisions::{SessionDecisions, Suggestions, suggestion};
    use wasm_bindgen::JsCast;
    let ws = crate::workspace::use_workspace();
    let live = api::live();
    let id = StoredValue::new(session.clone());
    let open = list.open;
    let close = Callback::new(move |()| open.set(false));
    let Feed { recovery, secrets, events, .. } = feed;
    let now = crate::util::clock();
    let notice_blocked = Signal::derive(move || {
        running.get()
            || !feed.synced.get()
            || feed.stream_failed.get()
            || recovery.with(|s| s.as_ref().is_some_and(|s| !s.automatic))
            || live.session(&id.get_value()).is_some_and(|s| s.liveness_loss.is_some())
    });
    let notices = Memo::new(move |_| {
        if notice_blocked.get() {
            return 0;
        }
        feed.notices.with(|snapshot| match snapshot {
            Some(rows) => waiting_notices(rows, now.get()).len(),
            None => events.with(|rows| waiting_notices(rows, now.get()).len()),
        })
    });
    let cards = Memo::new(move |_| list.own.get().and_then(Result::ok).unwrap_or_default());
    let tasks = Memo::new(move |_| cards.with(|ds| ds.iter().filter(|d| suggestion(d)).cloned().collect::<Vec<_>>()));
    let n = move || tasks.with(Vec::len);
    let blocking = Memo::new(move |_| {
        let mut rows = cards
            .with(|ds| ds.iter().filter(|d| !suggestion(d)).map(|d| (format!("decision:{}", d.id), d.title.clone())).collect::<Vec<_>>());
        if let Some(r) = recovery.get() {
            rows.push((format!("recovery:{}", r.incident), r.reason));
        }
        secrets.with(|ss| rows.extend(ss.iter().map(|s| (format!("secret:{}", s.call_id), s.title.clone()))));
        rows
    });
    let blockers = Memo::new(move |_| blocking.with(Vec::len));
    let label = move || match (blockers.get(), n()) {
        (0, 0) if notices.get() > 0 => format!("{} notices", notices.get()),
        (0, 0) => String::new(),
        (0, n) => format!("{n} suggested"),
        (b, 0) => format!("{b} waiting"),
        (b, n) => format!("{b} waiting · {n} suggested"),
    };
    let toast = RwSignal::new(None::<String>);
    // The first completed list is a baseline, not a set of arrivals. A
    // refresh error must not cause every existing card to announce again.
    Effect::new(move |seen: Option<Option<HashSet<String>>>| {
        if !list.own.with(|result| matches!(result, Some(Ok(_)))) {
            return seen.flatten();
        }
        let mut rows = blocking.get();
        tasks.with(|ds| rows.extend(ds.iter().map(|d| (format!("task:{}", d.id), d.title.clone()))));
        if let Some(seen) = seen.flatten()
            && let Some((key, title)) = rows.iter().find(|(k, _)| !seen.contains(k))
        {
            let prefix = if key.starts_with("task:") { "New suggestion" } else { "Waiting for you" };
            toast.set(Some(format!("{prefix}: {title}")));
        }
        Some(rows.into_iter().map(|(key, _)| key).collect::<HashSet<_>>())
    });
    Effect::new(move |_| {
        let waiting = blockers.get() > 0;
        let any = waiting || n() > 0;
        ws.card_marks.update(|marks| {
            if any {
                marks.insert(id.get_value(), waiting);
            } else {
                marks.remove(&id.get_value());
            }
        });
        if !any && notices.get() == 0 {
            open.set(false);
            toast.set(None);
        }
    });
    on_cleanup(move || {
        ws.card_marks.try_update(|marks| marks.remove(&session));
    });
    let root = NodeRef::<leptos::html::Div>::new();
    let pointer = window_event_listener(leptos::ev::pointerdown, move |ev| {
        toast.set(None);
        if !open.get_untracked() {
            return;
        }
        if let Some(el) = ev.target().and_then(|t| t.dyn_into::<web_sys::Element>().ok()) {
            // On a phone the panel is a sheet portalled to the body, outside
            // `root`: a touch in it (to scroll or read) is not outside.
            if root.get_untracked().is_some_and(|node| node.contains(Some(&el)))
                || el.closest("[data-task-chooser], .c6-suggestions-sheet").ok().flatten().is_some()
            {
                return;
            }
            open.set(false);
        }
    });
    let keys = window_event_listener(leptos::ev::keydown, move |ev| {
        toast.set(None);
        if ev.key() == "Escape" {
            open.set(false);
        }
    });
    on_cleanup(move || {
        pointer.remove();
        keys.remove();
    });
    view! {
        <div node_ref=root class="min-w-0" data-suggestion-control="">
            <button type="button" data-suggestion-chip="" title="Waiting and suggested tasks" aria-expanded=move || open.get().to_string()
                aria-label=move || if label().is_empty() {"Suggested tasks".to_owned()} else {label()}
                disabled=move ||label().is_empty()
                class=move ||format!("flex h-7 max-w-full items-center gap-1 rounded-full px-1.5 text-xs font-semibold pointer-coarse:h-9 {}",if blockers.get()>0 {"bg-amber-700 text-white"} else if open.get() {"bg-amber-200 text-amber-950 ring-2 ring-amber-500"} else if n()>0 {"bg-amber-100 text-amber-800 ring-1 ring-inset ring-amber-300"} else {"text-zinc-400"})
                on:click=move |_|open.update(|v|*v = !*v)>
                {move ||icon(if blockers.get()>0 || (n()==0 && notices.get()>0) {Icon::Bell} else {Icon::Lightbulb},Size::S16)}
                <span class="truncate">{label}</span>
            </button>
            {move || toast.get().map(|text|view!{<div role="status" class="pointer-events-none absolute bottom-full right-1 z-30 mb-2 max-w-full rounded-lg bg-zinc-900 px-3 py-2 text-xs text-white shadow-lg">{text}</div>})}
            <Show when=move ||open.get()>
                {move || {
                    let build = move || {
                    let waiting = view! {
                        <SessionDecisions session=id.get_value() list />
                        <RecoveryBanner recovery session_id=id.get_value() />
                        {move || secrets.get().into_iter().map(|c|view!{<SecretCardView card=c on_dismiss=Callback::new(move |id:String|secrets.update(|ss|ss.retain(|s|s.call_id!=id))) />}).collect_view()}
                    }.into_any();
                    let any_notices = move || notices.get() > 0;
                    let other = view! {<Show when=any_notices>
                        <div class="c6-transcript-notices space-y-2"><b>{move ||format!("Notices · {}",notices.get())}</b>
                            <WaitingNotices events now session_id=id.get_value() snapshot=feed.notices blocked=notice_blocked />
                        </div>
                    </Show>}.into_any();
                    view!{<Suggestions tasks refresh=list.refresh waiting notices=other close blockers />}.into_any()
                    };
                    if crate::util::phone() || crate::util::touch_first() {
                        view!{<leptos::portal::Portal><BottomSheet open label="Waiting and suggested tasks" close_icon=false class="c6-suggestions-sheet">{build()}</BottomSheet></leptos::portal::Portal>}.into_any()
                    } else {
                        let body = build();
                        let height = root.get_untracked().and_then(|node|node.closest("[data-tile-motion]").ok().flatten()).map(|tile|format!("max-height:{}px",tile.client_height()*3/5));
                        view!{<div role="dialog" aria-label="Waiting and suggested tasks" class="absolute inset-x-0 bottom-full z-40 mb-2 flex max-h-[60dvh] flex-col overflow-hidden rounded-xl border border-zinc-300 bg-white shadow-xl dark:border-zinc-700 dark:bg-zinc-900" style=height>{body}</div>}.into_any()
                    }
                }}
            </Show>
        </div>
    }
}

/// While the session is idle: the notices waiting for its agent, and a way
/// to deliver them now.
#[component]
fn WaitingNotices(
    events: RwSignal<Vec<Event>>,
    now: RwSignal<i64>,
    session_id: String,
    #[prop(optional)] snapshot: Option<RwSignal<Option<Vec<Event>>>>,
    #[prop(default = Signal::derive(|| false))] blocked: Signal<bool>,
) -> impl IntoView {
    let waiting = Memo::new(move |_| match snapshot.and_then(|snapshot| snapshot.get()) {
        Some(notices) => waiting_notices(&notices, now.get()),
        None => events.with(|evs| waiting_notices(evs, now.get())),
    });
    let status = RwSignal::new(None::<String>);
    let id = StoredValue::new(session_id);
    let deliver = move |_| {
        spawn_local(async move {
            status.set(api::deliver_notices(id.get_value()).await.err());
        });
    };
    move || {
        let w = waiting.get();
        (!w.is_empty() && !blocked.get()).then(|| {
            let n = w.len();
            let needs_you = w.iter().any(|notice| notice.hold.needs_you());
            let paused = w.iter().any(|notice| notice.hold.needs_you() && notice.reason.starts_with("paused:"));
            let slowed = w.iter().any(|notice| notice_backoff_evidence(notice.hold, &notice.reason).is_some());
            let spending = w.iter().any(|notice| notice.reason.starts_with("paused:") && notice.reason.contains("spending"));
            let reasons: Vec<String> = w.iter().map(|notice| notice_waiting_line(notice.hold, &notice.reason)).fold(Vec::new(), |mut lines, line| {
                if !lines.contains(&line) {
                    lines.push(line);
                }
                lines
            });
            view! {
                <div role="status" class=if needs_you {
                    "space-y-1 rounded-md border border-amber-300 bg-amber-50 px-3 py-2 text-sm text-amber-900 dark:border-amber-800 dark:bg-amber-950 dark:text-amber-200"
                } else {
                    "space-y-1 px-3 py-2 text-sm text-zinc-600 dark:text-zinc-400"
                }>
                    <div class="flex flex-wrap items-center gap-3">
                        <span class="min-w-0 flex-1">
                            {if paused {
                                format!("Paused · Needs you — {n} {} held", if n == 1 { "notice" } else { "notices" })
                            } else if needs_you {
                                format!("Needs you — {n} {} held", if n == 1 { "notice" } else { "notices" })
                            } else if slowed {
                                "Slowed — the agent wakes automatically; no action needed.".into()
                            } else {
                                "The agent wakes automatically; no action needed.".into()
                            }}
                        </span>
                        {spending.then(|| view! {
                            <Go to=View::Settings { note: None, section: "agents".into() } class=BUTTON_QUIET
                                title="Change the optional token cap; select Continue to resume delivery">"Raise limit"</Go>
                        })}
                        <button class=if needs_you { BUTTON } else { "text-xs text-muted underline underline-offset-2 hover:text-zinc-900 dark:hover:text-zinc-100" }
                            on:click=deliver title=if needs_you { "Start a turn with these notices now" } else { "Optional: deliver the available reports before the rest finish" }>
                            {if paused { "Continue" } else if needs_you { "Deliver now" } else { "Deliver now anyway" }}
                        </button>
                    </div>
                    {reasons.into_iter().map(|reason| view! { <p class="wrap-anywhere text-xs">{reason}</p> }).collect_view()}
                    <ul class="space-y-0.5 text-xs text-zinc-600 dark:text-zinc-400">
                        {w.into_iter().map(|notice| view! {
                            <li>
                                <div class="truncate">{if notice.from.is_empty() { notice.line } else { format!("From {}: {}", notice.from, notice.line) }}</div>
                            </li>
                        }).collect_view()}
                    </ul>
                    {move || status.get().map(|e| view! { <p class="text-xs text-red-600">{e}</p> })}
                </div>
            }
        })
    }
}

/// Calls `f` as the element comes into view (or near it): scrolled to, not
/// where it is when it's drawn.
fn on_sight(el: NodeRef<leptos::html::Div>, f: impl Fn() + Clone + 'static) {
    Effect::new(move || {
        let Some(el) = el.get() else { return };
        let f = f.clone();
        let mut first = true;
        let cb = wasm_bindgen::closure::Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
            let seen =
                entries.iter().any(|e| wasm_bindgen::JsCast::unchecked_into::<web_sys::IntersectionObserverEntry>(e).is_intersecting());
            if seen && !std::mem::take(&mut first) {
                f();
            }
            first = false;
        });
        let opts = web_sys::IntersectionObserverInit::new();
        opts.set_root_margin("200px");
        if let Ok(o) = web_sys::IntersectionObserver::new_with_options(wasm_bindgen::JsCast::unchecked_ref(cb.as_ref()), &opts) {
            o.observe(&el);
            let kept = send_wrapper::SendWrapper::new((o, cb));
            on_cleanup(move || kept.0.disconnect());
        }
    });
}

// Share confirmation buttons' typed DOM/event machinery (the WASM is bounded).
fn rewind_action(label: &'static str, action: Callback<()>, busy: Signal<bool>, quiet: bool) -> AnyView {
    view! {
        <button class=format!("{} text-xs", if quiet { BUTTON_QUIET } else { BUTTON }) prop:disabled=move || busy.get()
            on:click=move |_| action.run(())>{label}</button>
    }
    .into_any()
}

fn rewind_error(error: RwSignal<Option<String>>) -> AnyView {
    view! { {move || error.get().map(|e| view! { <ErrorBox message=e /> })} }.into_any()
}

// Hand off to the new session's ordinary draft signals, not the parent's.
// The first composer to mount for that id consumes the handoff exactly once.
thread_local! {
    static SUCCESSOR_DRAFTS: std::cell::RefCell<HashMap<String, (String, Vec<c6_api::AttachmentUpload>)>> = std::cell::RefCell::new(HashMap::new());
}

fn take_successor_draft(id: &str) -> Option<(String, Vec<c6_api::AttachmentUpload>)> {
    SUCCESSOR_DRAFTS.with_borrow_mut(|drafts| drafts.remove(id))
}

/// Explicit confirmation only; this panel never sends a replacement message.
#[component]
fn RewindPanel(
    session: String,
    seq: u64,
    events: RwSignal<Vec<Event>>,
    ready: Signal<bool>,
    composer: RwSignal<Option<ComposerDraft>>,
    on_done: Callback<bool>,
) -> AnyView {
    use futures::FutureExt;
    let original = StoredValue::new(events.with_untracked(|evs| {
        evs.iter().find_map(|e| match &e.kind {
            EventKind::User { text, command_id, attachments, .. } if e.seq == seq => {
                Some((text.clone(), command_id.clone(), !attachments.is_empty()))
            }
            _ => None,
        })
    }));
    // Read ahead without changing the draft. Refusal, Cancel and old markers
    // must not change either the message box or its attachment list.
    let files: MessageFiles = match original.get_value() {
        Some((_, command_id, true)) => api::message_draft(session.clone(), command_id).boxed_local().shared(),
        _ => async { Ok(Vec::new()) }.boxed_local().shared(),
    };
    let prefetch = files.clone();
    spawn_local(async move {
        let _ = prefetch.await;
    });
    let files = StoredValue::new_local(files);
    let restore = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let pending = RwSignal::new(None::<u64>);
    let accepted = StoredValue::new(false);
    let session = StoredValue::new(session);
    let failed = Callback::new(move |e| {
        pending.set(None);
        busy.set(false);
        error.set(Some(format!(
            "Rewind was not confirmed. Your draft is kept; nothing was resent. Retry Rewind when the problem is resolved. {e}"
        )));
    });
    Effect::new(move || {
        let Some(after) = pending.get() else { return };
        // A replay after disconnect can contain older rewind results. Require
        // a new click after the feed catches up, not that replay's confirmation.
        if !ready.get() {
            failed.run("The session stream disconnected. Wait for it to reconnect.".to_owned());
            return;
        }
        match events.with(|evs| rewind_result(evs, seq, after)) {
            Some(Ok(())) if accepted.get_value() => {
                pending.set(None);
                if let Some(draft) = composer.get_untracked()
                    && let Some((text, _, _)) = original.get_value()
                {
                    let files = files.get_value();
                    let cached = files.peek().and_then(|r| r.as_ref().ok()).cloned();
                    let ticket = draft.insert(text, cached.clone().unwrap_or_default());
                    if cached.is_none() {
                        draft.loading.update(|n| *n += 1);
                        spawn_local(async move {
                            let files = files.await;
                            if draft.text.is_disposed() {
                                return;
                            }
                            match files {
                                Ok(files) => draft.attachments(ticket, files),
                                Err(e) => draft.note.set(Some(format!("The conversation was rewound, but its attachments couldn't be restored. Your text is still in the box. {e}"))),
                            }
                            draft.loading.update(|n| *n -= 1);
                        });
                    }
                }
                on_done.run(true);
            }
            Some(Err(e)) => failed.run(e),
            _ => {}
        }
    });
    let go = move || {
        if busy.get_untracked() || !ready.get_untracked() {
            return;
        }
        // POST only enqueues. A previous rewind (even to this same message)
        // is not confirmation; capture the feed's highwater at this click.
        let after = events.with_untracked(|evs| evs.last().map(|e| e.seq).unwrap_or(0));
        pending.set(Some(after));
        accepted.set_value(false);
        error.set(None);
        busy.set(true);
        spawn_local(async move {
            let r = api::rewind(session.get_value(), seq, restore.get_untracked()).await;
            // A worker error can arrive before HTTP, and the user can retry.
            if pending.try_get_untracked() != Some(Some(after)) {
                return;
            }
            match r {
                Ok(()) => {
                    accepted.set_value(true);
                    // Recheck the ordered feed: its result can precede HTTP.
                    pending.set(Some(after));
                }
                Err(e) => failed.run(e),
            }
        });
    };
    let col = use_column();
    let successor = Callback::new(move |()| {
        if busy.get_untracked() || !ready.get_untracked() {
            return;
        }
        let Some((text, _, _)) = original.get_value() else { return };
        let Some(col) = col else {
            error.set(Some("Open the session in the workspace to rewind in a new session.".into()));
            return;
        };
        busy.set(true);
        error.set(None);
        let files = files.get_value();
        let id = session.get_value();
        spawn_local(async move {
            let result = match files.await {
                Ok(uploads) if !busy.is_disposed() => api::rewind_successor(id, seq).await.map(|s| (s.id, uploads)),
                Ok(_) => return,
                Err(e) => Err(format!("Could not recover this message's attachments. {e}")),
            };
            if busy.is_disposed() {
                return;
            }
            match result {
                Ok((id, uploads)) => {
                    SUCCESSOR_DRAFTS.with_borrow_mut(|drafts| drafts.insert(id.clone(), (text, uploads)));
                    on_done.run(true);
                    col.open(View::Session { id, target: None }, crate::workspace::How::Beside);
                }
                Err(e) => {
                    error.set(Some(e));
                    busy.set(false);
                }
            }
        });
    });
    let blocked = Signal::derive(move || busy.get() || !ready.get());
    view! {
        <div class="space-y-2 rounded-lg border border-amber-200 bg-amber-50/60 p-3 text-sm dark:border-amber-900 dark:bg-amber-950/30">
            <p>"Open a new session with this message ready to edit, not sent. The original conversation and files stay unchanged."</p>
            {rewind_action("Rewind to before this message", successor, blocked, false)}
            <p class="text-zinc-700 dark:text-zinc-300">"Or rewind in place. This message and later messages stop counting (they stay visible, folded)."</p>
            <div class="flex flex-wrap items-center gap-3">
                <label class="flex items-center gap-1.5 text-xs text-zinc-600 dark:text-zinc-400" title="Files in the session's folder go back to how they were before this message. Other sessions in the same folder see the change too.">
                    <input type="checkbox" class=crate::components::CHECKBOX prop:checked=move || restore.get() on:change=move |ev| restore.set(event_target_checked(&ev)) />
                    "Also restore files to before this message"
                </label>
                <span class="flex-1"></span>
                {rewind_action("Cancel", Callback::new(move |_| on_done.run(false)), busy.into(), true)}
                {rewind_action("Rewind in place", Callback::new(move |_| go()), blocked, false)}
            </div>
            {rewind_error(error)}
        </div>
    }
    .into_any()
}

// Any worker error while waiting fails this attempt, even if a matching rewind
// arrived before HTTP. Earlier attempts' errors cannot poison its retry.
fn rewind_result(events: &[Event], to_seq: u64, after: u64) -> Option<Result<(), String>> {
    let mut confirmed = false;
    for e in events.iter().filter(|e| e.seq > after) {
        match &e.kind {
            EventKind::Rewound { to_seq: target, .. } if *target == to_seq => confirmed = true,
            EventKind::Error { message, .. } => return Some(Err(message.clone())),
            _ => {}
        }
    }
    confirmed.then_some(Ok(()))
}

/// A collapsible side-chat thread. Returns `AnyView` to end the type
/// recursion (side chats contain transcripts that contain side chats).
/// Side chats a deep link expands (from `?open=`).
#[derive(Clone, Copy)]
struct ForceOpen(RwSignal<Vec<String>>);

fn side_chat(s: Session, open_now: bool) -> AnyView {
    let key = format!("c6.side.{}", s.id);
    // Opened for a deep link: open now, without changing the saved state.
    let force = use_context::<ForceOpen>();
    let forced = force.is_some_and(|f| f.0.with_untracked(|ids| ids.contains(&s.id)));
    let open = RwSignal::new(open_now || forced || storage_get(&key).is_some_and(|v| v == "1"));
    // Also when stepping through matches later.
    if let Some(f) = force {
        let id = s.id.clone();
        Effect::new(move || {
            if f.0.with(|ids| ids.contains(&id)) {
                open.set(true);
            }
        });
    }
    if open_now {
        storage_set(&key, "1");
    }
    let toggle = move |_| {
        open.update(|o| *o = !*o);
        storage_set(&key, if open.get_untracked() { "1" } else { "0" });
    };
    // The row's model is current as of loading the page; an open side chat
    // keeps it current from its log (model switches).
    let (title, model) = (s.title.clone(), RwSignal::new(model_label(&s.model, s.effort.as_deref().unwrap_or_default())));
    let s = StoredValue::new(s);
    view! {
        <div class="ml-2 border-l-2 border-sky-300 pl-3 dark:border-sky-800">
            <button class="flex w-full items-center gap-2 py-1 text-left text-xs text-muted hover:text-zinc-900 dark:hover:text-zinc-200" on:click=toggle>
                <span class="inline-block w-3 shrink-0 text-[9px] transition-transform" class:rotate-90=move || open.get()>{crate::icons::chevron_right()}</span>
                <span class="shrink-0 font-medium text-sky-700 dark:text-sky-400">"Side chat"</span>
                <span class="truncate text-zinc-700 dark:text-zinc-300">{title}</span>
                <span class="ml-auto shrink-0 font-mono">{move || model.get()}</span>
            </button>
            <Show when=move || open.get()>
                <SideChatBody session=s.get_value() model_label=model />
            </Show>
        </div>
    }
    .into_any()
}

#[component]
fn SideChatBody(session: Session, model_label: RwSignal<String>) -> impl IntoView {
    let feed = Feed::open(session.id.clone(), Window::Tail);
    let running = Signal::derive(move || feed.running());
    let error = RwSignal::new(None::<String>);
    let id = session.id.clone();
    let start = (session.connection_id.clone(), session.model.clone(), session.effort.clone().unwrap_or_default());
    let choice = ModelChoice::follow(feed.events, start);
    let place = (session.worker_id.to_string(), session.cwd.clone());
    let no_claude_code = session.ssh.is_some();
    Effect::new(move || {
        let (_, m, e) = choice.current.get();
        model_label.set(self::model_label(&m, &e));
    });
    view! {
        <div class="space-y-3 pb-2 pt-1">
            <Transcript session feed running />
            <Composer id feed running disabled=Signal::derive(|| false) error inline=true model=choice files=Signal::derive(move || Some(place.clone())) no_claude_code recovery=feed.composer />
        </div>
    }
}

/// The model picker of a side chat's reply box: sending with a different
/// choice than `current` switches the side chat to it.
#[derive(Clone, Copy)]
struct ModelChoice {
    connection: RwSignal<String>,
    model: RwSignal<String>,
    /// Empty for the model's default.
    effort: RwSignal<String>,
    /// (connection, model, effort) the session runs on now.
    current: Memo<(String, String, String)>,
}

impl ModelChoice {
    /// A picker that follows the session's model: its last switch, else the
    /// one it started with (`start` until the log has loaded). It resets
    /// to the current model whenever that changes.
    fn follow(events: RwSignal<Vec<Event>>, start: (String, String, String)) -> Self {
        let current = Memo::new(move |_| {
            events.with(|evs| {
                evs.iter()
                    .rev()
                    .find_map(|e| match &e.kind {
                        EventKind::ModelSwitched { connection_id, model, effort, .. }
                        | EventKind::Started { connection_id, model, effort, .. } => {
                            Some((connection_id.clone(), model.clone(), effort.clone()))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| start.clone())
            })
        });
        let choice = ModelChoice {
            connection: RwSignal::new(String::new()),
            model: RwSignal::new(String::new()),
            effort: RwSignal::new(String::new()),
            current,
        };
        Effect::new(move || {
            let (c, m, e) = current.get();
            choice.connection.set(c);
            choice.model.set(m);
            choice.effort.set(e);
        });
        choice
    }

    /// The (connection, model, effort) to switch to, if the choice differs.
    fn switch(&self) -> Option<(String, String, String)> {
        let chosen = (self.connection.get_untracked(), self.model.get_untracked().trim().to_owned(), self.effort.get_untracked());
        // Keep incomplete choices too: sending must report them, not silently
        // leave the session on its previous connection.
        (chosen != self.current.get_untracked()).then_some(chosen)
    }
}

/// The picker for a session's subagents (docs/subagents.md §14): it
/// follows their default, its last change in the log, else the one on the
/// session's row (`start`). An empty model: the session's own.
#[derive(Clone, Copy)]
struct SubagentChoice {
    connection: RwSignal<String>,
    model: RwSignal<String>,
    effort: RwSignal<String>,
    /// (connection, model, effort) they run on by default now.
    current: RwSignal<(String, String, String)>,
}

impl SubagentChoice {
    fn follow(events: RwSignal<Vec<Event>>, start: (String, String, String)) -> Self {
        let current = Memo::new(move |_| {
            events.with(|evs| {
                evs.iter()
                    .rev()
                    .find_map(|e| match &e.kind {
                        EventKind::SubagentModelSet { connection_id, model, effort, .. } => {
                            Some((connection_id.clone(), model.clone(), effort.clone()))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| start.clone())
            })
        });
        Self::new(current.into())
    }

    fn new(current: Signal<(String, String, String)>) -> Self {
        let (c, m, e) = current.get_untracked();
        let choice = SubagentChoice {
            connection: RwSignal::new(c.clone()),
            model: RwSignal::new(m.clone()),
            effort: RwSignal::new(e.clone()),
            current: RwSignal::new((c, m, e)),
        };
        Effect::new(move || choice.sync(current.get()));
        choice
    }

    fn sync(self, value: (String, String, String)) {
        let (c, m, e) = value.clone();
        self.connection.try_set(c);
        self.model.try_set(m);
        self.effort.try_set(e);
        self.current.try_set(value);
    }

    /// What to set, if the picker differs from the default now.
    fn change(&self, allowed: Signal<Vec<String>>) -> Option<c6_api::SetSubagentModel> {
        let (c, m, e) = (self.connection.get(), self.model.get().trim().to_owned(), self.effort.get());
        let (cc, cm, ce) = self.current.get();
        ((c.is_empty() || allowed.with(|ids| ids.contains(&c))) && (c != cc || m != cm || e != ce)).then_some(c6_api::SetSubagentModel {
            connection_id: c,
            model: m,
            effort: e,
        })
    }
}

/// Claude Code can choose its own model; API connections need an explicit one.
fn picker_model(kind: &str, default: Option<String>) -> String {
    default.filter(|m| !m.trim().is_empty()).unwrap_or_else(|| if kind == "claude_code" { "default".to_owned() } else { String::new() })
}

/// Connection select plus a model field that lists the connections' models
/// and also takes free text. `no_claude_code`: leave Claude Code out (it
/// cannot run there, e.g. over SSH or for subagents). `auto`: offer Auto
/// (connection "": your routing rules choose) while it says so, or while
/// Auto is chosen; on Auto there's no model to type.
#[component]
pub(crate) fn ModelPicker(
    connection: RwSignal<String>,
    model: RwSignal<String>,
    effort: RwSignal<String>,
    #[prop(optional)] no_claude_code: bool,
    /// Why Claude Code can't run here (Ask on a head without `claude`):
    /// its connections are shown, not chosen.
    #[prop(optional)]
    claude_off: Option<Signal<Option<String>>>,
    #[prop(optional, into)] auto: Option<Signal<bool>>,
    #[prop(optional)] auto_label: Option<&'static str>,
    /// With inheritance, a model can be set without selecting a connection.
    #[prop(optional)]
    inherit_connection: bool,
    /// When present, the head's allowlist is authoritative, even while empty.
    #[prop(optional)]
    allowed_connections: Option<Signal<Vec<String>>>,
    /// Inside a scrolling sheet, keep the offered models in that same scroll.
    #[prop(optional)]
    inline_list: bool,
    /// The phone composer sheet gives the labelled model field its own full row.
    #[prop(optional)]
    stacked: bool,
    /// The new-session form puts effort in its advanced settings.
    #[prop(optional)]
    hide_effort: bool,
) -> impl IntoView {
    // The new-session sheet and Ask's inline form also scroll on phones.
    // An absolutely positioned offered list can be clipped by those scrollports.
    #[cfg(target_arch = "wasm32")]
    let inline_list = inline_list || crate::util::phone();
    let connections = crate::resources::connections();
    let allowed = move |id: &str| allowed_connections.is_none_or(|ids| ids.with(|ids| ids.iter().any(|c| c == id)));
    // Effort only where the connection passes it on to the model.
    let supports_effort =
        move |id: &str| connections.get().and_then(Result::ok).is_some_and(|cs| cs.iter().any(|c| c.id == id && c.supports_effort));
    view! {
        <select class=format!("{SMALL_INPUT} {}", if stacked { "w-full" } else { "max-w-48" }) on:change=move |ev| {
            let c = event_target_value(&ev);
            if !c.is_empty() && !allowed(&c) {
                return;
            }
            let chosen = connections.get().and_then(Result::ok).and_then(|cs| cs.into_iter().find(|x| x.id == c));
            let default = chosen.map(|x| picker_model(&x.kind, x.default_model)).unwrap_or_default();
            if c.is_empty() || !supports_effort(&c) {
                effort.set(String::new());
            }
            connection.set(c);
            model.set(default);
        }>
            {move || auto.filter(|a| a.get() || connection.with(String::is_empty)).map(|_| view! {
                <option value="" selected=move || connection.with(String::is_empty)>{auto_label.unwrap_or("Auto (your routing rules)")}</option>
            })}
            {move || connection.with(|c| (!c.is_empty() && !allowed(c)).then(|| view! {
                <option disabled=true selected=true>{"Connection unavailable"}</option>
            }))}
            {move || connections.get().and_then(Result::ok).unwrap_or_default().into_iter()
                .filter(|c| allowed(&c.id))
                .filter(|c| !(no_claude_code && c.kind == "claude_code") || connection.get_untracked() == c.id)
                .map(|c| {
                let id = c.id.clone();
                let off = (c.kind == "claude_code").then(|| claude_off.and_then(|o| o.get())).flatten();
                let label = match &off {
                    Some(why) => format!("{} — {why}", c.name),
                    None => crate::quota::option_label(&c.id, &c.name),
                };
                view! { <option value=c.id.clone() disabled=off.is_some() selected=move || connection.get() == id>{label}</option> }
            }).collect_view()}
        </select>
        <crate::quota::QuotaNote connection />
        <div class=if stacked { "w-full space-y-2" } else { "w-56 max-w-full" } class:hidden=move || connection.with(|c| (auto.is_some() && c.is_empty() && !inherit_connection) || (!c.is_empty() && !allowed(c)))>
            {stacked.then(|| view! { <div class="font-medium">"Model"</div> })}
            <ModelInput connection=connection value=model on_set=move |v| model.set(v) allowed_connections=allowed_connections
                class=if stacked { format!("{SMALL_INPUT} min-w-0 flex-1") } else { SMALL_INPUT.to_owned() }
                placeholder=Signal::derive(move || if inherit_connection && connection.with(String::is_empty) { "Inherited model".to_owned() } else { "model id".to_owned() }) inline_list />
        </div>
        {(!hide_effort).then(|| view! {
            <div class=if stacked { "w-full" } else { "" }
                hidden=move || connection.with(|c| !(inherit_connection && c.is_empty() || allowed(c) && supports_effort(c)))>
                <ReasoningEffort effort stacked />
            </div>
        })}
    }
}

/// Share the form and running-session catalog, including its stale-place guard.
pub(crate) fn subagent_catalog(place: Signal<Option<(String, String, bool)>>) -> (Signal<Vec<String>>, Signal<Option<String>>) {
    let connections = LocalResource::new(move || {
        let place = place.get();
        async move {
            let catalog = match &place {
                Some((worker, realm, ssh)) => api::subagent_connections(worker, realm, *ssh).await,
                None => Ok(Vec::new()),
            };
            (place, catalog)
        }
    });
    let current =
        Signal::derive(move || connections.get().filter(|(loaded, _)| place.with(|current| loaded == current)).map(|(_, catalog)| catalog));
    (
        Signal::derive(move || current.get().and_then(Result::ok).unwrap_or_default().into_iter().map(|c| c.id).collect()),
        Signal::derive(move || current.get().and_then(Result::err)),
    )
}

/// An empty subagent override inherits, rather than invoking model routing.
#[component]
pub(crate) fn SubagentModelPicker(
    connection: RwSignal<String>,
    model: RwSignal<String>,
    effort: RwSignal<String>,
    catalog: Signal<Vec<String>>,
    #[prop(optional)] inline_list: bool,
    #[prop(optional)] stacked: bool,
) -> impl IntoView {
    view! {
        <ModelPicker connection model effort allowed_connections=catalog auto=Signal::derive(|| true) auto_label="Default" inherit_connection=true inline_list stacked />
    }
}

#[component]
pub(crate) fn ReasoningEffort(effort: RwSignal<String>, #[prop(optional)] stacked: bool) -> impl IntoView {
    view! {
        <select class=format!("{SMALL_INPUT} {}", if stacked { "w-full" } else { "" }) aria-label="Reasoning effort" title="Reasoning effort" on:change=move |ev| effort.set(event_target_value(&ev))>
            {EFFORTS.iter().map(|&(value, label)| view! {
                <option value=value selected=move || effort.get() == value>{label}</option>
            }).collect_view()}
        </select>
    }
}

/// Reasoning efforts; "" is the model's default.
const EFFORTS: [(&str, &str); 6] =
    [("", "default effort"), ("low", "low"), ("medium", "medium"), ("high", "high"), ("xhigh", "xhigh"), ("max", "max")];

/// What a switch between Claude Code and carbon6's own agent does
/// (docs/architecture.md, "Model switching").
const HANDOFF_HELP: &str = "Claude Code and carbon6's agent are different runtimes, each with its own tools, system prompt and memory of \
    the conversation. Switching between them hands the session over: it stays this session, with its log, but the next turn runs on the \
    other runtime, which gets a transcript of the conversation so far (your messages, the replies, and tool calls with their output, long \
    ones shortened) as context. Hidden reasoning, provider-side state and unfinished tool calls do not carry over, and you cannot rewind to \
    before the handoff.";

const SMALL_INPUT: &str =
    "rounded-md border border-zinc-300 bg-white px-2 py-1 text-xs text-zinc-900 dark:border-zinc-600 dark:bg-zinc-900 dark:text-zinc-100";

/// The question box that starts a side chat after `anchor_seq`.
#[component]
fn NewSideChat(parent: String, anchor_seq: u64, defaults: (String, String, String), on_done: Callback<Option<Session>>) -> impl IntoView {
    let text = RwSignal::new(String::new());
    let (connection, model, effort) = (RwSignal::new(defaults.0), RwSignal::new(defaults.1), RwSignal::new(defaults.2));
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let parent = StoredValue::new(parent);
    let send = move || {
        let prompt = text.get_untracked();
        if prompt.trim().is_empty() || busy.get_untracked() {
            return;
        }
        busy.set(true);
        let req = c6_api::CreateSideChat {
            anchor_seq,
            connection_id: connection.get_untracked(),
            model: model.get_untracked(),
            effort: Some(effort.get_untracked()).filter(|e| !e.is_empty()),
            prompt,
        };
        spawn_local(async move {
            match api::create_side_chat(parent.get_value(), req).await {
                Ok(s) => on_done.run(Some(s)),
                Err(e) => {
                    error.set(Some(e));
                    busy.set(false);
                }
            }
        });
    };
    let input = NodeRef::<leptos::html::Textarea>::new();
    crate::util::autosize(input, move || text.track());
    Effect::new(move || {
        if let Some(el) = input.get() {
            let _ = el.focus();
        }
    });
    view! {
        <div class="ml-2 space-y-2 rounded-lg border border-sky-200 bg-sky-50/60 p-3 dark:border-sky-900 dark:bg-sky-950/30">
            <textarea
                node_ref=input
                class=format!("{INPUT} {} min-h-[2.75rem]", crate::util::GROWS)
                rows="2"
                placeholder=if crate::util::touch_first() { "Ask about this in a side chat" } else { "Ask about this in a side chat (Enter to send, Esc to cancel)" }
                prop:value=move || text.get()
                on:input=move |ev| text.set(event_target_value(&ev))
                on:keydown=move |ev| {
                    if crate::util::sends(&ev) { ev.prevent_default(); send(); }
                    if ev.key() == "Escape" { on_done.run(None); }
                }
            ></textarea>
            <div class="flex flex-wrap items-center gap-2">
                <ModelPicker connection model effort />
                <span class="flex-1"></span>
                <button class=format!("{BUTTON_QUIET} text-xs") on:click=move |_| on_done.run(None)>"Cancel"</button>
                <button class=format!("{BUTTON} text-xs") prop:disabled=move || busy.get() on:click=move |_| send()>"Ask"</button>
            </div>
            {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
        </div>
    }
}

/// The message box's Send: a small soft square (`rounded-full` makes it a
/// circle), quiet while there's nothing to send, sky once there is.
pub(crate) const SEND_SHAPE: &str = "rounded-md";
pub(crate) const SEND: &str = "c6-send flex size-5.5 shrink-0 items-center justify-center disabled:opacity-50";
pub(crate) const SEND_EMPTY: &str = "bg-zinc-600 text-zinc-200";
pub(crate) const SEND_READY: &str = "bg-sky-600 text-white hover:bg-sky-700";

/// One Esc pressed while the agent runs (when, in ms): a second within
/// 1.5s stops it, and until then Stop reads "Esc".
#[derive(Clone, Copy)]
struct EscArmed(RwSignal<Option<i64>>);

/// Stop (and Esc twice) while Claude Code's own agents run in the
/// background: an interrupt stops them too, so Stop asks first
/// (docs/background.md §4). Send now spares them.
#[derive(Clone, Copy)]
struct StopGuard {
    /// How many run now.
    agents: Memo<usize>,
    /// The question is open, by the Stop button.
    confirm: RwSignal<bool>,
}

/// What Stop asks while `n` background agents run.
fn stop_question(n: usize) -> String {
    let agents = if n == 1 { "1 background agent".to_owned() } else { format!("{n} background agents") };
    format!("This also stops {agents}. Stop anyway?")
}

/// Stop: a thin ring, a small square in it.
const STOP: &str = "c6-send flex size-5.5 shrink-0 items-center justify-center rounded-full border-[1.2px] border-zinc-400 text-muted hover:border-zinc-500 hover:text-zinc-500 disabled:opacity-50";

pub(crate) fn send_icon() -> impl IntoView {
    icon(Icon::ArrowUp, Size::S14)
}

fn stop_icon() -> impl IntoView {
    crate::icons::stop()
}

/// The tile bar's ⋯ menu: an item, the hint after it, and the line
/// between groups.
pub(crate) const MENU_ITEM: &str = "flex min-h-9 w-full items-center gap-3 rounded px-2 py-1 text-left hover:bg-zinc-100 disabled:opacity-40 pointer-coarse:min-h-11 dark:hover:bg-zinc-800";
const MENU_HINT: &str = "ml-auto text-[11px] text-muted";
const MENU_RULE: &str = "my-1 border-t border-zinc-200 dark:border-zinc-700";

/// The message box's model chip: quiet, grey text with a background only on
/// hover, so the toolbar doesn't compete with what you're typing.
const CHIP: &str = "inline-flex h-6 max-w-full items-center gap-1 rounded-md px-1.5 text-muted hover:bg-zinc-100 hover:text-zinc-800 dark:hover:bg-zinc-800 dark:hover:text-zinc-100";

const SUBAGENTS_HELP: &str = "New Tasks use these model settings unless the call or a named agent specifies a different one. Already-running subagents keep their model.";

#[component]
fn SubagentSettings(
    id: StoredValue<String>,
    choice: SubagentChoice,
    session: Memo<Option<Session>>,
    stacked: bool,
    divided: bool,
) -> impl IntoView {
    let place = Memo::new(move |_| session.with(|s| s.as_ref().map(|s| (s.worker_id.to_string(), s.realm.clone(), s.ssh.is_some()))));
    let (catalog, catalog_error) = subagent_catalog(place.into());
    view! {
        <div data-session-subagents class=if divided { "space-y-2 border-t border-zinc-200 pt-2 dark:border-zinc-700" } else { "space-y-2" }>
            <div class="font-medium">"Subagents"</div>
            <p class="max-w-md text-muted">{SUBAGENTS_HELP}</p>
            <p class="text-muted">"Default inherits this session’s model."</p>
            {move || catalog_error.get().map(|message| view! { <ErrorBox message /> })}
            <SubagentModelSetting id choice catalog stacked />
        </div>
    }
}

#[component]
fn SubagentModelSetting(id: StoredValue<String>, choice: SubagentChoice, catalog: Signal<Vec<String>>, stacked: bool) -> impl IntoView {
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let set = move |req: c6_api::SetSubagentModel| {
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        let id = id.get_value();
        spawn_local(async move {
            match api::set_subagent_model(id, req).await {
                Ok(row) => choice.sync((row.subagent_connection_id, row.subagent_model, row.subagent_effort)),
                Err(e) => {
                    error.try_set(Some(e));
                }
            }
            busy.try_set(false);
        });
    };
    view! {
        <div class=if stacked { "flex flex-col items-stretch gap-2" } else { "flex flex-wrap items-center gap-2" }>
            <SubagentModelPicker connection=choice.connection model=choice.model effort=choice.effort catalog inline_list=stacked stacked />
            {move || choice.change(catalog).map(|req| view! {
                <button type="button" class="rounded-md bg-violet-600 px-2 py-1 text-white hover:bg-violet-700 disabled:opacity-50"
                    prop:disabled=move || busy.get() on:click=move |_| set(req.clone())>"Set"</button>
            })}
        </div>
        {move || error.get().map(|message| view! { <ErrorBox message /> })}
    }
}

/// A model change waiting for Send, as (what it does, more about it).
fn switch_note(m: ModelChoice, kinds: Vec<c6_api::Connection>) -> Option<(AnyView, String)> {
    let _ = (m.connection.get(), m.model.get(), m.effort.get(), m.current.get());
    let (to, model, effort) = m.switch()?;
    if to.trim().is_empty() || model.is_empty() {
        return Some((view! { "choose a connection and model before sending" }.into_any(), String::new()));
    }
    // Into or out of Claude Code: a handoff, not a switch.
    let is_cc = |id: &str| kinds.iter().any(|c| c.id == id && c.kind == "claude_code");
    let (from_cc, to_cc) = (is_cc(&m.current.get_untracked().0), is_cc(&to));
    if from_cc == to_cc {
        return Some((
            view! { {crate::icons::arrow_right()}" "{format!("{} on send", model_label(&model, &effort))} }.into_any(),
            String::new(),
        ));
    }
    let (to, from) = if to_cc { ("Claude Code", "carbon6's agent") } else { ("carbon6's agent", "Claude Code") };
    Some((
        view! { {format!("hands over to {to} on send")}" "{crate::icons::info()} }.into_any(),
        format!("It gets a transcript of the conversation, not {from}'s reasoning or tool state. {HANDOFF_HELP}"),
    ))
}

/// "model · effort", or just the model when it runs at its default effort.
fn model_label(model: &str, effort: &str) -> String {
    if effort.is_empty() { model.to_owned() } else { format!("{model} · {effort}") }
}

#[wasm_bindgen::prelude::wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = c6Search, js_name = reveal)]
    fn js_reveal(root: &str, id: &str, terms_json: &str) -> bool;

    #[wasm_bindgen(js_namespace = c6Search, js_name = clear)]
    fn js_clear_highlights(root: &str);

    #[wasm_bindgen(js_namespace = c6Search, js_name = highlightAll)]
    fn js_highlight_all(root: &str, terms_json: &str);
}

/// Find in session: steps through the matches of a query in this session
/// and its side chats, expanding side chats and blocks on the way.
#[component]
fn FindBar(session: String, initial: String, open: RwSignal<bool>, force_open: ForceOpen, root: String) -> impl IntoView {
    let col = use_column();
    let FeedNavigation(navigation) = expect_context::<FeedNavigation>();
    let root = StoredValue::new(root);
    let text = RwSignal::new(initial.clone());
    let applied = RwSignal::new(initial);
    let current = RwSignal::new(None::<usize>);
    let error = RwSignal::new(None::<String>);
    let session = StoredValue::new(session);
    let matches = LocalResource::new({
        let session = session.get_value();
        move || {
            let q = applied.get();
            let session = session.clone();
            async move { if q.trim().is_empty() { Ok(None) } else { api::session_matches(session, q).await.map(Some) } }
        }
    });
    let found = Memo::new(move |_| matches.get().and_then(|r| r.ok()).flatten());
    let (reach, follow) = (use_context::<Reach>(), use_context::<Follow>());
    let timeline = use_context::<crate::timeline::Timeline>();
    let go = move |i: usize| {
        let Some(m) = found.get_untracked() else { return };
        let Some(hit) = m.matches.get(i).cloned() else { return };
        current.set(Some(i));
        // Its transcripts load back to it, if they start after it; you're
        // looking there now, not at the end.
        if let Some(Follow(f)) = follow {
            f.set(false);
        }
        if let Some(Reach(r)) = reach {
            r.update(|r| {
                r.insert(session.get_value(), hit.at);
                if let Some(own) = hit.open.last() {
                    r.insert(own.clone(), hit.seq);
                }
            });
        }
        // Its turn opens, while finished turns fold.
        if let Some(tl) = timeline {
            tl.pin(hit.at);
        }
        force_open.0.update(|ids| ids.extend(hit.open.iter().filter(|o| !ids.contains(o)).cloned().collect::<Vec<_>>()));
        reveal_when_rendered(root.get_value(), hit.anchor, serde_json::to_string(&m.terms).unwrap_or_else(|_| "[]".into()), navigation);
    };
    let step = move |delta: isize| {
        let n = found.with_untracked(|m| m.as_ref().map_or(0, |m| m.matches.len()));
        if n == 0 {
            return;
        }
        let next = match current.get_untracked() {
            Some(i) => (i as isize + delta).rem_euclid(n as isize) as usize,
            None if delta < 0 => n - 1,
            None => 0,
        };
        go(next);
    };
    // When results arrive: start at the deep-linked match if there is one
    // (the page already revealed it), else at the first.
    Effect::new(move || {
        let Some(r) = matches.get() else { return };
        match r {
            Err(e) => error.set(Some(e)),
            Ok(None) => {
                js_clear_highlights(&root.get_value());
                current.set(None);
            }
            Ok(Some(m)) => {
                error.set(None);
                js_highlight_all(&root.get_value(), &serde_json::to_string(&m.terms).unwrap_or_else(|_| "[]".into()));
                let hash = window().location().hash().unwrap_or_default();
                match m.matches.iter().position(|x| format!("#{}", x.anchor) == hash) {
                    Some(i) if current.get_untracked().is_none() => current.set(Some(i)),
                    _ if !m.matches.is_empty() => go(0),
                    _ => current.set(None),
                }
            }
        }
    });
    let close = move || {
        js_clear_highlights(&root.get_value());
        open.set(false);
    };
    // Leaving the page (or closing the bar) stops highlighting.
    on_cleanup(move || js_clear_highlights(&root.get_value()));
    let keys = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key().eq_ignore_ascii_case("g")
            && (ev.meta_key() || ev.ctrl_key())
            && col.is_none_or(|c| c.active.try_get_untracked() == Some(true))
        {
            ev.prevent_default();
            step(if ev.shift_key() { -1 } else { 1 });
        }
    });
    on_cleanup(move || keys.remove());
    let input = NodeRef::<leptos::html::Input>::new();
    Effect::new(move || {
        if let Some(el) = input.get()
            && applied.get_untracked().is_empty()
        {
            let _ = el.focus();
        }
    });
    view! {
        <div data-c6-nohl class="absolute right-3 top-2 z-30 flex items-center gap-1 rounded-lg border border-zinc-200 bg-white/95 p-1.5 text-sm shadow-md backdrop-blur dark:border-zinc-700 dark:bg-zinc-900/95">
            <input
                node_ref=input
                type="search"
                class="w-48 rounded-md border border-zinc-300 bg-white px-2 py-1 text-xs dark:border-zinc-700 dark:bg-zinc-900"
                placeholder="Find in this session"
                prop:value=move || text.get()
                on:input=move |ev| text.set(event_target_value(&ev))
                on:keydown=move |ev| match ev.key().as_str() {
                    "Enter" if text.get_untracked() != applied.get_untracked() => {
                        current.set(None);
                        applied.set(text.get_untracked());
                    }
                    "Enter" => step(if ev.shift_key() { -1 } else { 1 }),
                    "Escape" => close(),
                    _ => {}
                }
            />
            <span class="min-w-16 px-1 text-center text-xs tabular-nums text-muted" title=move || error.get().unwrap_or_default()>
                {move || match (error.get(), found.get()) {
                    (Some(_), _) => "—".to_owned(),
                    (None, Some(m)) if m.matches.is_empty() => "no matches".to_owned(),
                    (None, Some(m)) => format!("{} of {}{}", current.get().map_or(0, |i| i + 1), m.matches.len(), if m.truncated { "+" } else { "" }),
                    (None, None) => String::new(),
                }}
            </span>
            <button class=format!("{BUTTON_QUIET} px-2 py-1 text-xs") title="Previous match (Shift+Enter, ⇧⌘G)" on:click=move |_| step(-1)>{icon(Icon::ChevronUp, Size::S14)}</button>
            <button class=format!("{BUTTON_QUIET} px-2 py-1 text-xs") title="Next match (Enter, ⌘G)" on:click=move |_| step(1)>{icon(Icon::ChevronDown, Size::S14)}</button>
            <button class=format!("{BUTTON_QUIET} px-2 py-1 text-xs text-muted") title="Close (Esc)" on:click=move |_| close()>{crate::icons::x()}</button>
        </div>
    }
}

/// Where drawing a log from event `at` stops: one of your messages about
/// [`TAIL`] events on; None: at the end.
fn bound(evs: &[Event], at: u64) -> Option<u64> {
    let i = evs.partition_point(|e| e.seq < at) + TAIL as usize;
    let rest = evs.get(i..)?;
    // One of your messages within reach, else (a long autonomous turn) an
    // assistant message, so its tool calls stay with their results, else
    // your next message wherever it is.
    let user = |e: &&Event| matches!(e.kind, EventKind::User { .. });
    rest.iter()
        .take(2 * TAIL as usize)
        .find(user)
        .or_else(|| rest.iter().find(|e| matches!(e.kind, EventKind::Assistant { .. })))
        .or_else(|| rest.iter().find(user))
        .map(|e| e.seq)
}

/// Adds a fetched page to `evs` in seq order, skipping events already there
/// and model calls already counted in the folded totals.
fn merge_page(evs: &mut Vec<Event>, page: Vec<Event>, folded_through: u64) {
    for e in page {
        if matches!(e.kind, EventKind::Usage { .. }) && e.seq <= folded_through {
            continue;
        }
        if let Err(at) = evs.binary_search_by_key(&e.seq, |x| x.seq) {
            evs.insert(at, e);
        }
    }
}

/// Where a window may start or end: your message or an assistant message.
fn boundary(kind: &EventKind) -> bool {
    matches!(kind, EventKind::User { .. } | EventKind::Assistant { .. })
}

/// Before `cut`, keep only what totals and the model need, compactly: each
/// background task's latest state, the last turn start, turn end and model
/// call, and the other summary records. Older model calls are returned, to
/// stay in the totals; everything else loads again from the head.
fn compact_before(evs: &mut Vec<Event>, cut: u64) -> Tokens {
    compact_range(evs, 0, cut)
}

/// [`compact_before`] for the events in `lo..hi`: other events are untouched.
fn compact_range(evs: &mut Vec<Event>, lo: u64, hi: u64) -> Tokens {
    let first = evs.partition_point(|e| e.seq < lo);
    let split = evs.partition_point(|e| e.seq < hi);
    let (mut usage, mut start, mut end) = (None, None, None);
    let mut tasks = HashMap::new();
    for (i, e) in evs.iter().enumerate().take(split).skip(first) {
        match &e.kind {
            EventKind::Usage { .. } => usage = Some(i),
            EventKind::TurnStarted { .. } => start = Some(i),
            EventKind::TurnEnded { .. } => end = Some(i),
            EventKind::BackgroundTask { task_id, .. } => {
                tasks.insert(task_id.clone(), i);
            }
            _ => {}
        }
    }
    let tasks: HashSet<usize> = tasks.into_values().collect();
    let mut folded = Tokens::default();
    let mut i = 0;
    evs.retain(|e| {
        let at = i;
        i += 1;
        at < first
            || at >= split
            || match &e.kind {
                EventKind::Usage { .. } if Some(at) != usage => {
                    folded.add(&e.kind);
                    false
                }
                EventKind::TurnStarted { .. } => Some(at) == start,
                EventKind::TurnEnded { .. } => Some(at) == end,
                EventKind::BackgroundTask { .. } => tasks.contains(&at),
                kind => kind.summary(),
            }
    });
    folded
}

/// The session's worker is away, so it can't run there now. Never for one
/// the head runs itself (the assistant): it has no worker.
pub(crate) fn worker_offline(s: &Session, workers: &[c6_api::Worker]) -> bool {
    !s.on_head && !workers.iter().any(|w| w.id == s.worker_id && w.status == c6_api::WorkerStatus::Online)
}

/// The first transcript row showing at the top of `sc`, and where it is.
fn first_visible_row(sc: &web_sys::Element) -> Option<(web_sys::Element, f64)> {
    use wasm_bindgen::JsCast;
    let top = sc.get_bounding_client_rect().top();
    let rows = sc.query_selector_all(".c6-transcript-row[id]").ok()?;
    (0..rows.length()).filter_map(|i| rows.item(i)?.dyn_into::<web_sys::Element>().ok()).find_map(|row| {
        let r = row.get_bounding_client_rect();
        (r.height() > 0.0 && r.bottom() > top).then(|| (row, r.top()))
    })
}

/// The nearest ancestor that scrolls.
fn scroll_parent(el: &web_sys::Element) -> Option<web_sys::Element> {
    let mut at = el.parent_element();
    while let Some(e) = at {
        let style = window().get_computed_style(&e).ok().flatten();
        if style.and_then(|s| s.get_property_value("overflow-y").ok()).is_some_and(|o| o == "auto" || o == "scroll") {
            return Some(e);
        }
        at = e.parent_element();
    }
    None
}

/// The event an anchor of this session names (`e<seq>`, `<session>-e<seq>`).
fn anchor_seq(anchor: &str, session: &str) -> Option<u64> {
    let seq = anchor.strip_prefix(session).and_then(|a| a.strip_prefix('-')).unwrap_or(anchor);
    seq.strip_prefix('e')?.parse().ok()
}

/// Sessions' transcripts asked to load back to an event (by Find), by
/// session: each loads its own.
#[derive(Clone, Copy)]
struct Reach(RwSignal<HashMap<String, u64>>);

/// Cancels delayed historical reveals when Latest supersedes them.
#[derive(Clone, Copy)]
struct FeedNavigation(RwSignal<u64>);

/// The page follows the end of the transcript (you haven't scrolled up).
#[derive(Clone, Copy)]
struct Follow(RwSignal<bool>);

/// The transcript has drawn what it opened with: what is drawn now has
/// just arrived (and fades in).
#[derive(Clone, Copy)]
struct Arrived(StoredValue<bool>);

impl Arrived {
    /// The class for something drawn now: `c6-arrive` once the transcript
    /// is drawn.
    fn class() -> &'static str {
        if use_context::<Arrived>().is_some_and(|a| a.0.get_value()) { "c6-arrive" } else { "" }
    }
}

/// Reveals a search hit once its element exists (events render in batches).
fn reveal_when_rendered(root: String, id: String, terms: String, navigation: RwSignal<u64>) {
    fn attempt(root: String, id: String, terms: String, navigation: RwSignal<u64>, visit: u64, tries: u32) {
        set_timeout(
            move || {
                if navigation.try_get_untracked() != Some(visit) {
                    return;
                }
                // Nested side chats load their events one after another.
                if !js_reveal(&root, &id, &terms) && tries < 200 {
                    attempt(root, id, terms, navigation, visit, tries + 1);
                }
            },
            std::time::Duration::from_millis(50),
        );
    }
    attempt(root, id, terms, navigation, navigation.get_untracked(), 0);
}

/// Reveals the first of `ids` that exists, trying for about a second and a
/// half (a thread opens, a turn unfolds), else does `elsewhere`.
fn reveal_or(root: String, ids: Vec<String>, navigation: RwSignal<u64>, elsewhere: impl FnOnce() + 'static) {
    fn attempt(root: String, ids: Vec<String>, navigation: RwSignal<u64>, visit: u64, tries: u32, elsewhere: impl FnOnce() + 'static) {
        set_timeout(
            move || {
                if navigation.try_get_untracked() != Some(visit) || ids.iter().any(|id| js_reveal(&root, id, "[]")) {
                    return;
                }
                if tries < 30 {
                    attempt(root, ids, navigation, visit, tries + 1, elsewhere);
                } else {
                    elsewhere();
                }
            },
            std::time::Duration::from_millis(50),
        );
    }
    attempt(root, ids, navigation, navigation.get_untracked(), 0, elsewhere);
}

/// Reveals the first of the elements `pick` names (asked again each try:
/// what they are may be known only once events load) that exists.
fn reveal_picked(root: String, pick: impl Fn() -> Vec<String> + 'static, navigation: RwSignal<u64>) {
    fn attempt(root: String, pick: impl Fn() -> Vec<String> + 'static, navigation: RwSignal<u64>, visit: u64, tries: u32) {
        set_timeout(
            move || {
                if navigation.try_get_untracked() != Some(visit) {
                    return;
                }
                if !pick().iter().any(|id| js_reveal(&root, id, "[]")) && tries < 200 {
                    attempt(root, pick, navigation, visit, tries + 1);
                }
            },
            std::time::Duration::from_millis(50),
        );
    }
    attempt(root, pick, navigation, navigation.get_untracked(), 0);
}

pub(crate) fn tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

/// The files a paste, drop or picker brought (`ev`), added to `attachments`
/// within the head's limits; else why not, in `error`.
pub(crate) fn add_attachments(ev: web_sys::Event, attachments: RwSignal<Vec<c6_api::AttachmentUpload>>, error: RwSignal<Option<String>>) {
    // Read starts synchronously to capture clipboard/drag data before the
    // browser closes access to the event's file list.
    let reading = js_read_files(&ev);
    spawn_local(async move {
        match wasm_bindgen_futures::JsFuture::from(reading).await.ok().and_then(|v| v.as_string()) {
            Some(json) => match serde_json::from_str::<Vec<c6_api::AttachmentUpload>>(&json) {
                Ok(files) => match too_large(&attachments.get_untracked(), &files) {
                    Some(e) => error.set(Some(e)),
                    None => attachments.update(|a| a.extend(files)),
                },
                Err(e) => error.set(Some(e.to_string())),
            },
            None => error.set(Some("could not read the file".into())),
        }
    });
}

fn attachment_size(a: &c6_api::AttachmentUpload) -> usize {
    let data = a.data.trim();
    (data.len() / 4 * 3).saturating_sub(data.len() - data.trim_end_matches('=').len())
}

/// Only the raster formats supported by the inline transcript preview.
/// Other images can still be picked, sent and opened as files.
pub(crate) fn attachment_preview_mime(mime: &str) -> Option<&'static str> {
    let essence = mime.split(';').next().unwrap_or_default().trim();
    ["image/png", "image/jpeg", "image/gif", "image/webp"].into_iter().find(|m| m.eq_ignore_ascii_case(essence))
}

/// Why `adding` can't join the attachments already `held`, if it can't: the
/// head takes 10 MB a file and 20 MB a message (c6-head sessions.rs).
pub(crate) fn too_large(held: &[c6_api::AttachmentUpload], adding: &[c6_api::AttachmentUpload]) -> Option<String> {
    const MB: usize = 1024 * 1024;
    let mb = |n: usize| format!("{:.1} MB", n as f64 / MB as f64);
    if let Some(a) = adding.iter().find(|a| attachment_size(a) > 10 * MB) {
        return Some(format!("{} is too large to attach ({}; the limit is 10 MB a file)", a.name, mb(attachment_size(a))));
    }
    let total: usize = held.iter().chain(adding).map(attachment_size).sum();
    (total > 20 * MB).then(|| format!("Too much to send in one message ({}; the limit is 20 MB in all)", mb(total)))
}

/// The person's actions are barred only by positive nonhuman provenance.
/// Unknown input stays neutral in presentation, not locked against editing.
/// Task-card attribution deliberately retains Unknown's action eligibility.
fn own_message(kind: &EventKind) -> bool {
    matches!(kind, EventKind::User { command, from_session_id, delegated_by, origin, .. }
        if command != "task-notification" && command != "stop-hook" && command != "machine-reclaim"
            && from_session_id.is_empty() && delegated_by.is_empty()
            && matches!(origin.as_deref(), None | Some(c6_api::MessageOrigin::Human | c6_api::MessageOrigin::Unknown
                | c6_api::MessageOrigin::TaskCard | c6_api::MessageOrigin::TaskCardAnswer)))
}

/// Human and legacy bubbles keep their existing presentation. Eligibility for
/// Rewind must not invent a human identity for unknown or task-card input.
fn person_bubble(kind: &EventKind) -> bool {
    own_message(kind)
        && matches!(kind, EventKind::User { origin, .. } if matches!(origin.as_deref(), None | Some(c6_api::MessageOrigin::Human)))
}

/// A message from another session's agent or automation: not a bubble of yours but a card
/// on the left in the sender's mark. It says what it is, names the sender
/// as a link, leads with the message's first line (agents are asked to make
/// it say what it's about), and folds the rest; what the agent was given
/// sits behind a disclosure.
#[component]
fn SessionMessage(
    from: String,
    title: String,
    text: String,
    prompt: String,
    #[prop(optional)] origin: Option<c6_api::MessageOrigin>,
    #[prop(optional)] attachments: Option<AnyView>,
    #[prop(optional)] blocked: String,
    #[prop(optional)] command: String,
    #[prop(optional)] delegated: bool,
) -> impl IntoView {
    let mark = Memo::new({
        let from = from.clone();
        move |_| crate::marks::of_id(&from)
    });
    let source = text.clone();
    let (subject, rest) = if command == "card-answer" { (text, None) } else { subject_of(&text) };
    let subject = message_text(subject, &command);
    let open = RwSignal::new(false);
    let name = if title.is_empty() { "another session".to_owned() } else { title };
    let label = match origin {
        Some(c6_api::MessageOrigin::Api { token_name }) if !token_name.is_empty() => format!("Sent via the API · token {token_name}"),
        Some(c6_api::MessageOrigin::Api { .. }) => "Sent via the API".to_owned(),
        _ if delegated => "From the agent that started it".to_owned(),
        Some(c6_api::MessageOrigin::TaskCard) => "From a task card".to_owned(),
        Some(c6_api::MessageOrigin::TaskCardAnswer) => "Answer to a task card".to_owned(),
        Some(c6_api::MessageOrigin::Unknown) => "Message · origin unknown".to_owned(),
        _ => "Message from another session".to_owned(),
    };
    view! {
        <div class="c6-message-card flex flex-col items-start">
            <div class="max-w-[85%] space-y-1.5 rounded-r-md border-l-4 bg-zinc-50 px-3 py-2 text-sm dark:bg-zinc-900/60"
                style=move || format!("border-left-color:{}", mark.get().map_or("#a1a1aa", |m| crate::marks::colour_hex(&m)))>
                <p class="break-words text-[11px] font-medium uppercase tracking-wide text-sky-700 dark:text-sky-400">{icon(Icon::CornerDownRight, Size::S14)}" "{label}</p>
                {(!from.is_empty()).then(|| view! {
                <Go to=View::session(from.clone()) stop=true
                    class="inline-flex max-w-full items-center gap-1.5 rounded-md border border-sky-300 px-2 py-0.5 text-xs text-sky-800 hover:bg-sky-50 dark:border-sky-800 dark:text-sky-300 dark:hover:bg-sky-950"
                    title="Open the session that sent it">
                    {move || mark.get().map(|m| view! { <span class="h-2.5 w-2.5 shrink-0 rounded-full" style=crate::marks::fill(&m)></span> })}
                    <span class="truncate font-medium">{name}</span>
                    <span class="shrink-0">{crate::icons::square_arrow_out()}</span>
                </Go>
                })}
                {attachments}
                <p class="font-medium text-zinc-900 dark:text-zinc-100">{subject}</p>
                <crate::components::CopyButton text=source label="Copy message" />
                {rest.map(|rest| view! {
                    {move || open.get().then(|| view! { <div class="whitespace-pre-wrap text-zinc-800 dark:text-zinc-200">{rest.clone()}</div> })}
                    <button class="text-xs text-sky-700 hover:underline dark:text-sky-400" on:click=move |_| open.update(|o| *o = !*o)>
                        {move || if open.get() { "Show less" } else { "Show the full message" }}
                    </button>
                })}
                {(!blocked.is_empty()).then(|| view! {
                    <p class="text-xs text-red-600 dark:text-red-400">{format!("Not sent: a UserPromptSubmit hook blocked it. {blocked}")}</p>
                })}
                {(!prompt.is_empty()).then(|| view! {
                    <details class="text-xs text-muted">
                        <summary class="cursor-pointer select-none">"What the agent received"</summary>
                        <crate::components::CopyButton text=prompt.clone() label="Copy expanded prompt" />
                        <pre class="mt-1 max-h-80 overflow-auto whitespace-pre-wrap rounded-md bg-zinc-100 p-3 font-mono text-[11px] dark:bg-zinc-900">{prompt}</pre>
                    </details>
                })}
            </div>
        </div>
    }
}

/// A message's lead and the rest: its first line, cut at a sentence's end
/// (or with …) when that line runs past 160 characters.
fn subject_of(text: &str) -> (String, Option<String>) {
    let text = text.trim();
    let (first, after) = text.split_once('\n').map_or((text, ""), |(a, b)| (a.trim(), b.trim()));
    let (lead, spill) = if first.chars().count() <= 160 {
        (first.to_owned(), String::new())
    } else {
        let head: String = first.chars().take(160).collect();
        match head.rfind(". ") {
            Some(i) if i > 40 => (head[..=i].to_owned(), first[i + 1..].trim().to_owned()),
            _ => (format!("{}…", head.trim_end()), first.to_owned()),
        }
    };
    let rest = [spill.as_str(), after].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
    (lead, (!rest.is_empty()).then_some(rest))
}

/// A button on the dark backdrop behind a full-size image.
const FULL_BUTTON: &str =
    "shrink-0 whitespace-nowrap rounded-md bg-zinc-800 px-3 py-1.5 text-xs text-zinc-100 ring-1 ring-zinc-600 hover:bg-zinc-700";

/// An image full size over the page, focused so Esc closes it, as Close or
/// a click outside it does. `info` (its size, say) shows by its name, and
/// `children` (more buttons) before Close. `fill`: as big as the screen
/// allows, even past its own size (a drawing, sharp at any size).
#[component]
pub(crate) fn FullImage(
    src: String,
    name: String,
    #[prop(optional, into)] info: String,
    #[prop(optional)] fill: bool,
    #[prop(into)] close: Callback<()>,
    #[prop(optional)] children: Option<ChildrenFn>,
) -> impl IntoView {
    let el = NodeRef::<leptos::html::Div>::new();
    Effect::new(move || {
        if let Some(el) = el.get() {
            use wasm_bindgen::JsCast;
            let previous = document().active_element().and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok());
            // Removing an attachment can remove its opener too. Keep its own
            // composer's input as the fallback, not another tile's input.
            let input = previous
                .as_ref()
                .and_then(|el| el.closest("[data-pane-motion]").ok().flatten())
                .and_then(|pane| pane.query_selector("textarea").ok().flatten())
                .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok());
            let return_to = send_wrapper::SendWrapper::new((previous, input));
            on_cleanup(move || {
                if let Some(target) =
                    return_to.0.as_ref().filter(|el| el.is_connected()).or_else(|| return_to.1.as_ref().filter(|el| el.is_connected()))
                {
                    let _ = target.focus();
                }
            });
            let _ = el.focus();
        }
    });
    view! {
        // content-visibility on transcript rows contains fixed descendants;
        // tile/pane transforms during motion do too. All three callers escape
        // those ancestors here, rather than depending on their current layout.
        <leptos::portal::Portal>
        <div node_ref=el role="dialog" aria-modal="true" aria-label=name.clone() tabindex="-1" class="fixed inset-0 z-50 flex flex-col items-center justify-center gap-3 bg-black/90 p-4 text-sm text-zinc-100 outline-none backdrop-blur-sm"
            on:click=move |ev| { ev.stop_propagation(); close.run(()); }
            on:keydown=move |ev| if ev.key() == "Escape" { ev.stop_propagation(); close.run(()) }>
            <img class=if fill { "h-[80dvh] w-[92vw] rounded-md bg-white object-contain shadow-2xl" } else { "max-h-[80dvh] max-w-[92vw] rounded-md object-contain shadow-2xl" } src=src.clone() alt=name.clone() on:click=|ev| ev.stop_propagation() />
            // The name gets its own line (cut short), so the buttons never wrap
            // or run into it on a phone.
            <div class="flex w-full max-w-[92vw] flex-col items-center gap-2 text-sm text-zinc-100" on:click=|ev| ev.stop_propagation()>
                <div class="flex min-w-0 max-w-full items-baseline gap-2">
                    <span class="truncate">{name.clone()}</span>
                    {(!info.is_empty()).then(|| view! { <span class="shrink-0 text-zinc-400">{info.clone()}</span> })}
                </div>
                <div class="flex items-center gap-2">
                {children.as_ref().map(|c| c())}
                <button class=FULL_BUTTON title="Close (Esc)" on:click=move |_| close.run(())>"Close"</button>
                </div>
            </div>
        </div>
        </leptos::portal::Portal>
    }
}

/// An image sent in the transcript: a click shows it full size, and ⌘-,
/// Ctrl-, Shift- or middle-click opens it in a new tab as a link would.
#[component]
fn TranscriptImage(src: String, name: String, info: String) -> impl IntoView {
    let open = RwSignal::new(false);
    let (full, title) = (src.clone(), name.clone());
    let (href, hover) = (src.clone(), format!("{name} · {info}"));
    view! {
        <a href=href target="_blank" title=hover
            on:click=move |ev: web_sys::MouseEvent| {
                if ev.button() == 0 && !(ev.meta_key() || ev.ctrl_key() || ev.shift_key() || ev.alt_key()) {
                    ev.prevent_default();
                    open.set(true);
                }
            }>
            <img src=src alt=name class="max-h-40 max-w-60 rounded-lg border border-zinc-300 object-cover dark:border-zinc-700" />
        </a>
        {move || open.get().then(|| {
            let href = full.clone();
            view! {
                <FullImage src=full.clone() name=title.clone() info=info.clone() close=move |_| open.set(false)>
                    <a class=FULL_BUTTON href=href.clone() target="_blank" on:click=move |_| open.set(false)>"Open in new tab"</a>
                </FullImage>
            }
        })}
    }
}

/// A file sent in the transcript (pictures use `TranscriptImage`).
fn transcript_file(src: String, name: String, info: String) -> AnyView {
    let hover = format!("{name} · {info}");
    let (label, description) = (name.clone(), info.clone());
    view! {
        <a href=src target="_blank" title=hover aria-label=label aria-description=description
            class="flex min-w-0 items-center gap-1.5 rounded-md border border-zinc-300 bg-white px-2 py-1 text-xs text-zinc-600 hover:text-zinc-900 dark:border-zinc-700 dark:bg-zinc-900 dark:text-zinc-400 dark:hover:text-zinc-100">
            <span class="shrink-0">{icon(Icon::File, Size::S14)}</span>
            <span class="min-w-0">
                <span class="block truncate font-mono">{name}</span>
                <span class="block truncate text-muted">{info}</span>
            </span>
        </a>
    }.into_any()
}

/// An agent's notice, independent of the rest of the event log.
fn notice_line(title: &str, message: &str, priority: &str) -> AnyView {
    let tone = if priority == "high" {
        "border-amber-300 bg-amber-50 dark:border-amber-900 dark:bg-amber-950"
    } else {
        "border-zinc-200 dark:border-zinc-800"
    };
    view! {
        <div class=format!("rounded-md border px-3 py-2 text-sm {tone}")>
            <crate::components::CopyButton text=format!("{title}\n{message}") label="Copy notice" />
            <p class="flex items-center gap-2 font-medium"><span>{crate::icons::bell()}</span><span>{title.to_owned()}</span></p>
            {(!message.is_empty()).then(|| view! { <p class="mt-1 whitespace-pre-wrap text-xs text-zinc-600 dark:text-zinc-400">{message.to_owned()}</p> })}
        </div>
    }.into_any()
}

/// A memory change keeps its brain icon beside what happened.
fn memory_line(op: &str, id: &str, scope: &str, text: &str) -> AnyView {
    let what = if op == "forget" {
        format!("Forgot note {id}")
    } else {
        format!("Remembered ({}): {text}", if scope.is_empty() { "every session" } else { scope })
    };
    view! { <p class="flex items-start gap-2 text-xs text-muted"><span>{crate::icons::brain()}</span><span class="whitespace-pre-wrap">{what}</span></p> }.into_any()
}

fn can_anchor(kind: &EventKind) -> bool {
    matches!(kind, EventKind::Assistant { .. }) || matches!(kind, EventKind::User { command, .. } if command != "machine-reclaim")
}

fn machine_reclaim_line(text: &str) -> AnyView {
    notice_line(text.lines().next().unwrap_or_default(), "", "low")
}

/// Bounded plain text for the picker, never another markdown render of a message.
fn message_action_context(kind: &EventKind) -> (&'static str, String) {
    let (speaker, text) = match kind {
        EventKind::User { text, attachments, .. } => (
            if person_bubble(kind) {
                "You"
            } else if own_message(kind) {
                "Message"
            } else {
                "Sender"
            },
            if text.trim().is_empty() { attachments.first().map(|a| a.name.as_str()).unwrap_or("User message") } else { text.as_str() },
        ),
        EventKind::Assistant { blocks, .. } => (
            "Agent",
            blocks
                .iter()
                .find_map(|b| match b {
                    ContentBlock::Text { text, .. } | ContentBlock::Narration { text } if !text.trim().is_empty() => Some(text.as_str()),
                    _ => None,
                })
                .unwrap_or("Tool activity"),
        ),
        _ => ("Message", ""),
    };
    (speaker, text.trim().chars().take(160).collect())
}

/// Describe only structured metadata. An older notice is not evidence of who
/// sent it; its exact agent-facing text remains available in the disclosure.
fn task_notice_label(notice: Option<&c6_api::TaskNotice>) -> (String, String) {
    let Some(n) = notice else { return ("Background notice".into(), String::new()) };
    let status = match n.status.as_str() {
        "completed" | "finished" => "finished",
        "completed without a report" => "finished without a report",
        "failed" => "failed",
        "interrupted" => "interrupted",
        "lost" => "lost",
        "stopped" | "stopped_by_user" => "stopped",
        _ => "",
    };
    let title = n.title.trim();
    match n.kind.as_str() {
        "subagent" => (format!("Report from {}", if title.is_empty() { "a subagent" } else { title }), status.into()),
        "command" => {
            let what = if status.is_empty() { "ended" } else { status };
            let title = if title.is_empty() { "Background command".into() } else { format!("Background command {what}: {title}") };
            (title, if n.title.trim().is_empty() { what.into() } else { String::new() })
        }
        _ => (if title.is_empty() { "Background notice".into() } else { title.into() }, status.into()),
    }
}

/// Transcript entries are keyed by sequence, so the child list (or its
/// spawn link) can arrive after this row has already been mounted.
fn background_row(event: &EventKind) -> AnyView {
    let subagents = use_context::<Subagents>();
    let task = match event {
        EventKind::BackgroundTask { task_id, .. } => task_id.clone(),
        EventKind::User { command_id, task_notice, .. } => command_id
            .strip_prefix("task:")
            .and_then(|s| s.rsplit_once(':'))
            .map(|(id, _)| id.to_owned())
            .or_else(|| task_notice.as_deref().map(|n| n.session_id.clone()))
            .unwrap_or_default(),
        _ => return ().into_any(),
    };
    let event = event.clone();
    let target = Memo::new(move |_| {
        let agents = subagents?;
        agents.links.with(|links| {
            agents.rows.with(|rows| {
                let title = crate::tasks::title_for_task(&task, links, rows)?;
                Some((links.child(&task).unwrap_or(&task).to_owned(), title))
            })
        })
    });
    (move || {
        let linked = target.get();
        match &event {
            EventKind::BackgroundTask { task_id, kind, description, state, exit_code, elapsed_ms, .. } => {
                let label = linked.as_ref().map_or(description, |(_, title)| title);
                let line = crate::tasks::ended_line(task_id, kind, label, state, *exit_code, *elapsed_ms).unwrap_or_else(|| ().into_any());
                if let Some((child, _)) = linked {
                    view! { <a class="block hover:underline" href=format!("/sessions/{child}")>{line}</a> }.into_any()
                } else {
                    line
                }
            }
            EventKind::User { text, task_notice: notice, .. } => {
                let mut metadata = notice.as_deref().cloned();
                if let Some((child, title)) = linked {
                    let n = metadata.get_or_insert_with(Default::default);
                    n.title = title;
                    n.session_id = child;
                }
                task_notice(text, metadata.as_ref())
            }
            _ => ().into_any(),
        }
    })
    .into_any()
}

fn task_notice(text: &str, notice: Option<&c6_api::TaskNotice>) -> AnyView {
    let (label, status) = task_notice_label(notice);
    let tone = if notice.is_some_and(|n| matches!(n.status.as_str(), "failed" | "lost")) { "text-red-600 dark:text-red-400" } else { "" };
    let full = if status.is_empty() { label.clone() } else { format!("{label} · {status}") };
    let content = notice.map(|n| n.markdown.clone()).filter(|s| !s.trim().is_empty());
    let source = notice.filter(|n| !n.session_id.is_empty()).map(|n| {
        let title = if n.title.trim().is_empty() { "subagent" } else { n.title.trim() };
        view! { <a class="text-accent hover:underline" href=format!("/sessions/{}", n.session_id)>{format!("Open {title}")}</a> }
    });
    view! {
        <details class="c6-task-notice min-w-0 text-xs text-muted">
            <summary class=format!("flex cursor-pointer select-none items-center gap-1 {tone}") title=full>
                <span class="shrink-0">{crate::icons::corner_down_right()}</span>
                <span class="min-w-0 truncate">{label}</span>
                {(!status.is_empty()).then(|| view! { <span class="shrink-0">" · "{status}</span> })}
            </summary>
            {source.map(|link| view! { <p class="mt-2">{link}</p> })}
            {match content {
                Some(markdown) => view! { <div class="md mt-2 min-w-0 break-words text-sm text-zinc-800 dark:text-zinc-200" inner_html=crate::markdown::with_citations(&markdown, &[])></div> }.into_any(),
                None => view! { <p class="mt-2">"No structured description was recorded for this notice."</p> }.into_any(),
            }}
            <details class="mt-2">
                <summary class="cursor-pointer select-none">"Raw text the agent received"</summary>
                <crate::components::CopyButton text=text.to_owned() label="Copy raw notice" />
                <pre class="mt-1 max-h-60 overflow-auto whitespace-pre-wrap break-all rounded-md bg-zinc-100 p-2 font-mono text-[11px] dark:bg-zinc-900">{text.to_owned()}</pre>
            </details>
        </details>
    }
    .into_any()
}

/// Your transcript message, including card-button answers. Kept separate so
/// native UI tests exercise the same right-aligned markup as the live view.
fn user_attachments(session: &str, seq: u64, attachments: &[c6_api::AttachmentInfo]) -> AnyView {
    attachments
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let url = crate::api::url(&format!("/api/v1/sessions/{session}/attachments/{seq}/{i}"));
            let mime = if a.mime.is_empty() { "application/octet-stream" } else { &a.mime };
            let info = format!("{mime} · {} bytes", a.size);
            let copy = if mime.starts_with("text/") || matches!(mime, "application/json" | "application/xml") {
                view! { <crate::components::CopyButton text=String::new() url=url.clone() label="Copy attachment content" /> }.into_any()
            } else {
                view! { <crate::components::CopyButton text=crate::util::absolute_api_link(&url) label="Copy attachment link" /> }
                    .into_any()
            };
            let preview = if attachment_preview_mime(mime).is_some() {
                view! { <TranscriptImage src=url name=a.name.clone() info=info /> }.into_any()
            } else {
                transcript_file(url, a.name.clone(), info)
            };
            view! { <div>{preview}{copy}</div> }.into_any()
        })
        .collect_view()
        .into_any()
}

fn message_text(text: String, command: &str) -> AnyView {
    if command == "card-answer" {
        let (col, ws) = (use_column(), use_context::<crate::workspace::Workspace>());
        view! {
            <span on:click=move |ev| if let Some(ws) = ws { crate::mentions::follow_link(&ev, col, ws); }
                inner_html=markdown::text_with_mentions(&text)></span>
        }
        .into_any()
    } else {
        text.into_any()
    }
}

fn user_message(session: &str, e: &Event) -> AnyView {
    let EventKind::User { text, attachments, command, prompt, blocked, delegated_by, .. } = &e.kind else {
        return ().into_any();
    };
    // In a subagent: who sent it.
    let from = if !delegated_by.is_empty() {
        Some((icon(Icon::CornerDownRight, Size::S14), "from the agent that started it"))
    } else if command == "resume" {
        Some((crate::icons::rotate(), "resumed by you"))
    } else {
        None
    };
    let delegated = !delegated_by.is_empty();
    let has_text = !text.is_empty();
    let source = text.clone();
    let text = message_text(text.clone(), command);
    let shown = user_attachments(session, e.seq, attachments);
    view! {
        <div class="flex flex-col items-end gap-1.5">
            {from.map(|(icon, text)| view! { <p class="text-[11px] text-violet-700 dark:text-violet-400">{icon}" "{text}</p> })}
            {(!attachments.is_empty()).then(|| view! { <div class="flex max-w-[85%] flex-wrap justify-end gap-1.5">{shown}</div> })}
            {has_text.then(|| view! {
                <div class=format!("max-w-[85%] whitespace-pre-wrap rounded-2xl rounded-br-sm bg-zinc-200 px-4 py-2 text-sm dark:bg-zinc-800 {}", if blocked.is_empty() { "" } else { "line-through opacity-60" })>{text}<crate::components::CopyButton text=source label="Copy message" /></div>
            })}
            {(!blocked.is_empty()).then(|| view! {
                <p class="max-w-[85%] text-right text-xs text-red-600 dark:text-red-400">{format!("Not sent: a UserPromptSubmit hook blocked it. {blocked}")}</p>
            })}
            {(!prompt.is_empty()).then(|| view! {
                <details class="max-w-[85%] text-xs text-muted">
                    <summary class="cursor-pointer select-none text-right">{if delegated { "sent with the subagent note".to_owned() } else if command.is_empty() { "sent with hook context".to_owned() } else { format!("/{command} expanded to") }}</summary>
                    <crate::components::CopyButton text=prompt.clone() label="Copy expanded prompt" />
                    <pre class="mt-1 max-h-80 overflow-auto whitespace-pre-wrap rounded-md bg-zinc-100 p-3 font-mono text-[11px] dark:bg-zinc-900">{prompt.clone()}</pre>
                </details>
            })}
        </div>
    }
    .into_any()
}

/// Shared nonhuman event renderer, including generated card-answer navigation
/// and delegated sender metadata. Kept separate from unrelated tool views.
fn sender_message(session: &str, e: &Event) -> AnyView {
    let EventKind::User { text, prompt, attachments, blocked, command, delegated_by, from_session_id, from_title, origin, .. } = &e.kind
    else {
        return ().into_any();
    };
    view! {
        <SessionMessage from=from_session_id.clone() title=from_title.clone() text=text.clone() prompt=prompt.clone()
            origin=origin.as_deref().cloned().unwrap_or(c6_api::MessageOrigin::Session)
            attachments=user_attachments(session, e.seq, attachments) blocked=blocked.clone()
            command=command.clone() delegated=!delegated_by.is_empty() />
    }
    .into_any()
}

/// Keep source copying separate from Markdown rendering/citation cleanup.
fn streaming_reply(text: Memo<String>, paths: Memo<Option<markdown::Paths>>) -> AnyView {
    let blocks = Memo::new(move |old| markdown::StreamBlocks::new(text.get(), old));
    let count = Memo::new(move |_| blocks.with(|b| b.starts.len()));
    let body = view! {
        <div class="md" on:click=crate::mentions::link_clicks()>
            <For each=move || 0..count.get() key=|i| *i let:i>
                {let piece = Memo::new(move |_| blocks.with(|b| b.piece(i).to_owned()));
                view! {
                    <div class="c6-stream-piece" inner_html=move || piece.with(|s| markdown::session_html(s, &[], paths.get().as_ref()))></div>
                }}
            </For>
        </div>
    };
    reply_body(text.into(), body.into_any())
}

fn reply_body(text: Signal<String>, body: AnyView) -> AnyView {
    view! { <div><crate::components::CopyButton text label="Copy as Markdown" />{body}</div> }.into_any()
}

fn reply_text(text: &str, citations: &[c6_api::citations::UrlCitation], paths: Option<&markdown::Paths>) -> AnyView {
    let (col, ws) = (use_column(), use_context::<crate::workspace::Workspace>());
    reply_body(text.to_owned().into(), view! { <div class="md" on:click=move |ev| if let Some(ws) = ws { crate::mentions::follow_link(&ev, col, ws); } inner_html=markdown::session_html(text, citations, paths)></div> }.into_any())
}

#[derive(Clone, Copy)]
struct EventDisplay {
    paths: Memo<Option<markdown::Paths>>,
    show_thinking: Memo<bool>,
}

fn render_event(
    session: &str,
    e: &Event,
    results: Memo<HashMap<String, ToolResultView>>,
    decided: Memo<std::collections::HashSet<String>>,
    streaming: RwSignal<Streaming>,
    usage: Memo<UsageStats>,
    display: EventDisplay,
) -> AnyView {
    let EventDisplay { paths, show_thinking } = display;
    match &e.kind {
        EventKind::Started { system_prompt, tools, .. } => view! {
            <details class="text-xs text-muted">
                <summary class="cursor-pointer select-none">{format!("Session started · {} tools", tools.len())}</summary>
                <crate::components::CopyButton text=system_prompt.clone() label="Copy system prompt" />
                <pre class="mt-2 max-h-96 overflow-auto whitespace-pre-wrap rounded-md bg-zinc-100 p-3 font-mono text-[11px] dark:bg-zinc-900">{system_prompt.clone()}</pre>
            </details>
        }
        .into_any(),
        EventKind::Output { name, title, mime, size } => crate::outputs::published_line(session, e.seq, name, title, mime, *size),
        EventKind::Approval { call_id, state, tool, input, policy, message } => match state.as_str() {
            "requested" => {
                // Open until the log says what became of it.
                let call = call_id.clone();
                let open = Signal::derive(move || !decided.with(|d| d.contains(&call)) && !results.with(|r| r.contains_key(&call)));
                view! { <ApprovalCard session=session.to_owned() call_id=call_id.clone() tool=tool.clone() input=input.clone() policy=policy.clone() message=message.clone() open /> }.into_any()
            }
            s => {
                let (icon, what, tone) = match s {
                    "allowed" => (crate::icons::check(), "Approved", "text-emerald-700 dark:text-emerald-400"),
                    "denied" => (icon(Icon::CircleX, Size::S14), "Denied", "text-red-600 dark:text-red-400"),
                    _ => (crate::icons::hourglass(), "No answer: not run", "text-muted"),
                };
                view! { <p class=format!("flex items-center gap-2 text-xs {tone}")><span>{icon}</span><span>{what}</span></p> }.into_any()
            }
        },
        EventKind::Question { call_id, title, fields, state, answer } => match state.as_str() {
            "asked" => {
                let call = call_id.clone();
                let open = Signal::derive(move || results.with(|r| !r.contains_key(&call)));
                view! { <QuestionCard session=session.to_owned() call_id=call_id.clone() title=title.clone() fields=fields.clone() open /> }.into_any()
            }
            "answered" => {
                let shown: Vec<String> = fields
                    .iter()
                    .filter_map(|f| {
                        let v = &answer[&f.name];
                        if v.is_null() {
                            return None;
                        }
                        let text = match v {
                            serde_json::Value::String(s) => f.choices.iter().find(|c| &c.value == s).map(|c| c.label.clone()).unwrap_or_else(|| s.clone()),
                            other => other.to_string(),
                        };
                        Some(format!("{}: {text}", if f.label.is_empty() { &f.name } else { &f.label }))
                    })
                    .collect();
                view! { <p class="flex items-start gap-2 text-xs text-muted"><span>{icon(Icon::PenLine, Size::S14)}</span><span>{format!("Answered “{title}” · {}", shown.join(" · "))}</span></p> }.into_any()
            }
            _ => view! { <p class="flex items-center gap-2 text-xs text-muted"><span>{icon(Icon::CircleX, Size::S14)}</span><span>{format!("Not answered: {title}")}</span></p> }.into_any(),
        },
        EventKind::Notice { title, message, priority } => notice_line(title, message, priority),
        EventKind::PlaceChanged { from, to, copied_paths, uncommitted_files, setup_log, .. } => {
            let branch = if to.worktree_branch.is_empty() { String::new() } else { format!("; branch {}", to.worktree_branch) };
            let cross_worker = !from.worker_id.is_empty() && !to.worker_id.is_empty() && from.worker_id != to.worker_id;
            let location = |place: &c6_api::SessionPlace| {
                if !cross_worker {
                    return place.cwd.clone();
                }
                let name = use_context::<api::LiveFeed>().and_then(|live| {
                    live.workers.with_untracked(|workers| {
                        workers.iter().find(|worker| worker.id.to_string() == place.worker_id && !worker.name.is_empty()).map(|worker| worker.name.clone())
                    })
                });
                let worker = name.as_deref().unwrap_or(&place.worker_id);
                format!("{worker} · {}", place.cwd)
            };
            let message = format!("Moved from {} to {}{branch}; {} files copied, {uncommitted_files} uncommitted files carried", location(from), location(to), copied_paths.len());
            view! { <div>
                {notice_line("Place changed", &message, "low")}
                {(!setup_log.is_empty()).then(|| view! { <details class="ml-5 text-xs text-muted"><summary>"Worktree setup"</summary><crate::components::CopyButton text=setup_log.clone() label="Copy setup log" /><pre class="whitespace-pre-wrap">{setup_log.clone()}</pre></details> })}
                {(!copied_paths.is_empty()).then(|| view! { <details class="ml-5 text-xs text-muted"><summary>"Copied files"</summary><ul class="list-inside list-disc">{copied_paths.iter().map(|p| view! { <li>{p.clone()}</li> }).collect_view()}</ul></details> })}
            </div> }.into_any()
        },
        EventKind::Memory { op, id, scope, text } => memory_line(op, id, scope, text),
        EventKind::BackgroundTask { state, .. } if state == "started" => ().into_any(),
        EventKind::BackgroundTask { .. } => background_row(&e.kind),
        EventKind::User { command, .. } if command == "task-notification" => background_row(&e.kind),
        EventKind::User { command_id, .. } if command_id.starts_with("idle-compact:") => notice_line("Compacting while idle", "", "low"),
        EventKind::User { text, command, .. } if command == "stop-hook" => view! {
            <p class="flex items-start gap-2 text-xs text-amber-700 dark:text-amber-400"><span>{crate::icons::rotate()}</span><span class="whitespace-pre-wrap">{text.clone()}</span></p>
        }
        .into_any(),
        EventKind::User { command, text, .. } if command == "machine-reclaim" => machine_reclaim_line(text),
        // From another session's agent (docs/background.md §6).
        EventKind::User { .. } if !person_bubble(&e.kind) => sender_message(session, e),
        EventKind::User { .. } => user_message(session, e),
        EventKind::Assistant { blocks, stop_reason, .. } => {
            let interrupted = stop_reason == "interrupted";
            // Claude Code can send the agent's only reply as narration: then it is the reply, full size.
            let reply = !blocks.iter().any(|b| matches!(b, ContentBlock::Text { text, .. } if !text.trim().is_empty()));
            view! {
                <div class="space-y-2">
                    {blocks.iter().map(|b| match b {
                        ContentBlock::ServerTool { label } => view! {
                            <p class="flex items-center gap-2 text-xs text-muted"><span>{crate::icons::search()}</span><span class="font-mono">{label.clone()}</span></p>
                        }.into_any(),
                        ContentBlock::Text { text, citations } => reply_text(text, citations, paths.get_untracked().as_ref()),
                        ContentBlock::Thinking { text } => view! { <Thinking text=text.clone() show=show_thinking /> }.into_any(),
                        ContentBlock::Narration { text } => view! { <SummarizedUpdate text=text.clone() reply /> }.into_any(),
                        ContentBlock::ToolUse { id, name, input_json } => {
                            // Memos: a card redraws for its own result and output, not
                            // for every other call's (or every streamed token).
                            let (out_id, res_id) = (id.clone(), id.clone());
                            let live_output = Memo::new(move |_| streaming.with(|s| s.tool_output.get(&out_id).cloned()));
                            let result = Memo::new(move |_| results.with(|r| r.get(&res_id).cloned()));
                            view! { <ToolCard name=name.clone() input_json=input_json.clone() call_id=id.clone() result=result.into() live_output=live_output.into() /> }.into_any()
                        }
                    }).collect_view()}
                    {interrupted.then(|| view! { <p class="text-xs italic text-muted">"(response cut off)"</p> })}
                </div>
            }
            .into_any()
        }
        EventKind::Error { message, failure } => view! { <ErrorBox message=failure.as_ref().map(|f|f.summary()).unwrap_or_else(||message.clone()) /> }.into_any(),
        EventKind::ModelSwitched { model, handoff: None, .. } => view! {
            <p class="flex items-center gap-2 text-xs text-muted">
                <span class="h-px flex-1 bg-zinc-200 dark:bg-zinc-800"></span>
                {format!("Switched to {model}")}
                <span class="h-px flex-1 bg-zinc-200 dark:bg-zinc-800"></span>
            </p>
        }
        .into_any(),
        // A handoff between runtimes: what the new one was given.
        EventKind::ModelSwitched { model, handoff: Some(h), .. } => {
            let runtime = if h.into_claude_code() { "Claude Code".to_owned() } else { format!("carbon6's agent ({} tools)", h.tool_profile) };
            let shown = (!h.into_claude_code()).then(|| (h.system_prompt.clone(), h.tools.join(", ")));
            view! {
                <div class="space-y-1 rounded-md border border-dashed border-amber-300 px-3 py-2 text-xs text-zinc-600 dark:border-amber-900 dark:text-zinc-400">
                    <p class="font-medium" title=HANDOFF_HELP>{format!("Handed over to {runtime}, on {model}")}" "{crate::icons::info()}</p>
                    <p>"It got the conversation so far as a transcript: your messages, the replies, and tool calls with their output. The other runtime's reasoning and tool state did not carry over."</p>
                    {shown.map(|(prompt, tools)| view! {
                        <details>
                            <summary class="cursor-pointer select-none text-muted">"Its system prompt and tools"</summary>
                            <crate::components::CopyButton text=prompt.clone() label="Copy system prompt" />
                            <p class="mt-1">{tools}</p>
                            <pre class="mt-1 max-h-96 overflow-auto whitespace-pre-wrap rounded-md bg-zinc-100 p-3 font-mono text-[11px] dark:bg-zinc-900">{prompt}</pre>
                        </details>
                    })}
                </div>
            }
            .into_any()
        }
        EventKind::Compaction { summary, tokens_before } => view! {
            <details class="rounded-md border border-dashed border-zinc-300 px-3 py-2 text-xs text-muted dark:border-zinc-700">
                <summary class="cursor-pointer select-none">
                    {format!("Context compacted ({} tokens summarized); the model continues from this summary", tokens(*tokens_before))}
                </summary>
                <crate::components::CopyButton text=summary.clone() label="Copy compaction summary as Markdown" />
                <div class="md mt-2 text-zinc-700 dark:text-zinc-300" on:click=crate::mentions::link_clicks() inner_html=markdown::to_html(summary)></div>
            </details>
        }
        .into_any(),
        EventKind::TurnEnded { reason, turn, failure } => {
            let turn = *turn;
            let note = match reason {
                TurnEndReason::Interrupted => Some("Interrupted"),
                TurnEndReason::WorkerRestarted => Some("Stopped: the worker restarted during this turn"),
                _ => None,
            };
            view! {
                {note.map(|n|failure.as_ref().map(|f|f.summary()).unwrap_or_else(||n.to_owned())).map(|n| view! { <p class="text-center text-xs text-muted">{n}</p> })}
                {move || usage.with(|u| u.turns.get(&turn).map(|t| turn_line(t, None))).map(|line| view! {
                    <p class="border-t border-zinc-200 pt-1 font-mono text-[11px] text-muted dark:border-zinc-800">
                        {format!("Turn {turn} · {line}")}
                    </p>
                })}
            }
            .into_any()
        }
        _ => ().into_any(),
    }
}

/// A hidden reasoning-only reply must not leave an empty event (or its
/// branching buttons and padding) between the tool cards around it.
fn thinking_only(kind: &EventKind) -> bool {
    matches!(kind, EventKind::Assistant { blocks, stop_reason, .. }
        if stop_reason != "interrupted" && blocks.iter().all(|b| matches!(b, ContentBlock::Thinking { .. })))
}

/// Keep each summary in its own item so a future full-text action can live
/// beside its label without flattening the transcript into generated HTML.
#[component]
fn SummarizedUpdate(text: String, #[prop(optional)] reply: bool) -> impl IntoView {
    let (col, ws) = (crate::workspace::use_column(), use_context::<crate::workspace::Workspace>());
    view! {
        <div data-summarized-update class="summarized-update flex items-start gap-2 text-xs text-muted" class:summarized-reply=reply>
            <crate::components::CopyButton text=text.clone() label="Copy summarized update" />
            <span class="shrink-0 font-medium">"Summarized update"</span>
            <div class="md min-w-0 flex-1" on:click=move |ev| if let Some(ws) = ws { crate::mentions::follow_link(&ev, col, ws); } inner_html=markdown::to_html(&text)></div>
        </div>
    }
}

#[component]
fn Thinking(#[prop(into)] text: Signal<String>, #[prop(into)] show: Signal<bool>) -> impl IntoView {
    thinking_view(text, show, RwSignal::new(true))
}

fn thinking_view(text: Signal<String>, show: Signal<bool>, open: RwSignal<bool>) -> impl IntoView {
    // Its Markdown as the agent's text renders it; links open like theirs
    // where there's a workspace to open them in.
    let (col, ws) = (crate::workspace::use_column(), use_context::<crate::workspace::Workspace>());
    view! {
        <Show when=move || show.get()>
            <details class="border-l-2 border-zinc-300 pl-3 text-sm text-muted dark:border-zinc-700" open=move || open.get()
                on:toggle=move |ev| open.set(event_target::<web_sys::HtmlDetailsElement>(&ev).open())>
                <summary class="cursor-pointer select-none text-xs">"Thinking"</summary>
                <Show when=move || open.get()>
                    <crate::components::CopyButton text label="Copy thinking as Markdown" />
                    <div class="md mt-1 text-xs" on:click=move |ev| if let Some(ws) = ws { crate::mentions::follow_link(&ev, col, ws); } inner_html=move || text.with(|t| markdown::to_html(t))></div>
                </Show>
            </details>
        </Show>
    }
}

/// A session's subagents: by the call that started each (from the log's
/// `SubagentSpawned`, so a thread shows as soon as one starts, else from
/// the child's row), by background task id, and their rows and progress.
#[derive(Clone, Copy)]
struct Subagents {
    by_call: Memo<HashMap<String, String>>,
    links: Memo<crate::tasks::TaskLinks>,
    rows: Memo<HashMap<String, Session>>,
    progress: Memo<HashMap<String, String>>,
}

fn subagent_progress(kind: &EventKind) -> Option<&c6_api::TaskNotice> {
    let EventKind::NoticeQueued { task_notice, .. } = kind else { return None };
    task_notice.as_deref().filter(|n| n.kind == "subagent" && n.status == "progress")
}

pub(crate) fn latest_subagent_progress(events: &[Event]) -> HashMap<String, String> {
    let (rewound, _) = rewound_events(events);
    events
        .iter()
        .filter(|e| !rewound.contains_key(&e.seq))
        .filter_map(|e| subagent_progress(&e.kind))
        .filter(|n| !n.session_id.is_empty())
        // In journal order; even a contentless update supersedes the previous report.
        .map(|n| {
            let report = n.markdown.trim();
            let markdown = if report.is_empty() || report.eq_ignore_ascii_case("Waiting for background work.") {
                String::new()
            } else {
                n.markdown.clone()
            };
            (n.session_id.clone(), markdown)
        })
        .collect()
}

impl Subagents {
    fn new(events: RwSignal<Vec<Event>>, children: Memo<Vec<Session>>) -> Self {
        let spawned = Memo::new(move |_| {
            events.with(|evs| {
                evs.iter()
                    .filter_map(|e| match &e.kind {
                        EventKind::SubagentSpawned { call_id, child_session_id, background_task_id, .. } => {
                            Some((call_id.clone(), child_session_id.clone(), background_task_id.clone()))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
        });
        let by_call = Memo::new(move |_| {
            let mut m: HashMap<String, String> =
                children.with(|cs| cs.iter().filter_map(|c| Some((c.parent_call_id.clone()?, c.id.clone()))).collect());
            spawned.with(|sp| m.extend(sp.iter().map(|(call, child, _)| (call.clone(), child.clone()))));
            m
        });
        let links = Memo::new(move |_| events.with(|evs| crate::tasks::task_links(evs)));
        let rows = Memo::new(move |_| children.with(|cs| cs.iter().map(|c| (c.id.clone(), c.clone())).collect()));
        let progress = Memo::new(move |_| events.with(|evs| latest_subagent_progress(evs)));
        Self { by_call, links, rows, progress }
    }

    /// A subagent named as a SendMessage call names it: its session id or
    /// background task id.
    fn resolve(&self, to: &str) -> Option<String> {
        if self.by_call.with(|m| m.values().any(|c| c == to)) {
            return Some(to.to_owned());
        }
        self.links.with(|links| links.child(to).map(str::to_owned))
    }
}

/// How many subagents work now in the tree of the top-level session `root`
/// (from the live session list).
fn tree_working(root: String) -> Memo<u32> {
    let live = api::live();
    Memo::new(move |_| live.sessions.with(|ss| ss.iter().find(|s| s.id == root).map_or(0, |s| s.subagents_running)))
}

/// How a subagent stands: (pill, its colors).
fn subagent_state(running: bool, end: Option<TurnEndReason>) -> (AnyView, &'static str) {
    match (running, end) {
        (true, _) => (
            view! { <span class="inline-flex animate-spin">{icon(Icon::LoaderCircle, Size::S14)}</span>" running" }.into_any(),
            "text-blue-600 dark:text-blue-400",
        ),
        (false, Some(TurnEndReason::Completed)) => {
            (view! { {crate::icons::check()}" done" }.into_any(), "text-emerald-700 dark:text-emerald-400")
        }
        (false, Some(TurnEndReason::Interrupted)) => {
            (view! { {icon(Icon::Pause, Size::S14)}" interrupted" }.into_any(), "text-amber-700 dark:text-amber-400")
        }
        (false, Some(TurnEndReason::WorkerRestarted)) => {
            (view! { {crate::icons::warning()}" lost" }.into_any(), "text-amber-700 dark:text-amber-400")
        }
        (false, Some(_)) => (view! { {icon(Icon::CircleX, Size::S14)}" failed" }.into_any(), "text-red-600 dark:text-red-400"),
        (false, None) => (view! { {icon(Icon::CircleDashed, Size::S14)}" starting" }.into_any(), "text-muted"),
    }
}

/// Where a subagent runs: "connection · model · effort" (a subagent may
/// run on another connection than its parent's).
fn runs_on(row: Memo<Option<Session>>, connections: LocalResource<Result<Vec<c6_api::Connection>, String>>) -> (String, AnyView) {
    let live = api::live();
    row.with(|r| {
        let Some(r) = r else { return (String::new(), ().into_any()) };
        let model = model_label(&r.model, r.effort.as_deref().unwrap_or_default());
        let name = connections.get().and_then(Result::ok).and_then(|cs| cs.into_iter().find(|c| c.id == r.connection_id).map(|c| c.name));
        let model = match name {
            Some(n) => format!("{n} · {model}"),
            None => model,
        };
        // A remote subagent: where it runs, too (docs/remote-subagents.md).
        if r.remote_template.is_empty() {
            return (model.clone(), model.into_any());
        }
        let worker = live.worker_name(&r.worker_id.to_string());
        let place = match (&r.ssh, r.cwd.is_empty()) {
            (Some(t), _) => format!("{worker} ⇄ {t}:{}", r.cwd),
            (None, true) => worker.clone(),
            (None, false) => format!("{worker}:{}", r.cwd),
        };
        let label = match &r.ssh {
            Some(target) => crate::sessions::relationship_label(worker, format!("{target}:{}", r.cwd)).into_any(),
            None => place.clone().into_any(),
        };
        (format!("{place} · {model}"), view! { {label}" · "{model} }.into_any())
    })
}

/// A subagent's name in its thread's header: its named agent, or the
/// template a remote one was started from.
fn subagent_name(r: &Session) -> Option<AnyView> {
    if !r.remote_template.is_empty() {
        return Some(view! { {crate::icons::layout_template()}" "{r.remote_template.clone()} }.into_any());
    }
    Some(r.agent.clone()).filter(|a| !a.is_empty()).map(IntoAny::into_any)
}

/// Scrolls the element with this id into view.
/// Scrolls to the element `id`; whether there was one.
fn scroll_to(id: &str) -> bool {
    match web_sys::window().and_then(|w| w.document()).and_then(|d| d.get_element_by_id(id)) {
        Some(el) => {
            el.scroll_into_view();
            true
        }
        None => false,
    }
}

/// A subagent's thread under the call that started it: its state, a live
/// look at its last steps while it runs, and, opened, its conversation
/// with Stop, Resume and a reply box. `waiting`: the call still waits on
/// it. Returns `AnyView` to end the type recursion (threads hold
/// transcripts that hold threads).
fn subagent_thread(id: String, subagents: Subagents, waiting: Signal<bool>) -> AnyView {
    let key = StoredValue::new(format!("c6.sub.{id}"));
    let saved = storage_get(&key.get_value());
    let force = use_context::<ForceOpen>();
    let forced = force.is_some_and(|f| f.0.with_untracked(|ids| ids.contains(&id)));
    // Opened by you (saved), or for a deep link or the subagents list.
    let open = RwSignal::new(forced || saved.as_deref() == Some("1"));
    if let Some(f) = force {
        let id = id.clone();
        Effect::new(move || {
            if f.0.with(|ids| ids.contains(&id)) {
                open.set(true);
            }
        });
    }
    let row = {
        let id = id.clone();
        let live = api::live();
        Memo::new(move |_| live.session(&id).or_else(|| subagents.rows.with(|m| m.get(&id).cloned())))
    };
    let toggle = move |_: web_sys::MouseEvent| {
        open.update(|o| *o = !*o);
        if row.with_untracked(|s| s.as_ref().is_some_and(|s| !s.incognito)) {
            storage_set(&key.get_value(), if open.get_untracked() { "1" } else { "0" });
        }
    };
    // While it runs or is open, its log is followed live.
    let busy = Signal::derive(move || {
        waiting.get() || row.with(|r| r.as_ref().is_some_and(|r| r.status == SessionStatus::Running || r.tasks_running > 0))
    });
    let live = move || open.get() || busy.get();
    let sid = StoredValue::new(id.clone());
    let progress = Memo::new(move |_| sid.with_value(|id| subagents.progress.with(|m| m.get(id).cloned())));
    let connections = crate::resources::connections();
    view! {
        <div id=format!("sub-{id}") class="mt-1 border-l-2 border-violet-300 pl-3 dark:border-violet-800">
            {move || if live() {
                view! { <SubagentLive id=sid.get_value() row open progress toggle=Callback::new(toggle) /> }.into_any()
            } else {
                let (pill, tone) = row.with(|r| subagent_state(false, r.as_ref().and_then(|r| r.end_reason)));
                let badge = subagent_liveness_loss(row).map_or_else(
                    || view! { <span class=format!("shrink-0 {tone}")>{pill}</span> }.into_any(),
                    subagent_lost_badge,
                );
                view! {
                    <button class="flex w-full items-center gap-2 py-1 text-left text-xs text-muted hover:text-zinc-900 dark:hover:text-zinc-200" on:click=toggle>
                        <span class="inline-block w-3 shrink-0 text-[9px]">{crate::icons::chevron_right()}</span>
                        <span class="shrink-0 font-medium text-violet-700 dark:text-violet-400">"Subagent"</span>
                        {move || row.with(|r| r.as_ref().and_then(subagent_name)).map(|a| view! { <span class="shrink-0 whitespace-nowrap font-mono" title="Started from this template, where it says">{a}</span> })}
                        {badge}
                        {move || progress.get().map(subagent_progress_badge)}
                        // Where and on what it runs gives way first (cut
                        // short, whole on hover): squeezed, the name went a
                        // letter a line.
                        {move || {
                            let (title, on) = runs_on(row, connections);
                            view! { <span class="ml-auto min-w-0 truncate font-mono" title=title>{on}</span> }
                        }}
                    </button>
                }.into_any()
            }}
        </div>
    }
    .into_any()
}

pub(crate) fn subagent_progress_badge(markdown: String) -> impl IntoView {
    let summary = markdown.lines().find(|line| !line.trim().is_empty());
    let label = summary.map_or_else(|| "Progress reported".to_owned(), |line| format!("Progress: {}", line.trim()));
    let title = if summary.is_some() { markdown } else { label.clone() };
    view! { <span class="min-w-0 truncate text-violet-700 dark:text-violet-400" title=title>{label}</span> }
}

fn subagent_liveness_loss(row: Memo<Option<Session>>) -> Option<String> {
    row.with(|r| r.as_ref().and_then(|r| r.liveness_loss.clone()))
}

fn subagent_lost_badge(cause: String) -> AnyView {
    view! { <span class="min-w-0 truncate text-red-600 dark:text-red-400" title=cause.clone()>{format!("Lost: {cause}")}</span> }.into_any()
}

/// The foreground turn can finish while its task still owes a report.
/// Only the last lifecycle record for a task can say it is still running.
fn subagent_background_wait(running: bool, tasks_running: u32, events: &[Event]) -> Option<String> {
    if running {
        return None;
    }
    let mut seen = HashSet::new();
    for event in events.iter().rev() {
        if let EventKind::BackgroundTask { task_id, kind, description, state, notify, foreground, .. } = &event.kind
            && seen.insert(task_id)
            && state == "started"
            && !foreground
            && (*notify || kind == "claude_code")
            && !description.trim().is_empty()
        {
            let title = crate::tasks::title_for_task(task_id, &crate::tasks::task_links(events), &HashMap::new());
            return Some(format!("Waiting on {}", title.as_deref().unwrap_or(description)));
        }
    }
    (tasks_running > 0).then(|| "Waiting on background work".to_owned())
}

/// A subagent's thread while it is followed: header with its numbers, its
/// last steps (running, not opened) or its whole conversation (opened).
#[component]
fn SubagentLive(
    id: String,
    row: Memo<Option<Session>>,
    open: RwSignal<bool>,
    progress: Memo<Option<String>>,
    toggle: Callback<web_sys::MouseEvent>,
) -> impl IntoView {
    let feed = Feed::open(id.clone(), Window::Tail);
    let running = Signal::derive(move || subagent_liveness_loss(row).is_none() && feed.running());
    let error = RwSignal::new(None::<String>);
    let wake = RwSignal::new(false);
    let sid = StoredValue::new(id.clone());
    let connections = crate::resources::connections();
    let end = Memo::new(move |_| {
        feed.events.with(|evs| {
            evs.iter().rev().find_map(|e| match &e.kind {
                EventKind::TurnEnded { reason, .. } => Some(*reason),
                _ => None,
            })
        })
    });
    let calls = Memo::new(move |_| feed.events.with(|evs| evs.iter().filter(|e| matches!(e.kind, EventKind::ToolResult { .. })).count()));
    let now = RwSignal::new(js_sys::Date::now() as i64);
    let ticker = set_interval_with_handle(move || now.set(js_sys::Date::now() as i64), std::time::Duration::from_secs(1)).ok();
    on_cleanup(move || {
        if let Some(t) = ticker {
            t.clear();
        }
    });
    let usage = feed.usage;
    // Time spent working: its turns, the running one so far.
    let elapsed = move || {
        let ms: i64 = usage.with(|u| u.turns.values().map(|t| t.ended.unwrap_or_else(|| now.get()) - t.started).sum());
        (ms > 0).then(|| duration(ms))
    };
    let resumable = move || {
        !running.get() && matches!(end.get(), Some(TurnEndReason::Interrupted | TurnEndReason::Error | TurnEndReason::WorkerRestarted))
    };
    let stop = move |_| {
        spawn_local(async move {
            if let Err(e) = api::interrupt(sid.get_value()).await {
                error.set(Some(e));
            }
        });
    };
    let resume = move |_| {
        spawn_local(async move {
            match api::resume(sid.get_value(), wake.get_untracked()).await {
                Ok(_) => error.set(None),
                Err(e) => error.set(Some(e)),
            }
        });
    };
    view! {
        <button class="flex w-full items-center gap-2 py-1 text-left text-xs text-muted hover:text-zinc-900 dark:hover:text-zinc-200" on:click=move |ev| toggle.run(ev)>
            <span class="inline-block w-3 shrink-0 text-[9px] transition-transform" class:rotate-90=move || open.get()>{crate::icons::chevron_right()}</span>
            <span class="shrink-0 font-medium text-violet-700 dark:text-violet-400">"Subagent"</span>
            {move || row.with(|r| r.as_ref().and_then(subagent_name)).map(|a| view! { <span class="shrink-0 whitespace-nowrap font-mono" title="Started from this template, where it says">{a}</span> })}
            {move || {
                if let Some(cause) = subagent_liveness_loss(row) {
                    return subagent_lost_badge(cause);
                }
                let active = running.get();
                let tasks_running = row.with(|r| r.as_ref().map_or(0, |s| s.tasks_running));
                let background = feed.events.with(|events| subagent_background_wait(active, tasks_running, events));
                if let Some(label) = background {
                    let title = label.clone();
                    return view! { <span class="min-w-0 truncate text-amber-700 dark:text-amber-400" title=title>{label}</span> }.into_any();
                }
                let (pill, tone) = subagent_state(active, end.get());
                view! { <span class=format!("shrink-0 {tone}")>{pill}</span> }.into_any()
            }}
            {move || progress.get().map(subagent_progress_badge)}
            <span class="shrink-0 whitespace-nowrap">{move || {
                let n = calls.get();
                let mut parts = vec![format!("{n} call{}", if n == 1 { "" } else { "s" })];
                parts.extend(elapsed());
                let t = usage.with(|u| u.total);
                if t.calls > 0 {
                    parts.push(format!("{} in · {} out", tokens(t.prompt()), tokens(t.output)));
                }
                parts.join(" · ")
            }}</span>
            {move || {
                let (title, on) = runs_on(row, connections);
                view! { <span class="ml-auto min-w-0 truncate font-mono" title=title>{on}</span> }
            }}
            <Go to=View::session(id.clone()) class="shrink-0 text-violet-700 hover:underline dark:text-violet-400" title="Open subagent session" stop=true>{crate::icons::square_arrow_out()}</Go>
        </button>
        {move || if open.get() {
            match row.get() {
                // Claude Code's own subagent: shown, not run from here.
                Some(s) if s.observed => view! {
                    <div class="space-y-3 pb-2 pt-1">
                        <Transcript session=s feed running />
                        <div class="relative"><SuggestionChip list=crate::decisions::session_decision_list(sid.get_value()) feed running session=sid.get_value() /></div>
                        <p class="text-xs text-muted">"Claude Code's own subagent: Claude Code runs and continues it."</p>
                    </div>
                }.into_any(),
                Some(s) => view! {
                    <div class="space-y-3 pb-2 pt-1">
                        {move || progress.get().filter(|markdown| !markdown.trim().is_empty()).map(|markdown| view! {
                            <div class="md min-w-0 break-words text-sm" aria-label="Latest subagent progress" inner_html=crate::markdown::with_citations(&markdown, &[])></div>
                        })}
                        <Transcript session=s.clone() feed running />
                        {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
                        <div class="flex flex-wrap items-center gap-2">
                            {move || running.get().then(|| view! {
                                <button class=format!("{BUTTON_QUIET} text-xs text-red-600") title="Stop this subagent's turn (not the agent that started it)" on:click=stop>{crate::icons::stop()}" Stop"</button>
                            })}
                            {move || resumable().then(|| view! {
                                <button class=format!("{BUTTON} text-xs") title="Continue it where it stopped, with the resume prompt (Settings → Prompts)" on:click=resume>{crate::icons::rotate()}" Resume"</button>
                            })}
                        </div>
                        <Composer id=sid.get_value() feed running disabled=Signal::derive(|| false) error inline=true incognito=s.incognito wake recovery=feed.composer />
                    </div>
                }.into_any(),
                None => view! { <p class="py-1 text-xs text-muted">"Starting…"</p> }.into_any(),
            }
        } else {
            view! { <SubagentPeek events=feed.events streaming=feed.streaming /> }.into_any()
        }}
    }
}

/// A running subagent's last few steps, followed live.
#[component]
fn SubagentPeek(events: RwSignal<Vec<Event>>, streaming: RwSignal<Streaming>) -> impl IntoView {
    let lines = Memo::new(move |_| {
        events.with(|evs| {
            let mut out: Vec<(&'static str, String)> = Vec::new();
            for e in evs {
                match &e.kind {
                    // From the agent that started it, or from you.
                    EventKind::User { text, delegated_by, command, .. } if command != "task-notification" && !text.is_empty() => {
                        let mark = if command == "session-message" {
                            "message"
                        } else if person_bubble(&e.kind) {
                            "edit"
                        } else if delegated_by.is_empty() {
                            "message"
                        } else {
                            "delegated"
                        };
                        out.push((mark, text.lines().next().unwrap_or_default().to_owned()));
                    }
                    EventKind::Assistant { blocks, .. } => {
                        for b in blocks {
                            match b {
                                ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                                    let text = c6_api::citations::clean(text);
                                    out.push(("", text.trim().lines().next().unwrap_or_default().to_owned()))
                                }
                                ContentBlock::ToolUse { name, input_json, .. } => {
                                    let input = serde_json::from_str(input_json).unwrap_or(serde_json::Value::Null);
                                    out.push(("tool", format!("{} {}", tool_label(name).0, summarize(name, &input))));
                                }
                                _ => {}
                            }
                        }
                    }
                    EventKind::Error { message, .. } => out.push(("error", message.lines().next().unwrap_or_default().to_owned())),
                    _ => {}
                }
            }
            let skip = out.len().saturating_sub(3);
            out.split_off(skip)
        })
    });
    view! {
        <div class="space-y-0.5 pb-1 text-xs text-muted">
            {move || lines.get().into_iter().map(|(mark, text)| view! {
                <p class="flex gap-2 truncate"><span class="w-3 shrink-0">{match mark {
                    "message" | "delegated" => icon(Icon::CornerDownRight, Size::S14),
                    "edit" => crate::icons::user(),
                    "tool" => crate::icons::chevron_right(),
                    "error" => icon(Icon::CircleX, Size::S14),
                    _ => ().into_any(),
                }}</span><span class="truncate font-mono">{text}</span></p>
            }).collect_view()}
            {move || streaming.with(|s| s.text.trim().lines().last().map(str::to_owned)).filter(|t| !t.is_empty()).map(|t| view! {
                <p class="flex gap-2 truncate italic"><span class="w-3 shrink-0"></span><span class="truncate">{t}</span></p>
            })}
        </div>
    }
}

/// Normalizes tool names across profiles (Claude, Codex, generic).
/// A tool's name as people read it: an MCP server's tool
/// (`mcp__carbon6__SendMessage`) as its words ("Send message") and its
/// server ("carbon6"); Ask's tools for carbon6's operations as "carbon6"
/// (what they do, in words, is their summary); any other tool as it's
/// named.
fn tool_label(name: &str) -> (String, Option<String>) {
    if matches!(tool_kind(name), "c6_call" | "c6_discover" | "c6_describe") {
        return ("carbon6".to_owned(), None);
    }
    let Some(rest) = name.strip_prefix("mcp__") else { return (name.to_owned(), None) };
    let Some((server, tool)) = rest.split_once("__") else { return (name.to_owned(), None) };
    let server = server.strip_prefix("claude_ai_").unwrap_or(server).replace('_', " ");
    (words(tool), Some(server))
}

/// `SendMessage`, `send_message` or `settings.routes.put` as "Send
/// message", "Settings routes put".
fn words(s: &str) -> String {
    let mut out = String::new();
    let mut prev_lower = false;
    for c in s.chars() {
        if c == '_' || c == '-' || c == '.' {
            out.push(' ');
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower {
            out.push(' ');
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        out.extend(if out.is_empty() { c.to_uppercase().collect::<Vec<_>>() } else { c.to_lowercase().collect() });
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tool_kind(name: &str) -> &str {
    match name {
        "Bash" | "shell" => "bash",
        "Read" => "read",
        "Write" => "write",
        "Edit" => "edit",
        "Grep" => "grep",
        "Glob" => "glob",
        "TodoWrite" | "update_plan" => "plan",
        "Task" | "mcp__carbon6__Task" => "task",
        "SendMessage" | "mcp__carbon6__SendMessage" => "send_message",
        "message_session" | "MessageSession" | "mcp__carbon6__MessageSession" => "message_session",
        "list_sessions" | "ListSessions" | "mcp__carbon6__ListSessions" => "list_sessions",
        "WebFetch" => "web_fetch",
        "BashOutput" | "mcp__carbon6__TaskOutput" => "bash_output",
        "KillShell" | "mcp__carbon6__TaskStop" => "kill_shell",
        "Skill" => "load_skill",
        "doc" | "Doc" | "mcp__carbon6__doc" => "doc",
        "c6_ask" | "mcp__carbon6__ask" => "ask",
        "app_call" | "AppCall" | "mcp__carbon6__app_call" | "mcp__carbon6__AppCall" => "app_call",
        // Ask's (docs/assistant.md): an operation run, looked up, read.
        "c6_call" | "c6_discover" | "c6_describe" => name,
        other => other,
    }
}

/// One-line description of a tool call from its input.
fn summarize(name: &str, input: &serde_json::Value) -> String {
    let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let path = || input.get("file_path").or_else(|| input.get("path")).and_then(|v| v.as_str()).unwrap_or("").to_owned();
    match tool_kind(name) {
        "bash" => match input.get("command") {
            Some(serde_json::Value::Array(argv)) => {
                let argv: Vec<&str> = argv.iter().filter_map(|a| a.as_str()).collect();
                let script = if argv.len() == 3 && argv[1].ends_with('c') { argv[2].to_owned() } else { argv.join(" ") };
                script.lines().next().unwrap_or("").to_owned()
            }
            _ => {
                let desc = s("description");
                if desc.is_empty() { s("command").lines().next().unwrap_or("").to_owned() } else { desc }
            }
        },
        "read" | "write" | "edit" => path(),
        "grep" => {
            format!("{}{}", s("pattern"), input.get("path").and_then(|v| v.as_str()).map(|p| format!("  in {p}")).unwrap_or_default())
        }
        "glob" => s("pattern"),
        "apply_patch" => {
            s("input").lines().filter_map(|l| l.strip_prefix("*** ").filter(|r| r.contains("File:"))).collect::<Vec<_>>().join(", ")
        }
        "task" => s("description"),
        "send_message" => s("message").lines().next().unwrap_or("").to_owned(),
        // To whom (the session's title, when it's in the live list), then what.
        "message_session" => {
            let first = s("message").lines().next().unwrap_or("").to_owned();
            let to = s("to");
            let title = use_context::<crate::api::LiveFeed>()
                .and_then(|l| l.sessions.with(|ss| ss.iter().find(|x| x.id == to).map(|x| x.title.clone())))
                .filter(|t| !t.trim().is_empty());
            match title {
                Some(t) => format!("to {t}: {first}"),
                None => first,
            }
        }
        "list_sessions" => s("query"),
        "web_fetch" => s("url"),
        "bash_output" | "kill_shell" => input
            .get("id")
            .or_else(|| input.get("bash_id"))
            .or_else(|| input.get("shell_id"))
            .or_else(|| input.get("task_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned(),
        "load_skill" => input.get("skill").or_else(|| input.get("name")).and_then(|v| v.as_str()).unwrap_or("").to_owned(),
        "doc" => {
            let what = s("action");
            let title = s("title");
            if title.is_empty() { format!("{what} {}", s("id")) } else { format!("{what} \"{title}\"") }
        }
        // Which operation, with the first of its input; none: a listing.
        "app_call" => {
            let (instance, op) = (s("instance"), s("operation"));
            if op.is_empty() {
                return "list the app operations it can call".into();
            }
            let args: Vec<String> = input
                .get("input")
                .and_then(|v| v.as_object())
                .map(|o| {
                    o.iter().take(2).map(|(k, v)| format!("{k}: {}", v.as_str().map_or_else(|| v.to_string(), str::to_owned))).collect()
                })
                .unwrap_or_default();
            let target = if instance.is_empty() { op } else { format!("{instance}.{op}") };
            if args.is_empty() { format!("run {target}") } else { format!("run {target} ({})", args.join(", ")) }
        }
        // What Ask does, in words rather than its JSON.
        "c6_call" => match s("op").as_str() {
            "" => "Run a carbon6 operation".into(),
            "sessions.create" => "Start a session".into(),
            "docs.create" => "Make a document".into(),
            op => words(op),
        },
        "c6_discover" => match (s("query"), s("area")) {
            (q, _) if !q.trim().is_empty() => format!("Look up {}", q.trim()),
            (_, a) if !a.is_empty() => format!("Look up what {a} can do"),
            _ => "Look up what carbon6 can do".into(),
        },
        "c6_describe" => format!("Read how {} works", s("op")),
        // Its title, else its first question.
        "ask" => {
            let first = input.pointer("/fields/0/label").and_then(|v| v.as_str()).unwrap_or("").to_owned();
            Some(s("title")).filter(|t| !t.is_empty()).unwrap_or(first)
        }
        "plan" => {
            let items = plan_items(input);
            let done = items.iter().filter(|(_, st)| st == "completed").count();
            format!("{done}/{} done", items.len())
        }
        _ => input.to_string(),
    }
}

/// The operation of Ask's approval ("<op> <input JSON>") as a c6_call's
/// input; anything else (a session's first message): null.
fn c6_approval_op(input: &str) -> serde_json::Value {
    input
        .split_once(' ')
        .filter(|(op, rest)| op.contains('.') && serde_json::from_str::<serde_json::Value>(rest).is_ok())
        .map_or(serde_json::Value::Null, |(op, _)| serde_json::json!({ "op": op }))
}

/// (text, status) for update_plan / TodoWrite inputs.
fn plan_items(input: &serde_json::Value) -> Vec<(String, String)> {
    let list = input.get("plan").or_else(|| input.get("todos")).and_then(|v| v.as_array()).cloned().unwrap_or_default();
    list.iter()
        .map(|i| {
            let text = i.get("step").or_else(|| i.get("content")).and_then(|v| v.as_str()).unwrap_or("").to_owned();
            (text, i.get("status").and_then(|v| v.as_str()).unwrap_or("pending").to_owned())
        })
        .collect()
}

/// The session a `sessions.create` call made, from its result (the
/// session, as JSON; its start if the output was cut short): its id and
/// title.
fn made_session(output: &str) -> Option<(String, String)> {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(output) {
        let id = v["id"].as_str().filter(|i| !i.is_empty())?.to_owned();
        return Some((id, v["title"].as_str().unwrap_or("").to_owned()));
    }
    let field = |k: &str| {
        let at = output.find(&format!("\"{k}\":"))? + k.len() + 3;
        let rest = output[at..].trim_start().strip_prefix('"')?;
        Some(rest[..rest.find('"')?].to_owned())
    };
    Some((field("id").filter(|i| !i.is_empty())?, field("title").unwrap_or_default()))
}

/// A session Ask started: its colour as a stripe, its title, how it
/// stands and where it runs, live; it opens the session (⌘/Ctrl-click: in
/// a new tile). One line with an Open button on a desktop, two short lines
/// to tap on a phone.
#[component]
fn MadeSession(id: String, title: String) -> impl IntoView {
    let live = api::live();
    let (col, ws) = (use_column(), crate::workspace::use_workspace());
    let row = {
        let id = id.clone();
        Memo::new(move |_| live.sessions.with(|ss| ss.iter().find(|s| s.id == id).cloned()))
    };
    let target = StoredValue::new(id.clone());
    let open = move |ev: web_sys::MouseEvent| {
        // Not the tool card's details opening and closing.
        ev.prevent_default();
        ev.stop_propagation();
        let (to, how) = (View::session(target.get_value()), crate::workspace::How::from_mouse(&ev));
        match col {
            Some(c) => c.open(to, how),
            None => ws.open(None, to, how),
        }
    };
    let hashed = c6_api::marks::hashed(&id).to_owned();
    view! {
        <div class="flex h-full cursor-pointer items-stretch overflow-hidden rounded-md border border-zinc-200 bg-white hover:bg-zinc-50 dark:border-zinc-700 dark:bg-zinc-900 dark:hover:bg-zinc-800"
            title="Open the session (⌘/Ctrl-click: new tile if not already open)" on:click=open>
            <span class="w-1 shrink-0" style=move || crate::marks::fill(&row.with(|r| r.as_ref().map(crate::marks::of)).unwrap_or_else(|| hashed.clone()))></span>
            {move || {
                let s = row.get();
                let title = s.as_ref().map(|s| s.title.clone()).filter(|t| !t.trim().is_empty())
                    .or_else(|| Some(title.clone()).filter(|t| !t.trim().is_empty()))
                    .unwrap_or_else(|| "New session".into());
                let (cls, word) = match &s {
                    Some(s) if s.needs_you() => ("text-amber-700 dark:text-amber-400", "needs you"),
                    Some(s) => match s.display_status() {
                        SessionStatus::Running => ("text-blue-600 dark:text-blue-400", "running"),
                        SessionStatus::Idle => ("text-muted", "idle"),
                        SessionStatus::Starting => ("text-amber-700 dark:text-amber-400", "starting"),
                        SessionStatus::Failed => ("text-red-600 dark:text-red-400", "failed"),
                    },
                    None => ("text-muted", "starting"),
                };
                let place = s.as_ref().map(|s| live.session_worker(s));
                view! {
                    <div class="flex min-w-0 flex-1 flex-col px-2 py-1 md:flex-row md:items-center md:gap-2">
                        <span class="min-w-0 truncate text-sm font-medium">{title}</span>
                        <span class="flex min-w-0 items-center gap-1.5 text-xs">
                            <span class=format!("shrink-0 {cls}")>{(word == "running").then(crate::icons::circle)}" "{word}</span>
                            {place.map(|p| view! { <span class="truncate text-muted">{format!("· {p}")}</span> })}
                        </span>
                    </div>
                }
            }}
            <button class="mr-1.5 hidden shrink-0 self-center rounded-md border border-zinc-200 px-2 py-0.5 text-xs hover:bg-zinc-100 md:block dark:border-zinc-700 dark:hover:bg-zinc-700"
                on:click=open>"Open"</button>
        </div>
    }
}

#[component]
fn ToolOutput(result: Signal<Option<ToolResultView>>, live_output: Signal<Option<String>>) -> impl IntoView {
    let live_box = NodeRef::<leptos::html::Div>::new();
    let live_tail = StoredValue::new(true);
    #[cfg(target_arch = "wasm32")]
    Effect::new(move || {
        live_output.track();
        result.track();
        if live_tail.get_value() {
            request_animation_frame(move || {
                if let Some(el) = live_box.try_get_untracked().flatten() {
                    el.set_scroll_top(el.scroll_height());
                }
            });
        }
    });
    // Live and final output share a single, bounded disclosure. Neither
    // arriving output nor its result changes the height of an open card.
    view! {
        <div node_ref=live_box class="h-48 overflow-auto rounded bg-zinc-100 p-2 dark:bg-zinc-900"
            on:scroll=move |_| if let Some(el) = live_box.get_untracked() { live_tail.set_value(el.scroll_height() - el.scroll_top() - el.client_height() < 24) }>
            <crate::components::CopyButton label="Copy tool output" text=Signal::derive(move || result.get().map(|r| r.output).or_else(|| live_output.get()).unwrap_or_default()) />
            <pre class=move || format!("whitespace-pre-wrap font-mono text-xs {}", if result.with(|r| r.as_ref().is_some_and(|r| r.is_error)) { "text-red-700 dark:text-red-300" } else { "" })>
                {move || result.get().map(|r| r.output).or_else(|| live_output.get()).unwrap_or_else(|| "Waiting for output…".into())}
            </pre>
            {move || result.with(|r| r.as_ref().is_some_and(|r| r.truncated)).then(|| view! { <p class="text-[11px] text-muted">"Output was truncated for the model."</p> })}
            // Images belong to the same bounded area, not a new row on arrival.
            {move || result.get().filter(|r| !r.images.is_empty()).map(|r| view! {
                <div class="mt-2 flex flex-wrap gap-2">
                    {r.images.into_iter().map(|u| {
                        let href = u.clone();
                        view! {
                            <a href=href target="_blank" title="What the model saw">
                                <img src=u class="max-h-40 rounded border border-zinc-200 dark:border-zinc-700" loading="lazy" />
                            </a>
                        }
                    }).collect_view()}
                </div>
            })}
        </div>
    }
}

/// Formatting potentially large inputs belongs to the lazy body, not the
/// summary: a collapsed tool mustn't pretty-print a whole file or JSON value.
fn tool_detail(kind: &str, input: &serde_json::Value) -> Option<String> {
    match kind {
        "write" => input.get("content").and_then(|v| v.as_str()).map(str::to_owned),
        "edit" => Some(format!(
            "- {}\n+ {}",
            input.get("old_string").and_then(|v| v.as_str()).unwrap_or("").replace('\n', "\n- "),
            input.get("new_string").and_then(|v| v.as_str()).unwrap_or("").replace('\n', "\n+ ")
        )),
        "bash" => {
            let s = summarize(kind, input);
            let full = match input.get("command") {
                Some(serde_json::Value::String(c)) => c.clone(),
                Some(serde_json::Value::Array(a)) => a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" "),
                _ => String::new(),
            };
            (full.contains('\n') || full != s).then_some(full)
        }
        "apply_patch" => input.get("input").and_then(|v| v.as_str()).map(str::to_owned),
        "task" => input.get("prompt").and_then(|v| v.as_str()).map(str::to_owned),
        "send_message" | "message_session" => input.get("message").and_then(|v| v.as_str()).map(str::to_owned),
        "read" | "glob" | "grep" | "plan" | "web_fetch" | "bash_output" | "kill_shell" | "load_skill" | "list_sessions" => None,
        _ => serde_json::to_string_pretty(input).ok(),
    }
}

#[component]
fn ToolCard(
    name: String,
    input_json: String,
    call_id: String,
    result: Signal<Option<ToolResultView>>,
    live_output: Signal<Option<String>>,
) -> impl IntoView {
    let input: serde_json::Value = serde_json::from_str(&input_json).unwrap_or(serde_json::Value::Null);
    let summary = summarize(&name, &input);
    let kind = tool_kind(&name).to_owned();
    let plan = (kind == "plan").then(|| plan_items(&input));
    // A Task call's subagent, shown as a thread under the card; the one a
    // SendMessage call continues.
    let subagents = use_context::<Subagents>();
    let thread = (kind == "task").then_some(()).and(subagents).map(|s| {
        let call = call_id.clone();
        (s, Memo::new(move |_| s.by_call.with(|m| m.get(&call).cloned())))
    });
    let continued = (kind == "send_message").then_some(()).and(subagents).map(|s| {
        let to = input.get("to").and_then(|v| v.as_str()).unwrap_or_default().to_owned();
        Memo::new(move |_| s.resolve(&to))
    });
    // Ask's operation, if it is one: a session or a document it made shows
    // as a card.
    let op = if kind == "c6_call" { input.get("op").and_then(|v| v.as_str()).unwrap_or("").to_owned() } else { String::new() };
    let worded = matches!(kind.as_str(), "c6_call" | "c6_discover" | "c6_describe");
    let made_session = (op == "sessions.create")
        .then(|| Memo::new(move |_| result.with(|r| r.as_ref().filter(|r| !r.is_error).and_then(|r| made_session(&r.output)))));
    let session_title = input.pointer("/input/body/title").and_then(|v| v.as_str()).unwrap_or("Starting session…").to_owned();
    // A document it wrote: a card that opens it (docs/docs.md §12).
    let action = input.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let doc_input = if op == "docs.create" { input.pointer("/input/body").unwrap_or(&input) } else { &input };
    let doc_title = doc_input.get("title").and_then(|v| v.as_str()).unwrap_or("Document…").to_owned();
    let deck = doc_input.get("kind").and_then(|v| v.as_str()) == Some("deck");
    let doc_card = (kind == "doc" && matches!(action, "create" | "edit" | "restore") || op == "docs.create").then(|| {
        let action = if op == "docs.create" { "created" } else { action }.to_owned();
        Signal::derive(move || {
            let r = result.get().filter(|r| !r.is_error)?;
            let v: serde_json::Value = serde_json::from_str(&r.output).ok()?;
            let d = v.get("doc")?;
            let what = match v["did"].as_str().unwrap_or(&action) {
                "created" => "made".to_owned(),
                "edited" => {
                    let n: usize = v["changed"].as_array().map(Vec::len).unwrap_or(0);
                    format!("{n} {} changed", if n == 1 { "block" } else { "blocks" })
                }
                other => other.to_owned(),
            };
            Some((
                d["id"].as_str()?.to_owned(),
                d["title"].as_str().unwrap_or("").to_owned(),
                d["kind"].as_str().unwrap_or("doc").to_owned(),
                what,
            ))
        })
    });
    // A message to another session: to whom (its title, from the result),
    // and a way there (docs/background.md §6).
    let sent_to = (kind == "message_session").then(|| {
        let to = input.get("to").and_then(|v| v.as_str()).unwrap_or_default().to_owned();
        let title = Memo::new(move |_| result.get().filter(|r| !r.is_error).and_then(|r| r.output.split('"').nth(1).map(str::to_owned)));
        (to, title)
    });
    // Where a search hit in this call's output scrolls to.
    let dom_id = format!("call-{call_id}");
    let started_open = plan.is_some();
    let open = RwSignal::new(started_open);
    view! {
        <div id=dom_id class=format!("rounded-md border border-zinc-200 text-sm dark:border-zinc-800 {}", Arrived::class())>
        <details class="c6-tool-details group" open=started_open on:toggle=move |ev| {
            open.set(event_target::<web_sys::HtmlDetailsElement>(&ev).open());
            crate::util::reveal_tool(ev);
        }>
            // A session it made shows on a line of its own below.
            <summary class=if made_session.is_some() {
                "flex cursor-pointer select-none flex-wrap items-center gap-x-2 px-3 py-1.5"
            } else {
                "flex cursor-pointer select-none items-center gap-2 px-3 py-1.5"
            }>
                {move || {
                    let (icon, cls) = match result.get() {
                        None => (icon(Icon::LoaderCircle, Size::S14), "animate-spin text-blue-500"),
                        Some(r) if r.is_error => (icon(Icon::CircleX, Size::S14), "text-red-500"),
                        Some(_) => (crate::icons::check(), "text-emerald-600"),
                    };
                    view! { <span class=format!("shrink-0 text-xs {cls}")>{icon}</span> }
                }}
                {
                    // The name never gives way: the summary and the
                    // recipient do (a long one squeezed it to a letter a line).
                    let (label, server) = tool_label(&name);
                    view! {
                        <span class="shrink-0 whitespace-nowrap text-xs font-semibold" title=name.clone()>{label}</span>
                        {server.map(|s| view! { <span class="shrink-0 whitespace-nowrap rounded bg-zinc-100 px-1 text-[10px] text-muted dark:bg-zinc-800" title=name.clone()>{s}</span> })}
                    }
                }
                <span class=if worded { "min-w-0 flex-1 truncate text-xs text-zinc-600 dark:text-zinc-300" } else { "min-w-0 flex-1 truncate font-mono text-xs text-soft" }>{summary}</span>
                {sent_to.map(|(to, title)| view! {
                    <Go to=View::session(to.clone()) class="min-w-0 max-w-[50%] truncate text-[11px] text-sky-700 hover:underline dark:text-sky-400" stop=true>
                        {crate::icons::arrow_right()}" "{move || format!("sent to {}", title.get().unwrap_or_else(|| "a session".into()))}" "{crate::icons::arrow_up_right()}
                    </Go>
                })}
                {move || continued.and_then(|c| c.get()).map(|cid| {
                    let target = format!("sub-{cid}");
                    // Its thread may be far above what's drawn: then its
                    // own session, beside.
                    let col = use_column();
                    view! {
                        <button class="text-[11px] text-violet-700 hover:underline dark:text-violet-400" title="Go to its thread"
                            on:click=move |ev| {
                                ev.prevent_default();
                                ev.stop_propagation();
                                if !scroll_to(&target)
                                    && let Some(c) = col
                                {
                                    c.open(View::session(cid.clone()), crate::workspace::How::Beside);
                                }
                            }>{crate::icons::rotate()}" its thread"</button>
                    }
                })}
                {move || result.get().map(|r| view! { <span class="shrink-0 whitespace-nowrap text-[11px] text-muted">{if r.duration_ms >= 60_000 { duration(r.duration_ms as i64) } else { format!("{:.1}s", r.duration_ms as f64 / 1000.0) }}</span> })}
                // Reserve its final phone/desktop height before the result
                // gives us a destination. A title must not add a new row.
                {made_session.map(|made| view! {
                    <div class="mt-1.5 h-12 min-w-0 basis-full md:h-8">
                        {move || match made.get() {
                            Some((id, title)) => view! { <MadeSession id title /> }.into_any(),
                            None => view! {
                                <div class="flex h-full items-center gap-2 rounded-md border border-zinc-200 px-2 text-sm text-muted dark:border-zinc-700">
                                    {crate::icons::circle()}
                                    <span class="min-w-0 truncate">{let title = session_title.clone(); move || if result.with(Option::is_some) { "Session not created".to_owned() } else { title.clone() }}</span>
                                </div>
                            }.into_any(),
                        }}
                    </div>
                })}
            </summary>
            <ToolBody open plan kind input raw_input=input_json result live_output />
        </details>
        {doc_card.map(|doc| view! {
            <div class="mx-3 mb-2 h-8 min-w-0">
                {move || match doc.get() {
                    Some((id, title, kind, what)) => view! {
                        <crate::workspace::Go to=crate::workspace::View::Docs { id, target: None } class="inline-flex h-full max-w-full items-center gap-2 rounded-md border border-zinc-200 px-2 text-sm hover:bg-zinc-50 dark:border-zinc-700 dark:hover:bg-zinc-900">
                            <span class="shrink-0 text-muted">{if kind == "deck" { crate::icons::chart() } else { crate::icons::file() }}</span>
                            <span class="min-w-0 truncate font-medium">{title}</span>
                            <span class="shrink-0 text-xs text-muted">{what}</span>
                        </crate::workspace::Go>
                    }.into_any(),
                    None => view! {
                        <div class="inline-flex h-full max-w-full items-center gap-2 rounded-md border border-zinc-200 px-2 text-sm text-muted dark:border-zinc-700">
                            <span class="shrink-0">{if deck { crate::icons::chart() } else { crate::icons::file() }}</span>
                            <span class="min-w-0 truncate">{let title = doc_title.clone(); move || if result.with(Option::is_some) { "No document returned".to_owned() } else { title.clone() }}</span>
                        </div>
                    }.into_any(),
                }}
            </div>
        })}
        {thread.map(|(s, child)| {
            let waiting = Signal::derive(move || result.with(Option::is_none));
            move || child.get().map(|cid| view! { <div class="px-3 pb-2">{subagent_thread(cid, s, waiting)}</div> })
        })}
        </div>
    }
}

/// Mount only while open, never on result arrival: ToolOutput retains D2's
/// one bounded pre through streaming/completion in an open card.
#[component]
fn ToolBody(
    open: RwSignal<bool>,
    plan: Option<Vec<(String, String)>>,
    kind: String,
    input: serde_json::Value,
    #[prop(optional)] raw_input: String,
    result: Signal<Option<ToolResultView>>,
    live_output: Signal<Option<String>>,
) -> impl IntoView {
    let plan = StoredValue::new(plan);
    let input = StoredValue::new(input);
    let kind = StoredValue::new(kind);
    let raw_input = StoredValue::new(raw_input);
    view! {
        <Show when=move || open.get()>
            <div class="space-y-2 border-t border-zinc-200 px-3 py-2 dark:border-zinc-800">
                <crate::components::CopyButton label="Copy tool input" text=Signal::derive(move || {
                    let raw = raw_input.get_value();
                    if raw.is_empty() { input.with_value(|v| serde_json::to_string_pretty(v).unwrap_or_default()) } else { raw }
                }) />
                {plan.get_value().map(|items| view! {
                    <ul class="space-y-1 text-sm">
                        {items.into_iter().map(|(text, status)| {
                            let (mark, cls) = match status.as_str() {
                                "completed" => (crate::icons::check_box(true), "text-muted line-through"),
                                "in_progress" => (crate::icons::play(), "font-medium"),
                                _ => (crate::icons::check_box(false), ""),
                            };
                            view! { <li class=format!("flex gap-2 {cls}")><span>{mark}</span><span>{text}</span></li> }
                        }).collect_view()}
                    </ul>
                })}
                {input.with_value(|input| kind.with_value(|kind| tool_detail(kind, input))).map(|d| view! { <pre class="max-h-64 overflow-auto whitespace-pre-wrap font-mono text-xs text-zinc-600 dark:text-zinc-400">{d}</pre> })}
                <ToolOutput result live_output />
            </div>
        </Show>
    }
}

#[component]
fn Queued(
    command_id: StoredValue<String>,
    queued: RwSignal<Vec<QueuedInput>>,
    session_id: String,
    take_back: Callback<QueuedInput>,
) -> impl IntoView {
    // The key survives queue snapshots. Don't capture the first text or
    // handoff state, even in the Copy and Take back handlers.
    let q = Memo::new(move |_| {
        queued.with(|rows| command_id.with_value(|id| rows.iter().find(|q| &q.command_id == id && q.rejected.is_none()).cloned()))
    });
    let text = Memo::new(move |_| q.with(|row| row.as_ref().map(|q| q.text.clone()).unwrap_or_default()));
    let with_agent = Memo::new(move |_| q.with(|row| row.as_ref().is_some_and(|q| q.with_agent)));
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let session_id = StoredValue::new(session_id);
    view! {
        <div class="flex flex-col items-end gap-1" data-queued-command=command_id.get_value()>
            <div class="max-w-[85%] whitespace-pre-wrap break-words rounded-2xl rounded-br-sm bg-zinc-200 px-4 py-2 text-sm dark:bg-zinc-800">
                {move || text.get()}
                <crate::components::CopyButton text label="Copy queued message" />
            </div>
            <div class="flex items-center justify-end gap-2 text-xs text-muted" data-queue-actions="true">
            <button class="relative flex h-7 w-7 items-center justify-center rounded-md hover:bg-zinc-100 dark:hover:bg-zinc-800 [@media(pointer:coarse)]:after:absolute [@media(pointer:coarse)]:after:-inset-2"
                title="Take this back" aria-label="Take this back"
                on:click=move |_| if let Some(row) = q.get_untracked() { take_back.run(row); }>{crate::icons::x()}</button>
            // Send now only interrupts an input already handed to the worker;
            // it cannot dispatch an input still held in the head's queue.
            {move || with_agent.get().then(|| view! {
                <button class="relative h-7 rounded-md bg-zinc-100 px-2 text-xs hover:bg-zinc-200 dark:bg-zinc-800 dark:hover:bg-zinc-700 [@media(pointer:coarse)]:after:absolute [@media(pointer:coarse)]:after:-inset-y-2 [@media(pointer:coarse)]:after:inset-x-0" title="Send now"
                    prop:disabled=move || busy.get() on:click=move |_| {
                        busy.set(true);
                        let (id, cid) = (session_id.get_value(), command_id.get_value());
                        spawn_local(async move {
                            if let Err(e) = api::send_queued_now(id, cid).await { error.set(Some(e)); }
                            busy.set(false);
                        });
                    }>"Send now"</button>
            })}
            </div>
            {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
        </div>
    }
}

#[wasm_bindgen::prelude::wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = c6Files, js_name = has)]
    pub(crate) fn js_has_files(ev: &web_sys::Event) -> bool;

    #[wasm_bindgen(js_namespace = c6Files, js_name = read)]
    fn js_read_files(ev: &web_sys::Event) -> js_sys::Promise;
}

/// Starts a browser download of `url`.
fn download(url: &str) {
    use wasm_bindgen::JsCast;
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else { return };
    if let Ok(a) = doc.create_element("a") {
        let _ = a.set_attribute("href", url);
        let _ = a.set_attribute("download", "");
        if let Ok(a) = a.dyn_into::<web_sys::HtmlElement>() {
            a.click();
        }
    }
}

fn unavailable_incognito(name: &str) -> bool {
    matches!(name, "updates" | "goal" | "export" | "todo" | "next" | "clear")
}

#[component]
fn Composer(
    feed: Feed,
    #[prop(optional)] suggestions: Option<crate::decisions::SessionDecisionList>,
    id: String,
    running: Signal<bool>,
    disabled: Signal<bool>,
    #[prop(optional, into)] archived: Option<Signal<bool>>,
    error: RwSignal<Option<String>>,
    #[prop(optional)] recovery: Option<RwSignal<Option<ComposerDraft>>>,
    /// Inside a side chat instead of fixed at the bottom of the page.
    #[prop(optional)]
    inline: bool,
    /// The root session's composer can control periodic updates.
    #[prop(optional)]
    top_level: bool,
    #[prop(optional)] incognito: bool,
    /// Offer a model picker; sending with another model switches to it.
    #[prop(optional)]
    model: Option<ModelChoice>,
    /// Lets the tile header open this composer's existing model selector.
    #[prop(optional)]
    header_model: Option<RwSignal<Option<ChipDisclosure>>>,
    /// (worker id, directory): for @-mention completion.
    #[prop(optional, into)]
    files: Option<Signal<Option<(String, String)>>>,
    /// A subagent's reply box: whether its report should wake its parent.
    #[prop(optional)]
    wake: Option<RwSignal<bool>>,
    /// Offer a picker for the model its subagents run on.
    #[prop(optional_no_strip)]
    subagents: Option<(SubagentChoice, Memo<Option<Session>>)>,
    /// Leave Claude Code out of the model picker (an SSH session).
    #[prop(optional)]
    no_claude_code: bool,
    /// An Ask conversation: @ also offers projects, docs, work and your
    /// mail, chat and calendar (docs/ask.md §4).
    #[prop(optional)]
    ask: bool,
) -> impl IntoView {
    let archived = archived.unwrap_or_else(|| Signal::derive(|| false));
    let disabled = Signal::derive(move || disabled.get() || archived.get());
    let subagent_id = StoredValue::new(id.clone());
    // In Ask, Claude Code runs on the head's machine: why it can't, if so.
    let claude_check = LocalResource::new(move || async move { if ask { api::ask_claude().await.ok() } else { None } });
    let claude_off = Signal::derive(move || claude_check.get().flatten().and_then(|c| (!c.available).then_some(c.reason)));
    // Connection kinds: a switch into or out of Claude Code is a handoff.
    let kinds = crate::resources::connections();
    if model.is_some() || subagents.is_some() {
        crate::models::prefetch();
    }
    let text = if incognito { RwSignal::new(String::new()) } else { crate::util::draft(&id) };
    let (attachments, draft_note, draft_ready) = crate::util::draft_attachments((!incognito).then_some(id.as_str()));
    if let Some((prompt, files)) = take_successor_draft(&id) {
        text.set(prompt);
        attachments.set(files);
    }
    // What you'd likely type next (docs/suggestions.md): fetched when a turn
    // ends, shown faintly while the box is empty, taken with a tap or Tab.
    let next = RwSignal::new(None::<c6_api::Suggestion>);
    let suggest_for = id.clone();
    let suggests = !inline && wake.is_none();
    Effect::new(move |was: Option<bool>| {
        let now = running.get();
        if suggests && !now && was != Some(false) {
            let id = suggest_for.clone();
            spawn_local(async move {
                let s = api::session_suggestion(id.clone()).await.ok().flatten();
                if let Some(s) = &s {
                    api::suggestion_seen(id, s.for_seq, false).await;
                }
                next.set(s);
            });
        } else if now {
            next.set(None);
        }
        now
    });
    let shown_next = move || next.get().filter(|_| text.with(String::is_empty) && !running.get() && !disabled.get()).map(|s| s.text);
    // The model row, on phones (always shown on wider screens).
    // Whether the model chip's menu (the model and its subagents') is open.
    let picking = RwSignal::new(false);
    let model_anchor = NodeRef::<leptos::html::Div>::new();
    let picking_phone = RwSignal::new(false);
    let picking_present = crate::util::presence(move || picking.get());
    let toggle = move || {
        if !picking.get_untracked() {
            picking_phone.set(crate::util::phone());
        }
        picking.update(|p| *p = !*p);
    };
    let picking_pop = StoredValue::new(crate::util::dismissable(
        move || picking.get(),
        move || {
            picking.try_set(false);
        },
    ));
    if let Some(header) = header_model.filter(|_| model.is_some()) {
        let disclosure = ChipDisclosure { toggle: Callback::new(move |()| toggle()), open: picking, pop: picking_pop, dialog: false };
        Effect::new(move || header.set((!disabled.get()).then_some(disclosure)));
        on_cleanup(move || {
            header.try_set(None);
        });
    }
    let id = StoredValue::new(id);
    let area = NodeRef::<leptos::html::Textarea>::new();
    let revision = RwSignal::new(0u64);
    let restoring = RwSignal::new(0usize);
    if let Some(recovery) = recovery {
        recovery.set(Some(ComposerDraft {
            text,
            files: attachments,
            area,
            revision,
            loading: restoring,
            note: draft_note,
            returned: StoredValue::new(ReturnedDrafts::default()),
        }));
        on_cleanup(move || {
            recovery.try_set(None);
        });
    }
    // A suggestion shown in the empty box is sized to show all of it (on a
    // phone it ran past two lines and was cut off); typing sizes to the text.
    crate::util::autosize_hint(
        area,
        move || {
            // Working/suggestion changes only affect the empty-box hint.
            // Refitting an unchanged draft briefly sets height:auto: WebKit
            // clamps the transcript to that temporary end, then misses the
            // restored height because ResizeObserver sees no net size change.
            if text.with(String::is_empty) {
                next.track();
                running.track();
                disabled.track();
            }
        },
        shown_next,
    );
    // One path for a tap and Tab: fill the draft, never send it. Focus in the
    // gesture handler itself so a phone can open its software keyboard.
    let accept_next = move || {
        if disabled.get_untracked() {
            return;
        }
        let Some(s) = shown_next() else { return };
        let Some(n) = next.get_untracked() else { return };
        // Kept: emptying the box again brings it back (until the next turn,
        // or Esc).
        text.set(s.clone());
        if let Some(el) = area.get_untracked() {
            el.set_value(&s);
            let _ = el.focus();
            let caret = s.encode_utf16().count() as u32;
            let _ = el.set_selection_range(caret, caret);
        }
        spawn_local(api::suggestion_seen(id.get_value(), n.for_seq, true));
    };
    // Only Composer offers slash commands alongside shared @ completion.
    let commands = LocalResource::new({
        let id = id.get_value();
        move || {
            let id = id.clone();
            async move {
                let mut list = api::commands(id).await.unwrap_or_default();
                // Side chats have no /clear, and only the root has /updates.
                list.retain(|c| {
                    c.source != "built-in"
                        || !(inline && c.name == "clear"
                            || !top_level && c.name == "updates"
                            || incognito && unavailable_incognito(&c.name))
                });
                if top_level && !incognito && !list.iter().any(|c| c.name == "updates") {
                    list.push(c6_api::CommandInfo {
                        name: "updates".into(),
                        description: "Set or turn off periodic session updates".into(),
                        argument_hint: "<minutes|off>".into(),
                        source: "built-in".into(),
                    });
                }
                if top_level && !list.iter().any(|c| c.name == "incognito") {
                    list.push(c6_api::CommandInfo {
                        name: "incognito".into(),
                        description: "Start a new incognito session in this folder".into(),
                        argument_hint: String::new(),
                        source: "built-in".into(),
                    });
                }
                list
            }
        }
    });
    let completion = crate::completion::use_completion(
        text,
        area,
        Signal::derive(move || files.and_then(|f| f.get())),
        (!ask).then(|| subagent_id.get_value()),
        Some(Signal::derive(move || commands.get().unwrap_or_default())),
        None,
    );
    let (mention, command, suggest_pop) = (completion.mention, completion.command, completion.pop);
    let update_mention = move || completion.update.run(());
    let add_files = move |ev: web_sys::Event| add_attachments(ev, attachments, error);
    let updates_busy = RwSignal::new(false);
    let set_updates = move |request: Option<c6_api::UpdatesSet>, submitted: Option<String>| {
        if updates_busy.get_untracked() {
            error.set(Some("An updates request is already in progress. Try again in a moment.".into()));
            return;
        }
        updates_busy.set(true);
        let session = id.get_value();
        error.set(None);
        spawn_local(async move {
            let result = match request {
                Some(request) => api::set_session_updates(session, request).await.map(|_| ()),
                None => api::clear_session_updates(session).await,
            };
            match result {
                Ok(()) => {
                    if submitted.is_some() && text.try_get_untracked() == submitted {
                        text.try_set(String::new());
                        command.try_set(None);
                    }
                }
                Err(e) => {
                    error.try_set(Some(e));
                }
            }
            updates_busy.try_set(false);
        });
    };
    let (col, ws) = (crate::workspace::use_column(), crate::workspace::use_workspace());
    // /clear and /incognito reuse the place and model.
    let live = api::live();
    let start_fresh = move |private: bool| {
        let Some(m) = model else { return };
        let session_id = id.get_value();
        let (connection_id, model, effort) = (m.connection.get_untracked(), m.model.get_untracked(), m.effort.get_untracked());
        spawn_local(async move {
            let result = async {
                let d = api::session(session_id.clone()).await?;
                if private && d.session.ssh.is_some() {
                    return Err("Incognito sessions don’t support SSH. Start one in a local folder or scratch space instead.".to_owned());
                }
                // The requested cwd may be the repository root while Started
                // resolved a worktree. Reuse the actual latest placement.
                let placements = api::placements(session_id.clone()).await?;
                let cwd = placements.last().map(|place| place.cwd.clone()).filter(|cwd| !cwd.is_empty()).unwrap_or(d.session.cwd.clone());
                let work = if private {
                    Some("none".into())
                } else {
                    api::work_of(format!("session:{}", d.session.id)).await.ok().and_then(|w| w.first().map(|w| w.id.clone()))
                };
                let s = api::create_session(c6_api::CreateSession {
                    incognito: private,
                    work,
                    work_refs: Vec::new(),
                    todo: None,
                    todos: Vec::new(),
                    labels: if private { Vec::new() } else { d.session.labels },
                    worker_id: placements.last().and_then(|place| place.worker_id.parse().ok()).unwrap_or(d.session.worker_id),
                    cwd,
                    ssh: d.session.ssh,
                    connection_id,
                    model,
                    subagent_connection_id: None,
                    subagent_model: None,
                    subagent_effort: None,
                    title: None,
                    prompt: None,
                    attachments: Vec::new(),
                    effort: Some(effort).filter(|e| !e.is_empty()),
                    worktree: false,
                    worktree_options: None,
                    realm: Some(d.session.realm),
                })
                .await?;
                if s.incognito {
                    live.remember_session(s.clone());
                }
                Ok::<_, String>(s.id)
            }
            .await;
            match result {
                Ok(id) if private => match col {
                    Some(c) => c.open(crate::workspace::View::session(id), crate::workspace::How::OwnTile),
                    None => ws.open(None, crate::workspace::View::session(id), crate::workspace::How::OwnTile),
                },
                Ok(id) => match col {
                    Some(c) => c.replace(crate::workspace::View::session(id)),
                    None => ws.open(None, crate::workspace::View::session(id), crate::workspace::How::Beside),
                },
                Err(e) => {
                    error.try_set(Some(e));
                }
            }
        });
    };
    // `now`: Send now (the agent gets it at once, not at its next step).
    let send_with = move |now: bool| {
        let t = text.get_untracked();
        let uploads = attachments.get_untracked();
        let saved_note = draft_note.get_untracked();
        if (t.trim().is_empty() && uploads.is_empty())
            || disabled.get_untracked()
            || !draft_ready.get_untracked()
            || restoring.get_untracked() > 0
        {
            return;
        }
        // Commands the UI runs (unless a custom command took the name).
        let custom = |n: &str| {
            commands.get_untracked().and_then(|l| l.into_iter().find(|c| c.name == n).map(|c| c.source == "custom")).unwrap_or(false)
        };
        let trimmed = t.trim();
        if top_level && trimmed.split_whitespace().next() == Some("/incognito") && !custom("incognito") {
            if trimmed != "/incognito" || !uploads.is_empty() {
                error.set(Some("Use /incognito without arguments or attachments.".into()));
                return;
            }
            text.set(String::new());
            command.set(None);
            start_fresh(true);
            return;
        }
        if incognito
            && trimmed.strip_prefix('/').and_then(|t| t.split_whitespace().next()).is_some_and(|n| unavailable_incognito(n) && !custom(n))
        {
            error.set(Some("That command isn’t available in incognito sessions.".into()));
            return;
        }
        if top_level && !custom("updates") {
            let arg = t.trim().strip_prefix("/updates").filter(|r| r.is_empty() || r.starts_with(char::is_whitespace));
            if let Some(arg) = arg.map(str::trim) {
                let request = if arg == "off" {
                    None
                } else if let Some(every_minutes) = arg.parse().ok().filter(|n| (5..=720).contains(n)) {
                    Some(c6_api::UpdatesSet { every_minutes })
                } else {
                    error.set(Some("Use /updates with 5–720 minutes (for example, /updates 30), or /updates off.".into()));
                    return;
                };
                set_updates(request, Some(t));
                return;
            }
        }
        // A goal it keeps going toward (docs/goals.md).
        let goal =
            t.trim().strip_prefix("/goal").filter(|r| r.is_empty() || r.starts_with(char::is_whitespace)).map(|r| r.trim().to_owned());
        if let Some(what) = goal.filter(|_| !custom("goal")) {
            if what.is_empty() {
                error.set(Some("Write what done looks like after /goal.".into()));
                return;
            }
            let session = id.get_value();
            spawn_local(async move {
                match api::goal_set(session, what).await {
                    Ok(g) => {
                        text.set(String::new());
                        command.set(None);
                        error.set(None);
                        draft_note.set(Some(format!(
                            "Goal set: it keeps going until it's reached, needs you, or uses its {} turns.",
                            g.max_turns
                        )));
                    }
                    Err(e) => error.set(Some(e)),
                }
            });
            return;
        }
        // Thoughts you note while it works (docs/capture.md §3): never sent.
        let capture = ["todo", "next"].into_iter().find_map(|name| {
            let rest = t.trim().strip_prefix('/')?.strip_prefix(name)?;
            (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| (name, rest.trim().to_owned()))
        });
        if let Some((name, what)) = capture.filter(|(name, _)| !custom(name)) {
            if what.is_empty() {
                error.set(Some(format!("Write what to note after /{name}.")));
                return;
            }
            let session = id.get_value();
            spawn_local(async move {
                let done = if name == "todo" {
                    api::session_todo(session, what, None).await.map(|w| format!("To-do added to “{}”.", w.title))
                } else {
                    api::followup_add(session, what, None).await.map(|_| {
                        crate::capture::noted();
                        "Held in Up next, to send when it's done.".to_owned()
                    })
                };
                match done {
                    Ok(note) => {
                        text.set(String::new());
                        command.set(None);
                        error.set(None);
                        draft_note.set(Some(note));
                    }
                    Err(e) => error.set(Some(e)),
                }
            });
            return;
        }
        match t.trim() {
            "/export" if !custom("export") => {
                text.set(String::new());
                command.set(None);
                download(&crate::api::url(&format!("/api/v1/sessions/{}/export", id.get_value())));
                return;
            }
            "/clear" if !inline && !custom("clear") => {
                if model.is_none() {
                    return;
                }
                text.set(String::new());
                command.set(None);
                start_fresh(false);
                return;
            }
            _ => {}
        }
        let switch = model.and_then(|m| m.switch());
        if switch.as_ref().is_some_and(|(c, m, _)| c.trim().is_empty() || m.is_empty()) {
            error.set(Some("Choose a connection and a model before sending; the session has not switched.".to_owned()));
            return;
        }
        text.set(String::new());
        // Sent: the suggestion was for before this message.
        next.set(None);
        attachments.set(Vec::new());
        if let Some(draft) = recovery.and_then(|r| r.get_untracked()) {
            draft.returned.update_value(|r| {
                r.parts.clear();
                r.base.clear();
                r.files.clear();
            });
        }
        draft_note.set(None);
        // Also clear a loss marker when no files survived restoration: the
        // empty attachment signal alone would not trigger a storage write.
        if !incognito {
            crate::util::forget_draft(&id.get_value());
        }
        mention.set(None);
        command.set(None);
        let waking = wake.is_some_and(|w| w.get_untracked());
        spawn_local(async move {
            if let Err(e) = api::send_message_waking(id.get_value(), t.clone(), switch, uploads.clone(), waking, now).await {
                error.set(Some(e));
                if let Some(draft) = recovery.and_then(|r| r.get_untracked()) {
                    draft.failed_send(&t, uploads);
                } else {
                    text.update(|current| append_draft(current, &t));
                    attachments.update(|current| current.extend(uploads));
                }
                if draft_note.get_untracked().is_none() {
                    draft_note.set(saved_note);
                }
            } else {
                error.set(None);
            }
        });
    };
    let interrupt = move || {
        spawn_local(async move {
            if let Err(e) = api::interrupt(id.get_value()).await {
                error.set(Some(e));
            }
        });
    };
    let send = move || send_with(false);
    // The session's own Stop asks first while Claude Code's background agents
    // run (a side chat's box is another session's).
    let guard = if inline { None } else { use_context::<StopGuard>() };
    let stop = move |_| match guard {
        Some(g) if g.agents.get_untracked() > 0 => g.confirm.set(true),
        _ => interrupt(),
    };
    Effect::new(move || {
        if let Some(g) = guard
            && !running.get()
        {
            g.confirm.set(false);
        }
    });
    let esc_armed = use_context::<EscArmed>();
    // The session's own box keeps in line with its transcript.
    let beside = if inline { None } else { use_context::<GlanceBeside>() };
    // The ▾ beside Send while the agent works.
    let send_menu = RwSignal::new(false);
    let send_anchor = NodeRef::<leptos::html::Div>::new();
    let send_pop = StoredValue::new(crate::util::dismissable(
        move || send_menu.get(),
        move || {
            send_menu.try_set(false);
        },
    ));
    // Send now: the agent gets it at once. Claude Code moves what holds its
    // turn to the background (or stops only that turn), sparing its
    // background agents; carbon6's own loop stops the step and this starts
    // the next (docs/background.md §4).
    let send_now = move || {
        send_menu.set(false);
        send_with(true);
    };
    let has_text = Memo::new(move |_| !text.with(|t| t.trim().is_empty()) || !attachments.with(Vec::is_empty));
    // The ▾ menu goes with the buttons it belongs to.
    Effect::new(move || {
        if !(running.get() && has_text.get()) {
            send_menu.set(false);
        }
    });
    let picker = NodeRef::<leptos::html::Input>::new();
    let touch = crate::util::touch_first();
    // Desktop stays compact; touch gets a 36px primary target. The take
    // button shares this size and the toolbar's 4px right inset.
    const TAP_SEND: &str = "pointer-coarse:size-9";
    let send_label = if touch { "Send" } else { "Send (Enter)" };
    // Esc stops the session the page shows (not a side chat's).
    let stop_label = if touch || inline { "Stop" } else { "Stop (Esc)" };
    let armed = Memo::new(move |_| running.get() && esc_armed.is_some_and(|EscArmed(a)| a.get().is_some()));
    let stop_shown = Memo::new(move |_| running.get() && (!has_text.get() || armed.get()));
    let split_send = Memo::new(move |_| running.get() && has_text.get() && !armed.get());
    // A pending image shown full size (its index).
    let preview = RwSignal::new(None::<usize>);
    view! {
        <div
            class=if inline { "" } else { "shrink-0 border-t border-zinc-200 bg-zinc-50 dark:border-zinc-800 dark:bg-zinc-950" }
            on:dragover=|ev| ev.prevent_default()
            on:drop=move |ev| {
                let ev: web_sys::Event = ev.into();
                if js_has_files(&ev) {
                    ev.prevent_default();
                    add_files(ev);
                }
            }
        >
            // In line with the transcript, the glance's room beside it.
            <div class=if inline { "" } else { READING_ROW }>
            <div class=if inline { "space-y-2" } else { "w-full min-w-0 max-w-4xl space-y-2 px-2 py-1.5 focus-mode:max-w-7xl sm:px-3 sm:py-2" }>
                // The goal it works toward (docs/goals.md), and what you noted
                // to send once it's done (docs/capture.md §4).
                {(!inline).then(|| view! {
                    <crate::goal::GoalStrip session=id.get_value() top_level updates_busy
                        updates_off=Callback::new(move |()| set_updates(None, None)) />
                })}
                {(!inline).then(|| view! { <crate::capture::UpNext session=id.get_value() running=running /> })}
                {move || error.get().map(|e| view! { <ErrorBox message=e /> })}
                <Show when=move || archived.get()>
                    <p class="text-xs text-muted" role="status">"This session is archived. Unarchive it to send messages."</p>
                </Show>
                {move || (!draft_ready.get() || restoring.get() > 0).then(|| view! { <p class="text-xs text-muted" role="status">"Restoring draft attachments…"</p> })}
                {move || draft_note.get().map(|note| view! { <p class="text-xs text-muted" role="status">{note}</p> })}
                // One box: what's attached, the text, and a toolbar along its
                // bottom edge (📎, the chips, Send).
                <div class="relative rounded-xl border border-zinc-300 bg-white has-[textarea:focus]:border-zinc-400 has-[textarea:focus]:ring-2 has-[textarea:focus]:ring-zinc-300/60 dark:border-zinc-700 dark:bg-zinc-900 dark:has-[textarea:focus]:border-zinc-500 dark:has-[textarea:focus]:ring-zinc-700/60">
                {move || (!attachments.with(Vec::is_empty)).then(|| view! {
                    <div class="flex flex-wrap gap-2 px-2 pt-2">
                        {attachments.get().into_iter().enumerate().map(|(i, a)| {
                            let preview_mime = attachment_preview_mime(&a.mime);
                            view! {
                                <div class="group relative flex items-center gap-1.5 rounded-md border border-zinc-200 bg-white p-1 pr-2 text-xs dark:border-zinc-700 dark:bg-zinc-900">
                                    {if let Some(mime) = preview_mime {
                                        view! {
                                            <button class="shrink-0 rounded focus-visible:ring-2 focus-visible:ring-blue-500" title="See it full size" on:click=move |_| preview.set(Some(i))>
                                                <img class="h-10 w-10 rounded object-cover" src=format!("data:{mime};base64,{}", a.data) />
                                            </button>
                                        }.into_any()
                                    } else {
                                        view! { <span class="px-1">{crate::icons::file()}</span> }.into_any()
                                    }}
                                    <span class="max-w-40 truncate">{a.name.clone()}</span>
                                    <button class="text-muted hover:text-zinc-900 dark:hover:text-zinc-100" title="Remove" on:click=move |_| attachments.update(|v| { v.remove(i); })>{crate::icons::x()}</button>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                })}
                // An image waiting to go, full size: Esc or a click outside closes it.
                {move || preview.get().and_then(|i| attachments.with(|v| v.get(i).cloned()).map(|a| (i, a))).and_then(|(i, a)| {
                    let mime = attachment_preview_mime(&a.mime)?;
                    let size = attachment_size(&a);
                    let size = if size >= 1 << 20 { format!("{:.1} MB", size as f64 / (1 << 20) as f64) } else { format!("{} KB", size.div_ceil(1024)) };
                    Some(view! {
                        <FullImage src=format!("data:{mime};base64,{}", a.data) name=a.name.clone() info=size close=move |_| preview.set(None)>
                            <button class=FULL_BUTTON
                                on:click=move |_| { attachments.update(|v| { if i < v.len() { v.remove(i); } }); preview.set(None) }>"Remove"</button>
                        </FullImage>
                    })
                })}
                    <crate::completion::CompletionList completion=completion />
                    // The suggestion is the empty box's text, in italics, with a
                    // small ⇥ at its right edge: tap it, or press Tab or →.
                    // Any text in the box (typed, pasted) puts both away.
                    <div class="relative">
                    <textarea
                        node_ref=area
                        data-reply-box=""
                        class=move || format!("block w-full bg-transparent px-3 pb-1.5 pt-2 text-sm outline-none {} {}", crate::util::GROWS, match (shown_next().is_some(), touch) { (true, true) => "pr-11 placeholder:italic", (true, false) => "placeholder:italic", _ => "" })
                        rows="1"
                        enterkeyhint=if touch { "enter" } else { "send" }
                        data-pop=suggest_pop.get_value()
                        placeholder=move || if archived.get() { "Unarchive this session to send messages.".to_owned() } else if let Some(s) = shown_next() { s } else if disabled.get() { "This session failed to start.".to_owned() } else if touch {
                            // A phone's box is narrow: a hint that fits.
                            if running.get() { "Read at its next step…" } else { "@ to mention · / for commands" }.to_owned()
                        } else if running.get() { "Read at the agent's next step…".to_owned() } else { "@ to mention · / for commands".to_owned() }
                        prop:disabled=move || disabled.get()
                        prop:value=move || text.get()
                        on:input=move |ev| {
                            revision.update(|r| *r += 1);
                            text.set(event_target_value(&ev));
                            update_mention();
                        }
                        on:click=move |_| update_mention()
                        on:paste=move |ev| {
                            let ev: web_sys::Event = ev.into();
                            if js_has_files(&ev) {
                                ev.prevent_default();
                                add_files(ev);
                            }
                        }
                        on:keydown=move |ev| {
                            if completion.keydown(&ev, send) { return; }
                            // The suggested next message: Tab (or →, the box being
                            // empty) takes it, Esc puts it away.
                            if shown_next().is_some() && matches!(ev.key().as_str(), "Tab" | "Escape" | "ArrowRight") {
                                ev.prevent_default();
                                if ev.key() != "Escape" {
                                    accept_next();
                                } else {
                                    next.set(None);
                                }
                                return;
                            }
                            // While the agent works, ⌘/Ctrl+Shift+Enter is Send now.
                            if crate::util::sends_now(&ev) && running.get_untracked() && has_text.get_untracked() {
                                ev.prevent_default();
                                send_now();
                            } else if crate::util::sends(&ev) {
                                ev.prevent_default();
                                send();
                            }
                        }
                        on:keyup=move |ev| if matches!(ev.key().as_str(), "ArrowLeft" | "ArrowRight" | "Home" | "End") { update_mention() }
                    ></textarea>
                    // Touch screens only (a keyboard has Tab): drawn, not a ⇥
                    // character, which a phone may show as a coloured emoji.
                    {move || (touch && shown_next().is_some()).then(|| view! {
                        <button type="button"
                            class=format!("{SEND} {TAP_SEND} absolute right-1 top-1.5 rounded border border-sky-300 bg-sky-50 text-sky-700 hover:bg-sky-100 dark:border-sky-800 dark:bg-sky-950 dark:text-sky-300 dark:hover:bg-sky-900")
                            title="Use the suggestion: it goes in the box to edit or send, not sent" aria-label="Use the suggestion"
                            prop:disabled=move || disabled.get()
                            // Keep the box's focus (and a phone's keyboard) as it's tapped.
                            on:mousedown=|ev| ev.prevent_default()
                            on:click=move |_| accept_next()>
                            {icon(Icon::ArrowRightToLine, Size::S14)}
                        </button>
                    })}
                    </div>
                    // The toolbar: +, the model (its chip opening one menu above it
                    // for the plan's limits, the model and its subagents', a change waiting for Send
                    // beside), and Send.
                    <div class="flex items-center gap-1 px-1 pb-1">
                        // Drawn, not an emoji, so it matches the other icons.
                        <button class="flex size-6.5 shrink-0 items-center justify-center rounded-md text-muted hover:bg-zinc-100 hover:text-zinc-900 dark:hover:bg-zinc-800 dark:hover:text-zinc-100"
                            title="Attach images or files (or paste / drop them)" aria-label="Attach images or files" on:click=move |_| { if let Some(i) = picker.get_untracked() { i.click(); } }>
                            {icon(Icon::Plus, Size::S14)}
                        </button>
                        <input node_ref=picker type="file" multiple class="hidden" on:change=add_files />
                        <crate::voice::Voice text=text area=area session_id=id.get_value() disabled=disabled />
                        <SuggestionChip list=suggestions.unwrap_or_else(|| crate::decisions::session_decision_list(id.get_value())) feed running session=id.get_value() />
                {(model.is_some() || subagents.is_some()).then(|| view! {
                    <div node_ref=model_anchor class="relative flex min-w-0 flex-1 flex-wrap items-center gap-1 text-xs">
                        {model.map(|m| view! {
                            {move || {
                                let (_, mm, e) = m.current.get();
                                let mut label = model_label(&mm, &e);
                                // Subagents on another model say so; on the
                                // session's, nothing.
                                if let Some((_, sm, se)) = subagents.map(|(s, _)| s.current.get()).filter(|(_, sm, _)| !sm.is_empty()) {
                                    label.push_str(&format!(" · subagents {}", model_label(&sm, &se)));
                                }
                                view! {
                                    <button class=CHIP title="The model this session and its subagents run on: change them" aria-label=format!("Model: {label}, change it")
                                        aria-expanded=move || picking.get().to_string() data-pop=picking_pop.get_value() on:click=move |_| toggle()>
                                        <span class="min-w-0 truncate">{label.clone()}</span>
                                        // What's left of its plan, when it has one: "· 90%".
                                        <crate::quota::QuotaNote connection=Signal::derive(move || m.current.get().0) chip=true />
                                        <span class="text-muted">{crate::icons::chevron_down()}</span>
                                    </button>
                                }
                            }}
                            {move || switch_note(m, kinds.get().and_then(Result::ok).unwrap_or_default()).map(|(text, title)| view! {
                                <button class="rounded-full bg-amber-100 px-2 py-0.5 text-amber-800 dark:bg-amber-950 dark:text-amber-300" title=title data-pop=picking_pop.get_value() on:click=move |_| toggle()>{text}</button>
                            })}
                        })}
                        // No model chip to hold them (no caller does this today):
                        // subagents keep a chip of their own.
                        {subagents.filter(|_| model.is_none()).map(|(s, _)| view! {
                            {move || { let (_, mm, e) = s.current.get(); let label = (!mm.is_empty()).then(|| model_label(&mm, &e)); view! {
                                <button class=CHIP title=SUBAGENTS_HELP aria-label=format!("Subagents' model: {}, change it", label.as_deref().unwrap_or("the session's"))
                                    aria-expanded=move || picking.get().to_string() data-pop=picking_pop.get_value() on:click=move |_| toggle()>
                                    <span class="min-w-0 truncate">{match &label { Some(l) => format!("subagents: {l}"), None => "subagents".to_owned() }}</span>
                                    <span class="text-muted">{crate::icons::chevron_down()}</span>
                                </button>
                            } }}
                        })}
                        <Show when=move || picking.get() || (picking_phone.get() && picking_present.get())>
                            {move || {
                            let contents = move || view! {
                                // The plan's windows first, when it has one.
                                {model.map(|m| view! { <crate::quota::PlanMenu connection=Signal::derive(move || m.current.get().0) /> })}
                                {model.map(|m| view! {
                                    {(!picking_phone.get_untracked()).then(|| view! { <div class="font-medium">"Model"</div> })}
                                    <div class=if picking_phone.get_untracked() { "flex flex-col items-stretch gap-2" } else { "flex flex-wrap items-center gap-2" }>
                                        <ModelPicker connection=m.connection model=m.model effort=m.effort no_claude_code claude_off=claude_off inline_list=picking_phone.get_untracked() stacked=picking_phone.get_untracked() />
                                    </div>
                                    {move || switch_note(m, kinds.get().and_then(Result::ok).unwrap_or_default()).map(|(text, title)| view! {
                                        <p class="text-amber-700 dark:text-amber-400">{text}{(!title.is_empty()).then(|| view! { <span class="block text-muted">{title}</span> })}</p>
                                    })}
                                    <p class="text-muted">"It switches when you send your next message."</p>
                                })}
                                {subagents.map(|(choice, session)| view! {
                                    <SubagentSettings id=subagent_id choice session
                                        stacked=picking_phone.get_untracked() divided=model.is_some() />
                                })}
                            }.into_any();
                            if picking_phone.get_untracked() {
                                view! {
                                    <leptos::portal::Portal>
                                        <div data-pop=picking_pop.get_value()>
                                            <BottomSheet open=picking label="Model" close_icon=false>
                                                <div class="space-y-2 py-1 text-zinc-700 dark:text-zinc-200">{contents()}</div>
                                            </BottomSheet>
                                        </div>
                                    </leptos::portal::Portal>
                                }.into_any()
                            } else {
                                view! {
                                    // The desktop tile clips its transcript, not
                                    // the picker. Carry the toolbar's text size
                                    // across the portal; phones keep their sheet.
                                    <crate::workspace::ComposerPopover anchor=model_anchor pop=picking_pop.get_value() class="w-max space-y-2 p-3 text-xs">
                                        {contents()}
                                    </crate::workspace::ComposerPopover>
                                }.into_any()
                            }
                            }}
                        </Show>
                    </div>
                })}
                        <div node_ref=send_anchor class="relative ml-auto flex shrink-0 items-center gap-0.5">
                        // Both controls occupy the same 22px slot. State and input
                        // change immediately; only opacity/scale catch up. The old
                        // action is inert on that very frame, including via keyboard.
                        <div class="c6-send-slot">
                            <button class=move || format!("{SEND} {TAP_SEND} {} {}", if split_send.get() { "rounded-l-md rounded-r-none" } else { SEND_SHAPE }, if has_text.get() { SEND_READY } else { SEND_EMPTY })
                                data-active=move || (!stop_shown.get()).to_string() inert=move || stop_shown.get()
                                title=move || if running.get() { format!("{send_label}: the agent reads it at its next step") } else { send_label.to_owned() }
                                aria-label=send_label prop:disabled=move || disabled.get() || !draft_ready.get() || (restoring.get() > 0) || stop_shown.get()
                                on:click=move |_| send()>{send_icon()}</button>
                            <button class=STOP data-active=move || stop_shown.get().to_string() inert=move || !stop_shown.get()
                                title=move || if armed.get() { "Press Esc again to stop" } else { stop_label }
                                aria-label=move || if armed.get() { "Press Esc again to stop" } else { "Stop" }
                                prop:disabled=move || !stop_shown.get() on:click=stop>
                                {move || if armed.get() { view! { <span class="text-[10px] font-semibold">"Esc"</span> }.into_any() } else { stop_icon().into_any() }}
                            </button>
                        </div>
                        <Show when=move || split_send.get()>
                                    <button class="c6-send -ml-0.5 flex h-5.5 w-4 shrink-0 items-center justify-center rounded-r-md border-l border-sky-800 bg-sky-600 text-white hover:bg-sky-700 pointer-coarse:h-9 pointer-coarse:w-7"
                                        title="More ways to send" aria-label="More ways to send"
                                        aria-haspopup="menu" prop:aria-expanded=move || send_menu.get().to_string() data-pop=send_pop.get_value()
                                        on:click=move |ev| { ev.stop_propagation(); send_menu.update(|o| *o = !*o); }>
                                        {icon(Icon::ChevronDown, Size::S14)}
                                    </button>
                                    {move || send_menu.get().then(|| view! {
                                        <crate::workspace::ComposerPopover anchor=send_anchor pop=send_pop.get_value() menu=true class="w-max py-1 text-sm">
                                            <button role="menuitem" class="flex w-full items-center gap-4 px-3 py-1.5 text-left hover:bg-zinc-100 pointer-coarse:py-3 dark:hover:bg-zinc-800"
                                                title="The agent gets it now, not at its next step (Claude Code moves what it waits on to the background; its background agents go on)" on:click=move |_| send_now()>
                                                <span>"Send now"</span>
                                                <crate::components::Kbd text="⌘/Ctrl ⇧ ↵" />
                                            </button>
                                        </crate::workspace::ComposerPopover>
                                    })}
                        </Show>
                        // Stop (or Esc twice) while Claude Code's own agents run
                        // in the background: they'd stop too, so it asks.
                        {move || guard.filter(|g| g.confirm.get() && running.get()).map(|g| view! {
                            <div class="fixed inset-0 z-30" on:click=move |_| g.confirm.set(false)></div>
                            <div role="alertdialog" class="c6-pop absolute bottom-full right-0 z-40 mb-1 w-72 max-w-[90vw] space-y-2 rounded-md border border-zinc-200 bg-white p-3 text-sm shadow-lg dark:border-zinc-700 dark:bg-zinc-900" style="--pop-origin: bottom right">
                                <p>{move || stop_question(g.agents.get())}</p>
                                <div class="flex flex-wrap justify-end gap-2">
                                    {move || has_text.get().then(|| view! {
                                        <button class="rounded-md px-2 py-1 hover:bg-zinc-100 dark:hover:bg-zinc-800"
                                            title="Don't stop: the agent reads your message at its next step"
                                            on:click=move |_| { g.confirm.set(false); send(); }>"Send at the next step instead"</button>
                                    })}
                                    <button class="rounded-md px-2 py-1 hover:bg-zinc-100 dark:hover:bg-zinc-800" on:click=move |_| g.confirm.set(false)>"Cancel"</button>
                                    <button class="rounded-md bg-red-600 px-2 py-1 text-white hover:bg-red-700"
                                        on:click=move |_| { g.confirm.set(false); interrupt(); }>"Stop anyway"</button>
                                </div>
                            </div>
                        })}
                        </div>
                    </div>
                </div>
                {wake.map(|w| view! {
                    <label class="flex items-center gap-1.5 self-start text-xs text-muted"
                        title="Its report reaches the agent that started it at that agent's next step if it is working; otherwise with its next message, unless this wakes it now.">
                        <input type="checkbox" class=crate::components::CHECKBOX prop:checked=move || w.get() on:change=move |ev| w.set(event_target_checked(&ev)) />
                        "Wake the agent that started it"
                    </label>
                })}
            </div>
            {beside.map(|GlanceBeside(b)| glance_room(b))}
            </div>
        </div>
    }
}

/// A tool call held for your approval: what it would do, and Allow / Deny
/// while the session still waits.
#[component]
fn ApprovalCard(
    session: String,
    call_id: String,
    tool: String,
    input: String,
    policy: String,
    message: String,
    open: Signal<bool>,
) -> impl IntoView {
    let live = api::live();
    let sid = StoredValue::new(session);
    let call = StoredValue::new(call_id);
    let sent = RwSignal::new(None::<Result<bool, String>>);
    // Its session's row says whether it waits; a subagent's isn't in the live
    // list, so its log alone says (the head refuses a stale answer).
    let waiting =
        move || open.get() && live.sessions.with(|ss| ss.iter().find(|s| s.id == sid.get_value()).is_none_or(|s| s.awaiting_approval));
    // Ask's carbon6 call is "<op> <input>", or what its message says it
    // gives (a session's first message), shown as it is.
    let c6 = tool_kind(&tool) == "c6_call";
    let parsed =
        if c6 { c6_approval_op(&input) } else { serde_json::from_str::<serde_json::Value>(&input).unwrap_or(serde_json::Value::Null) };
    // A shell command reads best as itself.
    let shown = parsed["command"].as_str().filter(|_| !c6).map(str::to_owned).unwrap_or_else(|| input.clone());
    // What it would do, in words, where the tool is one we can say it for.
    let (label, server) = tool_label(&tool);
    let raw = parsed.to_string();
    let what = Some(summarize(&tool, &parsed)).filter(|w| !w.is_empty() && *w != raw && *w != shown && !(c6 && parsed.is_null()));
    let answer = move |allow: bool| {
        spawn_local(async move {
            sent.set(Some(api::decide(sid.get_value(), call.get_value(), allow).await.map(|_| allow)));
        });
    };
    view! {
        <div id=waiting_card_id(&sid.get_value(), &call.get_value()) class="space-y-2 rounded-lg border border-amber-300 bg-amber-50 p-3 text-sm dark:border-amber-900 dark:bg-amber-950/60">
            <div class="flex flex-wrap items-center gap-2">
                <span>{crate::icons::warning()}</span>
                <span class="font-medium">"Waiting for your approval"</span>
                <span class="text-xs text-muted">{format!("policy “{policy}”")}</span>
            </div>
            {(!message.is_empty()).then(|| view! { <p class="text-xs text-zinc-600 dark:text-zinc-400">{message.clone()}</p> })}
            <div class="text-sm" title=tool.clone()>
                <span class="font-medium">{label}</span>
                {what.map(|w| format!(": {w}"))}
                {server.map(|s| view! { <span class="text-xs text-muted">{format!(" · {s}")}</span> })}
            </div>
            <crate::components::CopyButton text=shown.clone() label="Copy approval input" />
            <pre class="max-h-48 overflow-auto whitespace-pre-wrap rounded-md bg-white p-2 font-mono text-xs dark:bg-zinc-900">{shown}</pre>
            {move || match sent.get() {
                Some(Ok(true)) => view! { <p class="text-xs text-emerald-700">"Approved."</p> }.into_any(),
                Some(Ok(false)) => view! { <p class="text-xs text-red-600">"Denied."</p> }.into_any(),
                Some(Err(e)) => view! { <p class="text-xs text-red-600">{e}</p> }.into_any(),
                None if waiting() => view! {
                    <div class="flex gap-2">
                        <button class=BUTTON on:click=move |_| answer(true)>"Allow"</button>
                        <button class="rounded-md border border-zinc-300 px-3 py-1.5 text-sm hover:bg-zinc-100 dark:border-zinc-700 dark:hover:bg-zinc-800" on:click=move |_| answer(false)>"Deny"</button>
                    </div>
                }.into_any(),
                None => ().into_any(),
            }}
        </div>
    }
}

/// The assistant's question: a form while it waits, with choices from your
/// setup.
#[component]
fn QuestionCard(session: String, call_id: String, title: String, fields: Vec<c6_api::QuestionField>, open: Signal<bool>) -> impl IntoView {
    let sid = StoredValue::new(session);
    let call = StoredValue::new(call_id);
    let values: Vec<(c6_api::QuestionField, RwSignal<String>)> = fields
        .into_iter()
        .map(|f| {
            let initial = match &f.default {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Null) | None => match f.r#type.as_str() {
                    "boolean" => "false".into(),
                    "choice" => f.choices.first().map(|c| c.value.clone()).filter(|_| f.required).unwrap_or_default(),
                    _ => String::new(),
                },
                Some(v) => v.to_string(),
            };
            (f, RwSignal::new(initial))
        })
        .collect();
    let values = StoredValue::new(values);
    let error = RwSignal::new(None::<String>);
    let sent = RwSignal::new(false);
    let submit = move |cancelled: bool| {
        let mut out = serde_json::Map::new();
        for (f, v) in values.get_value() {
            let raw = v.get_untracked();
            if f.required && raw.trim().is_empty() && !cancelled {
                error.set(Some(format!("{} is needed", if f.label.is_empty() { &f.name } else { &f.label })));
                return;
            }
            let value = match f.r#type.as_str() {
                _ if raw.trim().is_empty() => serde_json::Value::Null,
                "number" => match raw.trim().parse::<f64>() {
                    Ok(n) => serde_json::json!(n),
                    Err(_) => {
                        error.set(Some(format!("{} is a number", f.label)));
                        return;
                    }
                },
                "boolean" => serde_json::Value::Bool(raw == "true"),
                _ => serde_json::Value::String(raw),
            };
            out.insert(f.name.clone(), value);
        }
        sent.set(true);
        spawn_local(async move {
            if let Err(e) = api::answer(sid.get_value(), call.get_value(), out, cancelled).await {
                error.set(Some(e));
                sent.set(false);
            }
        });
    };
    view! {
        <div id=waiting_card_id(&sid.get_value(), &call.get_value()) class="space-y-3 rounded-lg border border-sky-300 bg-sky-50 p-3 text-sm dark:border-sky-900 dark:bg-sky-950/40">
            <p class="flex items-center gap-2 font-medium"><span>{icon(Icon::PenLine, Size::S14)}</span><span>{title}</span></p>
            {move || open.get().then(|| view! {
                <div class="space-y-2">
                    {values.get_value().into_iter().map(|(f, v)| {
                        let label = if f.label.is_empty() { f.name.clone() } else { f.label.clone() };
                        let input = match f.r#type.as_str() {
                            "choice" => {
                                let choices = f.choices.iter().map(|c| (c.value.clone(), if c.label.is_empty() { c.value.clone() } else { c.label.clone() })).collect();
                                view! { <crate::util::Choices choices value=v optional=!f.required /> }.into_any()
                            }
                            "boolean" => view! {
                                <input type="checkbox" class=crate::components::CHECKBOX prop:checked=move || v.get() == "true" on:change=move |ev| v.set(event_target_checked(&ev).to_string()) />
                            }.into_any(),
                            "longtext" => view! {
                                <textarea class=format!("{INPUT} min-h-20 text-sm") prop:value=move || v.get() on:input=move |ev| v.set(event_target_value(&ev))></textarea>
                            }.into_any(),
                            kind => {
                                let t = match kind { "secret" => "password", "number" => "number", _ => "text" };
                                view! { <input type=t autocomplete="off" class=format!("{INPUT} py-1 text-sm") prop:value=move || v.get() on:input=move |ev| v.set(event_target_value(&ev)) /> }.into_any()
                            }
                        };
                        view! {
                            <label class="block space-y-0.5">
                                <span class="text-xs text-zinc-600 dark:text-zinc-400">{label}{f.required.then_some(" *")}</span>
                                {input}
                                {(!f.description.is_empty()).then(|| view! { <span class="block text-[11px] text-muted">{f.description.clone()}</span> })}
                                {(f.r#type == "secret").then(|| view! { <span class="block text-[11px] text-muted">"Kept from the model: it only passes it on."</span> })}
                            </label>
                        }
                    }).collect_view()}
                    {move || error.get().map(|e| view! { <p class="text-xs text-red-600">{e}</p> })}
                    <div class="flex gap-2">
                        <button class=BUTTON disabled=move || sent.get() on:click=move |_| submit(false)>"Send"</button>
                        <button class="rounded-md border border-zinc-300 px-3 py-1.5 text-sm hover:bg-zinc-100 dark:border-zinc-700 dark:hover:bg-zinc-800" disabled=move || sent.get() on:click=move |_| submit(true)>"Cancel"</button>
                    </div>
                </div>
            })}
        </div>
    }
}

/// A secret an operation returned, for you: copy it now.
#[component]
fn SecretCardView(card: SecretCard, on_dismiss: Callback<String>) -> impl IntoView {
    let id = card.call_id.clone();
    view! {
        <div class="space-y-2 rounded-lg border border-emerald-300 bg-emerald-50 p-3 text-sm dark:border-emerald-900 dark:bg-emerald-950/40">
            <div class="flex items-center gap-2">
                <span>{crate::icons::key()}</span>
                <span class="font-medium">{card.title.clone()}</span>
                <span class="text-xs text-muted">"only you see this; it is not kept"</span>
                <span class="flex-1"></span>
                <button class="text-xs text-muted hover:underline" on:click=move |_| on_dismiss.run(id.clone())>"Dismiss"</button>
            </div>
            <pre class="select-all overflow-x-auto whitespace-pre-wrap break-all rounded-md bg-white p-2 font-mono text-xs dark:bg-zinc-900">{card.value.clone()}</pre>
            <div class="flex items-center gap-2">
                <crate::components::CopyButton text=card.value.clone() label="Copy secret" />
                <span class="text-xs text-zinc-600 dark:text-zinc-400">{card.note.clone()}</span>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_waiting_text_uses_reported_deadline_and_dependency() {
        let now = 100_000;
        assert_eq!(super::session_waiting_text("", None, now), None);
        assert_eq!(super::session_waiting_text("user", None, now).as_deref(), Some("waiting on you"));
        assert_eq!(super::session_waiting_text("background", None, now).as_deref(), Some("waiting on background"));
        assert_eq!(super::session_waiting_text("schedule", None, now).as_deref(), Some("waiting on schedule"));
        assert_eq!(super::session_waiting_text("nothing", None, now).as_deref(), Some("waiting on nothing"));
        assert_eq!(
            super::session_waiting_text("nothing", Some(now + 23 * 60_000), now).as_deref(),
            Some("keeping cache warm · next in 23 min")
        );
        assert_eq!(
            super::session_waiting_text("background", Some(now + 22 * 60_000 + 1), now).as_deref(),
            Some("waiting on background · keeping cache warm · next in 23 min")
        );
        assert_eq!(super::session_waiting_text("", Some(now + 1), now).as_deref(), Some("keeping cache warm · next in less than a minute"));
        assert_eq!(super::session_waiting_text("", Some(now - 1), now).as_deref(), Some("keeping cache warm · next due now"));
        assert_eq!(super::session_waiting_text("unknown", Some(0), now), None);
    }

    #[test]
    fn pauses_read_as_minutes_and_hours() {
        assert_eq!(super::pause(45 * 60_000), "45 min");
        assert_eq!(super::pause(2 * 3_600_000), "2 h");
        assert_eq!(super::pause(3 * 3_600_000 + 20 * 60_000), "3 h 20 min");
    }

    use super::*;

    #[test]
    fn borrowed_bar_effects_pause_before_transcript_signals_are_disposed() {
        let bar = Owner::new();
        let transcript = bar.with(Owner::new);
        let model = transcript.with(|| RwSignal::new("model"));
        let surface = bar.with(|| borrowed_chrome_owner(&transcript));
        let effect = surface.with(Owner::new);
        let nested_effect = effect.with(Owner::new);
        assert!(!effect.paused());
        transcript.with(|| {
            on_cleanup({
                let effect = effect.clone();
                let nested_effect = nested_effect.clone();
                move || {
                    assert!(effect.paused(), "queued bar effects must stop before arena disposal");
                    assert!(nested_effect.paused(), "nested model controls share the borrowed lifetime");
                    assert_eq!(model.get_untracked(), "model", "cleanup precedes signal disposal");
                }
            })
        });
        transcript.cleanup();
        assert_eq!(model.try_get_untracked(), None);
        assert!(surface.paused());
        assert!(!bar.paused(), "navigation must leave the persistent bar running");
        let weak = surface.downgrade();
        drop(surface);
        assert!(weak.upgrade().is_none(), "the transcript must not retain an unmounted bar surface");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn copy_actions_keep_message_sources_and_complete_tool_results() {
        let owner = Owner::new();
        owner.with(|| {
            let source = "Ask session:other about **literal Markdown**\n\nSecond line & <tag>.\r\n";
            let event: Event = serde_json::from_value(serde_json::json!({
                "seq": 1, "ts": 1, "type": "user", "command_id": "copy-user",
                "text": source, "prompt": "Hook expansion is not the original message"
            }))
            .unwrap();
            let html = user_message("parent", &event).to_html();
            assert_eq!(crate::components::copied_text(&html, "Copy message"), source);
            assert_eq!(crate::components::copied_text(&html, "Copy expanded prompt"), "Hook expansion is not the original message");

            let markdown = "# Original reply\n\n**Bold** and [a link](https://example.com).\n";
            let html = reply_text(markdown, &[], None).to_html();
            assert!(html.contains("<strong>Bold</strong>"));
            assert_eq!(crate::components::copied_text(&html, "Copy as Markdown"), markdown);

            let full = format!("{}\nlast line, not the tool's name", "full output\n".repeat(20_000));
            let event: Event = serde_json::from_value(serde_json::json!({
                "seq": 2, "ts": 2, "type": "tool_result", "call_id": "copy-tool", "tool": "Bash",
                "output": full, "is_error": false, "truncated": false, "duration_ms": 1
            }))
            .unwrap();
            let result = tool_results("parent", &[event]).remove("copy-tool");
            let html =
                view! { <ToolOutput result=Signal::stored(result) live_output=Signal::stored(Some("stale preview".into())) /> }.to_html();
            assert_eq!(crate::components::copied_text(&html, "Copy tool output"), full);

            let error = "Full failure\nCaused by:\n  permission denied at /tmp/雪\n";
            let html = view! { <ErrorBox message=error.to_owned() /> }.to_html();
            assert_eq!(crate::components::copied_text(&html, "Copy error"), error);
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn tool_input_copy_preserves_the_original_json() {
        let owner = Owner::new();
        owner.with(|| {
            let raw = "{ \"command\": \"printf '雪\\n'\", \"timeout\": 123 }";
            let html = view! { <ToolBody open=RwSignal::new(true) plan=None kind="bash".into()
            input=serde_json::from_str(raw).unwrap() raw_input=raw.to_owned()
            result=Signal::stored(None) live_output=Signal::stored(None) /> }
            .to_html();
            assert_eq!(crate::components::copied_text(&html, "Copy tool input"), raw);
        });
    }

    #[test]
    fn only_matching_durable_user_placements_remove_waiting_inputs() {
        let input = |command_id: &str, with_agent| QueuedInput {
            command_id: command_id.into(),
            text: "same text".into(),
            created_at: 0,
            rejected: None,
            with_agent,
        };
        let user = |seq, command_id: &str| Event {
            seq,
            ts: 0,
            kind: serde_json::from_value(serde_json::json!({"type": "user", "command_id": command_id, "text": "same text"})).unwrap(),
        };
        let snapshot = vec![input("placed", true), input("later", false), input("", false)];
        let mut waiting = snapshot.clone();
        assert!(!prune_placed_inputs(&mut waiting, &[], &[user(1, "other"), user(2, "")]));
        assert_eq!(waiting.len(), 3, "with_agent and same text are not placement");
        assert!(waiting[0].with_agent);

        assert!(prune_placed_inputs(&mut waiting, &[], &[user(3, "placed")]));
        assert_eq!(waiting.iter().map(|q| q.command_id.as_str()).collect::<Vec<_>>(), ["later", ""]);

        let mut delayed = snapshot;
        assert!(prune_placed_inputs(&mut delayed, &[user(3, "placed")], &[user(1, "other")]));
        assert_eq!(delayed, waiting, "confirmation during replay also supersedes a delayed snapshot");
        assert!(
            input_is_placed("placed", &[user(3, "placed")], &[]),
            "a failed withdrawal must not restore a replay-confirmed row before Synced"
        );
    }

    #[test]
    fn only_positive_nonhuman_origins_bar_own_message_actions_and_unknown_stays_neutral() {
        let mut input = serde_json::json!({"type": "user", "command_id": "message", "text": "Status"});
        let legacy: EventKind = serde_json::from_value(input.clone()).unwrap();
        assert!(own_message(&legacy));
        assert!(person_bubble(&legacy));
        assert_eq!(message_action_context(&legacy).0, "You");
        for origin in [
            serde_json::json!({"kind": "human"}),
            serde_json::json!({"kind": "api", "token_name": "c6-cli-zmbp"}),
            serde_json::json!({"kind": "unknown"}),
            serde_json::json!({"kind": "task_card"}),
            serde_json::json!({"kind": "task_card_answer"}),
            serde_json::json!({"kind": "session"}),
        ] {
            let human = origin["kind"] == "human";
            let unknown = matches!(origin["kind"].as_str(), Some("unknown" | "task_card" | "task_card_answer"));
            input["origin"] = origin;
            let kind: EventKind = serde_json::from_value(input.clone()).unwrap();
            assert_eq!(own_message(&kind), human || unknown);
            assert_eq!(person_bubble(&kind), human);
            assert_eq!(
                message_action_context(&kind).0,
                if human {
                    "You"
                } else if unknown {
                    "Message"
                } else {
                    "Sender"
                }
            );
            for field in ["from_session_id", "delegated_by"] {
                let mut other = input.clone();
                other[field] = "another-agent".into();
                let kind = serde_json::from_value(other).unwrap();
                assert!(!own_message(&kind) && !person_bubble(&kind), "nonhuman provenance wins over origin");
            }
            for command in ["task-notification", "stop-hook"] {
                let mut other = input.clone();
                other["command"] = command.into();
                assert!(!own_message(&serde_json::from_value(other).unwrap()), "agent notices are not editable");
            }
        }
        input.as_object_mut().unwrap().remove("origin");
        for field in ["from_session_id", "delegated_by"] {
            let mut other = input.clone();
            other[field] = "another-agent".into();
            assert!(!own_message(&serde_json::from_value(other).unwrap()));
        }
    }

    #[test]
    fn successor_draft_is_unsent_and_consumed_only_by_the_new_composer() {
        SUCCESSOR_DRAFTS.with_borrow_mut(|drafts| drafts.insert("new".into(), ("  edit me\n".into(), Vec::new())));
        assert!(take_successor_draft("original").is_none());
        assert_eq!(take_successor_draft("new").unwrap().0, "  edit me\n");
        assert!(take_successor_draft("new").is_none());
    }

    #[test]
    fn rewind_confirmation_requires_a_fresh_matching_worker_event() {
        let rewound =
            |seq, to_seq| Event { seq, ts: 0, kind: EventKind::Rewound { to_seq, restored_files: false, restore_error: String::new() } };
        let mut events = vec![rewound(90, 72), rewound(100, 72), rewound(101, 71)];
        assert_eq!(rewind_result(&[], 72, 100), None, "HTTP acceptance without an event is not success");
        assert_eq!(rewind_result(&events, 72, 100), None, "matching at/before highwater and fresh mismatches are ignored");
        events.push(rewound(102, 72));
        assert_eq!(rewind_result(&events, 72, 100), Some(Ok(())), "a fresh match also works when it precedes the HTTP response");
    }

    #[test]
    fn rewind_worker_error_fails_the_attempt_but_not_its_retry() {
        let events = vec![
            Event { seq: 100, ts: 0, kind: EventKind::Error { message: "Old error".into(), failure: None } },
            Event { seq: 101, ts: 0, kind: EventKind::Error { message: "Rewind failed".into(), failure: None } },
            Event { seq: 102, ts: 0, kind: EventKind::Rewound { to_seq: 72, restored_files: false, restore_error: String::new() } },
        ];
        assert_eq!(rewind_result(&events, 72, 100), Some(Err("Rewind failed".into())));
        let later_error = Event { seq: 103, ..events[1].clone() };
        assert_eq!(
            rewind_result(&[events[2].clone(), later_error], 72, 100),
            Some(Err("Rewind failed".into())),
            "a worker error also defeats a matching rewind received before HTTP"
        );
        assert_eq!(rewind_result(&events[..2], 72, 101), None, "retry ignores the previous error");
        assert_eq!(rewind_result(&events, 72, 101), Some(Ok(())));
    }

    #[test]
    fn rewind_count_uses_conversation_terms_and_singulars() {
        for (counts, label) in [
            ((1, 1), "1 message and its reply"),
            ((2, 3), "2 messages, 3 replies"),
            ((2, 1), "2 messages, 1 reply"),
            ((1, 2), "1 message, 2 replies"),
            ((1, 0), "1 message, 0 replies"),
            ((2, 0), "2 messages, 0 replies"),
            ((0, 1), "0 messages, 1 reply"),
            ((0, 0), "0 messages, 0 replies"),
        ] {
            assert_eq!(rewind_count_label(counts), label);
        }
    }

    #[test]
    fn rewind_count_excludes_bookkeeping_and_preserves_nested_fold_ownership() {
        let kinds = serde_json::json!([
            {"type": "user", "command_id": "first", "text": "Interrupted message"},
            {"type": "turn_started", "turn": 1},
            {"type": "assistant", "turn": 1, "blocks": [{"type": "text", "text": "Partial reply"}], "stop_reason": "interrupted"},
            {"type": "turn_ended", "turn": 1, "reason": "interrupted"},
            {"type": "rewound", "to_seq": 1, "restored_files": false},
            {"type": "user", "command_id": "second", "text": "", "attachments": [{"name": "notes.txt", "mime": "text/plain", "size": 4}]},
            {"type": "user", "command_id": "third", "text": "Another message"},
            {"type": "assistant", "turn": 2, "blocks": [{"type": "text", "text": "First block"}, {"type": "text", "text": "Second block"}], "stop_reason": "tool_use"},
            {"type": "assistant", "turn": 2, "blocks": [{"type": "text", "text": "Second reply"}], "stop_reason": "tool_use"},
            {"type": "assistant", "turn": 2, "blocks": [{"type": "text", "text": "Third reply"}], "stop_reason": "end_turn"},
            {"type": "checkpoint"},
            {"type": "user", "command_id": "notice", "command": "task-notification", "text": "Background notice"},
            {"type": "user", "command_id": "hook", "command": "stop-hook", "text": "Hook notice"},
            {"type": "user", "command_id": "agent", "from_session_id": "other", "text": "Agent message"},
            {"type": "assistant", "turn": 2, "blocks": [{"type": "thinking", "text": "Reasoning"}], "stop_reason": ""},
            {"type": "assistant", "turn": 2, "blocks": [{"type": "tool_use", "id": "call", "name": "bash", "input_json": "{}"}], "stop_reason": "tool_use"},
            {"type": "assistant", "turn": 2, "blocks": [{"type": "text", "text": "  \n "}], "stop_reason": ""},
            {"type": "assistant", "turn": 2, "blocks": [], "stop_reason": "interrupted"},
            {"type": "tool_result", "call_id": "call", "tool": "bash", "output": "ok", "is_error": false, "truncated": false, "duration_ms": 1},
            {"type": "usage", "model": "test", "input_tokens": 1, "output_tokens": 1, "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0},
            {"type": "error", "message": "Fixture error"},
            {"type": "rewound", "to_seq": 1, "restored_files": false},
            {"type": "rewound", "to_seq": 6, "restored_files": false}
        ]);
        let events: Vec<Event> = kinds
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, kind)| {
                let mut event = kind.clone();
                event["seq"] = (i + 1).into();
                event["ts"] = 1.into();
                serde_json::from_value(event).unwrap()
            })
            .collect();
        let (by, counts) = rewound_events(&events);
        assert_eq!(counts[&5], (1, 1), "four raw entries are one message and its interrupted reply");
        assert_eq!(counts[&22], (2, 3), "count each text reply once, not its blocks or whole turn");
        assert_eq!(counts[&23], (0, 0), "a repeated rewind cannot count already-rewound messages twice");
        assert_eq!((1..=4).map(|seq| by[&seq]).collect::<Vec<_>>(), vec![5; 4]);
        assert_eq!(by[&5], 22, "an older marker still folds but does not inflate the count");
        assert_eq!(by[&6], 22);
        assert_eq!(by[&22], 23);
        assert!(!by.contains_key(&11), "checkpoints retain their existing non-folded policy");
        assert!(!by.contains_key(&23));
    }

    #[test]
    fn phone_message_action_context_is_plain_bounded_text_with_a_speaker() {
        let user: EventKind = serde_json::from_value(serde_json::json!({
            "type": "user", "command_id": "message", "text": "  <b>keep this literal</b>  "
        }))
        .unwrap();
        assert_eq!(message_action_context(&user), ("You", "<b>keep this literal</b>".into()));
        let agent = EventKind::Assistant {
            turn: 1,
            blocks: vec![
                ContentBlock::Thinking { text: "Private reasoning is not an excerpt".into() },
                ContentBlock::Text { text: "界".repeat(180), citations: Vec::new() },
            ],
            stop_reason: String::new(),
        };
        let (speaker, excerpt) = message_action_context(&agent);
        assert_eq!(speaker, "Agent");
        assert_eq!(excerpt, "界".repeat(160));
        let tool_only = EventKind::Assistant { turn: 1, blocks: Vec::new(), stop_reason: String::new() };
        assert_eq!(message_action_context(&tool_only), ("Agent", "Tool activity".into()));
    }

    #[test]
    fn read_messages_have_only_explicit_rewind_and_ask_without_an_editor() {
        let source = include_str!("session.rs").split("#[cfg(test)]").next().unwrap();
        assert!(!source.contains("fn MessageEdit(") && !source.contains("fn QueueEditBox("));
        assert!(!source.contains("Send correction") && !source.contains("Edit queue…"));
        assert!(source.contains("title=\"Rewind\" aria-label=\"Rewind\""));
        assert!(source.contains("aria-label=\"Ask\"") && source.contains("title=if is_user { \"Ask\" }"));
        assert!(source.contains("mt-1 flex justify-end gap-4 text-muted [@media(pointer:coarse)]:pr-2"));
        let rewind = source.split("fn RewindPanel(").nth(1).unwrap().split("struct ForceOpen").next().unwrap();
        assert!(rewind.contains("api::rewind"));
        assert!(!rewind.contains("api::send_message") && !rewind.contains("Resend"));
        assert!(source.contains("feed.synced.get() && !feed.stream_failed.get()"));
        assert!(rewind.contains("!ready.get_untracked()") && rewind.contains("if !ready.get()"));
    }

    #[test]
    fn returned_drafts_stack_in_click_order_before_the_existing_draft() {
        let mut drafts = ReturnedDrafts::default();
        let a = drafts.insert("first 😀".into(), Vec::new(), "already typing".into(), Vec::new(), 0);
        let (text, files, caret) = drafts.value();
        assert_eq!(text, "first 😀\n\nalready typing");
        assert_eq!(caret, 8, "selection offsets count UTF-16, not bytes or scalar values");
        let b = drafts.insert("second".into(), Vec::new(), text, files, 0);
        assert_ne!(a, b);
        assert_eq!(drafts.value().0, "first 😀\n\nsecond\n\nalready typing");
        assert_eq!(drafts.value().2, 16);
        // Independent confirmations can finish in either order, without
        // rolling back a successful or still-pending neighboring insertion.
        drafts.parts.retain(|(id, _, _)| *id != a);
        assert_eq!(drafts.value().0, "second\n\nalready typing");
        drafts.parts.retain(|(id, _, _)| *id != b);
        assert_eq!(drafts.value().0, "already typing");
    }

    #[test]
    fn returned_draft_rollback_requires_unchanged_text_files_and_edit_revision() {
        let file = c6_api::AttachmentUpload { name: "notes.txt".into(), mime: "text/plain".into(), data: "aGk=".into() };
        let mut drafts = ReturnedDrafts::default();
        drafts.insert("returned".into(), vec![file.clone()], "draft".into(), vec![file.clone()], 3);
        let (text, files, _) = drafts.value();
        assert_eq!(files, vec![file.clone(), file]);
        assert!(drafts.unchanged(&text, &files, 3));
        assert!(!drafts.unchanged("user edited", &files, 3));
        assert!(!drafts.unchanged(&text, &[], 3));
        assert!(!drafts.unchanged(&text, &files, 4), "even edit-and-revert is a user change");
        drafts.insert("next".into(), Vec::new(), "user edited".into(), files.clone(), 4);
        assert_eq!(drafts.value().0, "next\n\nuser edited");
        assert_eq!(drafts.value().1, files, "a new recovery keeps all previously edited files");
    }

    fn recovery_box() -> ComposerDraft {
        ComposerDraft {
            text: RwSignal::new(String::new()),
            files: RwSignal::new(Vec::new()),
            area: NodeRef::new(),
            revision: RwSignal::new(0),
            loading: RwSignal::new(0),
            note: RwSignal::new(None),
            returned: StoredValue::new(ReturnedDrafts::default()),
        }
    }

    #[test]
    fn delayed_files_survive_an_edit_and_another_return_that_replaced_the_ticket() {
        Owner::new().with(|| {
            let draft = recovery_box();
            let a = draft.insert("A".into(), Vec::new());
            draft.revision.update(|r| *r += 1);
            draft.text.set("edited A".into());
            let b = draft.insert("B".into(), Vec::new());
            let file = c6_api::AttachmentUpload { name: "a.txt".into(), mime: "text/plain".into(), data: "YQ==".into() };
            draft.attachments(a, vec![file.clone()]);
            assert_eq!(draft.text.get_untracked(), "B\n\nedited A");
            assert_eq!(draft.files.get_untracked(), vec![file.clone()]);
            draft.rollback(b);
            assert_eq!(draft.text.get_untracked(), "edited A");
            assert_eq!(draft.files.get_untracked(), vec![file]);
        });
    }

    #[test]
    fn a_failed_send_cannot_overwrite_a_later_recovery_or_its_files() {
        Owner::new().with(|| {
            let draft = recovery_box();
            let file = |name: &str| c6_api::AttachmentUpload { name: name.into(), mime: "text/plain".into(), data: "YQ==".into() };
            let a = draft.insert("returned A".into(), vec![file("a.txt")]);
            draft.failed_send("earlier S", vec![file("s.txt")]);
            assert_eq!(draft.text.get_untracked(), "returned A\n\nearlier S");
            assert_eq!(draft.files.get_untracked(), vec![file("a.txt"), file("s.txt")]);
            draft.rollback(a);
            assert_eq!(draft.text.get_untracked(), "earlier S");
            assert_eq!(draft.files.get_untracked(), vec![file("s.txt")]);
        });
    }

    #[test]
    fn take_back_is_hoisted_outside_waiting_rows_and_never_pulls_a_tail() {
        let source = include_str!("session.rs").split("#[cfg(test)]").next().unwrap();
        let transcript = source.split("fn Transcript(").nth(1).unwrap().split("fn phone_status_row(").next().unwrap();
        let take_back = transcript.split("let take_back =").nth(1).unwrap().split("// One phone picker").next().unwrap();
        assert!(take_back.find("draft.insert(").unwrap() < take_back.find("spawn_local(").unwrap());
        assert!(take_back.find("let recovered = files.await").unwrap() < take_back.find("api::take_back(").unwrap());
        assert!(take_back.contains("draft.rollback(ticket)"));
        assert!(take_back.contains("The agent had already read this") && take_back.contains("Your text is still in the box."));
        assert!(!source.contains("api::pull_queued") && !source.contains("api::cancel_queued_input"));
        let queued = source.split("fn Queued(").nth(1).unwrap().split("#[wasm_bindgen").next().unwrap();
        assert!(queued.contains("aria-label=\"Take this back\""));
        assert!(queued.contains("with_agent.get().then") && queued.contains("api::send_queued_now"));
        assert!(!queued.contains("border-dashed") && !queued.contains("Edit"));
    }

    #[test]
    fn transcript_dividers_follow_hidden_rows_without_changing_caption_settings() {
        let source = include_str!("session.rs").split("#[cfg(test)]").next().unwrap();
        let divider = source.split("let divider = move || {").nth(1).unwrap().split("let label =").next().unwrap();
        assert!(divider.contains("times.get() == c6_api::TranscriptTimes::Off"));
        assert!(divider.contains("hidden()"), "folded Rewind rows must not leave orphan dividers");
        assert!(divider.contains("only_thinking && !show_thinking.get()"));
        assert!(
            source.contains("c6_api::TranscriptTimes::All => shows") && source.contains("c6_api::TranscriptTimes::Exchanges => arrives")
        );
    }

    #[test]
    fn hover_times_keep_visible_special_rows_without_filling_empty_bookkeeping() {
        let source = include_str!("session.rs").split("#[cfg(test)]").next().unwrap();
        let hover = source.split("let hover_time =").nth(1).unwrap().split("let divider =").next().unwrap();
        for visible in ["EventKind::Started { .. } => !side", "EventKind::Rewound { .. } => true", "_ => shows"] {
            assert!(hover.contains(visible), "preserve visible timestamp: {visible}");
        }
        assert!(hover.contains("EventKind::SubagentSpawned { .. } => false"), "render_event has no standalone spawn body");
        assert!(hover.contains("TurnEndReason::Interrupted | TurnEndReason::WorkerRestarted"));
        assert!(hover.contains("usage.with(|u| u.turns.contains_key(&turn))"), "turn usage visibility remains reactive");
        assert!(hover.contains("only_thinking && !show_thinking.get()"));
        let timestamp = source.split("{move || if captioned()").nth(1).unwrap().split("{anchorable.then").next().unwrap();
        assert!(timestamp.contains("else if hover_visible()") && timestamp.contains("().into_any()"));
    }

    #[test]
    fn phone_message_actions_keep_a_gutter_and_use_the_existing_action_paths() {
        let source = include_str!("session.rs").split("#[cfg(test)]").next().unwrap();
        let trigger = source
            .split("// Non-user transcript entries retain the phone picker.")
            .nth(1)
            .unwrap()
            .split("// A quiet notice")
            .next()
            .unwrap();
        assert!(source.contains("min-h-11 pr-12 md:min-h-0 md:pr-0 md:pb-7"));
        assert!(source.contains("if is_user { \"\" }"), "read messages keep their full width");
        assert!(trigger.contains("if is_user { \"hidden\" }"), "read messages expose direct actions instead");
        assert!(trigger.contains("size-11") && trigger.contains("md:hidden"));
        assert!(trigger.contains("crate::icons::ellipsis()"));
        assert!(trigger.contains("message_actions.set(Some(seq))") && trigger.contains("actions_open.set(true)"));
        assert!(!trigger.contains("rewinding.set") && !trigger.contains("asking.set"));
        assert!(!trigger.contains("pointerdown") && !trigger.contains("touchstart"));
        let sheet = source.split("<BottomSheet open=actions_open").nth(1).unwrap().split("</BottomSheet>").next().unwrap();
        assert!(sheet.contains("label=\"Message actions\"") && sheet.contains("class=\"phone-message-actions\""));
        assert!(sheet.contains("instant=true") && source.contains("class:phone-instant-scrim=instant"));
        assert!(sheet.contains("Ask in a side chat") && sheet.contains("Rewind…"));
        assert!(!sheet.contains("Edit") && sheet.contains("rewinding.set(Some(seq))"));
        assert!(sheet.contains("asking.set(message_actions.get_untracked())"));
        assert_eq!(sheet.matches("actions_can_rewind.get()").count(), 1, "only explicit Rewind needs rewind eligibility");
        assert!(!sheet.contains("Copy") && !sheet.contains("inner_html"));
        assert!(source.contains("crate::util::modal(actions_open, actions_panel)"));
        assert!(source.contains("node_ref=panel data-pop=pop role=\"dialog\" aria-modal=\"true\" aria-label=label tabindex=tabindex"));
        assert!(source.contains("let tabindex = panel.map(|_| \"-1\")"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn continuation_rows_use_the_linked_child_title() {
        Owner::new().with(|| {
            let events = RwSignal::new(vec![logged(
                1,
                serde_json::json!({
                    "type": "subagent_spawned", "call_id": "call", "child_session_id": "s",
                    "background_task_id": "bg10", "description": "Original delegation"
                }),
            )]);
            let mut child = session("00000000-0000-0000-0000-000000000001", false);
            child.title = "Review deployment".into();
            provide_context(Subagents::new(events, Memo::new(move |_| vec![child.clone()])));
            let end = logged(
                2,
                serde_json::json!({
                    "type": "background_task", "task_id": "bg10", "kind": "agent", "description": "continue bg9", "state": "finished"
                }),
            );
            let notice = logged(
                3,
                serde_json::json!({
                    "type": "user", "command_id": "task:bg10:lost", "command": "task-notification", "text": "raw",
                    "task_notice": {"kind":"task", "title":"continue bg9", "status":"lost"}
                }),
            );
            for (event, status) in [(end, "finished"), (notice, "lost")] {
                let html = background_row(&event.kind).to_html();
                assert!(html.contains("Review deployment") && html.contains(status) && html.contains("/sessions/s"), "{html}");
                assert!(!html.contains("continue bg9"), "{html}");
                if status == "lost" {
                    assert!(html.contains("text-red-600"));
                }
            }
        });
    }

    #[test]
    fn background_notice_labels_use_metadata_not_agent_facing_prose() {
        use c6_api::TaskNotice;
        assert_eq!(task_notice_label(None), ("Background notice".into(), String::new()));
        let mut notice = TaskNotice { kind: "subagent".into(), title: "zmbp ops".into(), status: "completed".into(), ..Default::default() };
        assert_eq!(task_notice_label(Some(&notice)), ("Report from zmbp ops".into(), "finished".into()));
        notice.status = "failed".into();
        assert_eq!(task_notice_label(Some(&notice)).1, "failed");
        notice.title.clear();
        assert_eq!(task_notice_label(Some(&notice)).0, "Report from a subagent");
        notice.kind = "command".into();
        notice.title = "Run all checks".into();
        notice.status = "finished".into();
        assert_eq!(task_notice_label(Some(&notice)), ("Background command finished: Run all checks".into(), String::new()));
        notice.status = "something an old worker did not describe".into();
        assert_eq!(task_notice_label(Some(&notice)).0, "Background command ended: Run all checks");
        let old: Event = serde_json::from_value(serde_json::json!({
            "seq": 1, "ts": 1, "type": "user", "command_id": "old",
            "command": "task-notification", "text": "The user messaged subagent unknown directly"
        }))
        .unwrap();
        let EventKind::User { task_notice, .. } = old.kind else { panic!("user event") };
        assert!(task_notice.is_none(), "old events need no migration or fabricated attribution");
    }

    #[test]
    fn child_lists_invalidate_on_spawn_not_tool_results_or_task_reports() {
        let owner = Owner::new();
        owner.with(|| {
            let events = RwSignal::new(Vec::<Event>::new());
            let spawns = child_spawns(events);
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let fetched = {
                let reads = reads.clone();
                Memo::new(move |_| {
                    spawns.get();
                    reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                })
            };
            let append = |kind: serde_json::Value| events.update(|evs| evs.push(Event {
                seq: evs.len() as u64 + 1, ts: 0, kind: serde_json::from_value(kind).unwrap(),
            }));
            assert_eq!(fetched.get_untracked(), 0);
            let result = serde_json::json!({"type":"tool_result","call_id":"call","tool":"Bash","output":"done","is_error":false,"truncated":false,"duration_ms":10});
            append(result.clone());
            assert_eq!(fetched.get_untracked(), 0, "an ordinary tool result must not refetch children/descendants");
            append(serde_json::json!({"type":"subagent_spawned","call_id":"call","child_session_id":"child","description":"Review"}));
            assert_eq!(fetched.get_untracked(), 1, "a new child refreshes membership");
            append(result);
            append(serde_json::json!({"type":"background_task","task_id":"task","kind":"shell","description":"Build","state":"finished"}));
            assert_eq!(fetched.get_untracked(), 1, "completion reports don't change membership");
            assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 2, "only initial load and spawn triggered downstream work");
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn phone_status_renders_all_eight_b_states_without_false_or_zero_parts() {
        let owner = Owner::new();
        owner.with(|| {
            // Quiet, working, background only, working + background,
            // waiting, waiting + background, failure, failure + background.
            for (state, expected) in [
                (PhoneStatusState::default(), vec![]),
                (PhoneStatusState { working: true, ..Default::default() }, vec!["Working…"]),
                (PhoneStatusState { background: 2, ..Default::default() }, vec!["2 background tasks"]),
                (PhoneStatusState { working: true, background: 2, ..Default::default() }, vec!["Working…", "2 background tasks"]),
                (PhoneStatusState { working: true, waiting: 1, ..Default::default() }, vec!["Waiting on you 1"]),
                (
                    PhoneStatusState { working: true, waiting: 1, background: 2, ..Default::default() },
                    vec!["Waiting on you 1", "2 background tasks"],
                ),
                (PhoneStatusState { failed: true, ..Default::default() }, vec!["Last turn failed"]),
                (PhoneStatusState { failed: true, background: 2, ..Default::default() }, vec!["Last turn failed", "2 background tasks"]),
            ] {
                let html = phone_status_row(state, Callback::new(|_| {}), Signal::derive(String::new), Signal::derive(|| None)).to_html();
                if expected.is_empty() {
                    assert!(
                        !html.contains("data-phone-status") && !html.contains("<button") && !html.contains("h-11"),
                        "quiet slot has no false status or opener: {html}"
                    );
                } else {
                    assert!(html.contains("h-11") && html.contains("absolute inset-0 flex w-full"), "{html}");
                    assert_eq!(html.matches("<button").count(), 1, "one whole-row opener: {html}");
                    assert!(html.contains("aria-haspopup=\"dialog\""), "{html}");
                    assert!(html.contains(&format!("aria-label=\"{}. Open session status details\"", expected.join(". "))), "{html}");
                    assert!(html.contains("focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-sky-500"), "{html}");
                    let (status, button) = html.split_once("</div><button").expect("live status is a sibling of the opener");
                    assert!(status.contains("role=\"status\"") && !status.contains("<button"), "{html}");
                    assert!(button.contains("m9 18 6-6-6-6") && button.contains("aria-hidden=\"true\""), "drawn chevron: {html}");
                }
                for label in ["Working…", "2 background tasks", "Waiting on you 1", "Last turn failed"] {
                    assert_eq!(html.contains(label), expected.contains(&label), "{state:?}: {html}");
                }
                assert!(
                    !html.contains("0 background tasks")
                        && !html.contains("running")
                        && !html.contains(">Show<")
                        && !html.contains("Idle")
                        && !html.contains("idle"),
                    "{html}"
                );
                assert_eq!(
                    html.matches("<svg").count(),
                    usize::from(state.working || state.waiting > 0 || state.failed)
                        + usize::from(state.background > 0)
                        + usize::from(state.visible()),
                    "every visible state keeps its drawn icon and the chevron: {html}"
                );
                if state.waiting > 0 {
                    assert!(html.contains("text-amber-700"), "waiting is amber: {html}");
                }
                if state.background > 0 {
                    assert!(html.contains("text-sky-700") && html.contains("M12 6v6l4 2"), "keep the real clock icon: {html}");
                }
                assert_eq!(html.contains("animate-spin"), state.working && state.waiting == 0, "only the working glyph spins: {html}");
            }
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn phone_status_background_wording_matches_desktop_at_every_count() {
        let owner = Owner::new();
        owner.with(|| {
            for count in [1, 2, 12, 123, usize::MAX] {
                let words = crate::tasks::running_line(count, 0);
                let html = phone_status_row(
                    PhoneStatusState { working: true, background: count, ..Default::default() },
                    Callback::new(|_| {}),
                    Signal::derive(String::new),
                    Signal::derive(|| None),
                )
                .to_html();
                assert!(html.contains(&format!("<span class=\"truncate\">{words}</span>")), "{html}");
                assert!(html.contains(&format!("aria-label=\"Working…. {words}. Open session status details\"")), "{html}");
                assert!(
                    html.contains("flex min-w-0 flex-1 items-center gap-2") && html.contains("leading-4") && !html.contains("flex-col"),
                    "two labels share one line inside the same 44px row: {html}"
                );
                assert!(!html.contains("running"), "{html}");
            }
        });
    }

    #[test]
    fn viewport_portals_escape_tiles_and_keep_their_own_typography() {
        let source = include_str!("session.rs");
        let picker = source
            .split("// The desktop tile clips its transcript, not")
            .nth(1)
            .unwrap()
            .split("</crate::workspace::ComposerPopover>")
            .next()
            .unwrap();
        let class = picker.split("class=\"").nth(1).unwrap().split('"').next().unwrap();
        assert!(class.split_whitespace().any(|c| c == "text-xs"), "desktop picker keeps the toolbar text size");
        let shared = include_str!("workspace.rs").split("fn ComposerPopover(").nth(1).unwrap().split("\n#[component]").next().unwrap();
        assert!(shared.contains("<leptos::portal::Portal>"));
        for token in ["text-zinc-700", "dark:text-zinc-200"] {
            assert!(shared.contains(token), "shared portal cannot inherit {token} from the composer toolbar");
        }
        let sheet = source.split("fn BottomSheet(").nth(1).unwrap().split("/// Where a subagent sits").next().unwrap();
        assert!(sheet.contains("bg-white text-sm shadow-xl"), "the phone sheet keeps its independent, larger text size");

        // The shared preview must escape once for *all* callers, not merely
        // for the composer path which happens to work at rest. Transcript
        // rows use content-visibility and tile motion creates containing blocks.
        let image = source.split("pub(crate) fn FullImage(").nth(1).unwrap().split("/// An image sent in the transcript").next().unwrap();
        let portal = image.find("<leptos::portal::Portal>").expect("FullImage owns the viewport escape");
        let fixed = image.find("class=\"fixed inset-0").unwrap();
        assert!(portal < fixed && image[fixed..].contains("</leptos::portal::Portal>"), "the complete scrim and content share one portal");
        assert!(image.contains("p-4 text-sm text-zinc-100"), "a portal cannot inherit the tile's typography");
        let actions = source.split("const FULL_BUTTON: &str =").nth(1).unwrap().split(';').next().unwrap();
        assert!(actions.split_whitespace().any(|c| c == "text-xs"), "image actions keep their own compact size");
        assert!(image.contains("role=\"dialog\" aria-modal=\"true\""));
        assert!(image.contains("return_to") && image.contains("is_connected()"), "dismissal restores a surviving opener or composer input");
        let product = source.split("#[cfg(test)]").next().unwrap();
        assert_eq!(product.matches("<FullImage ").count(), 2, "transcript and composer use the shared escaped preview");
        assert_eq!(
            include_str!("docs.rs").split("#[cfg(test)]").next().unwrap().matches("<crate::session::FullImage ").count(),
            1,
            "document images/drawings use that same preview"
        );

        // Audited viewport overlays: the escape belongs to the primitive,
        // so new tile callers cannot silently reintroduce clipping. Absolute
        // tile-local menus and responsive inline panels are not viewport modals.
        for (file, name) in [
            (source, "SessionPopover"),
            (source, "PhoneStatusDetails"),
            (include_str!("workspace.rs"), "Popover"),
            (include_str!("sessions.rs"), "RailCard"),
            (include_str!("util.rs"), "Menu"),
            (include_str!("people.rs"), "Person"),
            (include_str!("details.rs"), "SessionDetails"),
            (include_str!("files.rs"), "FolderPicker"),
            (include_str!("files.rs"), "FilePicker"),
            (include_str!("fleet.rs"), "AddWorker"),
        ] {
            let signature = format!("fn {name}(");
            let body = file.split(&signature).nth(1).unwrap().split("\n#[component]").next().unwrap();
            let start = body.find("<leptos::portal::Portal>").unwrap_or_else(|| panic!("{name} needs a viewport portal"));
            let end = body.rfind("</leptos::portal::Portal>").unwrap();
            let mut fixed_layers = 0;
            for (at, _) in body.match_indices("class=") {
                let class = body[at..].split('"').nth(1).unwrap();
                if class.split_whitespace().any(|token| token == "fixed") {
                    fixed_layers += 1;
                    assert!(start < at && at < end, "{name}'s fixed layers must stay inside its portal");
                }
            }
            assert!(fixed_layers > 0, "the {name} guard must inspect actual viewport-fixed markup");
        }
        // Comment sheets are intentionally tile-local, including their scrim:
        // narrow desktop tiles are not phones filling the whole workspace.
        let comments = include_str!("docs.rs").split("fn Sheet(").nth(1).unwrap().split("\n#[component]").next().unwrap();
        assert!(comments.contains("root.closest(\"[data-tile-surface]\")"));
        assert!(comments.contains("if mount.is_some() { \"absolute\" } else { \"fixed\" }"));
        assert!(comments.contains("<leptos::portal::Portal mount=mount>"));
        assert!(comments.contains("{position} inset-0 z-40") && comments.contains("{position} inset-x-0 bottom-0 z-50"));
        assert!(comments.contains("bg-white text-sm text-zinc-900") && comments.contains("dark:text-zinc-100"));
        let filters = include_str!("sessions.rs").split("fn Sheet(").nth(1).unwrap().split("\n#[component]").next().unwrap();
        assert!(filters.contains("root.closest(\"[data-tile-surface]\")"));
        assert!(filters.contains("if mount.is_some() { \"absolute\" } else { \"fixed\" }"));
        assert!(filters.contains("document().body().expect(\"body\").unchecked_into()"));
        assert!(filters.contains("<leptos::portal::Portal mount=mount>"));
        assert!(
            filters.contains("c6-session-filter-scrim {position} inset-0 z-40")
                && filters.contains("{keyboard} {position} inset-x-0 bottom-0 z-50")
        );
        assert!(
            filters.contains("if mount.is_some() { \"\" } else { \"phone-sheet\" }"),
            "only the viewport fallback needs its own keyboard inset"
        );
        assert!(filters.contains("max-h-[85%]") && filters.contains("min-h-0 flex-1 overflow-y-auto"));
        assert!(filters.contains("bg-white text-sm shadow-xl"));
        assert!(include_str!("workspace.rs").contains("data-tile-surface=\"\""));
        // BottomSheet deliberately leaves portal ownership at its retained
        // callsites (including Model); keep the SSR state/markup test below.
        let mut before = product;
        while let Some((prefix, rest)) = before.split_once("<BottomSheet ") {
            assert!(
                prefix.rsplit_once("<leptos::portal::Portal>").is_some_and(|(_, tail)| !tail.contains("</leptos::portal::Portal>")),
                "every BottomSheet callsite escapes the tile"
            );
            before = rest;
        }
    }

    #[test]
    fn session_popovers_retain_position_and_body_and_gate_interactivity_not_mounting() {
        let source = include_str!("session.rs");
        let popover = source.split("fn SessionPopover(").nth(1).unwrap().split("fn BottomSheet(").next().unwrap();
        assert!(popover.contains("let present = crate::util::presence(move || open.get())"));
        assert!(popover.contains("#[prop(default = Signal::derive(|| false))] keep: Signal<bool>"));
        assert!(popover.contains("<Show when=move || present.get() || keep.get()>"), "Outputs Back retains its hidden drill-in body");
        assert!(popover.contains("previous.copied().flatten()"), "closing keeps the exit anchored at the last position");
        assert!(popover.contains("c6-pop c6-presence phone-popover"));
        assert!(popover.contains("data-open=move || open.get().to_string() inert=move || !open.get()"));
        assert!(
            popover.contains("{children.with_value(|c| c())}"),
            "children must not be reconstructed on every open/close attribute update"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn shared_header_context_arc_is_neutral_at_every_usage_level() {
        use crate::session_ring::{AgentState, SessionRing};
        let owner = Owner::new();
        owner.with(|| {
            for state in [AgentState::Idle, AgentState::Working, AgentState::Waiting, AgentState::Failed] {
                for used in [None, Some(0), Some(25), Some(90), Some(137)] {
                    let html = untrack(|| view! { <SessionRing state=state context=used background=2_usize /> }.to_html());
                    let context = html.split("role=\"img\"").nth(1).unwrap().split("</svg>").next().unwrap();
                    assert!(context.contains("stroke-zinc-600 dark:stroke-zinc-300") || used.is_none(), "{html}");
                    assert!(context.contains("stroke-zinc-200 dark:stroke-zinc-700"), "{html}");
                    assert!(
                        !context.contains("blue") && !context.contains("amber") && !context.contains("animate"),
                        "context is not agent state: {html}"
                    );
                    assert!(html.contains("2 background tasks."), "{html}");
                }
            }
        });
    }

    #[test]
    fn phone_desktop_and_session_strip_share_one_ring_and_sheet_target() {
        let source = include_str!("session.rs");
        let controls = source.split("pub fn SessionControls(").nth(1).unwrap().split("pub(crate) const SESSION_SLOT").next().unwrap();
        let ring = controls.split("</button>").next().unwrap();
        assert_eq!(controls.matches("<crate::session_ring::SessionRing ").count(), 1);
        assert!(!ring.contains("<span"), "no separate responsive ring drawings");
        for expected in [
            "class=SESSION_SLOT",
            "chrome.toggle_glance",
            "chrome.ring_state()",
            "chrome.context_percent()",
            "phone_background_count(chrome)",
        ] {
            assert!(ring.contains(expected), "shared ring lost {expected}");
        }
        let strip = source.split("fn SessionStrip(").nth(1).unwrap().split("/// A session's").next().unwrap();
        assert!(strip.contains("<SessionControls chrome />"));
    }

    #[test]
    fn held_notices_stay_in_details_without_creating_a_quiet_status_row() {
        let source = include_str!("session.rs");
        let details = source.split("fn BackgroundWork(").nth(1).unwrap().split("/// Session chrome keeps").next().unwrap();
        assert!(details.contains("<WaitingNotices events=chrome.events now session_id=chrome.id.get_value()"));
        assert!(
            details.contains("chrome.recovery.with(|s| s.as_ref().is_some_and(|s| !s.automatic)) || chrome.loss.with(Option::is_some)")
        );
        assert!(details.contains("!chrome.notice_current.get()"), "disconnected and replaying feeds cannot promise an automatic wake");
        assert!(source.contains("blocked=notice_blocked"), "both mounts must withhold automatic claims during a live stop");
        assert!(!PhoneStatusState::default().visible(), "held notices are for the agent, not attention from you");
    }

    #[test]
    fn phone_status_is_outside_scrollbox_and_does_not_condition_the_composer() {
        let source = include_str!("session.rs");
        let view = source.split("// Measured: the glance").nth(1).unwrap().split("/// The transcript's reading column").next().unwrap();
        let scroll_end = view.find("</ScrollBox>").unwrap();
        let row = view.find("<PhoneStatus chrome").unwrap();
        let composer = view.find("<Composer id=").unwrap();
        assert!(scroll_end < row && row < composer);
        assert!(view[scroll_end..row].contains("hidden md:contents"), "no duplicate pinned child waiting row on phone");
        let conditional = source.split("fn phone_status_row").nth(1).unwrap().split("/// The most recent turn").next().unwrap();
        assert!(!conditional.contains("<Composer") && !conditional.contains("<Transcript"));
        assert!(source.contains("node_ref=row class=\"relative h-11 shrink-0 md:hidden\" data-phone-status-slot=\"true\""));
        let status = source.split("fn PhoneStatus(").nth(1).unwrap().split("/// A portal avoids").next().unwrap();
        assert!(!status.contains("style:height") && !status.contains("c6-rise"), "status changes never resize or translate the slot");
        assert!(status.contains("phone_status_row(state.get()"), "idle clears the left state immediately, without a retained working exit");
        assert!(!status.contains("set_scroll_top") && !status.contains("glide_to_end"), "one ScrollBox controller owns following");
        assert!(view.contains("<ScrollBox node_ref=scroller follow=stick"), "the shared controller must retain the reader's follow intent");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn retained_phone_sheet_serializes_open_state_and_disables_closed_tree() {
        let owner = Owner::new();
        owner.with(|| {
            let open = RwSignal::new(false);
            let html = view! { <BottomSheet open label="Catch up"><button>"Body"</button></BottomSheet> }.to_html();
            assert_eq!(html.matches("data-open=\"false\"").count(), 2, "CSS needs string states, not boolean custom attributes: {html}");
            assert_eq!(html.matches(" inert").count(), 2, "scrim and body immediately stop taking input: {html}");
            assert!(html.contains("c6-sheet c6-presence phone-sheet"), "retain keyboard viewport bounds: {html}");
            assert!(html.contains("aria-label=\"Catch up\""));
            assert!(html.contains("aria-label=\"Close\""), "other shared sheets retain their close icon: {html}");
            assert!(!html.contains("tabindex=") && !html.contains("data-pop="), "default sheets keep their existing focus markup: {html}");
            assert!(html.contains("Body"), "the exiting body remains mounted");
            open.set(true);
            let html = view! { <BottomSheet open><button>"Body"</button></BottomSheet> }.to_html();
            assert_eq!(html.matches("data-open=\"true\"").count(), 2);
            assert!(!html.contains(" inert"), "opening must not delay input: {html}");
            let html = view! { <BottomSheet open label="Model" close_icon=false><button>"Body"</button></BottomSheet> }.to_html();
            assert!(html.contains("aria-label=\"Close Model\""), "the native handle remains a named close action: {html}");
            assert!(!html.contains("aria-label=\"Close\""), "the model sheet has no redundant top X: {html}");
        });
    }

    #[test]
    fn last_turn_failure_clears_on_a_new_turn_or_success_and_keeps_details() {
        let started = |seq, turn| Event { seq, ts: 0, kind: EventKind::TurnStarted { turn, context_window: 0 } };
        let ended = |seq, turn, reason| Event { seq, ts: 0, kind: EventKind::TurnEnded { turn, reason, failure: None } };
        let mut events = vec![
            started(1, 1),
            Event { seq: 2, ts: 0, kind: EventKind::Error { message: "Model unavailable".into(), failure: None } },
            ended(3, 1, TurnEndReason::Error),
        ];
        assert_eq!(last_turn_failure(&events, None).as_deref(), Some("Model unavailable"));
        events.push(started(4, 2));
        assert_eq!(last_turn_failure(&events, Some(TurnEndReason::Error)), None);
        events.push(ended(5, 2, TurnEndReason::Completed));
        assert_eq!(last_turn_failure(&events, Some(TurnEndReason::Error)), None);
        events.push(started(6, 3));
        events.push(ended(7, 3, TurnEndReason::Error));
        assert_eq!(last_turn_failure(&events, None).as_deref(), Some("The last turn ended with an error."));
        events.push(ended(8, 3, TurnEndReason::Interrupted));
        assert_eq!(last_turn_failure(&events, None), None);
        assert_eq!(
            last_turn_failure(&[], Some(TurnEndReason::WorkerRestarted)).as_deref(),
            Some("The worker restarted during the last turn.")
        );
        assert_eq!(last_turn_failure(&[], Some(TurnEndReason::Completed)), None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn recorded_card_answers_keep_navigation_and_delegated_cards_keep_their_sender() {
        const ID: &str = "01a18f50-326a-7e26-9348-8ee7c41bb3bd";
        let owner = Owner::new();
        owner.with(|| {
            provide_context(crate::api::LiveFeed {
                workers: signal(Vec::new()).0,
                sessions: signal(Vec::new()).0,
                sessions_loaded: signal(false).0,
                resolved_sessions: RwSignal::new(Default::default()),
                connected: signal(false).0,
                doc: signal(None).0,
                marks: signal(c6_api::marks::Marks::new()).0,
                attention: signal(0).0,
            });
            for (origin, command, delegated_by, label) in [
                ("unknown", "card-answer", "", "Message · origin unknown"),
                ("task_card", "", "", "From a task card"),
                ("task_card_answer", "card-answer", "", "Answer to a task card"),
                ("unknown", "", "parent-call", "From the agent that started it"),
            ] {
                let e: Event = serde_json::from_value(serde_json::json!({
                    "seq": 17, "ts": 1234, "type": "user", "command_id": "answer-17",
                    "origin": {"kind": origin}, "command": command, "delegated_by": delegated_by,
                    "text": format!("Start session: **Cleanup** <script>alert(1)</script>\nStarted session:{ID}.")
                }))
                .unwrap();
                assert!(!person_bubble(&e.kind), "recorded external input uses the sender renderer");
                assert_eq!(own_message(&e.kind), delegated_by.is_empty(), "unknown alone cannot bar Rewind");
                let html = sender_message("s1", &e).to_html();
                assert!(html.contains("c6-message-card") && html.contains(label), "{html}");
                assert!(!html.contains("rounded-br-sm"), "not the user's bubble: {html}");
                assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "HTML is escaped: {html}");
                if command == "card-answer" {
                    assert!(html.contains(&format!("href=\"/sessions/{ID}\"")), "card answer still links the session: {html}");
                    assert!(html.contains(&format!("data-ref=\"session:{ID}\"")), "{html}");
                    assert!(!html.contains("Show the full message"), "don't split a generated mention: {html}");
                }
            }
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn card_button_answer_renders_as_your_right_aligned_message() {
        let owner = Owner::new();
        owner.with(|| {
            let e: Event = serde_json::from_value(serde_json::json!({
                "seq": 17, "ts": 1234, "type": "user", "command_id": "answer-17",
                "command": "card-answer", "text": "Not now: task card #185 \"Cleanup\"."
            }))
            .unwrap();
            let html = user_message("s1", &e).to_html();
            assert!(html.contains("items-end"), "right aligned like your other messages: {html}");
            assert!(html.contains("rounded-br-sm") && html.contains("bg-zinc-200"), "the normal user bubble: {html}");
            assert!(html.contains("Not now: task card #185 \"Cleanup\"."), "the exact message: {html}");
            assert!(
                !html.contains("<details") && !html.contains("the agent was told") && !html.contains("system note"),
                "no separate note label: {html}"
            );
            assert!(can_anchor(&e.kind), "a card answer is real user input in model history");
            assert!(waiting_notices(&[e], 1234 + NOTICE_GRACE_MS).is_empty(), "not a held-notice pill");
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn card_answer_links_its_session_but_ordinary_user_text_stays_plain() {
        const ID: &str = "01a18f50-326a-7e26-9348-8ee7c41bb3bd";
        let owner = Owner::new();
        owner.with(|| {
            let text = format!("Start session: **Cleanup** <script>alert(1)</script>\nStarted session:{ID}.");
            for command in ["card-answer", ""] {
                let e: Event = serde_json::from_value(serde_json::json!({
                    "seq": 17, "ts": 1234, "type": "user", "command_id": "answer-17",
                    "command": command, "text": text
                }))
                .unwrap();
                let html = user_message("s1", &e).to_html();
                assert!(html.contains("items-end") && html.contains("rounded-br-sm"), "the user bubble: {html}");
                assert!(html.contains("**Cleanup**"), "no Markdown interpretation: {html}");
                assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "HTML stays escaped: {html}");
                if command == "card-answer" {
                    assert!(html.contains(&format!("href=\"/sessions/{ID}\"")), "a real session link: {html}");
                    assert!(html.contains(&format!("data-ref=\"session:{ID}\"")), "the usual clickable/hoverable mention: {html}");
                    assert!(html.contains("class=\"c6-mention\""), "the usual mention styling: {html}");
                    assert!(html.contains("c6-mention-dot"), "keep the session's mark: {html}");
                } else {
                    assert!(html.contains(&format!("session:{ID}")), "ordinary user text is unchanged: {html}");
                    assert!(!html.contains("<a ") && !html.contains("data-ref="), "no links in ordinary user text: {html}");
                }
            }
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn thinking_is_expanded_by_default_and_absent_when_hidden() {
        let owner = Owner::new();
        owner.with(|| {
            let render = |show| {
                view! {
                    <Thinking text="Reasoning, not a status update".to_owned() show=Signal::stored(show) />
                }
                .to_html()
            };
            assert!(c6_api::TranscriptSettings::default().show_thinking, "shown unless hidden");
            let hidden = render(false);
            assert!(!hidden.contains("Reasoning"), "hidden thinking must not enter the DOM: {hidden}");
            assert!(!hidden.contains("<details"), "no empty thinking box: {hidden}");
            assert!(!hidden.contains("<summary"), "no folded label: {hidden}");
            let shown = render(true);
            assert!(shown.contains("Reasoning, not a status update"), "{shown}");
            assert!(shown.contains(">Thinking</summary>"), "{shown}");
            let bold = view! { <Thinking text="**Preparing process flag extract**".to_owned() show=Signal::stored(true) /> }.to_html();
            let body = bold.split("<div class=\"md").nth(1).unwrap();
            assert!(
                body.contains("<strong>Preparing process flag extract</strong>") && !body.contains("**"),
                "thinking renders its Markdown: {bold}"
            );
            assert_eq!(crate::components::copied_text(&bold, "Copy thinking as Markdown"), "**Preparing process flag extract**");
            let details = shown.split('>').find(|s| s.contains("<details")).unwrap();
            assert!(details.contains(" open"), "thinking starts expanded: {shown}");
        });
    }

    #[test]
    fn thinking_only_events_hide_without_hiding_tools_text_or_interruption() {
        let thinking = ContentBlock::Thinking { text: "Reasoning".into() };
        let event = |blocks, stop_reason: &str| EventKind::Assistant { turn: 1, blocks, stop_reason: stop_reason.into() };
        assert!(thinking_only(&event(vec![thinking.clone()], "tool_use")), "no empty event or branching controls");
        assert!(!thinking_only(&event(vec![thinking.clone()], "interrupted")), "keep the interruption notice");
        assert!(
            !thinking_only(&event(vec![ContentBlock::Narration { text: "Visible summary".into() }], "tool_use")),
            "summarized updates remain visible when thinking is hidden"
        );
        assert!(
            !thinking_only(&event(
                vec![thinking.clone(), ContentBlock::Text { text: "Status update".into(), citations: vec![] }],
                "end_turn"
            )),
            "keep ordinary text"
        );
        assert!(
            !thinking_only(&event(
                vec![thinking, ContentBlock::ToolUse { id: "t1".into(), name: "bash".into(), input_json: "{}".into() }],
                "tool_use"
            )),
            "a reasoning-plus-tools turn still shows its tool cards"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn summarized_updates_are_quiet_labeled_items_independent_of_thinking() {
        let owner = Owner::new();
        owner.with(|| {
            for show in [false, true] {
                let html = view! {
                    <SummarizedUpdate text="**Checking the setting** before continuing.".to_owned() />
                    <SummarizedUpdate text="Second, separate summary.".to_owned() />
                    <Thinking text="Private reasoning".to_owned() show=Signal::stored(show) />
                }
                .to_html();
                assert_eq!(html.matches("data-summarized-update").count(), 2, "keep per-item boundaries: {html}");
                assert_eq!(html.matches(">Summarized update</span>").count(), 2, "{html}");
                assert!(html.contains("<strong>Checking the setting</strong>"), "summaries keep Markdown: {html}");
                assert!(html.contains("Second, separate summary."), "{html}");
                assert!(html.contains("text-xs text-muted"), "summary is quiet, not ordinary reply styling: {html}");
                assert_eq!(html.contains("Private reasoning"), show, "only reasoning follows Show thinking: {html}");
                assert!(!html.contains("Ask for the full text"), "future actions are not implemented: {html}");
            }
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn subagent_statuses_and_template_names_keep_their_icons() {
        for (running, end, text) in [
            (true, None, "running"),
            (false, Some(TurnEndReason::Completed), "done"),
            (false, Some(TurnEndReason::Interrupted), "interrupted"),
            (false, Some(TurnEndReason::WorkerRestarted), "lost"),
            (false, Some(TurnEndReason::Error), "failed"),
            (false, None, "starting"),
        ] {
            let html = subagent_state(running, end).0.to_html();
            assert!(html.contains("<svg"), "{text} lost its icon: {html}");
            assert!(html.contains(text), "{html}");
            crate::icons::tests::assert_no_icon_glyphs(&html);
        }
        let mut s = session(W, false);
        s.remote_template = "review".into();
        let html = subagent_name(&s).unwrap().to_html();
        assert!(html.contains("<svg"), "template lost its icon: {html}");
        assert!(html.contains("review"), "{html}");
    }

    #[test]
    fn subagent_waits_for_the_latest_unfinished_background_task() {
        let task = |seq, task_id, description, state, notify| {
            logged(
                seq,
                serde_json::json!({
                    "type": "background_task", "task_id": task_id, "kind": "shell",
                    "description": description, "state": state, "notify": notify
                }),
            )
        };
        let events = [
            task(1, "tests", "tests", "started", true),
            task(2, "build", "build", "started", true),
            task(3, "watch", "watcher", "started", false),
            task(4, "build", "build", "finished", true),
        ];
        assert_eq!(subagent_background_wait(false, 1, &events).as_deref(), Some("Waiting on tests"));
        assert_eq!(subagent_background_wait(false, 1, &[]).as_deref(), Some("Waiting on background work"));
        assert_eq!(subagent_background_wait(false, 0, &events[1..]), None);
        assert_eq!(subagent_background_wait(true, 1, &events), None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn subagent_strip_shows_only_the_latest_effective_progress_per_child() {
        let queued = |seq, child, status, markdown, reason| {
            logged(
                seq,
                serde_json::json!({
                    "type": "notice_queued", "command_id": format!("report-{seq}"), "text": "not the strip text", "reason": reason,
                    "task_notice": {"kind": "subagent", "session_id": child, "status": status, "markdown": markdown}
                }),
            )
        };
        let events = [
            queued(1, "a", "progress", "Retired update", "paused: limit"),
            queued(2, "b", "progress", "\nChecking output\nMore detail", "waiting for group steps"),
            queued(3, "a", "progress", "", ""),
            queued(4, "b", "completed", "Final report", ""),
            queued(5, "b", "progress", "Rewound update", ""),
            logged(6, serde_json::json!({"type": "rewound", "to_seq": 5, "restored_files": false})),
        ];
        let progress = latest_subagent_progress(&events);
        let a = subagent_progress_badge(progress["a"].clone()).to_html();
        let b = subagent_progress_badge(progress["b"].clone()).to_html();
        assert!(a.contains(">Progress reported</span>"), "{a}");
        assert!(!a.contains("Retired update"), "{a}");
        assert!(b.contains(">Progress: Checking output</span>") && b.contains("More detail"), "{b}");
        assert!(!b.contains("Final report") && !b.contains("Rewound update") && !b.contains("not the strip text"), "{b}");
    }

    #[test]
    fn quiet_progress_is_not_a_held_notice_even_with_legacy_reasons() {
        let events = [
            "",
            "paused: limit",
            "collecting reports for delivery",
            "waiting for group steps",
            "quiet progress; included with the next natural turn",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, reason)| {
            let i = i as u64 + 1;
            logged(
                i,
                serde_json::json!({
                    "type": "notice_queued", "command_id": format!("progress-{i}"), "text": if i.is_multiple_of(2) { "Progress" } else { "" },
                    "reason": reason, "hold": c6_api::NoticeHoldReason::parse(reason),
                    "task_notice": {"kind": "subagent", "status": "progress"}
                }),
            )
        })
        .collect::<Vec<_>>();
        assert!(waiting_notices(&events, 20_000 + NOTICE_GRACE_MS).is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn thinking_preference_remount_preserves_matching_details_and_body_state() {
        let owner = Owner::new();
        owner.with(|| {
            let show = RwSignal::new(true);
            let open = RwSignal::new(true);
            let render = || thinking_view(Signal::derive(|| "private reasoning".to_owned()), show.into(), open).to_html();
            assert!(render().contains("private reasoning"));
            open.set(false);
            let collapsed = render();
            assert!(!collapsed.contains("private reasoning"));
            show.set(false);
            assert!(!render().contains("<details"));
            show.set(true);
            let remounted = render();
            assert!(remounted.contains("<details"), "the preference shows its summary again: {remounted}");
            assert!(
                !remounted.split('>').find(|s| s.contains("<details")).unwrap().contains(" open"),
                "a collapsed box remounts collapsed: {remounted}"
            );
            assert!(!remounted.contains("private reasoning"), "its closed body remains lazy");
            open.set(true);
            assert!(render().contains("private reasoning"), "opening restores the body");
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn collapsed_tool_body_does_not_read_or_render_output() {
        let owner = Owner::new();
        owner.with(|| {
            let open = RwSignal::new(false);
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let output_reads = reads.clone();
            let result = Signal::derive(move || {
                output_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(ToolResultView {
                    output: "private output".into(),
                    is_error: false,
                    truncated: false,
                    duration_ms: 10,
                    images: Vec::new(),
                })
            });
            let render = || {
                view! {
                <ToolBody open plan=None kind="write".into() input=serde_json::json!({"content": "private input"}) result live_output=Signal::derive(|| None) />
                }
                .to_html()
            };
            let closed = render();
            assert!(!closed.contains("private") && !closed.contains("<pre"), "closed bodies are absent: {closed}");
            assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 0, "closed bodies must not even read output");
            open.set(true);
            let expanded = render();
            assert!(expanded.contains("private input") && expanded.contains("private output"), "opening mounts the body: {expanded}");
            assert!(expanded.contains("h-48 overflow-auto"), "the output is bounded on its first visible frame: {expanded}");
            open.set(false);
            let before = reads.load(std::sync::atomic::Ordering::Relaxed);
            assert!(!render().contains("<pre"));
            assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), before, "closing suspends output work again");
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn tool_output_keeps_one_bounded_area_before_and_after_the_result() {
        let owner = Owner::new();
        owner.with(|| {
            let result = RwSignal::new(None::<ToolResultView>);
            let live_output = RwSignal::new(None::<String>);
            let render = || view! { <ToolOutput result=result.into() live_output=live_output.into() /> }.to_html();
            let success =
                ToolResultView { output: "Build finished".into(), is_error: false, truncated: false, duration_ms: 100, images: Vec::new() };
            // Drive the same signals that switch live to final output in a
            // mounted card; rendering a native view consumes it each time.
            let pending = render();
            live_output.set(Some("Building…".into()));
            let live = render();
            live_output.set(Some("stale live output".into()));
            result.set(Some(success.clone()));
            let finished = render();
            live_output.set(None);
            result.set(Some(ToolResultView {
                output: "Build failed".into(),
                is_error: true,
                truncated: true,
                images: vec!["/image.png".into()],
                ..success
            }));
            let error = render();
            for html in [&pending, &live, &finished, &error] {
                assert!(html.starts_with("<div class=\"h-48 overflow-auto"), "one fixed output area from its first frame: {html}");
                assert_eq!(html.matches("<pre").count(), 1, "never add a second live-output box: {html}");
                assert!(!html.contains("<details"), "the output cannot change its parent's open state: {html}");
            }
            assert!(pending.contains("Waiting for output…"), "{pending}");
            assert!(live.contains("Building…"), "{live}");
            assert!(finished.contains("Build finished") && !finished.contains("stale live output"), "{finished}");
            assert!(error.contains("Build failed") && error.contains("text-red-700"), "{error}");
            assert!(error.contains("Output was truncated for the model."), "{error}");
            assert!(error.contains("<img") && error.contains("/image.png"), "keep the model's images: {error}");
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn machine_reclaim_notice_only_renders_the_summary() {
        let owner = Owner::new();
        owner.with(|| {
            let html = machine_reclaim_line("cleanup requested: about 3 GB on fixture\n\nInternal cleanup prompt").to_html();
            assert!(html.contains("cleanup requested: about 3 GB on fixture"));
            assert!(html.contains("Copy notice"));
            assert!(!html.contains("Internal cleanup prompt"), "the prompt must not appear even in the copy control");
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn rendered_session_chrome_keeps_drawn_icons_not_emoji() {
        use crate::icons::tests::assert_no_icon_glyphs;
        let owner = Owner::new();
        owner.with(|| {
            provide_context(api::LiveFeed {
                workers: signal(Vec::new()).0,
                sessions: signal(Vec::new()).0,
                sessions_loaded: signal(false).0,
                resolved_sessions: RwSignal::new(Default::default()),
                connected: signal(false).0,
                doc: signal(None).0,
                marks: signal(Default::default()).0,
                attention: signal(0).0,
            });
            // Content deliberately has no emoji: this checks carbon6's
            // markup, not a user's text, filename or an agent's reply.
            let fixtures = [
                notice_line("Build finished", "Ready", "high").to_html(),
                notice_line("Build finished", "", "normal").to_html(),
                memory_line("remember", "n1", "", "Use this branch").to_html(),
                memory_line("forget", "n1", "", "").to_html(),
                transcript_file("/notes.txt".into(), "notes.txt".into(), "text/plain · 42 bytes".into()).to_html(),
                crate::outputs::published_line("s1", 1, "report.txt", "Report", "text/plain", 42).to_html(),
                view! { <ApprovalCard session="s1".into() call_id="a1".into() tool="bash".into() input="echo ready".into() policy="ask".into() message="Review".into() open=Signal::derive(|| true) /> }.to_html(),
                view! { <QuestionCard session="s1".into() call_id="q1".into() title="Which branch?".into() fields=Vec::new() open=Signal::derive(|| true) /> }.to_html(),
            ];
            for html in fixtures {
                assert!(!html.is_empty(), "empty fixture");
                assert!(html.contains("<svg"), "keep the icon: {html}");
                assert_no_icon_glyphs(&html);
            }
            let card = SecretCard { call_id: "secret1".into(), title: "Token".into(), value: "sample".into(), note: "Copy now".into() };
            let html = view! { <SecretCardView card on_dismiss=Callback::new(|_: String| {}) /> }.to_html();
            assert!(html.contains("<svg"), "the key must be drawn: {html}");
            assert_no_icon_glyphs(&html);
        });
    }

    #[test]
    fn what_waits_on_you_includes_decisions_cards_and_subagents_outside_the_loaded_log() {
        let approval = |seq: u64, call: &str, state: &str| Event {
            seq,
            ts: 0,
            kind: EventKind::Approval {
                call_id: call.into(),
                state: state.into(),
                tool: "bash".into(),
                input: r#"{"command":"cargo publish\n--dry-run"}"#.into(),
                policy: "ask".into(),
                message: String::new(),
            },
        };
        let question = |seq: u64, call: &str, state: &str| Event {
            seq,
            ts: 0,
            kind: EventKind::Question {
                call_id: call.into(),
                title: "Which branch?".into(),
                fields: Vec::new(),
                state: state.into(),
                answer: serde_json::Value::Null,
            },
        };
        let evs = [
            approval(1, "a1", "requested"),
            question(2, "q1", "asked"),
            approval(3, "a2", "requested"),
            approval(4, "a2", "allowed"),
            question(5, "q2", "asked"),
            question(6, "q2", "answered"),
        ];
        let item = |kind: &str, session: &str, call: Option<&str>, decision: i64| c6_api::AttentionItem {
            kind: kind.into(),
            title: "Choose a branch".into(),
            detail: "Nested agent".into(),
            session_id: Some(session.into()),
            call_id: call.map(str::to_owned),
            decision_id: Some(decision),
            ..Default::default()
        };
        let items = [
            item("approval", "parent", Some("a1"), 1),
            item("question", "parent", Some("q1"), 2),
            item("decision", "parent", None, 3),
            item("task", "parent", None, 4),
            item("approval", "nested", Some("a3"), 5),
            item("question", "nested", Some("q3"), 6),
        ];
        let w = waiting_on_you("parent", &evs, &items);
        assert_eq!(w.len(), 6);
        assert_eq!(w[0].target, WaitingTarget::Call { session: "parent".into(), call: "a1".into(), seq: Some(1) });
        assert_eq!(w[1].target, WaitingTarget::Call { session: "parent".into(), call: "q1".into(), seq: Some(2) });
        assert_eq!(w[2].target, WaitingTarget::Decision(3));
        assert_eq!(w[3].target, WaitingTarget::Decision(4));
        assert_eq!(w[4].target, WaitingTarget::Call { session: "nested".into(), call: "a3".into(), seq: None });
        assert!(w[5].what.contains("Nested agent"));
        // Answered cards don't survive just because their old log is loaded.
        assert!(waiting_on_you("parent", &evs, &[]).is_empty());
        // An approval outside the event window still has an answerable target.
        assert_eq!(
            waiting_on_you("parent", &[], &items)[0].target,
            WaitingTarget::Call { session: "parent".into(), call: "a1".into(), seq: None }
        );
    }

    /// Text streamed for a turn the log says ended is already in its
    /// messages: shown again, it doubles the reply, then stands in for the
    /// next turn's until that one's first message arrives.
    #[test]
    fn late_text_for_an_ended_turn_is_not_shown() {
        let l = Logged { ended: 3, ..Default::default() };
        assert!(l.has(3, 0), "its turn ended");
        assert!(l.has(2, 0), "an earlier turn");
        assert!(!l.has(4, 0), "the turn running now");
        assert!(!Logged::default().has(1, 0), "no turn has ended yet");
        assert!(!l.has(0, 0), "a stream that names no turn is shown");
    }

    #[test]
    fn trimming_keeps_totals_and_latest_task_states_but_not_every_old_record() {
        let usage = |seq| {
            logged(
                seq,
                serde_json::json!({"type": "usage", "model": "m", "keep_warm": false, "input_tokens": 10, "output_tokens": 1,
                "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0, "context_window": 100}),
            )
        };
        let task = |seq, state: &str| {
            logged(
                seq,
                serde_json::json!({"type": "background_task", "task_id": "bg1", "kind": "shell", "description": "t", "state": state}),
            )
        };
        let turn = |seq, ty: &str| logged(seq, serde_json::json!({"type": ty, "turn": seq, "reason": "completed", "context_window": 100}));
        let mut evs = vec![
            turn(1, "turn_started"),
            usage(2),
            task(3, "started"),
            reply(4, "old"),
            usage(5),
            task(6, "finished"),
            turn(7, "turn_ended"),
            turn(8, "turn_started"),
            reply(9, "kept"),
        ];
        let all = UsageStats::from_events(&evs).total;
        let folded = compact_before(&mut evs, 9);
        assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), [5, 6, 7, 8, 9], "latest of each, not the old reply");
        let mut kept = UsageStats::from_events(&evs).total;
        kept.merge(&folded);
        assert_eq!(kept, all, "totals survive trimming");
    }

    #[test]
    fn fetched_pages_skip_events_present_and_model_calls_already_counted() {
        let usage = |seq| {
            logged(
                seq,
                serde_json::json!({"type": "usage", "model": "m", "keep_warm": false, "input_tokens": 10, "output_tokens": 1,
                "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0, "context_window": 100}),
            )
        };
        let mut evs = vec![reply(5, "kept"), reply(9, "end")];
        merge_page(&mut evs, vec![usage(3), reply(5, "again"), usage(7), reply(8, "new")], 4);
        assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), [5, 7, 8, 9], "usage 3 is counted already; 5 was here");
        // Compacting a range leaves what's outside it alone.
        let task = |seq| {
            logged(
                seq,
                serde_json::json!({"type": "background_task", "task_id": "bg", "kind": "shell", "description": "t", "state": "started"}),
            )
        };
        let mut evs = vec![task(1), task(2), reply(3, "x"), task(4), task(5)];
        compact_range(&mut evs, 4, u64::MAX);
        assert_eq!(evs.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3, 5]);
    }

    #[test]
    fn a_long_turn_still_has_window_bounds() {
        let tool = |seq| {
            logged(
                seq,
                serde_json::json!({"type": "tool_result", "call_id": "c", "tool": "shell", "output": "", "is_error": false,
            "truncated": false, "duration_ms": 0, "images": 0}),
            )
        };
        let evs: Vec<_> = (1..=2000).map(|seq| if seq % 5 == 0 { reply(seq, "step") } else { tool(seq) }).collect();
        let to = bound(&evs, 100).expect("an assistant message bounds the next page without any message of yours");
        assert!((100 + TAIL..=100 + TAIL + 5).contains(&to), "{to}");
        assert!(boundary(&evs[to as usize - 1].kind));
    }

    fn logged(seq: u64, kind: serde_json::Value) -> Event {
        let mut e = kind;
        e["seq"] = seq.into();
        e["ts"] = 0.into();
        serde_json::from_value(e).unwrap()
    }

    fn reply(seq: u64, text: &str) -> Event {
        logged(
            seq,
            serde_json::json!({"type": "assistant", "turn": 3, "blocks": [{"type": "text", "text": text}], "stop_reason": "end_turn"}),
        )
    }

    fn result(seq: u64, call_id: &str) -> Event {
        logged(
            seq,
            serde_json::json!({"type": "tool_result", "call_id": call_id, "tool": "Bash", "output": "", "is_error": false, "truncated": false, "duration_ms": 0}),
        )
    }

    fn text(seq: u64, text: &str) -> StreamMsg {
        StreamMsg::Text { turn: 3, text: text.into(), seq }
    }

    /// Opened (or caught up) while a turn runs: the head sends the log, which
    /// already has a reply, then what streamed live meanwhile, that reply's
    /// text too. Its turn is still running, so only where the text streamed
    /// in the log tells it is in that reply; the reply is drawn once.
    #[test]
    fn text_a_reply_in_the_log_already_has_is_not_shown_again() {
        let (mut l, mut s) = (Logged::default(), Streaming::default());
        // Replayed: the turn's start, a tool's result, then the reply (seq 12).
        for e in
            [logged(10, serde_json::json!({"type": "turn_started", "turn": 3})), result(11, "c"), reply(12, "Now the catch-up preview.")]
        {
            l.note(&e);
        }
        // Then, live, the text that reply streamed (the log was at 12).
        l.stream(&mut s, text(12, "Now the catch-up "));
        l.stream(&mut s, text(12, "preview."));
        assert_eq!(s.text, "", "the reply is in the log: not drawn twice");
        // The next reply streams from 13 on: shown.
        l.stream(&mut s, text(13, "Next"));
        assert_eq!(s.text, "Next");
    }

    /// Live, in order: a reply clears what it streamed, and text for it that
    /// still comes after it is dropped, not the next reply's.
    #[test]
    fn a_reply_settles_what_streamed_before_it() {
        let (mut l, mut s) = (Logged::default(), Streaming::default());
        l.stream(&mut s, text(12, "Hello"));
        assert_eq!(s.text, "Hello");
        l.event(&mut s, &reply(12, "Hello there."));
        assert_eq!(s.text, "");
        l.stream(&mut s, text(12, " there."));
        assert_eq!(s.text, "", "late text for the reply drawn above");
        // A tool's result or a usage report in between settles nothing.
        l.event(&mut s, &result(13, "c"));
        l.stream(&mut s, text(14, "Then"));
        assert_eq!(s.text, "Then");
        l.stream(&mut s, StreamMsg::Text { turn: 0, text: ".".into(), seq: 0 });
        assert_eq!(s.text, "Then.", "a stream that says nothing (an older worker) is shown");
    }

    fn call(id: &str, name: &str, args: &str, seq: u64) -> StreamMsg {
        StreamMsg::ToolCall { turn: 1, call_id: id.into(), name: name.into(), args: args.into(), seq }
    }

    /// A call shows as it is written, with what it is about once that is
    /// written; the reply that has it takes its place.
    #[test]
    fn a_call_shows_as_it_is_written_until_its_reply_is_in() {
        let (mut l, mut s) = (Logged::default(), Streaming::default());
        assert!(l.stream(&mut s, call("c", "Edit", "", 12)));
        assert_eq!(call_preview(&s.calls[0].2), "starting…");
        l.stream(&mut s, call("c", "", "{\"file_path\": \"src/ma", 12));
        assert_eq!(s.calls, vec![("c".to_owned(), "Edit".to_owned(), "{\"file_path\": \"src/ma".to_owned())]);
        assert_eq!(call_preview(&s.calls[0].2), "src/ma");
        l.event(&mut s, &reply(12, "Editing."));
        assert!(s.calls.is_empty());
        assert!(!l.stream(&mut s, call("c", "", "in.rs\"}", 12)), "late pieces for the reply drawn above");
        assert_eq!(call_preview("{\"old_string\":\"abc"), "writing… 18 characters");
        assert_eq!(call_preview("{\"command\":\"cargo test\\n -q\"}"), "cargo test  -q");
    }

    #[test]
    fn stop_says_how_many_background_agents_it_stops() {
        assert_eq!(stop_question(1), "This also stops 1 background agent. Stop anyway?");
        assert_eq!(stop_question(3), "This also stops 3 background agents. Stop anyway?");
    }

    fn output(call_id: &str, text: &str) -> StreamMsg {
        StreamMsg::ToolOutput { call_id: call_id.into(), text: text.into() }
    }

    /// A call's output streamed live is dropped once its result is in,
    /// replayed (catching up, the result comes before the output that was
    /// live meanwhile) or live; another call's still shows.
    #[test]
    fn output_of_a_call_whose_result_is_in_is_not_kept() {
        let (mut l, mut s) = (Logged::default(), Streaming::default());
        l.note(&result(11, "c"));
        assert!(!l.stream(&mut s, output("c", "building…")), "its result was replayed");
        assert!(l.stream(&mut s, output("d", "running")));
        l.event(&mut s, &result(12, "d"));
        assert!(!l.stream(&mut s, output("d", " more")), "its result came live");
        assert!(s.tool_output.is_empty(), "{:?}", s.tool_output);
        assert!(l.stream(&mut s, output("e", "next")));
        assert_eq!(s.tool_output.get("e").map(String::as_str), Some("next"));
    }

    fn file(name: &str, mb: usize) -> c6_api::AttachmentUpload {
        c6_api::AttachmentUpload { name: name.into(), mime: "image/png".into(), data: "A".repeat(mb * 1024 * 1024 / 3 * 4) }
    }

    #[test]
    fn a_session_message_leads_with_its_first_line() {
        assert_eq!(subject_of("Ready to merge.\nDetails here."), ("Ready to merge.".into(), Some("Details here.".into())));
        assert_eq!(subject_of("Short."), ("Short.".into(), None));
        let long = format!("{} Then more words follow here.", "A first sentence that runs on. ".repeat(6));
        let (lead, rest) = subject_of(&long);
        assert!(lead.ends_with('.') && lead.chars().count() <= 160, "{lead}");
        assert!(rest.is_some_and(|r| r.contains("more words")));
    }

    #[test]
    fn an_app_call_reads_as_what_it_does() {
        assert_eq!(summarize("app_call", &serde_json::json!({})), "list the app operations it can call");
        let add = serde_json::json!({"instance": "crm", "operation": "add", "input": {"name": "Barbara"}});
        assert_eq!(summarize("mcp__carbon6__AppCall", &add), "run crm.add (name: Barbara)");
    }

    #[test]
    fn a_file_over_10_mb_or_a_message_over_20_mb_is_refused_with_its_size() {
        assert_eq!(too_large(&[], &[file("small.png", 3)]), None);
        assert!(too_large(&[], &[file("big.png", 11)]).is_some_and(|e| e.contains("big.png") && e.contains("10 MB a file")));
        assert!(too_large(&[file("a.png", 9), file("b.png", 9)], &[file("c.png", 9)]).is_some_and(|e| e.contains("20 MB in all")));
        let mut exact = file("exact.bin", 10);
        exact.mime = "application/octet-stream".into();
        exact.data.push_str("AA=="); // 10 MiB is one byte over a multiple of three.
        assert_eq!(too_large(&[exact.clone()], &[exact]), None);
    }

    #[test]
    fn arbitrary_files_show_their_name_media_type_and_size_in_the_transcript() {
        for (name, mime) in [("Résumé.pdf", "application/pdf"), ("diagram.svg", "image/svg+xml"), ("camera.heic", "image/heic")] {
            let html =
                user_attachments("session", 42, &[c6_api::AttachmentInfo { name: name.into(), mime: mime.into(), size: 1234 }]).to_html();
            for expected in ["/attachments/42/0", name, mime, "1234 bytes"] {
                assert!(html.contains(expected), "missing {expected}: {html}");
            }
            assert!(html.contains(&format!("aria-label=\"{name}\"")), "filename names the link: {html}");
            assert!(html.contains(&format!("aria-description=\"{mime} · 1234 bytes\"")), "metadata describes the link: {html}");
            assert!(!html.contains("<img"), "unsupported preview should use a file chip: {html}");
            assert_eq!(crate::components::copied_text(&html, "Copy attachment link"), "/api/v1/sessions/session/attachments/42/0");
        }
    }

    /// A notice is waiting until a turn takes it.
    #[test]
    fn notices_wait_until_a_turn_takes_them() {
        let ev = |seq, ts, kind| Event { seq, ts, kind };
        let queued = |id: &str, from: &str| EventKind::NoticeQueued {
            command_id: id.into(),
            text: format!("about {id}\nmore"),
            command: String::new(),
            from_title: from.into(),
            deliver_at_ms: 42,
            reason: String::new(),
            hold: c6_api::NoticeHoldReason::NeedsYou,
            task_notice: None,
        };
        let user = |id: &str| EventKind::User {
            command_id: id.into(),
            text: String::new(),
            attachments: Vec::new(),
            command: String::new(),
            prompt: String::new(),
            blocked: String::new(),
            delegated_by: String::new(),
            wake: false,
            from_session_id: String::new(),
            from_title: String::new(),
            task_notice: None,
            origin: None,
        };
        let ts = 10_000;
        let evs = [ev(1, ts, queued("task:bg1:finished", "")), ev(2, ts + 47, user("task:bg1:finished"))];
        assert!(waiting_notices(&evs, ts + 47).is_empty());
        assert!(waiting_notices(&evs, ts + NOTICE_GRACE_MS).is_empty());

        let mut evs = evs.to_vec();
        evs.push(ev(3, ts, queued("m-2", "Alice")));
        assert_eq!(
            waiting_notices(&evs, ts + NOTICE_GRACE_MS + 1),
            [WaitingNotice {
                from: "Alice".into(),
                line: "about m-2".into(),
                deliver_at_ms: 42,
                reason: String::new(),
                hold: c6_api::NoticeHoldReason::NeedsYou
            }]
        );
    }

    #[test]
    fn notice_wording_distinguishes_optional_delivery_from_required_action() {
        let notice_waiting_line = |reason: &str| super::notice_waiting_line(c6_api::NoticeHoldReason::parse(reason), reason);
        assert_eq!(notice_waiting_line("merging 2 reports"), "Collecting reports; delivering automatically in a few seconds.");
        let slowed = "collecting reports; slowing automatic delivery after repeated identical reports";
        assert!(!c6_api::NoticeHoldReason::parse(slowed).needs_you());
        assert_eq!(notice_waiting_line(slowed), "Automatic delivery is slowed: repeated identical reports");
        let line = notice_waiting_line("waiting for 5 of 5 in group da-audit (4 finished)");
        assert!(line.contains("4 of 5 finished; waiting for 1"), "{line}");
        assert!(line.contains("continues automatically"));
        assert!(!line.contains("waiting for 5 of 5"));
        assert_eq!(
            notice_waiting_line("group audit: 2 of 3 finished; waiting for 1 (Audit evidence)"),
            "The agent is waiting for its group audit: 2 of 3 finished; waiting for 1 (Audit evidence). It will continue automatically."
        );
        let line = "The agent is waiting for its group audit: 2 of 3 finished; waiting for 1. It continues when Audit evidence finishes.";
        assert_eq!(notice_waiting_line(line), line);
        assert_eq!(notice_waiting_line("paused: spending limit"), "Automatic delivery is paused: spending limit");
        assert!(notice_waiting_line("").contains("need you"));
    }

    #[test]
    fn grouped_notice_snapshots_appear_once_each_with_latest_progress() {
        let reason =
            "The agent is waiting for its group audit: 2 of 3 finished; waiting for 1 (Audit evidence). It will continue automatically.";
        let queued = |seq, id: &str, reason: &str| Event {
            seq,
            ts: 10_000 + seq as i64,
            kind: EventKind::NoticeQueued {
                command_id: id.into(),
                text: format!("Report {id}"),
                command: String::new(),
                from_title: String::new(),
                deliver_at_ms: 0,
                reason: reason.into(),
                hold: c6_api::NoticeHoldReason::parse(reason),
                task_notice: None,
            },
        };
        let events = [
            queued(1, "bg1", "collecting reports for delivery"),
            queued(2, "bg2", "collecting reports for delivery"),
            queued(3, "bg1", reason),
            queued(4, "bg2", reason),
        ];
        let notices = waiting_notices(&events, 10_000 + NOTICE_GRACE_MS + 4);
        assert_eq!(notices.len(), 2, "reason updates are not extra reports in the pill");
        assert_eq!(notices.iter().map(|n| n.line.as_str()).collect::<Vec<_>>(), ["Report bg1", "Report bg2"]);
        assert!(notices.iter().all(|n| n.reason == reason && n.hold == c6_api::NoticeHoldReason::Group));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn held_notice_rendering_uses_explicit_kind_not_reason_wording() {
        use c6_api::NoticeHoldReason;
        let group = "group audit: 2 of 3 finished; waiting for 1 (Audit evidence)";
        for (hold, reason) in [
            (NoticeHoldReason::Group, group),
            (NoticeHoldReason::NeedsYou, group),
            (NoticeHoldReason::NeedsYou, "paused: no progress after repeated identical reports"),
        ] {
            let owner = Owner::new();
            owner.with(|| {
                let events = RwSignal::new(vec![Event {
                    seq: 1,
                    ts: 10_000,
                    kind: EventKind::NoticeQueued {
                        command_id: "bg1".into(),
                        text: "Audit report".into(),
                        command: String::new(),
                        from_title: String::new(),
                        deliver_at_ms: 0,
                        reason: reason.into(),
                        hold,
                        task_notice: None,
                    },
                }]);
                let now = RwSignal::new(10_000 + NOTICE_GRACE_MS);
                let html = view! { <WaitingNotices events now session_id="s".to_owned() /> }.to_html();
                assert!(html.contains("role=\"status\""), "{html}");
                if hold == NoticeHoldReason::Group {
                    assert!(html.contains("no action needed") && html.contains("Deliver now anyway"), "{html}");
                    assert!(html.contains("2 of 3 finished") && html.contains("Audit evidence"), "{html}");
                    assert!(!html.contains("border-amber") && !html.contains("Needs you"), "{html}");
                } else {
                    assert!(html.contains("border-amber") && html.contains("Needs you"), "{html}");
                    assert!(!html.contains("no action needed") && !html.contains("Deliver now anyway"), "{html}");
                    if reason.starts_with("paused:") {
                        assert!(html.contains("Continue") && html.contains("no progress after repeated identical reports"), "{html}");
                    }
                }
            });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_live_stop_suppresses_an_old_groups_automatic_claim_and_deliver_control() {
        let owner = Owner::new();
        owner.with(|| {
            let events = RwSignal::new(vec![Event {
                seq: 1,
                ts: 10_000,
                kind: EventKind::NoticeQueued {
                    command_id: "bg1".into(),
                    text: "Audit report".into(),
                    command: String::new(),
                    from_title: String::new(),
                    deliver_at_ms: 0,
                    reason: "group audit: 2 of 3 finished; waiting for 1 (Audit evidence)".into(),
                    hold: c6_api::NoticeHoldReason::Group,
                    task_notice: None,
                },
            }]);
            let now = RwSignal::new(10_000 + NOTICE_GRACE_MS);
            // Legacy heads omit `automatic`; that still means manual recovery.
            let status: SessionRecovery = serde_json::from_value(serde_json::json!({
                "incident": "incident", "reason": "Recovery could not finish",
            }))
            .unwrap();
            assert!(!status.automatic);
            let recovery = RwSignal::new(Some(status));
            let stopped = Signal::derive(move || recovery.with(Option::is_some));
            let html = view! {
                <RecoveryBanner recovery session_id="s".to_owned() />
                <WaitingNotices events now session_id="s".to_owned() blocked=stopped />
            }
            .to_html();
            assert!(
                html.contains("Recovery could not finish") && html.contains("Retry") && html.contains("Restart this session agent"),
                "{html}"
            );
            assert!(html.contains("border-amber-300") && html.contains("bg-amber-50"), "manual recovery needs attention: {html}");
            assert!(!html.contains("no action needed") && !html.contains("Deliver now anyway"), "{html}");
            let html = view! { <WaitingNotices events now session_id="s".to_owned() blocked=Signal::derive(|| true) /> }.to_html();
            assert!(
                !html.contains("no action needed") && !html.contains("Deliver now anyway"),
                "lost work must not promise a wake: {html}"
            );
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn automatic_disk_recovery_has_no_manual_recovery_controls() {
        let owner = Owner::new();
        owner.with(|| {
            let reason = "Waiting for disk space on /data: 0 free. Recovery continues automatically; no action needed.";
            let status: SessionRecovery = serde_json::from_value(serde_json::json!({
                "incident": "disk", "reason": reason, "automatic": true,
            }))
            .unwrap();
            let recovery = RwSignal::new(Some(status));
            let html = view! { <RecoveryBanner recovery session_id="s".to_owned() /> }.to_html();
            assert!(html.contains("Waiting for disk space") && html.contains("no action needed"), "{html}");
            assert!(html.contains("border-zinc-200") && html.contains("bg-zinc-50"), "automatic recovery is neutral: {html}");
            assert!(!html.contains("amber"), "automatic recovery must not look like a manual stop: {html}");
            assert!(!html.contains("Retry") && !html.contains("Restart") && !html.contains("stuck") && !html.contains("stopped"), "{html}");
        });
    }

    #[test]
    fn rewinds_restore_consumed_notices_and_remove_withdrawn_queue_snapshots() {
        let mut events = vec![
            Event {
                seq: 1,
                ts: 10_000,
                kind: EventKind::NoticeQueued {
                    command_id: "bg1".into(),
                    text: "Report".into(),
                    command: String::new(),
                    from_title: String::new(),
                    deliver_at_ms: 0,
                    reason: "waiting for your next message".into(),
                    hold: c6_api::NoticeHoldReason::NeedsYou,
                    task_notice: None,
                },
            },
            Event {
                seq: 2,
                ts: 10_001,
                kind: EventKind::User {
                    command_id: "bg1".into(),
                    text: "Report".into(),
                    attachments: Vec::new(),
                    command: String::new(),
                    prompt: String::new(),
                    blocked: String::new(),
                    delegated_by: String::new(),
                    wake: false,
                    from_session_id: String::new(),
                    from_title: String::new(),
                    task_notice: None,
                    origin: None,
                },
            },
        ];
        let now = 10_000 + NOTICE_GRACE_MS;
        assert!(waiting_notices(&events, now).is_empty());
        events.push(Event {
            seq: 3,
            ts: 10_002,
            kind: EventKind::Rewound { to_seq: 2, restored_files: false, restore_error: String::new() },
        });
        assert_eq!(waiting_notices(&events, now).len(), 1, "the receipt was rewound");
        events.push(Event {
            seq: 4,
            ts: 10_003,
            kind: EventKind::Rewound { to_seq: 1, restored_files: false, restore_error: String::new() },
        });
        assert!(waiting_notices(&events, now).is_empty(), "the queue snapshot was rewound too");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn authoritative_notice_snapshot_survives_a_fresh_tail_and_clears_stale_history() {
        let owner = Owner::new();
        owner.with(|| {
            let pending = Event {
                seq: 1,
                ts: 1,
                kind: EventKind::NoticeQueued {
                    command_id: "old-report".into(),
                    text: "An old report".into(),
                    command: String::new(),
                    from_title: String::new(),
                    deliver_at_ms: 0,
                    reason: "waiting for your next message".into(),
                    hold: c6_api::NoticeHoldReason::NeedsYou,
                    task_notice: None,
                },
            };
            let events = RwSignal::new(Vec::<Event>::new());
            let now = RwSignal::new(10_000);
            let snapshot = RwSignal::new(Some(vec![pending.clone()]));
            let html = view! { <WaitingNotices events now session_id="s".to_owned() snapshot /> }.to_html();
            assert!(html.contains("An old report") && html.contains("Needs you"), "{html}");
            events.set(vec![pending]);
            snapshot.set(Some(Vec::new()));
            let html = view! { <WaitingNotices events now session_id="s".to_owned() snapshot /> }.to_html();
            assert!(!html.contains("An old report"), "a consumed or rewound notice must not return from stale history: {html}");
        });
    }

    #[test]
    fn notices_show_only_after_their_own_timestamp_grace_including_quota_holds() {
        let ts = 10_000;
        let ev = Event {
            seq: 1,
            ts,
            kind: EventKind::NoticeQueued {
                command_id: "m-1".into(),
                text: "\nReady\nMore details".into(),
                command: String::new(),
                from_title: "Alice".into(),
                deliver_at_ms: 0,
                reason: String::new(),
                hold: c6_api::NoticeHoldReason::NeedsYou,
                task_notice: None,
            },
        };
        let expected = |at| {
            [WaitingNotice {
                from: "Alice".into(),
                line: "Ready".into(),
                deliver_at_ms: at,
                reason: String::new(),
                hold: c6_api::NoticeHoldReason::NeedsYou,
            }]
        };
        let evs = std::slice::from_ref(&ev);
        assert!(waiting_notices(evs, ts - 1).is_empty());
        assert!(waiting_notices(evs, ts + 47).is_empty());
        assert!(waiting_notices(evs, ts + NOTICE_GRACE_MS - 1).is_empty());
        assert_eq!(waiting_notices(evs, ts + NOTICE_GRACE_MS), expected(0));
        assert_eq!(waiting_notices(evs, ts + NOTICE_GRACE_MS + 60_000), expected(0));

        let delivery = ts + 3_600_000;
        let mut update = ev.clone();
        update.seq += 1;
        update.ts = ts + NOTICE_GRACE_MS;
        if let EventKind::NoticeQueued { deliver_at_ms, reason, .. } = &mut update.kind {
            *deliver_at_ms = delivery;
            *reason = "paused: spending limit".into();
        }
        let evs = [ev, update];
        assert_eq!(
            waiting_notices(&evs, ts + NOTICE_GRACE_MS),
            [WaitingNotice { reason: "paused: spending limit".into(), ..expected(delivery)[0].clone() }]
        );
    }

    /// A message to another session reads as one, in every tool profile's
    /// naming and over Claude Code's MCP bridge.
    #[test]
    fn session_message_calls_read_as_messages() {
        let input = serde_json::json!({"to": "0199-b", "message": "What is your status?\nMore."});
        for name in ["message_session", "MessageSession", "mcp__carbon6__MessageSession"] {
            assert_eq!(tool_kind(name), "message_session");
            assert_eq!(summarize(name, &input), "What is your status?");
        }
        assert_eq!(tool_kind("mcp__carbon6__ListSessions"), "list_sessions");
        assert_eq!(summarize("mcp__carbon6__TaskStop", &serde_json::json!({"task_id": "bg3"})), "bg3");
    }

    fn session(worker: &str, on_head: bool) -> Session {
        serde_json::from_value(serde_json::json!({
            "id": "s", "worker_id": worker, "title": "t", "cwd": "", "connection_id": "c", "model": "m",
            "status": "running", "error": null, "created_at": 0, "updated_at": 0, "last_seq": 0, "on_head": on_head
        }))
        .unwrap()
    }

    fn worker(id: &str, status: &str) -> c6_api::Worker {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": "w", "hostname": "w", "os": "linux", "arch": "x86_64", "version": null,
            "status": status, "enrolled_at": 0, "last_seen": null, "connected_since": null, "rtt_us": null
        }))
        .unwrap()
    }

    const W: &str = "00000000-0000-0000-0000-000000000001";
    const HEAD: &str = "00000000-0000-0000-0000-0000000000ff";

    #[test]
    fn move_worker_requires_online_realm_access_and_capability() {
        let mut w = worker(W, "online");
        assert!(!move_worker_ready(&w, "team"));
        w.capabilities.push("session_move_v1".into());
        assert!(move_worker_ready(&w, "team"));
        w.realms.push("team".into());
        assert!(!move_worker_ready(&w, "other"));
        assert!(move_worker_ready(&w, "team"));
        w.status = c6_api::WorkerStatus::Offline;
        assert!(!move_worker_ready(&w, "team"));
    }

    #[test]
    fn placement_target_requires_explicit_destination_support_but_source_does_not() {
        let mut w = worker(W, "online");
        w.capabilities.push("session_move_v1".into());
        assert!(move_worker_ready(&w, "team"), "old workers can still be sources");
        assert!(!move_target_ready(&w, "team"), "old destinations ignore cwd and must not be offered");
        w.capabilities.push("session_move_target_v1".into());
        assert!(move_target_ready(&w, "team"));
        w.realms.push("other".into());
        assert!(!move_target_ready(&w, "team"));
        w.realms.push("team".into());
        assert!(move_target_ready(&w, "team"));
        w.status = c6_api::WorkerStatus::Offline;
        assert!(!move_target_ready(&w, "team"));
    }

    #[test]
    fn location_labels_distinguish_scratch_remote_home_folder_and_worktree() {
        let mut s = session(W, false);
        let scratch = Started { cwd: "/state/scratch/s".into(), branch: String::new(), repo: String::new() };
        assert_eq!(session_place(&s, None), ("Scratch workspace".into(), String::new(), None));
        s.cwd.clone_from(&scratch.cwd);
        assert_eq!(session_place(&s, Some(&scratch)), ("Scratch workspace".into(), scratch.cwd.clone(), None));
        assert_eq!(session_place(&s, None), ("Scratch workspace".into(), scratch.cwd, None));
        s.cwd = "/src/not-scratch/s".into();
        assert_eq!(session_place(&s, None), ("s".into(), s.cwd.clone(), None));
        s.cwd.clear();
        s.ssh = Some("host".into());
        assert_eq!(session_place(&s, None), ("~".into(), "~".into(), None));
        s.ssh = None;
        s.cwd = "/src/app".into();
        assert_eq!(session_place(&s, None), ("app".into(), "/src/app".into(), None));
        let worktree = Started { cwd: "/state/worktrees/s".into(), branch: "c6/task".into(), repo: s.cwd.clone() };
        assert_eq!(session_place(&s, Some(&worktree)), ("app".into(), "/src/app".into(), Some((worktree.branch, worktree.cwd))));
    }

    #[test]
    fn location_chips_offer_only_available_actions() {
        Owner::new().with(|| {
            let worker = view! { <LocationChip label="Worker" value="dev".to_owned() title=String::new() /> }.to_html();
            assert!(worker.starts_with("<span") && !worker.contains("<button"), "{worker}");
            let open = RwSignal::new(false);
            let editor = ChipDisclosure {
                toggle: Callback::new(move |()| open.update(|open| *open = !*open)),
                open,
                pop: StoredValue::new("composer-pop".to_owned()),
                dialog: false,
            };
            let model =
                view! { <LocationChip label="Model" value="opus".to_owned() title="Change model".to_owned() action=Some(editor) /> }
                    .to_html();
            assert!(
                model.starts_with("<button") && model.contains("aria-expanded=\"false\"") && model.contains("data-pop=\"composer-pop\""),
                "{model}"
            );
            editor.toggle.run(());
            let dialog = ChipDisclosure { dialog: true, ..editor };
            let folder =
                view! { <LocationChip label="Folder" value="app".to_owned() title="Change folder".to_owned() action=Some(dialog) /> }
                    .to_html();
            assert!(folder.contains("aria-haspopup=\"dialog\"") && folder.contains("aria-expanded=\"true\""), "{folder}");

            let cross_only = Memo::new(|_| (false, true));
            let chip = |label| placement_chip(label, "value".into(), String::new(), cross_only, dialog).to_html();
            assert!(chip("Worker").contains("<button"));
            assert!(chip("Folder").contains("<button"));
            assert!(chip("Worktree").contains("<button"));
        });
    }

    #[test]
    fn placement_clone_here_keeps_chosen_folder_for_worker_resolution() {
        let mut draft = PlacementDraft {
            worker: "destination".into(),
            cwd: " /home/dev/projects/ ".into(),
            candidates: api::PlacementCandidates { remote: Some("example.invalid/team/carbon6.git".into()), folders: Vec::new() },
            ..Default::default()
        };
        assert_eq!(draft.clone_destination().as_deref(), Some("/home/dev/projects/"));
        draft.cwd = "/".into();
        assert_eq!(draft.clone_destination().as_deref(), Some("/"));
        draft.cwd = "/home/dev/projects/carbon6".into();
        draft.candidates.folders.push(draft.cwd.clone());
        assert!(draft.clone_destination().is_none(), "do not offer a nested clone in a matching checkout");
        draft.cwd.push_str("/src");
        assert!(draft.clone_destination().is_none(), "a folder inside a matching checkout is also already usable");
        draft.cwd = "/home/dev/projects/carbon6-other".into();
        assert_eq!(draft.clone_destination().as_deref(), Some("/home/dev/projects/carbon6-other"));
        draft.clone = true;
        let request = serde_json::to_value(draft.request().unwrap()).unwrap();
        assert_eq!(request["cwd"], draft.cwd);
        assert_eq!(request["clone"], true);
        draft.cwd.clear();
        assert!(draft.clone_destination().is_none());
        draft.cwd = "/parent".into();
        draft.candidates.remote = None;
        assert!(draft.clone_destination().is_none());
    }

    #[test]
    fn placement_scratch_copy_is_explicit_and_resets_on_worker_change() {
        let mut draft = PlacementDraft { worker: "source".into(), cwd: "/destination".into(), ..Default::default() };
        assert_eq!(serde_json::to_value(draft.request().unwrap()).unwrap()["copy_scratch"], false);
        draft.copy_scratch = true;
        assert_eq!(serde_json::to_value(draft.request().unwrap()).unwrap()["copy_scratch"], true);
        draft.select_worker("other".into());
        assert!(!draft.copy_scratch);
    }

    #[test]
    fn placement_worker_selection_clears_the_entire_old_destination() {
        let mut draft = PlacementDraft {
            worker: "first".into(),
            cwd: "/old/repo".into(),
            branch: "old-branch".into(),
            clone: true,
            worktree: PlacementWorktree::New,
            ..Default::default()
        };
        draft.select_worker("second".into());
        assert_eq!(draft.worker, "second");
        assert!(draft.cwd.is_empty() && draft.branch.is_empty());
        assert!(!draft.clone);
        assert_eq!(draft.worktree, PlacementWorktree::None);
        assert!(draft.loading);
        assert!(draft.request().is_none());
    }

    #[test]
    fn placement_candidates_preselect_best_folder_without_overwriting_user_choice() {
        let mut draft = PlacementDraft::default();
        let generation = draft.select_worker("worker".into());
        let candidates = api::PlacementCandidates { remote: Some("origin".into()), folders: vec!["/best".into(), "/other".into()] };
        draft.receive_candidates("worker", generation, Ok(candidates.clone()));
        assert_eq!(draft.cwd, "/best");
        assert_eq!(draft.candidates.folders, ["/best", "/other"]);
        assert!(!draft.loading);

        let generation = draft.select_worker("worker".into());
        draft.cwd = "/manually/chosen".into();
        draft.receive_candidates("worker", generation, Ok(candidates));
        assert_eq!(draft.cwd, "/manually/chosen");
    }

    #[test]
    fn placement_candidates_ignore_stale_workers_generations_and_errors() {
        let mut draft = PlacementDraft::default();
        let first = draft.select_worker("a".into());
        let second = draft.select_worker("b".into());
        let third = draft.select_worker("a".into());
        let candidate = || api::PlacementCandidates { folders: vec!["/stale".into()], ..Default::default() };
        draft.receive_candidates("b", second, Ok(candidate()));
        draft.receive_candidates("a", first, Ok(candidate()));
        draft.receive_candidates("a", first, Err("old failure".into()));
        assert!(draft.cwd.is_empty() && draft.candidates.folders.is_empty());
        assert!(draft.loading && draft.candidate_error.is_none());
        draft.receive_candidates("a", third, Err("worker unavailable".into()));
        assert!(!draft.loading);
        assert_eq!(draft.candidate_error.as_deref(), Some("worker unavailable"));
        draft.cwd = "/manual".into();
        assert!(draft.request().is_some(), "failed discovery must still allow an explicit folder");
    }

    #[test]
    fn placement_empty_candidates_never_authorize_clone_or_reuse_an_old_path() {
        let mut draft = PlacementDraft { cwd: "/other-worker/repo".into(), clone: true, ..Default::default() };
        let generation = draft.select_worker("new-worker".into());
        draft.receive_candidates("new-worker", generation, Ok(api::PlacementCandidates::default()));
        assert!(!draft.loading);
        assert!(!draft.clone);
        assert!(draft.cwd.is_empty());
        assert!(draft.request().is_none());
        draft.cwd = "/new-worker/repo".into();
        draft.clone = true;
        assert!(draft.request().is_some());
        // Closing the dialog also invalidates an in-flight response.
        draft.generation += 1;
        draft.receive_candidates("new-worker", generation, Err("late failure".into()));
        assert!(draft.candidate_error.is_none());
    }

    #[test]
    fn placement_none_existing_and_new_send_one_complete_target() {
        let mut draft = PlacementDraft {
            worker: "selected-worker".into(),
            cwd: " /chosen/folder ".into(),
            branch: " feature/move ".into(),
            ..Default::default()
        };
        for mode in [PlacementWorktree::None, PlacementWorktree::Existing, PlacementWorktree::New] {
            draft.worktree = mode;
            let value = serde_json::to_value(draft.request().unwrap()).unwrap();
            assert_eq!(value["kind"], "target");
            assert_eq!(value["worker"], "selected-worker");
            assert_eq!(value["cwd"], "/chosen/folder");
            assert_eq!(value["clone"], false);
            assert_eq!(value["copy_scratch"], false);
            if mode == PlacementWorktree::New {
                assert_eq!(value["worktree"]["branch"], "feature/move");
            } else {
                assert!(value["worktree"].is_null());
            }
        }
        draft.clone = true;
        assert_eq!(serde_json::to_value(draft.request().unwrap()).unwrap()["clone"], true);
        draft.cwd = "   ".into();
        assert!(draft.request().is_none());
    }

    #[test]
    fn changing_place_requires_an_idle_local_top_level_session() {
        let mut s = session(W, false);
        assert!(!can_change_place(&s));
        s.status = SessionStatus::Idle;
        assert!(can_change_place(&s));
        s.ssh = Some("remote".into());
        assert!(!can_change_place(&s));
        s.ssh = None;
        s.observed = true;
        assert!(!can_change_place(&s));
        s.observed = false;
        s.parent_id = Some("parent".into());
        assert!(!can_change_place(&s));
        s.parent_id = None;
        s.servers_running = 1;
        assert!(!can_change_place(&s));
    }

    #[test]
    fn accepted_placement_waits_for_its_own_commit_or_worker_refusal() {
        let place = c6_api::SessionPlace {
            worker_id: W.into(),
            cwd: "/repo".into(),
            repo: String::new(),
            worktree_branch: String::new(),
            repo_root: String::new(),
        };
        let changed = Event {
            seq: 2,
            ts: 0,
            kind: EventKind::PlaceChanged {
                command_id: "committed".into(),
                from: Box::new(place.clone()),
                to: Box::new(place),
                copied_paths: Vec::new(),
                uncommitted_files: 0,
                setup_log: String::new(),
            },
        };
        let refused = QueuedInput {
            command_id: "refused".into(),
            text: "Placement change refused".into(),
            created_at: 0,
            rejected: Some("The destination contains existing files".into()),
            with_agent: false,
        };
        let events = [changed];
        let queued = [refused];
        assert_eq!(placement_outcome("pending", &events, &queued), None);
        assert_eq!(placement_outcome("committed", &events, &queued), Some(Ok(())));
        assert_eq!(placement_outcome("refused", &events, &queued), Some(Err("The destination contains existing files".into())));
    }

    #[test]
    fn a_session_the_head_runs_is_never_offline() {
        // The head's own worker is not in the workers list at all.
        assert!(!worker_offline(&session(HEAD, true), &[worker(W, "online")]));
        assert!(!worker_offline(&session(HEAD, true), &[]));
    }

    #[test]
    fn a_session_whose_worker_is_away_is_offline() {
        assert!(worker_offline(&session(W, false), &[worker(W, "offline")]));
        assert!(worker_offline(&session(W, false), &[]), "not listed: not connected");
        assert!(!worker_offline(&session(W, false), &[worker(W, "online")]));
    }

    #[test]
    fn a_calls_model_sets_the_window() {
        let ev = |seq: u64, v: serde_json::Value| -> Event {
            let mut e = serde_json::json!({"seq": seq, "ts": 0});
            e.as_object_mut().unwrap().extend(v.as_object().unwrap().clone());
            serde_json::from_value(e).unwrap()
        };
        let usage = |window: u64| {
            serde_json::json!({"type": "usage", "model": "claude-opus-5-5", "input_tokens": 10, "output_tokens": 5,
                "cache_read_tokens": 300_000, "cache_write_tokens": 0, "reasoning_tokens": 0, "context_window": window})
        };
        // An older worker's usage says no window: the session's stays.
        let u = UsageStats::from_events(&[
            ev(1, serde_json::json!({"type": "turn_started", "turn": 1, "context_window": 128_000})),
            ev(2, usage(0)),
        ]);
        assert_eq!((u.context, u.context_window), (Some(300_015), 128_000));
        let u = UsageStats::from_events(&[
            ev(1, serde_json::json!({"type": "turn_started", "turn": 1, "context_window": 128_000})),
            ev(2, usage(1_000_000)),
        ]);
        assert_eq!((u.context, u.context_window), (Some(300_015), 1_000_000));
    }

    #[test]
    fn turn_line_shows_accounts_used_by_an_alias_in_that_turn() {
        use serde_json::json;

        let usage = |id, name, alias| {
            json!({"type": "usage", "model": "gpt", "input_tokens": 10, "output_tokens": 5,
                "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0,
                "resolved_connection_id": id, "resolved_connection_name": name, "alias_connection_name": alias})
        };
        let events: Vec<Event> = [
            json!({"type": "turn_started", "turn": 1}),
            usage("account-1", "work account", "chatgpt"),
            usage("account-1", "work account", "chatgpt"),
            usage("account-2", "", "chatgpt"),
            json!({"type": "turn_ended", "turn": 1, "reason": "completed"}),
            json!({"type": "turn_started", "turn": 2}),
            // No alias: don't show a route, even if the account is known.
            usage("account-3", "direct account", ""),
            // A usage event from an old worker still counts.
            json!({"type": "usage", "model": "gpt", "input_tokens": 10, "output_tokens": 5,
                "cache_read_tokens": 0, "cache_write_tokens": 0, "reasoning_tokens": 0}),
        ]
        .into_iter()
        .enumerate()
        .map(|(seq, mut kind)| {
            kind["seq"] = json!(seq);
            kind["ts"] = json!(0);
            serde_json::from_value(kind).unwrap()
        })
        .collect();

        let live = UsageStats::from_events(&events[..4]);
        let ended = UsageStats::from_events(&events);
        let route = "chatgpt → work account, chatgpt → account-2";
        for line in [live.current_line(1_000).unwrap(), turn_line(&ended.turns[&1], None)] {
            assert!(line.contains(route), "{line}");
            assert_eq!(line.matches("work account").count(), 1);
            assert!(line.contains("3 model calls"), "{line}");
        }
        assert_eq!(ended.current_line(1_000).unwrap(), "1s · 2 model calls · 20 in (0% cached) · 10 out · context 15");
    }

    #[test]
    fn codex_subagent_tools_use_the_same_cards_and_threads_as_claude() {
        let task = serde_json::json!({"description": "Find code", "prompt": "Look around."});
        let send = serde_json::json!({"to": "bg1", "message": "Check tests too.\nDetails"});
        for name in ["task", "Task", "mcp__carbon6__Task"] {
            assert_eq!(tool_kind(name), "task");
            assert_eq!(summarize(name, &task), "Find code");
        }
        for name in ["send_message", "SendMessage", "mcp__carbon6__SendMessage"] {
            assert_eq!(tool_kind(name), "send_message");
            assert_eq!(summarize(name, &send), "Check tests too.");
        }
        for name in ["bash_output", "BashOutput", "mcp__carbon6__TaskOutput"] {
            assert_eq!(tool_kind(name), "bash_output");
        }
        for name in ["kill_shell", "KillShell", "mcp__carbon6__TaskStop"] {
            assert_eq!(tool_kind(name), "kill_shell");
        }
        let owner = Owner::new();
        owner.with(|| {
            let events = RwSignal::new(vec![Event {
                seq: 1,
                ts: 0,
                kind: serde_json::from_value(serde_json::json!({
                    "type": "subagent_spawned", "call_id": "call1", "child_session_id": "child1",
                    "background_task_id": "bg1", "description": "Find code", "agent": ""
                }))
                .unwrap(),
            }]);
            let subagents = Subagents::new(events, Memo::new(|_| Vec::new()));
            assert_eq!(subagents.by_call.get().get("call1").map(String::as_str), Some("child1"));
            assert_eq!(subagents.resolve("bg1").as_deref(), Some("child1"));
            assert_eq!(subagents.resolve("child1").as_deref(), Some("child1"));
        });
    }

    #[test]
    fn mcp_tools_read_as_words() {
        assert_eq!(tool_label("mcp__carbon6__SendMessage"), ("Send message".to_owned(), Some("carbon6".to_owned())));
        assert_eq!(tool_label("mcp__claude_ai_Slack__slack_read_channel"), ("Slack read channel".to_owned(), Some("Slack".to_owned())));
        assert_eq!(tool_label("mcp__carbon6__doc"), ("Doc".to_owned(), Some("carbon6".to_owned())));
        assert_eq!(tool_label("Bash"), ("Bash".to_owned(), None), "other tools as named");
        assert_eq!(tool_label("web_fetch"), ("web_fetch".to_owned(), None));
        assert_eq!(tool_label("c6_call"), ("carbon6".to_owned(), None), "Ask's: what it does is the summary");
    }

    #[test]
    fn asks_operations_read_as_words() {
        let call = |op: &str| summarize("c6_call", &serde_json::json!({"op": op, "input": {"body": {"prompt": "x"}}}));
        assert_eq!(call("sessions.create"), "Start a session");
        assert_eq!(call("docs.create"), "Make a document");
        assert_eq!(call("settings.routes.put"), "Settings routes put");
        assert_eq!(call("workers.enrollments.create"), "Workers enrollments create");
        assert_eq!(summarize("c6_call", &serde_json::Value::Null), "Run a carbon6 operation");
        // Its approvals: the operation, else (a session's first message) nothing to say.
        assert_eq!(summarize("c6_call", &c6_approval_op(r#"connections.delete {"id":"c1"}"#)), "Connections delete");
        assert!(c6_approval_op("Check the disk.usage on thalassa").is_null());
        assert!(c6_approval_op("README.md is out of date: fix it").is_null());
        let discover = |v: serde_json::Value| summarize("c6_discover", &v);
        assert_eq!(
            discover(serde_json::json!({"query": " enrollment token for a new worker "})),
            "Look up enrollment token for a new worker"
        );
        assert_eq!(discover(serde_json::json!({"area": "sessions"})), "Look up what sessions can do");
        assert_eq!(discover(serde_json::json!({})), "Look up what carbon6 can do");
        assert_eq!(summarize("c6_describe", &serde_json::json!({"op": "sessions.create"})), "Read how sessions.create works");
    }

    #[test]
    fn the_session_a_call_made() {
        let made =
            serde_json::json!({"id": "01a18f50-9f48-7567-8070-43e1f17ba642", "title": "Fix the login", "work": {"id": "w1", "title": "t"}});
        let whole = serde_json::to_string_pretty(&made).unwrap();
        let want = Some(("01a18f50-9f48-7567-8070-43e1f17ba642".to_owned(), "Fix the login".to_owned()));
        assert_eq!(made_session(&whole), want);
        assert_eq!(made_session(&whole[..whole.len() - 30]), want, "cut short");
        assert_eq!(made_session("no operation \"sessions.create\""), None);
        assert_eq!(made_session("{\"error\": \"x\"}"), None);
    }

    fn log(users: &[u64], n: u64) -> Vec<Event> {
        (1..=n)
            .map(|seq| {
                let kind = if users.contains(&seq) {
                    serde_json::json!({"type": "user", "command_id": "", "text": "hi"})
                } else {
                    serde_json::json!({"type": "turn_started", "turn": seq})
                };
                let mut e = serde_json::json!({"seq": seq, "ts": 0});
                e.as_object_mut().unwrap().extend(kind.as_object().unwrap().clone());
                serde_json::from_value(e).unwrap()
            })
            .collect()
    }

    #[test]
    fn context_meter_prefers_the_turn_window_and_accepts_older_events() {
        let events: Vec<Event> = [
            serde_json::json!({"seq": 1, "ts": 0, "type": "model_switched", "model": "qwen", "connection_id": "c", "effort": "", "context_window": 128_000}),
            serde_json::json!({"seq": 2, "ts": 0, "type": "turn_started", "turn": 1, "context_window": 16_384}),
            serde_json::json!({"seq": 3, "ts": 0, "type": "turn_started", "turn": 2}),
        ].into_iter().map(|v| serde_json::from_value(v).unwrap()).collect();
        assert_eq!(UsageStats::from_events(&events[..1]).context_window, 128_000);
        assert_eq!(UsageStats::from_events(&events).context_window, 16_384);
    }

    #[test]
    fn connection_without_a_default_does_not_silently_cancel_a_switch() {
        assert_eq!(picker_model("claude_code", None), "default");
        assert_eq!(picker_model("claude_code", Some("  ".into())), "default");
        assert_eq!(picker_model("claude_code", Some("sonnet".into())), "sonnet");
        assert_eq!(picker_model("anthropic", None), "");
        assert_eq!(picker_model("anthropic", Some("opus".into())), "opus");

        let owner = Owner::new();
        owner.with(|| {
            let current = ("api".to_owned(), "old-model".to_owned(), String::new());
            let choice = ModelChoice {
                connection: RwSignal::new(current.0.clone()),
                model: RwSignal::new(current.1.clone()),
                effort: RwSignal::new(current.2.clone()),
                current: Memo::new(move |_| current.clone()),
            };
            assert_eq!(choice.switch(), None);
            choice.connection.set("cc".into());
            choice.model.set(picker_model("claude_code", None));
            assert_eq!(choice.switch(), Some(("cc".into(), "default".into(), String::new())));
            // Clearing the model must stay a pending choice, so the composer
            // can report the missing model instead of dropping the switch.
            choice.model.set("  ".into());
            assert_eq!(choice.switch(), Some(("cc".into(), String::new(), String::new())));
        });
    }

    #[test]
    fn a_jump_draws_to_a_message_about_a_window_on() {
        let evs = log(&[1, 200, 400, 650, 1000], 1200);
        // From 50: at least TAIL on, then the next of your messages.
        assert_eq!(bound(&evs, 50), Some(400));
        assert_eq!(bound(&evs, 400), Some(1000));
        // None after it: to the end.
        assert_eq!(bound(&evs, 800), None);
    }

    #[test]
    fn anchors_name_their_events() {
        assert_eq!(anchor_seq("s1-e42", "s1"), Some(42));
        assert_eq!(anchor_seq("e7", "s1"), Some(7));
        assert_eq!(anchor_seq("call-abc", "s1"), None);
        assert_eq!(anchor_seq("s2-e42", "s1"), None);
    }
}
