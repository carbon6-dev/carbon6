-- Literal target hints are bounded by distinct path count, not history age.
CREATE TABLE resource_target_state (
    session_id TEXT PRIMARY KEY NOT NULL,
    checkpoint_seq INTEGER NOT NULL DEFAULT 0,
    last_event_ms INTEGER,
    root TEXT,
    delegated INTEGER NOT NULL DEFAULT 0,
    parent_session_id TEXT NOT NULL DEFAULT '',
    depth INTEGER NOT NULL DEFAULT 0,
    cwd TEXT NOT NULL DEFAULT '',
    repository TEXT NOT NULL DEFAULT '',
    worker_id TEXT NOT NULL DEFAULT '',
    local INTEGER NOT NULL DEFAULT 1,
    known INTEGER NOT NULL DEFAULT 0,
    blocked INTEGER NOT NULL DEFAULT 0,
    shell_cwd TEXT,
    home TEXT,
    env_target TEXT,
    setup_json TEXT,
    settings_floor INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

CREATE TABLE resource_target_refs (
    session_id TEXT NOT NULL,
    path TEXT NOT NULL,
    last_used_ms INTEGER NOT NULL,
    last_seq INTEGER NOT NULL,
    PRIMARY KEY (session_id, path)
) WITHOUT ROWID;

-- Keep reporter provenance so deleting or replacing a reporter removes just
-- its evidence. Readers take MAX(reported_at_ms) per child_session_id.
CREATE TABLE resource_target_reports (
    reporter_session_id TEXT NOT NULL,
    child_session_id TEXT NOT NULL,
    reported_at_ms INTEGER NOT NULL,
    PRIMARY KEY (reporter_session_id, child_session_id)
) WITHOUT ROWID;

CREATE TRIGGER resource_target_session_deleted AFTER DELETE ON sessions BEGIN
    DELETE FROM resource_target_state WHERE session_id = OLD.id;
    DELETE FROM resource_target_refs WHERE session_id = OLD.id;
    DELETE FROM resource_target_reports WHERE reporter_session_id = OLD.id;
END;
