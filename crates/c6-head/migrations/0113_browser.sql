CREATE TABLE browser_policy (
    realm TEXT PRIMARY KEY NOT NULL,
    policy TEXT NOT NULL
);

-- NULL ok means dispatch was authorized but completion has not been reported.
CREATE TABLE browser_audit (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    grant_id INTEGER NOT NULL,
    realm TEXT NOT NULL,
    at INTEGER NOT NULL,
    action TEXT NOT NULL,
    origin TEXT,
    ok INTEGER
);
