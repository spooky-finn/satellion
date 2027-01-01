use std::{fmt, future::pending};

use alloy::{
    consensus::TxEnvelope,
    primitives::{Address, B256},
};
use alloy_provider::DynProvider;
use tokio::{sync::Mutex, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{TxBuilder, provider::broadcast_signed};
use crate::{
    chain_trait::{AccountIndex, SecureKey},
    session::{SK, SessionAccess},
};

/// Serializes Ethereum submissions that share the app's pending nonce state.
#[derive(Default)]
pub struct SubmissionQueue {
    lock: Mutex<()>,
}

/// One send on the shared queue. Its authorization follows it from queueing
/// through broadcast, even while other sends wait on the same lock.
pub(super) struct Submission<'a> {
    queue: &'a SubmissionQueue,
    /// The wallet session that authorized this send.
    access: &'a SessionAccess,
    /// WalletConnect supplies a cancellation token and deadline. Ordinary sends use `None`.
    request: Option<(&'a CancellationToken, Instant)>,
}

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

impl SubmissionQueue {
    pub(super) fn submission<'a>(
        &'a self,
        access: &'a SessionAccess,
        request: Option<(&'a CancellationToken, Instant)>,
    ) -> Submission<'a> {
        Submission {
            queue: self,
            access,
            request,
        }
    }
}

