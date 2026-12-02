-- The worker may evict the runtime of a finished child while retaining its
-- journal. Omit these rows from attach and recovery, unless upload is dirty.
ALTER TABLE sessions ADD COLUMN dormant INTEGER NOT NULL DEFAULT 0;

CREATE INDEX sessions_awake_activity ON sessions(last_activity, id) WHERE dormant = 0;
CREATE INDEX sessions_pending_upload ON sessions(id) WHERE last_seq > acked_seq;
CREATE INDEX sessions_open_turns ON sessions(id) WHERE open_turn IS NOT NULL;
CREATE INDEX sessions_open_tasks ON sessions(id) WHERE open_tasks > 0;
CREATE INDEX session_ownership_blocked ON session_ownership(session_id) WHERE blocked != 0;

-- A receipt is written only once the worker finishes auditing old histories.
CREATE TABLE journal_backfills (name TEXT PRIMARY KEY NOT NULL) WITHOUT ROWID;
