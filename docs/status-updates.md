# Periodic session updates

Type `/updates 30` in a top-level session to ask for a report every 30 minutes,
or ask the agent to set it for you. The strip above the composer shows the
interval and next due time. Select ✕ or type `/updates off` to turn it off.
Updates are off by default and cannot be configured on subagents.

When an update is due, the head queues a notice asking the session to report
what changed, what's still running (with IDs), what's next and when, and
whether it needs anything from you. The notice and reply appear in the session
transcript. If the assistant already wrote to you within half the interval,
the head skips that tick. The next due time is one interval after the tick,
independent of when work finishes or when the session starts waiting.

If the session is already in a turn, the update waits for the turn to end. An
update does not interrupt that turn, cancel a `wait_for` subscription, or stop
the underlying work. A subscribed result still arrives when its condition is
met. Updates are for reporting; [goals](goals.md) and [Keep going](liveness.md#idle-with-work-left)
are separate controls for continuing work. The report prompt is editable as
`session.status_update`.

## API

The endpoint is `/api/v1/sessions/{id}/updates`:

| Method | Result |
| --- | --- |
| `GET` | Returns the schedule, or JSON `null` if updates are off. |
| `PUT` | Sets or replaces the schedule from `{"every_minutes": 5}` and returns the schedule. |
| `DELETE` | Clears the schedule and returns `204 No Content`. |

The interval must be 5–720 minutes. The schedule includes `every_minutes`,
`next_due_at`, and `last_update_at` (when the head last queued a request,
not when the session answered it). Timestamps are Unix milliseconds.
Clearing the schedule stops future reminders.
