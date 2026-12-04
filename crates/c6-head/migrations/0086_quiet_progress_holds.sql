-- Older heads could mistake quiet subagent progress for a held notice.
-- Rebuild affected projections in Rust, where the protobuf can be decoded.
INSERT OR IGNORE INTO notice_holds_backfill SELECT DISTINCT session_id FROM notice_holds WHERE consumed = 0;
