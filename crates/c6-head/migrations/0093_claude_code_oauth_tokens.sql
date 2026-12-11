CREATE TABLE claude_code_oauth_tokens (
    connection_id TEXT PRIMARY KEY NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
    ciphertext BLOB NOT NULL
);
