-- Rebuild rather than assigning decimal strings to BIGINT/INTEGER columns.
-- SQLite numeric affinity would convert large values to imprecise floats.
ALTER TABLE transactions RENAME TO transactions_legacy;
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
    amount          TEXT  NOT NULL,
    fee             TEXT,
    block_height    BIGINT,
    chain_data      TEXT,
    created_at      BIGINT  NOT NULL,
    confirmed_at    BIGINT
);

CREATE INDEX idx_tx_lookup ON transactions (
    wallet_name,
    chain,
    account_index,
    created_at DESC
);

INSERT INTO transactions
SELECT tx_hash, wallet_name, chain, account_index, direction, status, from_address, to_address,
       CASE WHEN chain = 'ethereum' AND json_valid(chain_data)
            THEN coalesce(json_extract(chain_data, '$.amount_base_units'), CAST(amount AS TEXT))
            ELSE CAST(amount AS TEXT) END,
       CAST(fee AS TEXT), block_height, chain_data, created_at, confirmed_at
FROM transactions_legacy;
DROP TABLE transactions_legacy;

CREATE TRIGGER immutable_transaction BEFORE UPDATE OF
    tx_hash, wallet_name, chain, account_index, direction, from_address,
    to_address, amount, fee, chain_data, created_at ON transactions
BEGIN
    SELECT RAISE(ABORT, 'cannot modify transaction intent');
END;

-- No payloads, addresses, wallet names, key material or signatures.
CREATE TABLE transaction_events (
    id INTEGER PRIMARY KEY,
    source TEXT NOT NULL,
    tx_hash TEXT NOT NULL,
    event TEXT NOT NULL,
    recorded_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
);
CREATE TRIGGER immutable_event BEFORE UPDATE ON transaction_events
BEGIN
    SELECT RAISE(ABORT, 'cannot edit transaction events');
END;
CREATE TRIGGER retain_event BEFORE DELETE ON transaction_events
BEGIN
    SELECT RAISE(ABORT, 'cannot remove transaction events');
END;

CREATE TRIGGER signed_tx AFTER INSERT ON transactions WHEN NEW.status = 'uncertain'
BEGIN
    INSERT INTO transaction_events(source, tx_hash, event)
    VALUES(NEW.chain, NEW.tx_hash, 'signed'), (NEW.chain, NEW.tx_hash, 'uncertain');
END;
CREATE TRIGGER retried_tx AFTER UPDATE OF status ON transactions WHEN NEW.status = 'uncertain'
BEGIN
    INSERT INTO transaction_events(source, tx_hash, event)
    VALUES(NEW.chain, NEW.tx_hash, 'signed'), (NEW.chain, NEW.tx_hash, 'uncertain');
END;
CREATE TRIGGER changed_tx AFTER UPDATE OF status ON transactions WHEN OLD.status <> NEW.status
BEGIN
    INSERT INTO transaction_events(source, tx_hash, event) VALUES(NEW.chain, NEW.tx_hash, NEW.status);
END;

-- WalletConnect keeps one mutable recovery row per intent. Preserve the
-- sequence of previous submission hashes even when a retry replaces it.
CREATE TRIGGER wc_signed AFTER INSERT ON walletconnect_broadcasts
BEGIN
    INSERT INTO transaction_events(source, tx_hash, event)
    VALUES('walletconnect', NEW.hash, 'signed'), ('walletconnect', NEW.hash, 'uncertain');
END;
CREATE TRIGGER wc_retry AFTER UPDATE OF hash ON walletconnect_broadcasts
BEGIN
    INSERT INTO transaction_events(source, tx_hash, event)
    VALUES('walletconnect', NEW.hash, 'signed'), ('walletconnect', NEW.hash, 'uncertain');
END;
CREATE TRIGGER wc_accepted AFTER UPDATE OF accepted ON walletconnect_broadcasts WHEN NEW.accepted
BEGIN
    INSERT INTO transaction_events(source, tx_hash, event) VALUES('walletconnect', NEW.hash, 'pending');
END;
CREATE TRIGGER wc_published AFTER UPDATE OF published ON walletconnect_broadcasts WHEN NEW.published
BEGIN
    INSERT INTO transaction_events(source, tx_hash, event) VALUES('walletconnect', NEW.hash, 'published');
END;
