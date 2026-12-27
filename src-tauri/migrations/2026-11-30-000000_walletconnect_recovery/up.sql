CREATE TABLE walletconnect_broadcasts (
    hash TEXT PRIMARY KEY NOT NULL,
    chain BIGINT NOT NULL,
    sender TEXT NOT NULL,
    intent TEXT NOT NULL,
    nonce TEXT NOT NULL,
    accepted BOOLEAN NOT NULL DEFAULT 0,
    published BOOLEAN NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX wc_matching_intent ON walletconnect_broadcasts(sender, chain, intent);
