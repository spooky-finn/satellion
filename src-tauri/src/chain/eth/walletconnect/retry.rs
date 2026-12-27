//! Recovery metadata for matching payments, not a queue for resubmission.
//! Relay retries resend a JSON-RPC answer only. A second payment always needs
//! another review, even if the previous RPC or relay response was lost.

use alloy::{
    primitives::{Address, B256, Keccak256, TxKind},
    rpc::types::TransactionRequest,
};
use diesel::prelude::*;

use super::WalletConnectReview;
use crate::{db::Pool, schema::walletconnect_broadcasts::dsl as journal};

#[derive(PartialEq, Eq, Queryable)]
pub(super) struct PreviousBroadcast {
    hash: String,
    accepted: bool,
    published: bool,
}

impl PreviousBroadcast {
    /// A stale nonce or spent balance can prevent another review from opening.
    pub(super) fn preparation_error(&self, error: &str) -> String {
        let error = error.trim_end_matches('.');
        format!(
            "{error}. Check the previous matching transaction {} before retrying.",
            self.hash
        )
    }

    pub(super) fn review(&self, review: &mut WalletConnectReview) {
        review.warn("A previous matching transaction may already have executed. Check its hash before sending again.");
        review.fields.extend([
            ("Previous broadcast hash".into(), self.hash.clone()),
            (
                "Previous RPC status".into(),
                if self.accepted {
                    "Accepted by RPC"
                } else {
                    "Broadcast outcome unknown"
                }
                .into(),
            ),
            (
                "Previous response".into(),
                if self.published {
                    "Published to relay; dApp receipt unknown"
                } else {
                    "Relay publication unconfirmed"
                }
                .into(),
            ),
        ]);
    }
}

pub(super) struct TransactionIntent {
    db: Pool,
    chain: u32,
    sender: Address,
    digest: B256,
}

impl TransactionIntent {
    pub(super) fn new(
        db: &Pool,
        chain: u32,
        sender: Address,
        tx: &TransactionRequest,
    ) -> Option<Self> {
        let TxKind::Call(target) = tx.to? else {
            return None;
        };
        // Each prefix has a fixed length. Nonce and fees intentionally do not
        // distinguish a second payment of the same value to the same contract.
        let mut digest = Keccak256::new();
        digest.update(target.as_slice());
        digest.update(tx.value.unwrap_or_default().to_be_bytes::<32>());
        digest.update(tx.input.input()?);
        Some(Self {
            db: db.clone(),
            chain,
            sender,
            digest: digest.finalize(),
        })
    }

    pub(super) fn previous_broadcast(&self) -> Result<Option<PreviousBroadcast>, String> {
        let mut conn = self
            .db
            .get()
            .map_err(|_| "Could not access transaction recovery history")?;
        let row = journal::walletconnect_broadcasts
            .filter(journal::sender.eq(self.sender.to_string()))
            .filter(journal::chain.eq(i64::from(self.chain)))
            .filter(journal::intent.eq(self.digest.to_string()))
            .select((journal::hash, journal::accepted, journal::published))
            .first::<PreviousBroadcast>(&mut conn)
            .optional()
            .map_err(|_| "Could not read transaction recovery history")?;
        Ok(row)
    }

    /// Commit the signed hash before any network attempt. If the process stops
    /// after this point, the conservative durable state is "outcome unknown".
    pub(super) fn record(&self, hash: B256, nonce: u64) -> Result<(), String> {
        let mut conn = self
            .db
            .get()
            .map_err(|_| "Could not access transaction recovery history")?;
        // Only an explicitly approved matching payment supersedes its predecessor.
        // Retain one durable warning per intent, including through long outages.
        let hash = hash.to_string();
        diesel::insert_into(journal::walletconnect_broadcasts)
            .values((
                journal::hash.eq(&hash),
                journal::chain.eq(i64::from(self.chain)),
                journal::sender.eq(self.sender.to_string()),
                journal::intent.eq(self.digest.to_string()),
                journal::nonce.eq(nonce.to_string()),
            ))
            .on_conflict((journal::sender, journal::chain, journal::intent))
            .do_update()
            .set((
                journal::hash.eq(&hash),
                journal::nonce.eq(nonce.to_string()),
                // Keep acceptance only when a retry produced the identical signed hash.
                journal::accepted.eq(journal::accepted.and(journal::hash.eq(&hash))),
                journal::published.eq(false),
            ))
            .execute(&mut conn)
            .map_err(|_| "Cannot record transaction recovery metadata. The wallet stopped before broadcasting.")?;
        Ok(())
    }

    pub(super) fn accepted(&self, hash: B256) -> Result<(), String> {
        let mut conn = self
            .db
            .get()
            .map_err(|_| "Could not access transaction recovery history")?;
        diesel::update(journal::walletconnect_broadcasts.find(hash.to_string()))
            .set(journal::accepted.eq(true))
            .execute(&mut conn)
            .map_err(|_| "Could not record RPC acceptance")?;
        Ok(())
    }
}

pub(crate) fn published(db: &Pool, address: Address, hash: B256) -> Result<(), String> {
    let mut conn = db
        .get()
        .map_err(|_| "Could not access transaction recovery history")?;
    diesel::update(
        journal::walletconnect_broadcasts
            .find(hash.to_string())
            .filter(journal::sender.eq(address.to_string())),
    )
    .set(journal::published.eq(true))
    .execute(&mut conn)
    .map_err(|_| "Could not record relay publication")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eth::walletconnect::tests::open_recovery_db;
    use alloy::primitives::Bytes;
    use alloy::rpc::types::TransactionInput;

    #[test]
    fn matching_payment_ignores_nonce_and_fee_but_not_account_chain_or_calldata() {
        let db = open_recovery_db(":memory:");
        let sender = Address::repeat_byte(1);
        let other = Address::repeat_byte(2);
        let mut tx = TransactionRequest::default()
            .to(other)
            .input(TransactionInput::new(Bytes::new()));
        let intent = |sender, chain, tx: &TransactionRequest| {
            TransactionIntent::new(&db, chain, sender, tx).unwrap()
        };
        let hash = B256::repeat_byte(3);
        intent(sender, 1, &tx).record(hash, 0).unwrap();
        tx.nonce = Some(1);
        tx.max_fee_per_gas = Some(10);
        let previous = |sender, chain, tx: &TransactionRequest| {
            intent(sender, chain, tx).previous_broadcast().unwrap()
        };
        assert_eq!(previous(sender, 1, &tx).unwrap().hash, hash.to_string());
        assert!(previous(other, 1, &tx).is_none());
        assert!(previous(sender, 8453, &tx).is_none());
        tx.input = TransactionInput::new(Bytes::from_static(&[1]));
        assert!(previous(sender, 1, &tx).is_none());
    }
}
