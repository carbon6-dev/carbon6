-- Only a root can carry start provenance. NULL marks legacy roots whose
-- opening commands still need to be checked on the first startup.
ALTER TABLE sessions ADD COLUMN trusted INTEGER DEFAULT 0;
UPDATE sessions SET trusted = CASE
    -- These two origins were stamped only for authenticated user starts.
    -- Manual grants (and revocations) say nothing about the start.
    WHEN EXISTS (SELECT 1 FROM authority_grants g WHERE g.session_id=sessions.id
                 AND g.realm=sessions.realm AND g.origin IN ('default','backfill')) THEN 1
    ELSE NULL END
WHERE parent_id IS NULL AND authority_parent_id IS NULL AND parent_call_id IS NULL
  AND fork_seq IS NULL AND remote_template='' AND (root_id IS NULL OR root_id=id)
  AND realm NOT IN ('','commons');
ALTER TABLE sessions DROP COLUMN authority_parent_id;

DROP TRIGGER decisions_end_assignment;
DROP INDEX decisions_delegated;
ALTER TABLE decisions DROP COLUMN delegate_session;
ALTER TABLE decisions DROP COLUMN delegate_grant;
ALTER TABLE decisions DROP COLUMN delegate_until;

DROP TABLE authority_audit;
DROP TABLE authority_grants;
DROP TABLE authority_settings;
DROP TABLE authority_backfill;
DROP TABLE agent_writers;
DELETE FROM settings WHERE key IN ('authority','docs') OR key GLOB 'authority@*' OR key GLOB 'docs@*';
