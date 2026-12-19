-- Keep the historical measurements, not the continuation state.
CREATE TABLE liveness_misses (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    misses INTEGER NOT NULL DEFAULT 0
);
INSERT INTO liveness_misses SELECT session_id, misses FROM session_idle;
CREATE TABLE liveness_intervals (
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES liveness_misses(session_id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    reason TEXT NOT NULL
);
INSERT INTO liveness_intervals SELECT id, session_id, started_at, ended_at, reason FROM session_idle_intervals;
CREATE INDEX liveness_history ON liveness_intervals(session_id, id DESC);
CREATE UNIQUE INDEX liveness_intervals_open ON liveness_intervals(session_id) WHERE ended_at IS NULL;
DROP TABLE session_idle_intervals;
DROP TABLE session_idle;

UPDATE settings SET value = json_remove(value, '$.idle_check_max_turns', '$.idle_check_timeout_seconds')
WHERE (key = 'subagent_limits' OR key GLOB 'subagent_limits@*') AND json_valid(value);
DELETE FROM records WHERE collection = 'prompts'
    AND json_extract(fields, '$.name') IN ('session.idle_check', 'session.idle_continue', 'session.idle_needs_card');
