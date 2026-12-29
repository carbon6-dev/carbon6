# Session history: your prompts

The session's history is a deterministic index of its input messages, not an
agent-written summary. It makes no model calls. It supersedes the disabled
turn outline in [catchup.md §3](catchup.md#3-timeline); catch-up cards and the
existing jump/loading/flash mechanism remain unchanged.

## Reading and moving

A thin ruler at the transcript's right edge maps elapsed wall-clock time to
height (oldest at the top). Marks identify prompts; busy days collapse into
density marks at small scales. Day ticks, and hour ticks for today, preserve
quiet gaps. Hover/focus previews the nearest prompt, its timestamp and its
turn duration. Click/drag jumps using the transcript's existing reach and flash
path, including events outside the loaded window. Arrow keys select adjacent
prompts; Page Up/Down select a day earlier/later. The ruler is keyboard focusable
and labelled. On phones its narrow strip opens a bottom sheet on tap/long press.

The glance contains **Your prompts**, newest first, grouped by local calendar
day (Today, Yesterday, otherwise weekday/month/day). Search filters only input
text. Rows show time, first line, provenance, Jump to it, and the shared Copy
control (copies the complete original prompt). Up next rows represent accepted
input not yet recorded by the worker and cannot jump until recorded. A checkbox,
off by default, shows the first sentence of the turn's last text reply. It is
extracted, never generated. The same list appears in the phone sheet.

The ruler is an absolutely positioned sibling of the transcript, not part of
its scrolling contents. Refreshing the index must never change scroll height,
scroll position, or the transcript's owner/window. Prompt and day keys remain
stable across refreshes. Lists are bounded on screen, with explicit Show more;
the ruler draws a bounded number of density buckets rather than thousands of
DOM nodes.

## Data contract

`GET /api/v1/sessions/{id}/prompts` (`sessions.prompts`, read-only) has the same
realm visibility checks as session reads. `since` is inclusive, `until`
exclusive, in Unix milliseconds; `after_ts` and `after_seq` form a stable
exclusive cursor for equal timestamps. `limit` defaults to 500, capped at 1000.
Results are chronological by `(ts, seq)`, with a continuation cursor and the
whole history's bounds. Queued inputs are returned separately on the first
page (without fabricated event sequence numbers).

Each recorded User event appears once: seq, timestamp, complete text, first
line, origin (`user`, `session`, or `follow_up`), source session/title, and its
turn's start/end/elapsed milliseconds. A follow-up is input recorded while a
turn runs. Null end/duration means running or not yet assigned, not zero.
Messages blocked before a turn remain visible without an invented duration.
Background/system events are not fabricated as user messages. Legacy User
events remain readable. Rewound-away events are excluded, like the transcript.

Recorded prompts live on `transcript_rows`, with a time/seq index for paging.
Only unfinished prompts need to survive in the append cursor. An in-place
rewind removes prompt metadata from the discarded suffix but preserves its
audit rows for the rewind fold. A browser refresh updates index data only;
navigation is explicit. Dates use the browser's timezone, including DST.

## Transcript windows

`GET /api/v1/sessions/{id}/window` (`sessions.window`) checks session visibility
before reading or building anything. `anchor` is `tail` (default), `row:N`,
`seq:N`, `prompt:N` or `unread` (first row after the session's seen time).
Row and prompt numbers start at one. `before` and `after` exclude the anchor;
the response is capped at 400 rows including it. An example deep link read is
`?anchor=seq:950&before=200&after=199`.

`rows` map to inclusive sequence ranges in `events`. Consecutive tool results
stay with their calling assistant message. `total` counts rows. `version`
identifies the projection, `last_seq` the page end and `head_seq` the live
cursor in the same database snapshot. Earlier `summaries` use the latest
configuration, turn and usage rows plus up to 128 recent activity records;
`folded` holds usage totals preceding the last usage summary. Older activity
remains in the log, not necessarily in the current browser window.

Open the stream with `window=1&after=<head_seq>` (at the tail this is
`last_seq`). The head subscribes before replaying the gap; no summary scan.
Historical pages fetch their missing middle on demand. Scrolling measures
evicted rows into edge spacers; find, prompt and unread jumps use sequence
anchors. Live tail growth rebases in batches of 64 events when there is no
selection. Legacy clients retain the original stream, and temporary sessions
use that stream rather than writing a persistent index.

The event log remains authoritative. New appends project inside the writer
transaction. Existing sessions build lazily at first read, 256 events per
transaction, skipping and logging damaged protobufs. No startup replay.
Bumping `VERSION` in `c6-head/src/transcript.rs` builds a separate generation
in the background while a current older generation serves. A generation is
read only at the log watermark; partial builds resume after interruption.

## Rewind without replacing the original

**Rewind to before this message** posts `{to_seq}` to
`/api/v1/sessions/{id}/rewind-successor`. It creates an idle branch using
the existing parent/fork sequence reference. The worker receives a context
seed, not duplicate transcript events. The new composer receives the selected
prompt and attachments as an unsent draft. It does not undo file changes,
interrupt the original, or submit a turn. **Rewind in place** remains separate.

## Verification

Deterministic head tests cover exact inputs, origins, shared-turn timing,
equal-time cursor boundaries, ranges, rewind invalidation and realm denial.
Window tests compare incremental projection with a rebuild, cover anchors
and tool grouping, and make out-of-range payload reads fail in SQLite. The
browser fixture serves 200,000 virtual events and checks one initial window
request, the socket cursor and row eviction.
UI unit tests cover local day/hour grouping, elapsed-time mapping, keyboard
selection and filtering. The registered private-fixture browser suite covers
desktop hover/jump/flash, refresh scroll stability, and the 390px phone sheet
in Chromium and WebKit. Implementing agents write but do not run builds/tests;
the integration agent owns execution. No live head/workers or paid evals.
