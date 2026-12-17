-- Standalone template runs remain separate conversation trees. Only the
-- head records their initiator; never infer it from editable labels.
ALTER TABLE sessions ADD COLUMN authority_parent_id TEXT;
