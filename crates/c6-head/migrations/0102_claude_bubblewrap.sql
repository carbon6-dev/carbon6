-- Machine prerequisites are independent of credential rejection on another host.
CREATE TABLE claude_bubblewrap_failures (
    connection_id TEXT NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
    credential_revision TEXT NOT NULL,
    worker TEXT NOT NULL,
    hosted INTEGER NOT NULL,
    cli_rejected INTEGER NOT NULL,
    PRIMARY KEY (connection_id, credential_revision, worker, hosted)
);
