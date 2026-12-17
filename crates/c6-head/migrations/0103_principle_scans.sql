-- Acceptance records the inventory job before any scan can be dispatched.
CREATE TABLE principle_scans (
    id TEXT PRIMARY KEY NOT NULL,
    realm TEXT NOT NULL,
    principle_id TEXT NOT NULL,
    version INTEGER NOT NULL,
    project_id TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'queued',
    inventory TEXT NOT NULL DEFAULT '[]' CHECK(json_valid(inventory)),
    cursor TEXT,
    scan_session TEXT UNIQUE REFERENCES sessions(id),
    attempt INTEGER NOT NULL DEFAULT 0,
    summary_card INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE(realm,principle_id,version,project_id)
);
CREATE INDEX principle_scans_pending ON principle_scans(state,created_at);
-- Retain every attempt's restriction even after an explicit retry.
CREATE TABLE principle_scan_sessions (
    session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id),
    run_id TEXT NOT NULL REFERENCES principle_scans(id),
    attempt INTEGER NOT NULL,
    UNIQUE(run_id,attempt)
);
CREATE TABLE principle_scan_findings (
    run_id TEXT NOT NULL REFERENCES principle_scans(id),
    identity TEXT NOT NULL,
    artifact TEXT NOT NULL,
    revision TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    detail TEXT NOT NULL,
    evidence TEXT NOT NULL CHECK(json_valid(evidence)),
    route TEXT NOT NULL DEFAULT 'pending',
    card INTEGER,
    PRIMARY KEY(run_id,identity)
);
