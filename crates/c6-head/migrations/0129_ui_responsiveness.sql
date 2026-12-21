-- Latest browser snapshot per build, not an additive series. Keep diagnostic
-- payloads out of realm records (history, triggers and indexing).
CREATE TABLE ui_responsiveness (
    build TEXT PRIMARY KEY NOT NULL,
    received INTEGER NOT NULL,
    report TEXT NOT NULL
);
