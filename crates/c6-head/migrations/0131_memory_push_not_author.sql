-- The session that wrote or changed a note already has it: notifying it
-- costs an extra model call and repeats what is in its context. Only the
-- other running sessions in scope hear about the change.
DROP TRIGGER memory_push_create;
CREATE TRIGGER memory_push_create AFTER INSERT ON records WHEN NEW.collection='memory' BEGIN
    UPDATE memory_rev SET rev = rev + 1;
    INSERT INTO memory_push(note,version,session)
    SELECT NEW.id,NEW.version,id FROM sessions WHERE archived=0
        AND (realm=NEW.realm OR (NEW.realm='commons' AND json_type(NEW.fields,'$.fact')='object'))
        AND status IN ('running','waiting','starting')
        AND 'session:'||id IS NOT NEW.updated_by;
END;
DROP TRIGGER memory_push_change;
CREATE TRIGGER memory_push_change AFTER UPDATE OF fields,version ON records
WHEN NEW.collection='memory' AND (NEW.version<>OLD.version OR NEW.fields<>OLD.fields) BEGIN
    UPDATE memory_rev SET rev = rev + 1;
    INSERT INTO memory_push(note,version,session)
    SELECT NEW.id,NEW.version,id FROM sessions WHERE archived=0
        AND (realm=NEW.realm OR (NEW.realm='commons' AND json_type(NEW.fields,'$.fact')='object'))
        AND status IN ('running','waiting','starting')
        AND 'session:'||id IS NOT NEW.updated_by;
END;
