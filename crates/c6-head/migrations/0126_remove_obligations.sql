-- Stop projections on live tables before removing their destinations.
DROP TRIGGER obligations_release;
DROP TRIGGER obligations_rebind;
DROP TRIGGER obligations_erase;
DROP TRIGGER obligations_rename;
DROP TRIGGER obligations_wait;
DROP TRIGGER obligations_bind_child;
DROP TRIGGER obligations_report;
DROP TRIGGER obligations_card;
DROP TRIGGER obligations_card_changed;
DROP VIEW obligation_waits;

-- These retired tables reference the ledger and may already have been
-- removed by the post-migration memory conversion on an earlier startup.
DROP TABLE IF EXISTS principle_receipts;
DROP TABLE IF EXISTS principle_deliveries;
DROP TABLE obligation_cleanup;
DROP TABLE obligation_report_links;
DROP TABLE obligation_work_inputs;
DROP TABLE obligation_turns;
DROP TABLE obligation_workers;
DROP TABLE obligation_delegation_keys;
DROP TABLE obligations_backfill;
DROP TABLE obligation_outbox;
DROP TABLE obligation_events;
DROP TABLE obligations;

-- Do not dispatch stale reminders or artifact hand-offs after an upgrade.
-- Keep original remote report commands and normal queued notifications.
UPDATE commands SET state='done' WHERE state IN ('pending','held') AND text IS NULL
    AND (id GLOB 'obligation:*' OR id GLOB 'handoff:*');
-- Already delivered reminders have a separate queue projection. Retire it
-- without deleting historical events or ordinary user-authored inputs.
UPDATE notice_holds SET consumed=1,needs_you=0
    WHERE (command_id GLOB 'obligation:*' OR command_id GLOB 'handoff:*')
    AND NOT EXISTS (SELECT 1 FROM commands WHERE id=command_id AND text IS NOT NULL);
UPDATE sessions SET
    notice_waiting_at=(SELECT MAX(at) FROM notice_holds WHERE session_id=sessions.id AND consumed=0 AND needs_you=1),
    notices_proceeding=EXISTS(SELECT 1 FROM notice_holds WHERE session_id=sessions.id AND consumed=0 AND needs_you=0)
    WHERE EXISTS (SELECT 1 FROM notice_holds WHERE session_id=sessions.id
        AND (command_id GLOB 'obligation:*' OR command_id GLOB 'handoff:*'));
DELETE FROM settings WHERE key IN ('obligation','obligations')
    OR key GLOB 'obligations.*' OR key GLOB 'obligations@*';
DELETE FROM records WHERE collection='prompts' AND
    (json_extract(fields,'$.name') IN ('obligation','obligations')
     OR json_extract(fields,'$.name') GLOB 'obligation.*'
     OR json_extract(fields,'$.name') GLOB 'obligations.*');
