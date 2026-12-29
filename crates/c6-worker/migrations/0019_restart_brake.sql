CREATE TABLE restart_brake (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    previous_ms INTEGER,
    last_ms INTEGER NOT NULL,
    tripped INTEGER NOT NULL
);
