use alloy::{
    consensus::{SignableTransaction, Transaction, TxEnvelope},
    network::TxSignerSync,
    primitives::{Address, B256, hex},
    signers::{SignerSync, local::PrivateKeySigner},
};
use serde::Serialize;
use specta::Type;
use tokio::{sync::Mutex, time::Instant};

use super::{
    WalletConnectConfig, now,
    request::{Action, PreparedRequest},
    transactions::PreparedTransaction,
};
use crate::{
    chain_trait::SecureKey,
    config::Config,
    eth::submission::{SubmissionError, SubmissionQueue},
    native_approval,
    session::{SK, SessionAccess},
    sys::clock,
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

/// The protocol claim identifies the exact prepared action. Bind it to the
/// current wallet generation and RPC before showing the native dialog.
pub(crate) struct Approval {
    pub(super) claim: walletconnect_core::Claim<Address, PreparedRequest>,
    access: SessionAccess,
    url: String,
}

pub(crate) async fn approve_request(
    handle: &str,
    config: &Mutex<Config>,
    sk: &SK,
    submissions: &SubmissionQueue,
    confirm: impl AsyncFnOnce(&Approval) -> Result<bool, String>,
) -> Result<WalletConnectOutcome, String> {
    // Configuration changes also acquire these locks in config-then-session order.
    let approval = {
        let config = config.lock().await;
        let settings = WalletConnectConfig::enabled(&config)?;
        let mut sk = sk.lock().await;
        let session = sk.unexpired_session()?;
        let access = session.access().clone();
        let Some(claim) = session.walletconnect.claim_approval(handle, now())? else {
            return Ok(WalletConnectOutcome::Expired);
        };
        let url = match settings.rpc_url(claim.chain) {
            Ok(url) => url.to_owned(),
            Err(error) => {
                session.walletconnect.reject(handle);
                return Err(error);
            }
        };
        Approval { claim, access, url }
    };

    let result = match confirm(&approval).await {
        _ if approval.claim.expires_at <= now() => Ok(WalletConnectOutcome::Expired),
        Ok(true) => approval.execute(config, sk, submissions).await,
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
        session.walletconnect.finish_approval(&approval.claim, hash);
    }
    if result.is_err() && approval.claim.expires_at <= now() {
        return Ok(WalletConnectOutcome::Expired);
    }
    result
}

impl Approval {
    /// Risky operations require a separate acknowledgement after the full review.
    pub(crate) async fn confirm(&self, app: &tauri::AppHandle) -> Result<bool, String> {
        let review = &self.claim.prepared.review;
        if !native_approval::confirm(
            app,
            &review.title,
            &self.description(),
            if review.warning.is_some() {
                "Review risk"
            } else {
                &review.title
            },
            || self.ensure_active(),
        )
        .await?
        {
            return Ok(false);
        }
        if let Some(warning) = &review.warning {
            return native_approval::confirm(
                app,
                &format!("{} despite this risk?", review.title),
                &format!("Requesting dApp: {}\n{warning}", self.claim.peer.display()),
                &review.title,
                || self.ensure_active(),
            )
            .await;
        }
        Ok(true)
    }

    pub(super) fn description(&self) -> String {
        self.claim.prepared.review.description(
            &self.claim.peer,
            self.claim.address,
            self.claim.chain,
            &self.claim.prepared.action,
        )
    }

    pub(super) fn ensure_active(&self) -> Result<(), String> {
        if self.claim.expires_at <= now()
            || self.access.is_cancelled()
            || self.claim.cancelled.is_cancelled()
        {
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
        submissions: &SubmissionQueue,
    ) -> Result<WalletConnectOutcome, String> {
        let signature = match &self.claim.prepared.action {
            Action::Transaction(transaction) => {
                return match self.submit(transaction, config, sk, submissions).await {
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
            Action::Message {
                bytes: message,
                expires_at,
            } => {
                self.with_signer(config, sk, |signer| {
                    if super::now() >= *expires_at {
                        return Err("The sign-in challenge expired".into());
                    }
                    signer
                        .sign_message_sync(message)
                        .map_err(|_| "Could not sign the message".into())
                })
                .await
            }
            Action::TypedData(revoke) => {
                revoke.check_state(&self.url).await?;
                self.with_signer(config, sk, |signer| {
                    revoke.check_time()?;
                    signer
                        .sign_hash_sync(&revoke.digest)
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
        submissions: &SubmissionQueue,
    ) -> Result<B256, SubmissionError> {
        let deadline = Instant::now() + clock::until_unix_seconds(self.claim.expires_at);
        let (hash, ()) = submissions
            .submission(&self.access, Some((&self.claim.cancelled, deadline)))
            .submit(
                async {
                    self.ensure_active()?;
                    let (provider, mut tx) = transaction
                        .revalidate(&self.url, self.claim.chain, self.claim.address)
                        .await?;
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
        if settings.rpc_url(self.claim.chain)? != self.url {
            return Err("The approved Ethereum RPC changed".into());
        }
        sk.lock()
            .await
            .with_current_session(&self.access, |session| {
                self.ensure_active()?;
                if !session.walletconnect.consume_confirmation(&self.claim) {
                    return Err("The WalletConnect request was cancelled".into());
                }
                let key = session.wallet.eth.prk()?;
                let signer = key.expose();
                if signer.address() != self.claim.address {
                    return Err("The active Ethereum account changed".into());
                }
                sign(signer)
            })
    }
}
