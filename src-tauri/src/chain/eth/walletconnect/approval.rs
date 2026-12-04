use alloy::{
    consensus::{SignableTransaction, Transaction, TxEnvelope},
    network::TxSignerSync,
    primitives::{B256, TxKind, hex},
    providers::Provider,
    signers::{SignerSync, local::PrivateKeySigner},
};
use serde::Serialize;
use specta::Type;
use tokio::{sync::Mutex, time::Instant};

use super::{
    WalletConnectConfig, now,
    request::{Action, PreparedTransaction, time_remaining},
    state::Approval,
    transaction_review::TransactionPolicy,
};
use crate::{
    chain_trait::SecureKey,
    config::Config,
    eth::{
        provider::checked_http_provider,
        submission::{SubmissionError, submit_transaction},
    },
    session::SK,
};

#[derive(Debug, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WalletConnectOutcome {
    Rejected,
    Expired,
    Signature { signature: String },
    ChainSwitched { chain: u32 },
    Submitted { hash: String },
    BroadcastUncertain { hash: String, message: String },
}

pub(super) async fn approve_request(
    handle: &str,
    config: &Mutex<Config>,
    sk: &SK,
    confirm: impl AsyncFnOnce(&Approval) -> Result<bool, String>,
) -> Result<WalletConnectOutcome, String> {
    // Configuration changes also acquire these locks in config-then-session order.
    let approval = {
        let config = config.lock().await;
        let settings = WalletConnectConfig::enabled(&config)?;
        let mut sk = sk.lock().await;
        let session = sk.unexpired_session()?;
        let access = session.access().clone();
        session
            .walletconnect
            .claim_approval(handle, &settings, access, now())?
    };
    let Some(approval) = approval else {
        return Ok(WalletConnectOutcome::Expired);
    };

    let result = match confirm(&approval).await {
        _ if approval.expires_at <= now() => Ok(WalletConnectOutcome::Expired),
        Ok(true) => approval.execute(config, sk).await,
        Ok(false) => Ok(WalletConnectOutcome::Rejected),
        Err(error) => Err(error),
    };
    if let Ok(session) = sk.lock().await.unexpired_session() {
        let hash = match &result {
            Ok(
                WalletConnectOutcome::Submitted { hash }
                | WalletConnectOutcome::BroadcastUncertain { hash, .. },
            ) => hash.parse().ok(),
            _ => None,
        };
        session.walletconnect.finish_approval(&approval, hash);
    }
    if result.is_err() && approval.expires_at <= now() {
        return Ok(WalletConnectOutcome::Expired);
    }
    result
}

impl Approval {
    pub(super) fn description(&self) -> String {
        self.prepared
            .review
            .description(&self.peer, self.address, self.chain)
    }

    pub(super) fn ensure_active(&self) -> Result<(), String> {
        if self.expires_at <= now() || self.access.is_cancelled() || self.cancelled.is_cancelled() {
            return Err(
                "The wallet locked or the WalletConnect request expired or was cancelled".into(),
            );
        }
        Ok(())
    }

    async fn execute(
        &self,
        config: &Mutex<Config>,
        sk: &SK,
    ) -> Result<WalletConnectOutcome, String> {
        let signature = match &self.prepared.action {
            Action::Transaction(transaction) => {
                return match self.submit(transaction, config, sk).await {
                    Ok(hash) => Ok(WalletConnectOutcome::Submitted {
                        hash: hash.to_string(),
                    }),
                    Err(SubmissionError::Expired) => Ok(WalletConnectOutcome::Expired),
                    Err(SubmissionError::Uncertain { hash, message }) => {
                        Ok(WalletConnectOutcome::BroadcastUncertain {
                            hash: hash.to_string(),
                            message,
                        })
                    }
                    Err(SubmissionError::Failed(message)) => Err(message),
                };
            }
            Action::Message(message) => {
                self.with_signer(config, sk, |signer| {
                    signer
                        .sign_message_sync(message)
                        .map_err(|_| "Could not sign the message".into())
                })
                .await
            }
            Action::TypedData(hash) => {
                self.with_signer(config, sk, |signer| {
                    signer
                        .sign_hash_sync(hash)
                        .map_err(|_| "Could not sign the typed data".into())
                })
                .await
            }
            Action::SwitchChain(chain) => {
                return self
                    .with_signer(config, sk, |_| {
                        Ok(WalletConnectOutcome::ChainSwitched { chain: *chain })
                    })
                    .await;
            }
        }?;
        Ok(WalletConnectOutcome::Signature {
            signature: format!("0x{}", hex::encode(signature.as_bytes())),
        })
    }

