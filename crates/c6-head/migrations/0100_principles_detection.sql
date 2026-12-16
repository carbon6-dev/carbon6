-- Shadow counts and explicitly opted-in correction drafts.
CREATE TABLE principle_turns (
 realm TEXT NOT NULL, session TEXT NOT NULL, seq INTEGER NOT NULL, pending TEXT,
 drift_at INTEGER, drift_seq INTEGER, drift_text TEXT, PRIMARY KEY(realm,session)
);
CREATE TABLE principle_candidates (
 realm TEXT NOT NULL, source TEXT NOT NULL, event_key TEXT NOT NULL, trigger TEXT NOT NULL,
 evidence TEXT, project TEXT, at INTEGER NOT NULL, status TEXT NOT NULL, card INTEGER,
 PRIMARY KEY(realm,event_key)
);
CREATE INDEX principles_candidates_queue ON principle_candidates(status,at);
CREATE INDEX principles_candidates_limit ON principle_candidates(realm,trigger,at);
