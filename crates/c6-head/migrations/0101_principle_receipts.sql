-- Injection is not acknowledgment. One immutable session-bound receipt per recall.
CREATE TABLE principle_receipts (
    id TEXT PRIMARY KEY NOT NULL,
    realm TEXT NOT NULL,
    obligation_id TEXT NOT NULL UNIQUE REFERENCES obligations(id),
    actor_session TEXT NOT NULL,
    actor_role TEXT NOT NULL,
    actor_epoch INTEGER NOT NULL,
    purpose TEXT NOT NULL CHECK(purpose = 'recall'),
    payload TEXT NOT NULL CHECK(json_valid(payload)),
    conflict_card INTEGER REFERENCES decisions(id),
    created_at INTEGER NOT NULL
);
-- A placement change needs a new quiet-boundary proof, not a fabricated receipt.
CREATE TABLE principle_deliveries (
    obligation_id TEXT NOT NULL REFERENCES obligations(id),
    epoch INTEGER NOT NULL,
    journal_seq INTEGER NOT NULL,
    PRIMARY KEY(obligation_id,epoch)
);
