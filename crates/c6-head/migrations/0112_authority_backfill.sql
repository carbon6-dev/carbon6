-- Widen the origin CHECK without changing grant IDs or audit references.
ALTER TABLE authority_grants RENAME TO old_authority_grants;
ALTER TABLE authority_audit RENAME TO old_authority_audit;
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
    origin TEXT NOT NULL CHECK(origin IN ('default','explicit','backfill'))
);
CREATE TABLE authority_audit (
    id INTEGER PRIMARY KEY,
    grant_id INTEGER NOT NULL REFERENCES authority_grants(id),
    session_id TEXT NOT NULL,
    op TEXT NOT NULL,
    target TEXT NOT NULL,
    at INTEGER NOT NULL
);
INSERT INTO authority_grants SELECT * FROM old_authority_grants;
INSERT INTO authority_audit SELECT * FROM old_authority_audit;
DROP TABLE old_authority_audit;
DROP TABLE old_authority_grants;
CREATE INDEX authority_session ON authority_grants(session_id,realm,id DESC);
CREATE INDEX authority_realm ON authority_grants(realm,id DESC);
CREATE INDEX authority_actions ON authority_audit(grant_id,id DESC);

CREATE TABLE authority_backfill (
    realm TEXT PRIMARY KEY NOT NULL, -- '' is the completion marker and aggregate
    summary TEXT NOT NULL
);
