-- The watchdog toggles this singleton to exercise a real durable commit.
CREATE TABLE journal_probe (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    generation INTEGER NOT NULL CHECK (generation IN (0, 1))
);