    async fn submit(
        &self,
        transaction: &PreparedTransaction,
        config: &Mutex<Config>,
        sk: &SK,
    ) -> Result<B256, SubmissionError> {
        let deadline = Instant::now() + time_remaining(self.expires_at);
        let (hash, ()) = submit_transaction(
            &self.access,
            Some((&self.cancelled, deadline)),
            async {
                self.ensure_active()?;
                if transaction.previous_broadcast != transaction.intent.previous_broadcast()? {
                    return Err(
                        "A matching transaction may have been broadcast. Review a fresh request."
                            .into(),
                    );
                }
                let provider = checked_http_provider(&self.url, self.chain).await?;
                let nonce = provider
                    .get_transaction_count(self.address)
                    .pending()
                    .await
                    .map_err(|_| "Could not get the pending nonce for this account")?;
                if transaction.tx.nonce != Some(nonce) {
                    return Err(
                        "The account nonce changed. Review a fresh transaction request.".into(),
                    );
                }
                let mut tx = transaction
                    .tx
                    .clone()
                    .build_1559()
                    .map_err(|_| "Could not build the approved Ethereum transaction")?;
                if transaction.policy == TransactionPolicy::NativeTransfer {
                    let TxKind::Call(recipient) = tx.to else {
                        return Err("The ETH transfer requires a recipient".into());
                    };
                    let code = provider
                        .get_code_at(recipient)
                        .pending()
                        .await
                        .map_err(|_| "Could not recheck the ETH recipient's pending code")?;
                    if !code.is_empty() {
                        return Err(
                            "The ETH recipient now has contract code. The transfer was blocked."
                                .into(),
                        );
                    }
                }
                let signature = self
                    .with_signer(config, sk, |signer| {
                        signer
                            .sign_transaction_sync(&mut tx)
                            .map_err(|_| "Could not sign the approved transaction".into())
                    })
                    .await?;
                self.ensure_active()?;
                Ok((provider, TxEnvelope::Eip1559(tx.into_signed(signature)), ()))
            },
            |signed| transaction.intent.record(*signed.tx_hash(), signed.nonce()),
        )
        .await?;
        // The signed hash is already durable. A failed status update leaves a
        // conservative recovery warning without concealing an accepted payment.
        if let Err(error) = transaction.intent.accepted(hash) {
            tracing::warn!("{error}");
        }
        Ok(hash)
    }

    async fn with_signer<T>(
        &self,
        config: &Mutex<Config>,
        sk: &SK,
        sign: impl FnOnce(&PrivateKeySigner) -> Result<T, String>,
    ) -> Result<T, String> {
        let config = config.lock().await;
        let settings = WalletConnectConfig::enabled(&config)?;
        if settings.rpc_url(self.chain)? != self.url {
            return Err("The approved Ethereum RPC changed".into());
        }
        sk.lock()
            .await
            .with_current_session(&self.access, |session| {
                self.ensure_active()?;
                if !session.walletconnect.consume_confirmation(self) {
                    return Err("The WalletConnect request was cancelled".into());
                }
                let key = session.wallet.eth.prk()?;
                let signer = key.expose();
                if signer.address() != self.address {
                    return Err("The active Ethereum account changed".into());
                }
                sign(signer)
            })
    }
}
