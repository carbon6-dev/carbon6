-- A failed/pending native reset deliberately holds input without settling it.
-- Keep its typed journal proof across head restart; never parse error prose.
ALTER TABLE obligation_turns ADD COLUMN hold_command TEXT;
