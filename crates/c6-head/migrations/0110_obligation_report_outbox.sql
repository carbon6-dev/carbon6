-- Only newly queued reports to exact-capable destinations opt in. Historical
-- rows and old workers retain their existing transport/alert path.
ALTER TABLE obligation_outbox ADD COLUMN command_id TEXT;
ALTER TABLE obligation_outbox ADD COLUMN deadline_at INTEGER;
ALTER TABLE obligation_outbox ADD COLUMN grace_ms INTEGER;
ALTER TABLE obligation_outbox ADD COLUMN rung INTEGER NOT NULL DEFAULT 0;
ALTER TABLE obligation_outbox ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE obligation_outbox ADD COLUMN rejected_at INTEGER;
ALTER TABLE obligation_outbox ADD COLUMN error_class TEXT;
CREATE UNIQUE INDEX obligation_report_command ON obligation_outbox(command_id) WHERE intent='report';
CREATE INDEX obligation_report_retry_due ON obligation_outbox(next_action_at) WHERE intent='report' AND state!='acknowledged';
CREATE INDEX obligation_report_deadline_due ON obligation_outbox(deadline_at) WHERE intent='report' AND state!='acknowledged';
CREATE INDEX obligation_report_lease_due ON obligation_outbox(lease_until) WHERE intent='report' AND state!='acknowledged';
