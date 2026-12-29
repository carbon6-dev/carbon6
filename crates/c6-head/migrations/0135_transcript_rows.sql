-- Generations coexist during an upgrade. The build cursor and its rows always
-- commit together. This is a projection, never the source of session events.
CREATE TABLE transcript_heads (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    last_seq INTEGER NOT NULL
) WITHOUT ROWID;
-- Raw imports and repairs needn't know about the index. No scan on startup.
CREATE TRIGGER transcript_watermark AFTER INSERT ON events WHEN EXISTS (SELECT 1 FROM sessions WHERE id=new.session_id) BEGIN
    INSERT INTO transcript_heads VALUES (new.session_id,new.seq)
    ON CONFLICT(session_id) DO UPDATE SET last_seq=max(last_seq,excluded.last_seq);
END;
CREATE TABLE transcript_builds (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    through INTEGER NOT NULL,
    state TEXT NOT NULL,
    PRIMARY KEY(session_id, version)
) WITHOUT ROWID;
CREATE TABLE transcript_rows (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    version INTEGER NOT NULL,
    row INTEGER NOT NULL,
    seq_first INTEGER NOT NULL,
    seq_last INTEGER NOT NULL,
    kind TEXT NOT NULL,
    prompt_no INTEGER,
    turn INTEGER,
    summary TEXT,
    summary_key TEXT,
    folded TEXT,
    ts INTEGER NOT NULL,
    prompt TEXT,
    PRIMARY KEY(session_id, version, row)
) WITHOUT ROWID;
CREATE INDEX transcript_seq ON transcript_rows(session_id,version,seq_last);
CREATE INDEX transcript_time ON transcript_rows(session_id,version,ts,row);
CREATE INDEX transcript_prompts ON transcript_rows(session_id,version,prompt_no) WHERE prompt_no IS NOT NULL;
CREATE INDEX transcript_inputs ON transcript_rows(session_id,version,ts,seq_first) WHERE prompt IS NOT NULL;
CREATE INDEX transcript_summary ON transcript_rows(session_id,version,summary_key,row) WHERE summary_key IS NOT NULL;
