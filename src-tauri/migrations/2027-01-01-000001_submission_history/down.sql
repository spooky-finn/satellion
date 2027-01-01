-- Refuse a rollback that would silently truncate a transaction.
CREATE TEMP TABLE valid_legacy (ok INTEGER CHECK (ok = 1));
INSERT INTO valid_legacy SELECT 0 FROM transactions
WHERE CAST(CAST(amount AS INTEGER) AS TEXT) <> amount OR CAST(fee AS INTEGER) > 2147483647;
DROP TABLE valid_legacy;
DROP TRIGGER wc_signed;
DROP TRIGGER wc_retry;
DROP TRIGGER wc_accepted;
DROP TRIGGER wc_published;
DROP TABLE transaction_events;
DROP TRIGGER immutable_transaction;
DROP TRIGGER signed_tx;
DROP TRIGGER changed_tx;
DROP TRIGGER retried_tx;
ALTER TABLE transactions RENAME TO transactions_exact;
DROP INDEX idx_tx_lookup;
CREATE TABLE transactions (
    tx_hash         TEXT PRIMARY KEY,
    wallet_name     TEXT    NOT NULL,
    chain           TEXT    NOT NULL,
    account_index   INTEGER NOT NULL,
    direction       SMALLINT NOT NULL,
    status          TEXT    NOT NULL,
    from_address    TEXT,
    to_address      TEXT,
    amount          BIGINT  NOT NULL,
    fee             INTEGER,
    block_height    BIGINT,
    chain_data      OBJECT,
    created_at      BIGINT  NOT NULL,
    confirmed_at    BIGINT
);

CREATE INDEX idx_tx_lookup ON transactions (
    wallet_name,
    chain,
    account_index,
    created_at DESC
);
INSERT INTO transactions SELECT * FROM transactions_exact;
DROP TABLE transactions_exact;
