-- Versioned principles follow the passive obligations projection.
CREATE TABLE principles (
 realm TEXT NOT NULL, id TEXT NOT NULL, version INTEGER NOT NULL,
 scope TEXT NOT NULL, scope_ref TEXT NOT NULL, payload TEXT NOT NULL,
 state TEXT NOT NULL, card INTEGER NOT NULL UNIQUE, proposer TEXT NOT NULL,
 accepter TEXT, accepted_at INTEGER, predecessor TEXT, successor TEXT,
 PRIMARY KEY(realm,id,version)
);
CREATE UNIQUE INDEX principles_active ON principles(realm,id) WHERE state='active';
CREATE INDEX principles_scope ON principles(realm,scope,scope_ref,state);
CREATE TABLE principle_history (
 revision INTEGER PRIMARY KEY AUTOINCREMENT, realm TEXT NOT NULL, id TEXT NOT NULL,
 version INTEGER NOT NULL, state TEXT NOT NULL, card INTEGER NOT NULL,
 at INTEGER NOT NULL, payload TEXT NOT NULL
);
CREATE INDEX principles_history_lookup ON principle_history(realm,id,version,revision);
