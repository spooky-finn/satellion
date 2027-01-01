use chrono::{TimeZone, Utc};
use diesel::{prelude::*, r2d2::ConnectionManager};
use r2d2::Pool;
use serde::{Deserialize, Serialize};
use specta::Type;
use strum::FromRepr;
use strum::{AsRefStr, Display, EnumString};

use crate::{
    config::BlockChain, repository::base_repository::BaseRepository, schema::transactions,
};

#[repr(i16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, FromRepr)]
#[serde(rename_all = "lowercase")]
pub enum TxDirection {
    Incoming = 0,
    Outgoing = 1,
    SelfTransfer = 2,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, AsRefStr, Display, EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum TxStatus {
    Uncertain,
    Pending,
    Replaced,
    Confirmed,
    Failed,
}

fn chain_as_str(chain: BlockChain) -> &'static str {
    match chain {
        BlockChain::Bitcoin => "bitcoin",
        BlockChain::Ethereum => "ethereum",
    }
}

fn chain_from_str(s: &str) -> Result<BlockChain, String> {
    match s {
        "bitcoin" => Ok(BlockChain::Bitcoin),
        "ethereum" => Ok(BlockChain::Ethereum),
        other => Err(format!("unknown chain: {other}")),
    }
}

fn unix_timestamp_to_iso(ts: i64) -> Result<String, String> {
    Utc.timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.to_rfc3339())
        .ok_or_else(|| format!("invalid unix timestamp: {ts}"))
}

/// Inputs for inserting a new transaction record. `chain_data` is the
/// chain-specific JSON payload — see e.g. [`BtcChainData`] / [`EthChainData`].
#[derive(Debug, Clone)]
pub struct NewTx {
    pub wallet_name: String,
    pub chain: BlockChain,
    pub account_index: i32,
    pub tx_hash: String,
    pub direction: TxDirection,
    pub status: TxStatus,
    pub from_address: Option<String>,
    pub to_address: Option<String>,
    pub amount: String,
    pub fee: Option<String>,
    pub block_height: Option<i64>,
    pub chain_data: serde_json::Value,
    pub created_at: i64,
}

#[derive(Insertable)]
#[diesel(table_name = transactions)]
struct NewTxRow<'a> {
    wallet_name: &'a str,
    chain: &'a str,
    account_index: i32,
    tx_hash: &'a str,
    direction: i16,
    status: &'a str,
    from_address: Option<&'a str>,
    to_address: Option<&'a str>,
    amount: String,
    fee: Option<String>,
    block_height: Option<i64>,
    chain_data: String,
    created_at: i64,
}

#[derive(Queryable, Selectable, Debug, Clone)]
#[diesel(table_name = transactions)]
struct TxRow {
    tx_hash: String,
    wallet_name: String,
    chain: String,
    account_index: i32,
    direction: i16,
    status: String,
    from_address: Option<String>,
    to_address: Option<String>,
    amount: String,
    fee: Option<String>,
    block_height: Option<i64>,
    chain_data: String,
    created_at: i64,
    confirmed_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Type)]
pub struct TxRecord {
    pub tx_hash: String,
    pub wallet_name: String,
    pub chain: BlockChain,
    pub account_index: i32,
    pub direction: TxDirection,
    pub status: TxStatus,
    pub from_address: Option<String>,
    pub to_address: Option<String>,
    pub amount: String,
    pub fee: Option<String>,
    pub block_height: Option<String>,
    /// Chain-specific JSON payload. Stored verbatim so the frontend can decode
    /// it according to the [`chain`] discriminator.
    pub chain_data: String,
    pub created_at: String,
    pub confirmed_at: Option<String>,
}

impl TryFrom<TxRow> for TxRecord {
    type Error = String;

