-- Replay may resolve the loss before the first post-attach sweep. Keep
-- the obligation to correct a delivered notice independent of resolved_at.
ALTER TABLE liveness_incidents ADD COLUMN reconnect_pending INTEGER NOT NULL DEFAULT 0;
UPDATE liveness_incidents SET reconnect_pending = 1
WHERE kind = 'lost' AND cause LIKE 'worker disconnected for %' AND resolved_at IS NULL AND worker_id IS NOT NULL;
CREATE INDEX liveness_reconnect ON liveness_incidents(worker_id) WHERE reconnect_pending = 1;
