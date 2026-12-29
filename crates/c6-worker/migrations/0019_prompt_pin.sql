CREATE TABLE prompt_bytes(hash TEXT PRIMARY KEY, body TEXT NOT NULL);
CREATE TABLE prompt_pin(
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    state TEXT NOT NULL, borrowed TEXT, receipt TEXT, receipt_seq INTEGER
);
CREATE TRIGGER release_prompt_bytes AFTER DELETE ON prompt_pin BEGIN
    DELETE FROM prompt_bytes WHERE hash NOT IN (SELECT json_extract(state,'$.pin') FROM prompt_pin
        UNION SELECT json_extract(state,'$.seen') FROM prompt_pin);
END;
