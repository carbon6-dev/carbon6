-- Only an exact, full session read can stand in for a legacy client's missing version.
CREATE TABLE memory_reads (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    note_id TEXT NOT NULL REFERENCES records(id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    PRIMARY KEY (session_id, note_id)
);
CREATE INDEX memory_reads_note ON memory_reads(note_id);
