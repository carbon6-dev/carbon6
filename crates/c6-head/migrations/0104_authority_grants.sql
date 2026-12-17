CREATE TABLE authority_settings (
    realm TEXT PRIMARY KEY NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    timeout_minutes INTEGER NOT NULL DEFAULT 15 CHECK(timeout_minutes BETWEEN 1 AND 1440)
);
CREATE TABLE authority_grants (
    id INTEGER PRIMARY KEY,
    realm TEXT NOT NULL,
    session_id TEXT NOT NULL,
    includes_descendants INTEGER NOT NULL,
    scopes TEXT NOT NULL,
    expires_at INTEGER,
    granted_by TEXT NOT NULL,
    granted_at INTEGER NOT NULL,
    revoked_at INTEGER,
    origin TEXT NOT NULL CHECK(origin IN ('default','explicit'))
);
CREATE INDEX authority_session ON authority_grants(session_id,realm,id DESC);
CREATE INDEX authority_realm ON authority_grants(realm,id DESC);
CREATE TABLE authority_audit (
    id INTEGER PRIMARY KEY,
    grant_id INTEGER NOT NULL REFERENCES authority_grants(id),
    session_id TEXT NOT NULL,
    op TEXT NOT NULL,
    target TEXT NOT NULL,
    at INTEGER NOT NULL
);
CREATE INDEX authority_actions ON authority_audit(grant_id,id DESC);
