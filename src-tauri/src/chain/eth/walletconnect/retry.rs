use alloy::{
    primitives::{Address, B256, Keccak256, TxKind},
    rpc::types::TransactionRequest,
};
use diesel::prelude::*;

use super::WalletConnectReview;
use crate::{db::Pool, schema::walletconnect_broadcasts::dsl as journal};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct PreviousBroadcast {
    hash: String,
    accepted: bool,
    published: bool,
}

impl PreviousBroadcast {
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
            .first::<(String, bool, bool)>(&mut conn)
            .optional()
            .map_err(|_| "Could not read transaction recovery history")?;
        Ok(row.map(|(hash, accepted, published)| PreviousBroadcast {
            hash,
            accepted,
            published,
        }))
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

pub(super) fn published(db: &Pool, address: Address, hash: B256) -> Result<(), String> {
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
