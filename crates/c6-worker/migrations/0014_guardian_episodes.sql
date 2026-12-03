-- Worker-local suppression must outlive reconnects, inventory refreshes and restarts.
CREATE TABLE guardian_episodes (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    state BLOB NOT NULL
);
