-- A session can opt in or out on an inherited grant without copying its
-- authority or changing what siblings and descendants inherit.
CREATE TABLE authority_browser_areas (
    grant_id INTEGER NOT NULL REFERENCES authority_grants(id),
    session_id TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    expires_at INTEGER,
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (grant_id, session_id)
);
