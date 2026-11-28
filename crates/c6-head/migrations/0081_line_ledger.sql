-- A run keeps its accepted line snapshot; edits cannot rewrite an active gate.
CREATE TABLE line_runs (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    work_id TEXT NOT NULL,
    line_name TEXT NOT NULL,
    stage INTEGER NOT NULL,
    stage_name TEXT NOT NULL,
    priority INTEGER NOT NULL,
    arrived_at INTEGER NOT NULL,
    owner_session TEXT NOT NULL REFERENCES sessions(id),
    outcome TEXT NOT NULL,
    current INTEGER NOT NULL DEFAULT 1,
    snapshot TEXT NOT NULL,
    data TEXT NOT NULL
);
CREATE UNIQUE INDEX line_runs_current ON line_runs(work_id) WHERE current = 1;
CREATE INDEX line_runs_queue ON line_runs(project_id, line_name, stage_name, current, outcome, priority DESC, arrived_at, id);
