CREATE TABLE request_parts(hash TEXT PRIMARY KEY, body TEXT NOT NULL);
CREATE TABLE request_refs(
    session_id TEXT NOT NULL, request_id TEXT NOT NULL, ts INTEGER NOT NULL,
    position INTEGER NOT NULL, hash TEXT NOT NULL REFERENCES request_parts(hash),
    PRIMARY KEY(session_id, request_id, position)
);
CREATE INDEX request_ref_hash ON request_refs(hash);
CREATE INDEX request_ref_expiry ON request_refs(ts);
