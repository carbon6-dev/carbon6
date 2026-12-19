-- A draft is deliberately not a record: it cannot appear in recall, search,
-- exports of the memory collection, or the worker's live notification queue.
CREATE TABLE memory_proposals (
    id TEXT PRIMARY KEY NOT NULL,
    realm TEXT NOT NULL,
    source TEXT NOT NULL,
    note TEXT NOT NULL CHECK(json_valid(note)),
    created_at INTEGER NOT NULL
);
CREATE INDEX memory_pending ON memory_proposals(realm,created_at);

-- Retain the mapping even if the user later removes the imported note.
CREATE TABLE memory_imports (
    realm TEXT NOT NULL,
    provenance TEXT NOT NULL,
    note_id TEXT NOT NULL UNIQUE,
    PRIMARY KEY(realm,provenance)
);

-- Split project opt-ins and deterministic matchers from the legacy scan settings.
INSERT INTO settings(key,value)
SELECT 'corrections' || substr(key,11),
       json_remove(value,'$.scan_places','$.product_project','$.fallback','$.fallback_per_hour','$.context_tokens','$.item_cap')
FROM settings WHERE key='principles' OR key GLOB 'principles@*';
UPDATE settings SET value=json_remove(value,'$.enabled_projects','$.phrases','$.overrides','$.drift_days','$.fallback','$.fallback_per_hour','$.context_tokens','$.item_cap')
WHERE key='principles' OR key GLOB 'principles@*';

ALTER TABLE principle_turns RENAME TO correction_turns;
ALTER TABLE correction_turns ADD COLUMN drift_project TEXT;
ALTER TABLE principle_candidates RENAME TO correction_candidates;
ALTER TABLE correction_candidates ADD COLUMN proposal TEXT;
UPDATE correction_candidates SET status='disabled', evidence=NULL WHERE status='queued' AND trigger='fallback';

-- Capture candidates in the write transaction, including collection writes,
-- imports and promotions. Never copy note contents into the retry queue.
CREATE TABLE memory_push (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    note TEXT NOT NULL,
    version INTEGER NOT NULL,
    session TEXT NOT NULL,
    due INTEGER NOT NULL DEFAULT 0,
    command TEXT UNIQUE
);
CREATE INDEX memory_push_due ON memory_push(due,seq) WHERE command IS NULL;

CREATE TRIGGER memory_push_create AFTER INSERT ON records WHEN NEW.collection='memory' BEGIN
    INSERT INTO memory_push(note,version,session)
    SELECT NEW.id,NEW.version,id FROM sessions WHERE archived=0
        AND (realm=NEW.realm OR (NEW.realm='commons' AND json_type(NEW.fields,'$.fact')='object'))
        AND status IN ('running','waiting','starting','idle');
END;
CREATE TRIGGER memory_push_change AFTER UPDATE OF fields,version ON records
WHEN NEW.collection='memory' AND (NEW.version<>OLD.version OR NEW.fields<>OLD.fields) BEGIN
    INSERT INTO memory_push(note,version,session)
    SELECT NEW.id,NEW.version,id FROM sessions WHERE archived=0
        AND (realm=NEW.realm OR (NEW.realm='commons' AND json_type(NEW.fields,'$.fact')='object'))
        AND status IN ('running','waiting','starting','idle');
END;

-- Normal command delivery handles disconnects and restarts. On explicit
-- rejection, retry from the current owner and scope after a short backoff.
CREATE TRIGGER memory_push_result AFTER UPDATE OF state ON commands WHEN NEW.id GLOB 'memory:*' BEGIN
    DELETE FROM memory_push WHERE command=NEW.id AND NEW.state='done';
    UPDATE memory_push SET command=NULL,due=unixepoch()*1000+5000 WHERE command=NEW.id AND NEW.state='rejected';
END;
