-- Separate the observer's state from the worker's journal.
CREATE TABLE session_idle (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    enabled INTEGER,
    state TEXT NOT NULL DEFAULT 'ready',
    why TEXT NOT NULL DEFAULT '',
    left_to_do TEXT NOT NULL DEFAULT '',
    checked_seq INTEGER NOT NULL DEFAULT 0,
    check_until INTEGER NOT NULL DEFAULT 0,
    deferred_check TEXT,
    generation INTEGER NOT NULL DEFAULT 0,
    turns INTEGER NOT NULL DEFAULT 0,
    card_requested INTEGER NOT NULL DEFAULT 0,
    misses INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE session_idle_intervals (
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES session_idle(session_id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    reason TEXT NOT NULL
);
CREATE INDEX session_idle_history ON session_idle_intervals(session_id, id DESC);
CREATE UNIQUE INDEX session_idle_open ON session_idle_intervals(session_id) WHERE ended_at IS NULL;
