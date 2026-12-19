-- Preserve the last evidenced phase (and the original state CHECK) underneath
-- a terminal display disposition. Late receipts can still complete the row.
ALTER TABLE obligations ADD COLUMN disposition TEXT CHECK(disposition IN ('unknown','superseded'));
ALTER TABLE obligation_events ADD COLUMN evidence_source TEXT GENERATED ALWAYS AS
    (CASE WHEN source_event LIKE 'legacy:%' THEN 'legacy' WHEN source_event LIKE 'exact:%' THEN 'exact' ELSE 'head' END) VIRTUAL;
CREATE TABLE obligation_cleanup (version INTEGER PRIMARY KEY, completed_at INTEGER NOT NULL);
CREATE INDEX obligation_legacy_open ON obligations(kind,owner_session_id,waiter_id)
    WHERE exact_capable=0 AND disposition IS NULL AND state NOT IN ('acknowledged','abandoned');
CREATE INDEX obligation_report_source ON obligation_report_links(child_id,source_id,parent_id);

-- One shared report can cover a continuation and the original input. Keep
-- separate calls with independent report IDs independent, even on one child.
CREATE TRIGGER obligation_shared_report AFTER INSERT ON obligation_report_links BEGIN
    UPDATE obligations SET disposition='superseded',deadline_at=NULL,next_action_at=NULL,revision=revision+1
    WHERE kind='subagent' AND owner_session_id=NEW.child_id AND waiter_id=NEW.parent_id
      AND disposition IS NULL AND state IN ('created','started','finished')
      AND idempotency_key IN (SELECT source_id FROM obligation_report_links
        WHERE report_id=NEW.report_id AND child_id=NEW.child_id AND parent_id=NEW.parent_id)
      AND id != (SELECT o.id FROM obligations o JOIN obligation_report_links l ON l.source_id=o.idempotency_key
        AND l.child_id=o.owner_session_id AND l.parent_id=o.waiter_id
        WHERE l.report_id=NEW.report_id AND l.child_id=NEW.child_id AND l.parent_id=NEW.parent_id AND o.kind='subagent'
        ORDER BY o.created_at DESC,o.rowid DESC LIMIT 1);
END;
CREATE TRIGGER obligation_disposition AFTER UPDATE OF disposition ON obligations
WHEN NEW.disposition IS NOT NULL AND OLD.disposition IS NULL BEGIN
    INSERT OR IGNORE INTO obligation_events VALUES(NEW.id,'legacy:'||NEW.disposition,NEW.disposition,NEW.state_since,NEW.idempotency_key);
END;
