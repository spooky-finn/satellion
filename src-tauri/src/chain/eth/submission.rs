use std::{fmt, future::pending};

use alloy::{consensus::TxEnvelope, primitives::B256};
use alloy_provider::DynProvider;
use tokio::{sync::Mutex, time::Instant};
use tokio_util::sync::CancellationToken;

use super::provider::broadcast_signed;
use crate::session::SessionAccess;

static SUBMISSION: Mutex<()> = Mutex::const_new(());

enum Revoked {
    WalletLocked,
    RequestCancelled,
    RequestExpired,
}

impl Revoked {
    fn before_signing(&self) -> SubmissionError {
        match self {
            Self::WalletLocked => {
                SubmissionError::Failed("The wallet locked before signing".into())
            }
            Self::RequestCancelled => {
                SubmissionError::Failed("WalletConnect request was cancelled before signing".into())
            }
            Self::RequestExpired => SubmissionError::Expired,
        }
    }

    fn after_signing(&self, hash: B256) -> String {
        let reason = match self {
            Self::WalletLocked => "Wallet locked",
            Self::RequestCancelled => "WalletConnect request was cancelled",
            Self::RequestExpired => "WalletConnect request expired",
        };
        format!("{reason}. Check transaction {hash} before retrying.")
    }
}

#[derive(Debug)]
pub(super) enum SubmissionError {
    Failed(String),
    Expired,
    Uncertain { hash: B256, message: String },
}

impl fmt::Display for SubmissionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(message) | Self::Uncertain { message, .. } => formatter.write_str(message),
            Self::Expired => formatter.write_str("WalletConnect request expired before signing"),
        }
    }
}

/// Serialize the nonce check, local signing, and broadcast for Ethereum sends.
/// The signing future starts under the submission lock and can return context
/// for the caller, such as the account to record in transaction history.
pub(super) async fn submit_transaction<T>(
    access: &SessionAccess,
    request: Option<(&CancellationToken, Instant)>,
    sign: impl Future<Output = Result<(DynProvider, TxEnvelope, T), String>>,
    before_broadcast: impl FnOnce(&TxEnvelope) -> Result<(), String>,
) -> Result<(B256, T), SubmissionError> {
    let _submission = tokio::select! {
        biased;
        reason = revoked(access, request) => return Err(reason.before_signing()),
        lock = SUBMISSION.lock() => lock,
    };
    let (provider, signed, context) = tokio::select! {
        biased;
        reason = revoked(access, request) => return Err(reason.before_signing()),
        result = sign => result.map_err(SubmissionError::Failed)?,
    };
    let hash = *signed.tx_hash();
    before_broadcast(&signed).map_err(SubmissionError::Failed)?;
    let broadcast = tokio::select! {
        biased;
        reason = revoked(access, request) => Err(reason.after_signing(hash)),
        result = broadcast_signed(&provider, signed) => result,
    };
    match broadcast {
        Ok(hash) => Ok((hash, context)),
        Err(message) => Err(SubmissionError::Uncertain { hash, message }),
    }
}

async fn revoked(
    access: &SessionAccess,
    request: Option<(&CancellationToken, Instant)>,
) -> Revoked {
    let request_revoked = async {
        let Some((cancelled, deadline)) = request else {
            return pending().await;
        };
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => Revoked::RequestCancelled,
            _ = tokio::time::sleep_until(deadline) => Revoked::RequestExpired,
        }
    };
    tokio::select! {
        biased;
        _ = access.cancelled() => Revoked::WalletLocked,
        reason = request_revoked => reason,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use alloy::{
        consensus::{SignableTransaction, TxEip1559},
        network::TxSignerSync,
        providers::{Provider, RootProvider},
        signers::local::PrivateKeySigner,
    };

    use super::*;

    #[tokio::test]
    async fn disconnected_grant_leaves_submission_queue_without_signing() {
        let _busy = SUBMISSION.lock().await;
        let access = SessionAccess::default();
        let grant = CancellationToken::new();
        grant.cancel();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            submit_transaction::<()>(
                &access,
                Some((&grant, Instant::now() + Duration::from_secs(5))),
                async {
                    panic!("disconnected grant reached signing");
                },
                |_| panic!("disconnected grant reached broadcast"),
            ),
        )
        .await
        .expect("revoked submission should leave the queue");
        assert_eq!(
            result.unwrap_err().to_string(),
            "WalletConnect request was cancelled before signing"
        );
    }

    #[tokio::test]
    async fn expired_request_leaves_submission_queue_without_signing() {
        let _busy = SUBMISSION.lock().await;
        let access = SessionAccess::default();
        let grant = CancellationToken::new();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            submit_transaction::<()>(
                &access,
                Some((&grant, Instant::now())),
                async { panic!("expired request reached signing") },
                |_| panic!("expired request reached broadcast"),
            ),
        )
        .await
        .expect("expired submission should leave the queue");
        assert!(matches!(result, Err(SubmissionError::Expired)));
    }

    #[tokio::test]
    async fn disconnection_after_signing_reports_the_signed_hash() {
        let access = SessionAccess::default();
        let grant = CancellationToken::new();
        let mut tx = TxEip1559::default();
        let signature = PrivateKeySigner::random()
            .sign_transaction_sync(&mut tx)
            .unwrap();
        let signed = TxEnvelope::Eip1559(tx.into_signed(signature));
        let expected = *signed.tx_hash();
        let mut remembered = None;
        let error = submit_transaction(
            &access,
            Some((&grant, Instant::now() + Duration::from_secs(5))),
            async {
                let provider =
                    RootProvider::new_http("http://127.0.0.1:1".parse().unwrap()).erased();
                grant.cancel();
                Ok((provider, signed, ()))
            },
            |tx| {
                assert!(SUBMISSION.try_lock().is_err());
                remembered = Some(*tx.tx_hash());
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(error, SubmissionError::Uncertain { hash, .. } if hash == expected));
        assert_eq!(remembered, Some(expected));
    }
}
