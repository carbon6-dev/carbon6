-- Disposable, lazy checkpoints. Reader names include a format version.
CREATE TABLE history_folds (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    reader TEXT NOT NULL,
    through INTEGER NOT NULL,
    state TEXT NOT NULL,
    PRIMARY KEY(session_id, reader)
) WITHOUT ROWID;
