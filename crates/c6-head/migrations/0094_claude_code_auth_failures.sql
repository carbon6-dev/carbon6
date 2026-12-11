CREATE TABLE claude_code_auth_failures (
    connection_id TEXT NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
    credential_revision TEXT NOT NULL,
    worker TEXT NOT NULL,
    os_user TEXT NOT NULL,
    rejected_at_ms INTEGER NOT NULL,
    PRIMARY KEY (connection_id, credential_revision)
);
