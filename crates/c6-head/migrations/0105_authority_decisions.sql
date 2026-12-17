-- Pending routing is head-owned, never taken from producer-supplied context.
-- Keep the original deadline independent of the delegate's response window.
ALTER TABLE decisions ADD COLUMN delegate_session TEXT;
ALTER TABLE decisions ADD COLUMN delegate_grant INTEGER;
ALTER TABLE decisions ADD COLUMN delegate_until INTEGER;
CREATE INDEX decisions_delegated ON decisions(delegate_until) WHERE delegate_session IS NOT NULL;

-- Human intervention, supersession and withdrawal also end the assignment.
CREATE TRIGGER decisions_end_assignment AFTER UPDATE OF state ON decisions
WHEN NEW.delegate_session IS NOT NULL AND NEW.state <> 'open'
BEGIN
    UPDATE decisions SET delegate_session = NULL, delegate_grant = NULL, delegate_until = NULL WHERE id = NEW.id;
END;
