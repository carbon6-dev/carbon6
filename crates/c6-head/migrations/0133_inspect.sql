CREATE TABLE request_index(
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    request_id TEXT NOT NULL, seq INTEGER NOT NULL, manifest TEXT NOT NULL,
    PRIMARY KEY(session_id, request_id), UNIQUE(session_id, seq)
);
