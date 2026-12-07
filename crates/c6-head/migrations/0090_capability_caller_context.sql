ALTER TABLE project_capability_runs ADD COLUMN caller_context TEXT;
ALTER TABLE project_capability_runs ADD COLUMN input_key TEXT;
CREATE INDEX project_capability_runs_reuse
    ON project_capability_runs(parent_id, project_id, capability, input_key, created_at DESC);