    fn try_from(row: TxRow) -> Result<Self, Self::Error> {
        // Older Ethereum summaries saturated at i32::MAX. Recover the exact
        // execution ceiling from the original gas terms whenever available.
        let mut amount = row.amount;
        let mut fee = row.fee;
        if row.chain == "ethereum"
            && let Ok(data) = serde_json::from_str::<serde_json::Value>(&row.chain_data)
        {
            if let Some(value) = data["amount_base_units"].as_str() {
                amount = value.to_owned();
            }
            if let (Some(gas), Some(price)) = (
                data["gas_limit"]
                    .as_str()
                    .and_then(|v| v.parse::<u64>().ok()),
                data["max_fee_per_gas"]
                    .as_str()
                    .and_then(|v| v.parse::<u128>().ok()),
            ) {
                fee = Some(
                    (alloy::primitives::U256::from(gas) * alloy::primitives::U256::from(price))
                        .to_string(),
                );
            }
        }
        Ok(Self {
            tx_hash: row.tx_hash,
            wallet_name: row.wallet_name,
            chain: chain_from_str(&row.chain)?,
            account_index: row.account_index,
            direction: TxDirection::from_repr(row.direction)
                .ok_or_else(|| format!("unknown tx direction: {}", row.direction))?,
            status: row
                .status
                .parse()
                .map_err(|e| format!("unknown tx status '{}': {e}", row.status))?,
            from_address: row.from_address,
            to_address: row.to_address,
            amount,
            fee,
            block_height: row.block_height.map(|h| h.to_string()),
            chain_data: row.chain_data,
            created_at: unix_timestamp_to_iso(row.created_at)?,
            confirmed_at: row.confirmed_at.map(unix_timestamp_to_iso).transpose()?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct TxQuery {
    pub wallet_name: String,
    pub chain: BlockChain,
    pub account_index: i32,
    pub limit: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct TxRepository {
    base: BaseRepository,
}

impl TxRepository {
    pub fn new(db_pool: Pool<ConnectionManager<SqliteConnection>>) -> Self {
        Self {
            base: BaseRepository::new(db_pool),
        }
    }

    /// A duplicate hash cannot silently replace another wallet's history.
    /// A failed journal write must stop the RPC call.
    pub fn stage(&self, mut tx: NewTx) -> Result<(), String> {
        tx.status = TxStatus::Uncertain;
        self.insert(tx).map(|_| ())
    }

    /// Never tell the user a payment failed solely because its acknowledgement
    /// could not be written. The pre-broadcast record remains recoverable.
    pub fn accepted(&self, wallet: &str, network: BlockChain, hash: &str) {
        if self
            .update_status(wallet, network, hash, TxStatus::Pending, None, None)
            .is_err()
        {
            tracing::warn!("Could not record RPC acceptance. Check transaction history.");
        }
    }

    pub fn unresolved(
        &self,
        wallet: &str,
        network: BlockChain,
        account: i32,
    ) -> Result<Vec<TxRecord>, String> {
        use crate::schema::transactions::dsl::*;
        let mut conn = self.base.get_conn().map_err(|e| e.to_string())?;
        transactions
            .filter(wallet_name.eq(wallet))
            .filter(chain.eq(chain_as_str(network)))
            .filter(account_index.eq(account))
            .filter(status.eq_any(["pending", "uncertain"]))
            .order(created_at.desc())
            .select(TxRow::as_select())
            .load(&mut conn)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(TxRecord::try_from)
            .collect()
    }

    pub fn warn_on_retry(
        &self,
        details: &mut String,
        wallet: &str,
        network: BlockChain,
        account: i32,
        recipient: Option<&str>,
        units: String,
    ) -> Result<(), String> {
        if let Some(prior) = self
            .unresolved(wallet, network, account)?
            .into_iter()
            .find(|tx| tx.to_address.as_deref() == recipient && tx.amount == units)
        {
            details.insert_str(0, &format!(
                "Check a previous {} payment with the same destination and base units before approving again: {}\n\n",
                prior.status, prior.tx_hash
            ));
        }
        Ok(())
    }

    fn insert(&self, tx: NewTx) -> Result<TxRecord, String> {
        let chain_data_str =
            serde_json::to_string(&tx.chain_data).map_err(|e| format!("encode chain_data: {e}"))?;
        let row = NewTxRow {
            wallet_name: &tx.wallet_name,
            chain: chain_as_str(tx.chain),
            account_index: tx.account_index,
            tx_hash: &tx.tx_hash,
            direction: tx.direction as i16,
            status: tx.status.as_ref(),
            from_address: tx.from_address.as_deref(),
            to_address: tx.to_address.as_deref(),
            amount: tx.amount,
            fee: tx.fee,
            block_height: tx.block_height,
            chain_data: chain_data_str,
            created_at: tx.created_at,
        };

        let mut conn = self.base.get_conn().map_err(|e| e.to_string())?;
        // A freshly approved retry can reproduce the same signed hash, e.g.
        // a sweep with no change output. Permit this only for an unresolved
        // attempt by the same account. Never overwrite intent or a receipt.
        let insert = diesel::insert_into(transactions::table)
            .values(&row)
            .on_conflict(transactions::tx_hash)
            .do_update()
            .set(transactions::status.eq("uncertain"));
        let inserted: TxRow = diesel::query_dsl::methods::FilterDsl::filter(
            insert,
            transactions::status
                .eq("uncertain")
                .and(transactions::wallet_name.eq(&tx.wallet_name))
                .and(transactions::chain.eq(chain_as_str(tx.chain)))
                .and(transactions::account_index.eq(tx.account_index)),
        )
        .returning(TxRow::as_returning())
        .get_result(&mut conn)
        .optional()
        .map_err(|_| "Cannot save transaction history. Broadcast stopped.")?
        .ok_or_else(|| {
            format!(
                "tx already recorded: {}. Check it before retrying.",
                tx.tx_hash
            )
        })?;
        TxRecord::try_from(inserted)
    }

    pub fn list(&self, q: &TxQuery) -> Result<Vec<TxRecord>, String> {
        use crate::schema::transactions::dsl::*;
        let mut conn = self.base.get_conn().map_err(|e| e.to_string())?;

        let rows: Vec<TxRow> = transactions
            .into_boxed()
            .filter(wallet_name.eq(&q.wallet_name))
            .filter(chain.eq(chain_as_str(q.chain)))
            .filter(account_index.eq(q.account_index))
            .order(created_at.desc())
            .limit(q.limit.unwrap_or(200))
            .select(TxRow::as_select())
            .load(&mut conn)
            .map_err(|e| e.to_string())?;

        rows.into_iter().map(TxRecord::try_from).collect()
    }

    pub fn update_status(
        &self,
        wallet: &str,
        chain_id: BlockChain,
        hash: &str,
        new_status: TxStatus,
        confirmed_block: Option<i64>,
        confirmed_at_ts: Option<i64>,
    ) -> Result<usize, String> {
        use crate::schema::transactions::dsl::*;

        let mut conn = self.base.get_conn().map_err(|e| e.to_string())?;
        diesel::update(
            transactions
                .filter(wallet_name.eq(wallet))
                .filter(chain.eq(chain_as_str(chain_id)))
                .filter(tx_hash.eq(hash))
                .filter(status.eq_any(["pending", "uncertain"])),
        )
        .set((
            status.eq(new_status.as_ref()),
            block_height.eq(confirmed_block),
            confirmed_at.eq(confirmed_at_ts),
        ))
        .execute(&mut conn)
        .map_err(|e| e.to_string())
    }

    pub fn delete_for_wallet(&self, wallet: &str) -> Result<usize, String> {
        use crate::schema::transactions::dsl::*;

        let mut conn = self.base.get_conn().map_err(|e| e.to_string())?;
        diesel::delete(transactions.filter(wallet_name.eq(wallet)))
            .execute(&mut conn)
            .map_err(|e| e.to_string())
    }
}

/// Chain-specific JSON payload stored in `transactions.chain_data` for Bitcoin
/// transactions.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct BtcChainData {
    pub vsize: Option<u32>,
    pub rbf: bool,
    /// Set on a CPFP child transaction to point at the parent it bumps.
    pub parent_tx_id: Option<String>,
    pub change_value_sat: Option<u64>,
}

/// Chain-specific JSON payload stored in `transactions.chain_data` for Ethereum
/// transactions.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct EthChainData {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub amount_base_units: String,
    pub nonce: u64,
    pub token_address: String,
    pub token_symbol: String,
    pub token_decimals: u8,
    pub max_fee_per_gas: String,
    pub max_priority_fee_per_gas: String,
    pub gas_limit: String,
}

#[cfg(test)]
mod tests {
    use diesel_migrations::MigrationHarness;

    use super::*;
    use crate::db::MIGRATIONS;

    fn make_pool() -> Pool<ConnectionManager<SqliteConnection>> {
        open_pool(":memory:")
    }

    fn open_pool(path: &str) -> Pool<ConnectionManager<SqliteConnection>> {
        let manager = ConnectionManager::<SqliteConnection>::new(path);
        let pool = Pool::builder().max_size(1).build(manager).unwrap();
        let mut conn = pool.get().unwrap();
        conn.run_pending_migrations(MIGRATIONS).unwrap();
        pool
    }

    #[test]
    fn insert_and_list_round_trip() {
        let repo = TxRepository::new(make_pool());
        let chain_data = serde_json::to_value(BtcChainData {
            vsize: Some(220),
            rbf: true,
            parent_tx_id: None,
            change_value_sat: Some(1_000),
        })
        .unwrap();
        repo.insert(NewTx {
            wallet_name: "alice".into(),
            chain: BlockChain::Bitcoin,
            account_index: 0,
            tx_hash: "deadbeef".into(),
            direction: TxDirection::Outgoing,
            status: TxStatus::Pending,
            from_address: None,
            to_address: Some("bc1qabc".into()),
            amount: "10000".into(),
            fee: Some("250".into()),
            block_height: None,
            chain_data,
            created_at: 1,
        })
        .unwrap();

        let rows = repo
            .list(&TxQuery {
                wallet_name: "alice".into(),
                chain: BlockChain::Bitcoin,
                account_index: 0,
                limit: None,
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.tx_hash, "deadbeef");
        assert_eq!(row.amount, "10000");
        assert_eq!(row.created_at, "1970-01-01T00:00:01+00:00");
        let parsed: BtcChainData = serde_json::from_str(&row.chain_data).unwrap();
        assert_eq!(parsed.vsize, Some(220));
    }

    #[test]
    fn ethereum_history_reads_exact_large_amounts_and_legacy_amounts() {
        let repo = TxRepository::new(make_pool());
        for (hash, chain_data) in [
            (
                "exact",
                serde_json::json!({"amount_base_units": "10000000000000000000", "gas_limit":"21000", "max_fee_per_gas":"5000000000"}),
            ),
            ("legacy", serde_json::json!({})),
        ] {
            repo.insert(NewTx {
                wallet_name: "alice".into(),
                chain: BlockChain::Ethereum,
                account_index: 0,
                tx_hash: hash.into(),
                direction: TxDirection::Outgoing,
                status: TxStatus::Pending,
                from_address: None,
                to_address: None,
                amount: i64::MAX.to_string(),
                fee: None,
                block_height: None,
                chain_data,
                created_at: 1,
            })
            .unwrap();
        }
        let rows = repo
            .list(&TxQuery {
                wallet_name: "alice".into(),
                chain: BlockChain::Ethereum,
                account_index: 0,
                limit: None,
            })
            .unwrap();
        let amount = |hash| &rows.iter().find(|row| row.tx_hash == hash).unwrap().amount;
        assert_eq!(amount("exact"), "10000000000000000000");
        assert_eq!(
            rows.iter()
                .find(|r| r.tx_hash == "exact")
                .unwrap()
                .fee
                .as_deref(),
            Some("105000000000000")
        );
        assert_eq!(amount("legacy"), &i64::MAX.to_string());
    }

    #[test]
    fn journal_survives_reopen_and_rejects_mutation_and_cross_account_retries() {
        use crate::schema::transaction_events::dsl as events;
        use diesel::connection::SimpleConnection;
        let path = std::env::temp_dir().join(format!(
            "satellion-history-{}.sqlite",
            rand::random::<u128>()
        ));
        let repo = TxRepository::new(open_pool(path.to_str().unwrap()));
        let mut tx = NewTx {
            wallet_name: "alice".into(),
            chain: BlockChain::Ethereum,
            account_index: 0,
            tx_hash: "0xabc".into(),
            direction: TxDirection::Outgoing,
            status: TxStatus::Uncertain,
            from_address: None,
            to_address: None,
            amount: alloy::primitives::U256::MAX.to_string(),
            fee: Some("50000000000000000".into()),
            block_height: None,
            chain_data: serde_json::json!({}),
            created_at: 1,
        };
        repo.stage(tx.clone()).unwrap();
        drop(repo);
        let pool = open_pool(path.to_str().unwrap());
        let repo = TxRepository::new(pool.clone());
        let unresolved = || repo.unresolved("alice", BlockChain::Ethereum, 0).unwrap();
        let rows = unresolved();
        assert_eq!(rows[0].status, TxStatus::Uncertain);
        assert_eq!(rows[0].amount, tx.amount);
        assert_eq!(rows[0].fee, tx.fee);
        let mut details = "Send".to_owned();
        repo.warn_on_retry(
            &mut details,
            "alice",
            BlockChain::Ethereum,
            0,
            None,
            tx.amount.clone(),
        )
        .unwrap();
        assert!(details.contains("0xabc"));
        tx.account_index = 1;
        assert!(repo.stage(tx.clone()).is_err());
        tx.account_index = 0;
        repo.stage(tx.clone()).unwrap();
        repo.accepted("alice", BlockChain::Ethereum, "0xabc");
        assert_eq!(unresolved()[0].status, TxStatus::Pending);
        assert!(repo.stage(tx.clone()).is_err());
        repo.update_status(
            "alice",
            BlockChain::Ethereum,
            "0xabc",
            TxStatus::Confirmed,
            Some(100),
            Some(125),
        )
        .unwrap();
        repo.accepted("alice", BlockChain::Ethereum, "0xabc");
        assert!(unresolved().is_empty());
        let mut conn = pool.get().unwrap();
        assert_eq!(
            events::transaction_events
                .order(events::id)
                .select(events::event)
                .load::<String>(&mut conn)
                .unwrap(),
            [
                "signed",
                "uncertain",
                "signed",
                "uncertain",
                "pending",
                "confirmed"
            ]
        );
        assert!(
            conn.batch_execute("UPDATE transactions SET amount = '1'")
                .is_err()
        );
        assert!(
            conn.batch_execute("DELETE FROM transaction_events")
                .is_err()
        );
        assert!(
            conn.batch_execute("UPDATE transaction_events SET event = 'other'")
                .is_err()
        );
        conn.batch_execute("CREATE TRIGGER unable BEFORE INSERT ON transaction_events BEGIN SELECT RAISE(ABORT, 'full'); END;").unwrap();
        drop(conn);
        tx.tx_hash = "another".into();
        assert!(repo.stage(tx).is_err());
        assert!(unresolved().is_empty());
        drop(repo);
        drop(pool);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn unique_violation_on_duplicate_hash() {
        let repo = TxRepository::new(make_pool());
        let base = NewTx {
            wallet_name: "alice".into(),
            chain: BlockChain::Bitcoin,
            account_index: 0,
            tx_hash: "0xabc".into(),
            direction: TxDirection::Outgoing,
            status: TxStatus::Pending,
            from_address: Some("0xfrom".into()),
            to_address: Some("0xto".into()),
            amount: "1".into(),
            fee: None,
            block_height: None,
            chain_data: serde_json::Value::Object(Default::default()),
            created_at: 1,
        };
        repo.insert(base.clone()).unwrap();
        let err = repo.insert(base).unwrap_err();
        assert!(err.contains("already recorded"));
    }

    #[test]
    fn update_status_marks_confirmed() {
        let chain = BlockChain::Ethereum;
        let account_index = 0;
        let repo = TxRepository::new(make_pool());
        repo.insert(NewTx {
            wallet_name: "alice".into(),
            chain,
            account_index,
            tx_hash: "0xdef".into(),
            direction: TxDirection::Outgoing,
            status: TxStatus::Pending,
            from_address: None,
            to_address: None,
            amount: "0".into(),
            fee: None,
            block_height: None,
            chain_data: serde_json::Value::Object(Default::default()),
            created_at: 1,
        })
        .unwrap();
        let updated = repo
            .update_status(
                "alice",
                BlockChain::Ethereum,
                "0xdef",
                TxStatus::Confirmed,
                Some(123),
                Some(200),
            )
            .unwrap();
        assert_eq!(updated, 1);
        let rows = repo
            .list(&TxQuery {
                wallet_name: "alice".into(),
                chain,
                account_index,
                limit: None,
            })
            .unwrap();
        assert_eq!(rows[0].status, TxStatus::Confirmed);
        assert_eq!(rows[0].block_height, Some("123".into()));
        assert_eq!(
            rows[0].confirmed_at,
            Some("1970-01-01T00:03:20+00:00".into())
        );
    }
}
