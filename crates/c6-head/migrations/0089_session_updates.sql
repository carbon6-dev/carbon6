CREATE TABLE session_updates (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    every_minutes INTEGER NOT NULL CHECK (every_minutes BETWEEN 5 AND 720),
    next_due_at INTEGER NOT NULL,
    last_update_at INTEGER
);

CREATE INDEX session_updates_due ON session_updates (next_due_at);
