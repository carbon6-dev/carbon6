-- Stable public revision ids, including edits from the legacy list editor.
-- Bodies and authors remain in the system collection's record_history.
CREATE TABLE skill_versions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    record_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    UNIQUE(record_id, revision)
);
INSERT INTO skill_versions(record_id, revision)
SELECT h.record_id, h.version FROM record_history h JOIN records r ON r.id=h.record_id
WHERE r.collection='skills' ORDER BY h.changed_at,h.record_id,h.version;
CREATE TRIGGER skill_history AFTER INSERT ON record_history
WHEN EXISTS (SELECT 1 FROM records WHERE id=NEW.record_id AND collection='skills')
BEGIN
    INSERT OR IGNORE INTO skill_versions(record_id,revision) VALUES(NEW.record_id,NEW.version);
END;

CREATE TABLE skill_loads (
    session_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    name TEXT NOT NULL,
    version INTEGER NOT NULL,
    at INTEGER NOT NULL,
    outcome TEXT,
    PRIMARY KEY(session_id,seq)
);
CREATE INDEX skill_loads_by_version ON skill_loads(version,at);
CREATE INDEX skill_loads_open ON skill_loads(session_id) WHERE outcome IS NULL;
