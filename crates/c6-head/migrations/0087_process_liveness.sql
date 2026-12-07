-- Worker observations use a stable key within the owning session. A wake and
-- its escalation cursor are committed together; journal progress does not
-- resolve an episode while the same process is still stalled.
ALTER TABLE liveness_incidents ADD COLUMN process_incident_id TEXT;
ALTER TABLE liveness_incidents ADD COLUMN process_task_id TEXT;
ALTER TABLE liveness_incidents ADD COLUMN process_stalled_since_ms INTEGER;
ALTER TABLE liveness_incidents ADD COLUMN process_last_recipient TEXT;
ALTER TABLE liveness_incidents ADD COLUMN process_last_issued_at INTEGER;
CREATE UNIQUE INDEX liveness_process_key ON liveness_incidents(session_id, process_incident_id)
    WHERE process_incident_id IS NOT NULL;
