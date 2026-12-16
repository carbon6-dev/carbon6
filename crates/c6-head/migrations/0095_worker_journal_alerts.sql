CREATE TABLE worker_journal_alerts (
    worker_id TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    episode_ms INTEGER NOT NULL,
    PRIMARY KEY (worker_id, kind, episode_ms)
) WITHOUT ROWID;
