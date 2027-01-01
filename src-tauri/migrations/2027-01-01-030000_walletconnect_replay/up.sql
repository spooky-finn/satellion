CREATE TABLE walletconnect_replay (
    digest BLOB NOT NULL PRIMARY KEY,
    expires_at BIGINT NOT NULL
);
CREATE INDEX walletconnect_replay_expiry ON walletconnect_replay (expires_at);
