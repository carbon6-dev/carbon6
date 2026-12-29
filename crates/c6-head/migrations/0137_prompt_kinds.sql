-- Prompt records use the collection's JSON columns, including realm overrides.
UPDATE records SET fields=json_set(fields,'$.kind',CASE json_extract(fields,'$.name')
    WHEN 'session.base' THEN 'Guidance' WHEN 'session.side_chat' THEN 'Guidance'
    ELSE 'Default' END) WHERE collection='prompts';
ALTER TABLE records ADD COLUMN prompt_kind TEXT GENERATED ALWAYS AS
    (CASE WHEN collection='prompts' THEN json_extract(fields,'$.kind') END) VIRTUAL;

-- A persistent command token survives offline workers and coalesced lazy refreshes.
ALTER TABLE sessions ADD COLUMN prompt_fold TEXT NOT NULL DEFAULT '';
