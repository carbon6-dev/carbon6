CREATE TABLE topology_batches (
    lead TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (lead, id)
) WITHOUT ROWID;
