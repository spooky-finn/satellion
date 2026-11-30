use std::collections::HashMap;

use alloy::primitives::{Address, B256};
use serde::Deserialize;
use specta::Type;
use tokio_util::sync::CancellationToken;

use super::{
    WalletConnectConfig, WalletConnectReview,
    request::{METHODS, PreparedRequest, WalletConnectRequest},
};
use crate::session::SessionAccess;

const MAX_GRANTS: usize = 16;
const MAX_REQUESTS_PER_GRANT: usize = 128;

#[derive(Default)]
pub(crate) struct WalletConnectState {
    grants: HashMap<String, Grant>,
    pending: Option<PendingRequest>,
}

#[derive(Deserialize, Type)]
pub struct WalletConnectGrant {
    topic: String,
    address: String,
    origin: Option<String>,
    sdk_verified_origin: Option<String>,
    expires_at: u32,
    chains: Vec<WalletConnectChainGrant>,
}

#[derive(Deserialize, Type)]
struct WalletConnectChainGrant {
    id: u32,
    methods: Vec<String>,
    events: Vec<String>,
}

impl WalletConnectGrant {
    pub(super) fn validate(&self, settings: &WalletConnectConfig<'_>) -> Result<(), String> {
        if self.topic.len() != 64
            || !self.topic.bytes().all(|byte| byte.is_ascii_hexdigit())
            || self.chains.is_empty()
        {
            return Err("Invalid WalletConnect session permissions".into());
        }
        for chain in &self.chains {
            settings.rpc_url(chain.id)?;
            if chain
                .methods
                .iter()
                .any(|method| !METHODS.contains(&method.as_str()))
            {
                return Err("Invalid WalletConnect session methods".into());
            }
            if chain
                .events
                .iter()
                .any(|event| !matches!(event.as_str(), "accountsChanged" | "chainChanged"))
            {
                return Err("Invalid WalletConnect session events".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Peer {
    origin: Option<String>,
    sdk_match: bool,
}

fn normalized_origin(origin: &str) -> Option<String> {
    if origin.len() > 512 {
        return None;
    }
    let url = tauri::Url::parse(origin).ok()?;
    (matches!(url.scheme(), "https" | "http")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.origin().ascii_serialization())
}

impl Peer {
    fn from_grant(grant: &WalletConnectGrant) -> Result<Self, String> {
        let origin = grant.origin.as_deref().and_then(normalized_origin);
        let sdk_match = if let Some(reported) = &grant.sdk_verified_origin {
            if origin.is_none() || normalized_origin(reported) != origin {
                return Err("Conflicting WalletConnect proposal domain".into());
            }
            true
        } else {
            false
        };
        Ok(Self { origin, sdk_match })
    }

    fn for_request(&self, reported: Option<&str>) -> Result<Self, String> {
        let mut peer = self.clone();
        if self.sdk_match
            && let Some(reported) = reported
            && normalized_origin(reported) != self.origin
        {
            return Err("The verified dApp domain changed".into());
        }
        peer.sdk_match &= reported.is_some();
        Ok(peer)
    }

    // Both Verify results are forwarded by the wallet UI. Rust does not attest them.
    pub(super) fn sdk_reported_origin(&self) -> Option<&str> {
        self.origin.as_deref().filter(|_| self.sdk_match)
    }

    pub(super) fn display(&self) -> String {
        match (&self.origin, self.sdk_reported_origin()) {
            (_, Some(origin)) => format!("{origin} (wallet UI reports WalletConnect Verify match)"),
            (Some(origin), None) => format!("{origin} (unverified domain)"),
            (None, None) => "Unknown domain (unverified)".into(),
        }
    }
}

struct GrantedRequest {
    handle: String,
    expires_at: u32,
    broadcast_hash: Option<B256>,
}

struct Grant {
    expires_at: u32,
    address: Address,
    peer: Peer,
    chains: Vec<WalletConnectChainGrant>,
    requests: HashMap<String, GrantedRequest>,
    cancelled: CancellationToken,
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

/// Distinguishes requests even when a dApp reuses a JSON-RPC ID after expiry.
#[derive(Clone, PartialEq, Eq)]
struct RequestKey {
    id: String,
    topic: String,
    handle: String,
    instance: u128,
}

struct PendingRequest {
    key: RequestKey,
    address: Address,
    peer: Peer,
    chain: u32,
    expires_at: u32,
    cancelled: CancellationToken,
    phase: RequestPhase,
}

enum RequestPhase {
    Preparing,
    Ready(Box<PreparedRequest>),
    Confirming,
    Executing,
}

pub(super) struct Preparation {
    key: RequestKey,
    pub(super) peer: Peer,
    pub(super) expires_at: u32,
    pub(super) address: Address,
    pub(super) chains: Vec<u32>,
    pub(super) cancelled: CancellationToken,
}

pub(super) struct Approval {
    key: RequestKey,
    pub(super) address: Address,
    pub(super) peer: Peer,
    pub(super) chain: u32,
    pub(super) expires_at: u32,
    pub(super) url: String,
    pub(super) prepared: PreparedRequest,
    pub(super) access: SessionAccess,
    pub(super) cancelled: CancellationToken,
}

impl WalletConnectState {
    pub(super) fn authorize(
        &mut self,
        grant: WalletConnectGrant,
        address: Address,
    ) -> Result<(), String> {
        if grant.address.parse::<Address>().ok() != Some(address) {
            return Err("The active Ethereum account changed".into());
        }
        let now = super::now();
        self.prune_expired(now);
        if grant.expires_at <= now {
            return Err("The WalletConnect session expired".into());
        }
        if self.grants.len() >= MAX_GRANTS || self.grants.contains_key(&grant.topic) {
            return Err("Disconnect a WalletConnect session before connecting another".into());
        }
        let peer = Peer::from_grant(&grant)?;
        self.grants.insert(
            grant.topic,
            Grant {
                expires_at: grant.expires_at,
                address,
                peer,
                chains: grant.chains,
                requests: HashMap::new(),
                cancelled: CancellationToken::new(),
            },
        );
        Ok(())
    }

    pub(super) fn disconnect(&mut self, topic: &str) {
        self.grants.remove(topic);
        self.pending.take_if(|pending| pending.key.topic == topic);
    }

    fn prune_expired(&mut self, now: u32) {
        self.grants.retain(|_, grant| grant.expires_at > now);
        self.cancel_pending_if(|pending| pending.expires_at <= now);
    }

    pub(super) fn begin_request(
        &mut self,
        request: &WalletConnectRequest,
        address: Address,
        now: u32,
    ) -> Result<Preparation, String> {
        self.prune_expired(now);
        if self.pending.is_some() {
            return Err("Another WalletConnect request is awaiting review".into());
        }
        let grant = self
            .grants
            .get_mut(&request.topic)
            .ok_or("WalletConnect session is disconnected")?;
        if grant.address != address
            || !grant
                .chains
                .iter()
                .any(|chain| chain.id == request.chain && chain.methods.contains(&request.method))
        {
            return Err("This account, network or method is outside the approved session".into());
        }
        let expires_at = request.expires_at.min(grant.expires_at);
        if expires_at <= now {
            return Err("The WalletConnect request expired".into());
        }
        let peer = grant.peer.for_request(request.verified_origin.as_deref())?;

        grant.requests.retain(|_, request| request.expires_at > now);
        if grant.requests.len() >= MAX_REQUESTS_PER_GRANT
            || grant.requests.contains_key(&request.id)
        {
            return Err("Duplicate request or session request limit reached".into());
        }
        grant.requests.insert(
            request.id.clone(),
            GrantedRequest {
                handle: request.handle.clone(),
                expires_at,
                broadcast_hash: None,
            },
        );
        let key = RequestKey {
            id: request.id.clone(),
            topic: request.topic.clone(),
            handle: request.handle.clone(),
            instance: rand::random(),
        };
        let cancelled = grant.cancelled.child_token();
        self.pending = Some(PendingRequest {
            key: key.clone(),
            address,
            peer: peer.clone(),
            chain: request.chain,
            expires_at,
            cancelled: cancelled.clone(),
            phase: RequestPhase::Preparing,
        });
        Ok(Preparation {
            key,
            peer,
            expires_at,
            address,
            chains: grant.chains.iter().map(|chain| chain.id).collect(),
            cancelled,
        })
    }

    pub(super) fn finish_request(
        &mut self,
        preparation: &Preparation,
        result: Result<PreparedRequest, String>,
    ) -> Result<WalletConnectReview, String> {
        let pending = self
            .pending
            .as_mut()
            .filter(|pending| {
                pending.key == preparation.key && matches!(pending.phase, RequestPhase::Preparing)
            })
            .ok_or("WalletConnect request was cancelled during preparation")?;
        match result {
            Ok(prepared) => {
                let review = prepared.review.clone();
                pending.phase = RequestPhase::Ready(Box::new(prepared));
                Ok(review)
            }
            Err(error) => {
                pending.cancelled.cancel();
                self.pending = None;
                Err(error)
            }
        }
    }

    pub(super) fn reject(&mut self, handle: &str) {
        self.cancel_pending_if(|pending| pending.key.handle == handle);
    }

    fn cancel_pending_if(&mut self, matches: impl FnOnce(&PendingRequest) -> bool) {
        if let Some(pending) = self.pending.take_if(|pending| matches(pending)) {
            pending.cancelled.cancel();
        }
    }

    pub(super) fn claim_approval(
        &mut self,
        handle: &str,
        settings: &WalletConnectConfig<'_>,
        access: SessionAccess,
        now: u32,
    ) -> Result<Option<Approval>, String> {
        let pending = self
            .pending
            .as_mut()
            .filter(|pending| {
                pending.key.handle == handle
                    && matches!(
                        pending.phase,
                        RequestPhase::Preparing | RequestPhase::Ready(_)
                    )
            })
            .ok_or("No matching WalletConnect request to approve")?;
        if pending.expires_at <= now {
            self.reject(handle);
            return Ok(None);
        }
        if pending.cancelled.is_cancelled() {
            return Err("WalletConnect request disconnected".into());
        }
        let url = settings.rpc_url(pending.chain)?.to_owned();
        let prepared = match std::mem::replace(&mut pending.phase, RequestPhase::Confirming) {
            RequestPhase::Ready(prepared) => *prepared,
            previous => {
                pending.phase = previous;
                return Err("The WalletConnect request is still being prepared".into());
            }
        };
        Ok(Some(Approval {
            key: pending.key.clone(),
            address: pending.address,
            peer: pending.peer.clone(),
            chain: pending.chain,
            expires_at: pending.expires_at,
            url,
            prepared,
            access,
            cancelled: pending.cancelled.clone(),
        }))
    }

    /// Consumes confirmation once while keeping the request cancellable during execution.
    pub(super) fn consume_confirmation(&mut self, approval: &Approval) -> bool {
        if let Some(pending) = self.pending.as_mut().filter(|pending| {
            pending.key == approval.key && matches!(pending.phase, RequestPhase::Confirming)
        }) {
            pending.phase = RequestPhase::Executing;
            true
        } else {
            false
        }
    }

    pub(super) fn finish_approval(&mut self, approval: &Approval, broadcast_hash: Option<B256>) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.key == approval.key)
            && let Some(entry) = self
                .grants
                .get_mut(&approval.key.topic)
                .and_then(|grant| grant.requests.get_mut(&approval.key.id))
        {
            entry.broadcast_hash = broadcast_hash;
        }
        self.cancel_pending_if(|pending| pending.key == approval.key);
    }

    pub(super) fn publication(
        &self,
        topic: &str,
        id: &str,
        handle: &str,
        address: Address,
        now: u32,
    ) -> Result<Option<B256>, String> {
        self.grants
            .get(topic)
            .filter(|grant| {
                grant.expires_at > now
                    && grant.address == address
                    && !grant.cancelled.is_cancelled()
            })
            .and_then(|grant| grant.requests.get(id))
            .filter(|entry| entry.handle == handle && entry.expires_at > now)
            .map(|entry| entry.broadcast_hash)
            .ok_or_else(|| "WalletConnect request is outside the active wallet session".into())
    }
}
