use serde::Deserialize;
use specta::Type;
use tokio_util::sync::CancellationToken;

use crate::Peer;

const MAX_REQUEST_BYTES: usize = 128 * 1024;
const MAX_REQUEST_LIFETIME: u32 = 7 * 24 * 60 * 60;

#[derive(Deserialize, Type)]
pub struct WalletConnectRequest {
    pub topic: String,
    pub id: String,
    pub handle: String,
    pub chain: u32,
    pub method: String,
    pub verified_origin: Option<String>,
    pub params_json: String,
    pub expires_at: u32,
}

impl WalletConnectRequest {
    pub(crate) fn validate(&self, now: u32) -> Result<(), String> {
        if self.expires_at <= now
            || self.expires_at.saturating_sub(now) > MAX_REQUEST_LIFETIME
            || self.id.parse::<u64>().is_err()
            || self.handle.len() != 32
            || !self.handle.bytes().all(|byte| byte.is_ascii_hexdigit())
            || self.params_json.len() > MAX_REQUEST_BYTES
        {
            return Err("Invalid or expired WalletConnect request".into());
        }
        Ok(())
    }
}

/// The native instance distinguishes old callbacks even if a replacement
/// session reuses the same topic, JSON-RPC ID and UI handle.
#[derive(Clone, PartialEq, Eq)]
struct RequestKey {
    id: String,
    topic: String,
    handle: String,
    instance: u128,
}

pub struct Preparation<Account> {
    key: RequestKey,
    pub peer: Peer,
    pub expires_at: u32,
    pub address: Account,
    pub cancelled: CancellationToken,
}

impl<Account> Preparation<Account> {
    pub(crate) fn new(
        request: &WalletConnectRequest,
        address: Account,
        peer: Peer,
        expires_at: u32,
        cancelled: CancellationToken,
    ) -> Self {
        Self {
            key: RequestKey {
                id: request.id.clone(),
                topic: request.topic.clone(),
                handle: request.handle.clone(),
                instance: rand::random(),
            },
            address,
            peer,
            expires_at,
            cancelled,
        }
    }
}

pub struct Claim<Account, Prepared> {
    key: RequestKey,
    pub address: Account,
    pub peer: Peer,
    pub chain: u32,
    pub expires_at: u32,
    pub prepared: Prepared,
    pub cancelled: CancellationToken,
}

pub(crate) struct PendingRequest<Account, Prepared> {
    key: RequestKey,
    address: Account,
    peer: Peer,
    chain: u32,
    expires_at: u32,
    cancelled: CancellationToken,
    phase: RequestPhase<Prepared>,
}

enum RequestPhase<Prepared> {
    Preparing,
    Ready(Box<Prepared>),
    Confirming,
    Executing,
}

// Releasing the wallet's review slot must also stop work outside the wallet lock.
impl<Account, Prepared> Drop for PendingRequest<Account, Prepared> {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

impl<Account: Copy, Prepared> PendingRequest<Account, Prepared> {
    pub(crate) fn new(preparation: &Preparation<Account>, chain: u32) -> Self {
        Self {
            key: preparation.key.clone(),
            address: preparation.address,
            peer: preparation.peer.clone(),
            chain,
            expires_at: preparation.expires_at,
            cancelled: preparation.cancelled.clone(),
            phase: RequestPhase::Preparing,
        }
    }

    pub(crate) fn topic(&self) -> &str {
        &self.key.topic
    }

    pub(crate) fn id(&self) -> &str {
        &self.key.id
    }

    pub(crate) fn has_handle(&self, handle: &str) -> bool {
        self.key.handle == handle
    }

    pub(crate) fn expired(&self, now: u32) -> bool {
        self.expires_at <= now
    }

    pub(crate) fn preparing(&self, preparation: &Preparation<Account>) -> bool {
        self.key == preparation.key && matches!(self.phase, RequestPhase::Preparing)
    }

    pub(crate) fn ready<Review>(
        &mut self,
        prepared: Prepared,
        review: impl FnOnce(&Prepared) -> Review,
    ) -> Review {
        let preview = review(&prepared);
        self.phase = RequestPhase::Ready(Box::new(prepared));
        preview
    }

    pub(crate) fn claim(
        &mut self,
        handle: &str,
        now: u32,
    ) -> Result<Option<Claim<Account, Prepared>>, String> {
        if !self.has_handle(handle)
            || !matches!(self.phase, RequestPhase::Preparing | RequestPhase::Ready(_))
        {
            return Err("No matching WalletConnect request to approve".into());
        }
        if self.expired(now) {
            return Ok(None);
        }
        if self.cancelled.is_cancelled() {
            return Err("WalletConnect request disconnected".into());
        }
        let prepared = match std::mem::replace(&mut self.phase, RequestPhase::Confirming) {
            RequestPhase::Ready(prepared) => *prepared,
            previous => {
                self.phase = previous;
                return Err("The WalletConnect request is still being prepared".into());
            }
        };
        Ok(Some(Claim {
            key: self.key.clone(),
            address: self.address,
            peer: self.peer.clone(),
            chain: self.chain,
            expires_at: self.expires_at,
            prepared,
            cancelled: self.cancelled.clone(),
        }))
    }

    pub(crate) fn matches(&self, approval: &Claim<Account, Prepared>) -> bool {
        self.key == approval.key
    }

    pub(crate) fn consume_confirmation(&mut self, approval: &Claim<Account, Prepared>) -> bool {
        if !self.matches(approval) || !matches!(self.phase, RequestPhase::Confirming) {
            return false;
        }
        self.phase = RequestPhase::Executing;
        true
    }
}
