CREATE TABLE memory_reviews (
    id TEXT PRIMARY KEY,
    realm TEXT NOT NULL,
    doc TEXT NOT NULL,
    rev INTEGER NOT NULL,
    manifest TEXT NOT NULL,
    digest TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',
    decision INTEGER,
    updated_at INTEGER NOT NULL
);