impl Submission<'_> {
    pub(super) async fn submit_transfer(
        self,
        builder: &mut TxBuilder,
        sender: Address,
        sk: &SK,
        stage: impl FnOnce(B256, &str, AccountIndex) -> Result<(), String>,
    ) -> Result<(B256, (String, AccountIndex)), String> {
        let access = self.access;
        self.submit(
            async {
                let nonce = builder.pending_nonce(sender).await?;
                let (signed, context) =
                    sk.lock().await.with_current_session(access, |session| {
                        let key = session.wallet.eth.prk()?;
                        let signed = builder.sign_pending_tx(key.expose(), nonce)?;
                        Ok((
                            signed,
                            (
                                session.wallet.name.clone(),
                                session.wallet.eth.active_account,
                            ),
                        ))
                    })?;
                stage(*signed.tx_hash(), &context.0, context.1)?;
                Ok((builder.provider().clone(), signed, context))
            },
            |_| Ok(()),
        )
        .await
        .map_err(|error| error.to_string())
    }

    /// Submit one Ethereum transaction while holding the wallet's submission lock.
    ///
    /// The lock is acquired before polling `sign` and held through the RPC call.
    /// This keeps two sends from reading the same account's pending nonce at the
    /// same time. On success, the caller gets the signed transaction's hash and
    /// the context returned by `sign`, such as the account to use for history.
    ///
    /// Each `biased;` select checks revocation first. If the wallet has locked
    /// and the submission lock is also available, a queued send exits before
    /// signing. The same priority applies while signing and broadcasting.
    ///
    /// After signing, `before_broadcast` can save the hash for recovery. If it
    /// returns an error, submission stops before contacting the RPC to broadcast.
    /// In the final select, revocation or an RPC error returns
    /// [`SubmissionError::Uncertain`]. The node may already have received the
    /// transaction, so the error includes its hash to check before retrying.
    pub(super) async fn submit<T>(
        // Consume this submission so it can only be used for one send.
        self,
        // The caller supplies the signing work and chooses what to return as context (T).
        sign: impl Future<Output = Result<(DynProvider, TxEnvelope, T), String>>,
        // Called once with the signed transaction if signing succeeds.
        before_broadcast: impl FnOnce(&TxEnvelope) -> Result<(), String>,
    ) -> Result<(B256, T), SubmissionError> {
        // Wait for our turn. Keeping the guard in _submission holds the lock until we return.
        let _submission = tokio::select! {
            // Poll from top to bottom. If both branches are ready, revocation wins.
            biased;
            // A wallet lock, request cancellation, or expiry ends the wait here.
            reason = self.revoked() => return Err(reason.before_signing()),
            lock = self.queue.lock.lock() => lock,
        };

        // Now the signer can check the pending nonce and sign while other sends wait.
        let (provider, signed, context) = tokio::select! {
            biased;
            // If revoked while the signer is waiting, drop its future and exit.
            reason = self.revoked() => return Err(reason.before_signing()),
            // On success, unpack the tuple above. The `?` returns a signing error immediately.
            result = sign => result.map_err(SubmissionError::Failed)?,
        };

        // The signed transaction already has a hash we can use if the RPC reply is lost.
        let hash = *signed.tx_hash();
        // WalletConnect records the transaction for recovery here. An error stops the send.
        before_broadcast(&signed).map_err(SubmissionError::Failed)?;

        let broadcast = tokio::select! {
            biased;
            // If revoked, stop waiting for the RPC reply. The node may already have the transaction.
            reason = self.revoked() => Err(reason.after_signing(hash)),
            // Send the signed transaction and check that the node returns its expected hash.
            result = broadcast_signed(&provider, signed) => result,
        };
        match broadcast {
            // The node acknowledged this hash. Give the caller its signing context back.
            Ok(hash) => Ok((hash, context)),
            // Return the local hash so the caller can check for acceptance before retrying.
            Err(message) => Err(SubmissionError::Uncertain { hash, message }),
        }
    }

    /// Wait until this send's session is revoked, or its request is cancelled or expires.
    /// The caller polls this alongside the lock, signing, or broadcast so work can proceed.
    async fn revoked(&self) -> Revoked {
        // Define the request watcher. The outer `select!` polls it below.
        let request_revoked = async {
            // Unpack the token and deadline, or enter the `else` for an ordinary send.
            let Some((cancelled, deadline)) = self.request else {
                // Keep only this branch asleep forever. A wallet lock can still wake the outer select.
                return pending().await;
            };
            // A WalletConnect request can end in either of these two ways.
            tokio::select! {
                // Poll top to bottom each time. Cancellation wins if the deadline is also ready.
                biased;
                // The token fired. Ignore its return value (`_`) and report cancellation.
                _ = cancelled.cancelled() => Revoked::RequestCancelled,
                // The deadline has been reached. Return the expiry reason.
                _ = tokio::time::sleep_until(deadline) => Revoked::RequestExpired,
            }
        };
        // Watch the wallet session and the request together. Either can finish this function.
        tokio::select! {
            // Check the session first, so a wallet lock wins a tie with either request event.
            biased;
            // The original wallet session was revoked, for example by locking the wallet.
            _ = self.access.cancelled() => Revoked::WalletLocked,
            // Forward the request watcher's reason. For ordinary sends this branch stays pending.
            reason = request_revoked => reason,
        }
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
    async fn next_send_waits_until_the_active_submission_releases_the_queue() {
        let queue = SubmissionQueue::default();
        let access = SessionAccess::default();
        let mut first = Box::pin(
            queue
                .submission(&access, None)
                .submit::<()>(pending(), |_| unreachable!()),
        );
        let mut second = Box::pin(queue.submission(&access, None).submit::<()>(
            async { Err("second signer reached".into()) },
            |_| unreachable!(),
        ));

        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        drop(first);
        assert!(
            matches!(second.await, Err(SubmissionError::Failed(message)) if message == "second signer reached")
        );
    }

    #[tokio::test]
    async fn disconnected_grant_leaves_submission_queue_without_signing() {
        let queue = SubmissionQueue::default();
        let access = SessionAccess::default();
        let mut ordinary_send = Box::pin(
            queue
                .submission(&access, None)
                .submit::<()>(pending(), |_| unreachable!()),
        );
        assert!(futures::poll!(&mut ordinary_send).is_pending());

        let grant = CancellationToken::new();
        let request = queue.submission(
            &access,
            Some((&grant, Instant::now() + Duration::from_secs(5))),
        );
        let mut queued_send = Box::pin(request.submit::<()>(
            async { panic!("disconnected grant reached signing") },
            |_| panic!("disconnected grant reached broadcast"),
        ));
        assert!(futures::poll!(&mut queued_send).is_pending());
        grant.cancel();
        let result = tokio::time::timeout(Duration::from_secs(1), queued_send)
            .await
            .expect("revoked submission should leave the queue");
        assert_eq!(
            result.unwrap_err().to_string(),
            "WalletConnect request was cancelled before signing"
        );
        assert!(futures::poll!(&mut ordinary_send).is_pending());
    }

    #[tokio::test]
    async fn expired_request_leaves_submission_queue_without_signing() {
        let queue = SubmissionQueue::default();
        let _busy = queue.lock.lock().await;
        let access = SessionAccess::default();
        let grant = CancellationToken::new();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            queue
                .submission(&access, Some((&grant, Instant::now())))
                .submit::<()>(async { panic!("expired request reached signing") }, |_| {
                    panic!("expired request reached broadcast")
                }),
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
        let queue = SubmissionQueue::default();
        let error = queue
            .submission(
                &access,
                Some((&grant, Instant::now() + Duration::from_secs(5))),
            )
            .submit(
                async {
                    let provider =
                        RootProvider::new_http("http://127.0.0.1:1".parse().unwrap()).erased();
                    grant.cancel();
                    Ok((provider, signed, ()))
                },
                |tx| {
                    assert!(queue.lock.try_lock().is_err());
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
