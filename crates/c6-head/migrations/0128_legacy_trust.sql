-- Older heads consumed 0122's NULL marker even when no opening pair
-- survived. Reopen only roots predating that migration, never a strict
-- new start. installed_on has second precision; leave ties alone.
UPDATE sessions SET trusted = NULL
WHERE trusted = 0 AND parent_id IS NULL AND parent_call_id IS NULL
  AND fork_seq IS NULL AND remote_template = '' AND (root_id IS NULL OR root_id = id)
  AND realm NOT IN ('', 'commons')
  AND created_at < (SELECT unixepoch(installed_on) * 1000 FROM _sqlx_migrations WHERE version = 122);
