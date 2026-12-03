use alloy::{
    primitives::hex,
    signers::{SignerSync, local::PrivateKeySigner},
};
use serde::Serialize;
use specta::Type;
use tokio::sync::Mutex;

use super::{WalletConnectConfig, now, request::Action, state::Approval};
use crate::{chain_trait::SecureKey, config::Config, session::SK};

#[derive(Debug, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WalletConnectOutcome {
    Rejected,
    Expired,
    Signature { signature: String },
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
        session.walletconnect.finish_approval(&approval);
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
        }?;
        Ok(WalletConnectOutcome::Signature {
            signature: format!("0x{}", hex::encode(signature.as_bytes())),
        })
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
