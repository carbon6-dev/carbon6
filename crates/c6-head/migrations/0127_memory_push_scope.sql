-- A note write queued a notice for every unarchived session, idle ones
-- included. Converting 6,553 notes queued 17 million. A worker that no longer
-- held an idle session rejected its notice, and the head restored that
-- session's whole log with an empty input. Only sessions in a turn get the
-- notice now. Idle sessions read current notes from their settings before
-- their next turn: memory_rev tells the head to announce a new config_rev.
DROP TRIGGER memory_push_create;
DROP TRIGGER memory_push_change;
DROP TRIGGER memory_push_result;

-- Keep only notices already handed to a worker. Copying them is much faster
-- than deleting millions of rows.
CREATE TABLE memory_push_kept (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    note TEXT NOT NULL,
    version INTEGER NOT NULL,
    session TEXT NOT NULL,
    due INTEGER NOT NULL DEFAULT 0,
    command TEXT UNIQUE
);
INSERT INTO memory_push_kept SELECT * FROM memory_push WHERE command IS NOT NULL;
DROP TABLE memory_push;
ALTER TABLE memory_push_kept RENAME TO memory_push;
CREATE INDEX memory_push_due ON memory_push(due,seq) WHERE command IS NULL;

CREATE TABLE memory_rev (id INTEGER PRIMARY KEY CHECK (id = 1), rev INTEGER NOT NULL);
INSERT INTO memory_rev VALUES (1, 0);

CREATE TRIGGER memory_push_create AFTER INSERT ON records WHEN NEW.collection='memory' BEGIN
    UPDATE memory_rev SET rev = rev + 1;
    INSERT INTO memory_push(note,version,session)
    SELECT NEW.id,NEW.version,id FROM sessions WHERE archived=0
        AND (realm=NEW.realm OR (NEW.realm='commons' AND json_type(NEW.fields,'$.fact')='object'))
        AND status IN ('running','waiting','starting');
END;
CREATE TRIGGER memory_push_change AFTER UPDATE OF fields,version ON records
WHEN NEW.collection='memory' AND (NEW.version<>OLD.version OR NEW.fields<>OLD.fields) BEGIN
    UPDATE memory_rev SET rev = rev + 1;
    INSERT INTO memory_push(note,version,session)
    SELECT NEW.id,NEW.version,id FROM sessions WHERE archived=0
        AND (realm=NEW.realm OR (NEW.realm='commons' AND json_type(NEW.fields,'$.fact')='object'))
        AND status IN ('running','waiting','starting');
END;
CREATE TRIGGER memory_rev_delete AFTER DELETE ON records WHEN OLD.collection='memory' BEGIN
    UPDATE memory_rev SET rev = rev + 1;
END;

-- A worker without the session has nothing to tell: its next start carries
-- current notes. Other rejections retry from the current owner and scope.
CREATE TRIGGER memory_push_result AFTER UPDATE OF state ON commands WHEN NEW.id GLOB 'memory:*' BEGIN
    DELETE FROM memory_push WHERE command=NEW.id AND (NEW.state='done' OR NEW.error LIKE '%unknown session%');
    UPDATE memory_push SET command=NULL,due=unixepoch()*1000+5000 WHERE command=NEW.id AND NEW.state='rejected';
END;

-- Undelivered notices from the conversion carry nothing a session's
-- settings don't. The trigger above clears their queue rows.
UPDATE commands SET state='done' WHERE id GLOB 'memory:*' AND state='pending';

-- A restore made for a rejected notice is followed, in the same transaction,
-- by an input with no text, no model and no attachments. Neither should run:
-- it would load the whole log onto the worker and start an empty turn.
-- Byte 77 is the kind's tag after the two 36-character ids: 0x6A Restore,
-- 0x5A Input.
CREATE TEMP TABLE memory_restores AS
SELECT r.seq AS restore_seq, i.seq AS input_seq FROM commands r JOIN commands i ON i.seq = r.seq + 1 AND i.session_id = r.session_id
WHERE r.state='pending' AND i.state='pending' AND r.text IS NULL AND i.text = '' AND length(i.data) < 200
    AND hex(substr(r.data,77,1))='6A' AND hex(substr(i.data,77,1))='5A';
UPDATE commands SET state='done' WHERE seq IN (SELECT restore_seq FROM memory_restores UNION ALL SELECT input_seq FROM memory_restores);
DROP TABLE memory_restores;
