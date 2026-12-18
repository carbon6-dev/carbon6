-- Capability is retained across disconnect/restart, not inferred from version.
ALTER TABLE obligations ADD COLUMN exact_capable INTEGER NOT NULL DEFAULT 0;
ALTER TABLE obligations ADD COLUMN start_eligible_at INTEGER;
ALTER TABLE obligations ADD COLUMN start_grace_ms INTEGER;
CREATE INDEX obligations_owner_source ON obligations(owner_session_id,idempotency_key);
CREATE INDEX obligations_start_samples ON obligations(realm,kind,owner_role,created_at DESC) WHERE state='acknowledged' AND escalation_level=0;
CREATE TABLE obligation_workers (
    worker_id TEXT PRIMARY KEY NOT NULL,
    capable INTEGER NOT NULL,
    changed_at INTEGER NOT NULL
);
CREATE TABLE obligation_turns (
    session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    turn INTEGER NOT NULL,
    active INTEGER NOT NULL,
    pending_inputs TEXT NOT NULL DEFAULT '[]'
);
-- Indexed raw evidence survives conversation rewind and opposite upload order.
CREATE TABLE obligation_work_inputs (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    command_id TEXT NOT NULL,
    turn INTEGER NOT NULL,
    started_seq INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    finished_seq INTEGER,
    finished_at INTEGER,
    outcome TEXT,
    PRIMARY KEY(session_id,command_id)
);
CREATE INDEX obligation_work_turn ON obligation_work_inputs(session_id,turn) WHERE finished_seq IS NULL;
CREATE TABLE obligation_report_links (
    report_id TEXT NOT NULL,
    source_id TEXT NOT NULL,
    child_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    parent_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    finished_at INTEGER NOT NULL,
    receipt_seq INTEGER,
    receipt_at INTEGER,
    acknowledged_seq INTEGER,
    acknowledged_at INTEGER,
    PRIMARY KEY(report_id,source_id)
);
CREATE INDEX obligation_report_destination ON obligation_report_links(parent_id,report_id);
