DROP TABLE task_shifts;

DELETE FROM settings
WHERE key GLOB 'decision_backfill_v1:*'
   OR substr(key, 1, instr(key || '@', '@') - 1) IN (
       'decision_clarity', 'decision_backfill_enabled',
       'decision_backfill_batch_size', 'decision_backfill_model_call_cap'
   );

UPDATE settings SET value = json_remove(value, '$.keep_warm.task_shift_enabled')
WHERE (key = 'subagent_limits' OR key GLOB 'subagent_limits@*')
  AND json_valid(value) AND json_type(value, '$.keep_warm.task_shift_enabled') IS NOT NULL;

-- Retire defaults and overrides, leaving historical records and decision revisions intact.
DELETE FROM records WHERE collection = 'prompts'
  AND json_extract(fields, '$.name') IN ('session.task_shift', 'session.handover', 'decision.rewrite');
