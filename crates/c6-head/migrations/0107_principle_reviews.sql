-- Append-only evidence, not authorization or a merge gate. No live obligations
-- are settled by these records. Actor identity comes from authenticated RPC.
CREATE TABLE principle_self_checks (
 id TEXT PRIMARY KEY NOT NULL,
 realm TEXT NOT NULL,
 project TEXT NOT NULL,
 actor_session TEXT NOT NULL,
 actor_epoch INTEGER NOT NULL,
 artifact_ref TEXT NOT NULL,
 artifact_version INTEGER NOT NULL,
 payload TEXT NOT NULL CHECK(json_valid(payload)),
 created_at INTEGER NOT NULL,
 UNIQUE(realm,actor_session,artifact_ref,artifact_version,payload)
);
CREATE INDEX principle_self_checks_project ON principle_self_checks(realm,project,created_at);
CREATE TABLE principle_review_baselines (
 id TEXT PRIMARY KEY NOT NULL,
 realm TEXT NOT NULL,
 project TEXT NOT NULL,
 actor_session TEXT NOT NULL,
 payload TEXT NOT NULL CHECK(json_valid(payload)),
 created_at INTEGER NOT NULL
);
CREATE INDEX principle_review_baselines_project ON principle_review_baselines(realm,project,created_at);
