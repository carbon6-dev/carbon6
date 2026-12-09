-- Incognito metering contains no session key, precise timestamp, or labels.
CREATE TABLE incognito_usage (
    day TEXT NOT NULL,
    realm TEXT NOT NULL,
    model TEXT NOT NULL,
    keep_warm INTEGER NOT NULL,
    calls INTEGER NOT NULL,
    input INTEGER NOT NULL,
    output INTEGER NOT NULL,
    cache_read INTEGER NOT NULL,
    cache_write INTEGER NOT NULL,
    PRIMARY KEY (day, realm, model, keep_warm)
);
