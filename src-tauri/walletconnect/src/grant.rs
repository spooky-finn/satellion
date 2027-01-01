use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use specta::Type;
use tokio_util::sync::CancellationToken;

use crate::{Preparation, WalletConnectRequest};

const MAX_REQUESTS_PER_GRANT: usize = 128;
pub(crate) const OUTSIDE_SESSION: &str =
    "WalletConnect request is outside the active wallet session";

#[derive(Clone, Deserialize, Serialize, Type, PartialEq, Eq)]
pub struct WalletConnectGrant {
    pub topic: String,
    pub address: String,
    origin: Option<String>,
    sdk_verified_origin: Option<String>,
    pub expires_at: u32,
    chains: Vec<WalletConnectChainGrant>,
}

#[derive(Clone, Deserialize, Serialize, Type, PartialEq, Eq)]
pub struct WalletConnectChainGrant {
    pub id: u32,
    pub methods: Vec<String>,
    pub events: Vec<String>,
}

/// Single-network permissions supplied by the wallet, not by the relay.
pub struct Policy {
    pub chain_id: u32,
    pub methods: &'static [&'static str],
    pub events: &'static [&'static str],
    pub matches_namespace: fn(&Value, &str, &WalletConnectChainGrant) -> bool,
}

impl WalletConnectGrant {
    pub fn verified_origin(&self) -> Result<String, String> {
        let origin = self.origin.as_deref().and_then(normalized_origin);
        if origin.is_none()
            || self
                .sdk_verified_origin
                .as_deref()
                .and_then(normalized_origin)
                != origin
        {
            return Err("WalletConnect requires a matching verified HTTPS domain".into());
        }
        Ok(origin.unwrap())
    }

    /// Never silently narrow a multichain grant: the peer still holds the
    /// originally negotiated session and must pair again for mainnet only.
    pub fn permissions(&self, policy: &Policy) -> Result<&WalletConnectChainGrant, String> {
        self.verified_origin()?;
        let [chain] = self.chains.as_slice() else {
            return Err("Expected a single WalletConnect chain grant".into());
        };
        if chain.id != policy.chain_id {
            return Err("Unsupported WalletConnect network".into());
        }
        if self.topic.len() != 64 || !self.topic.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("Invalid WalletConnect session topic".into());
        }
        if chain
            .methods
            .iter()
            .any(|method| !policy.methods.contains(&method.as_str()))
        {
            return Err("Invalid WalletConnect session methods".into());
        }
        if chain
            .events
            .iter()
            .any(|event| !policy.events.contains(&event.as_str()))
        {
            return Err("Invalid WalletConnect session events".into());
        }
        Ok(chain)
    }
}

/// Live permissions for one topic. Unlike a saved grant, this also owns the
/// request IDs reserved for redelivery and the lifetime of work on this topic.
pub(crate) struct Grant<Account, Receipt> {
    expires_at: u32,
    address: Account,
    peer: Peer,
    chain: u32,
    methods: Vec<String>,
    requests: HashMap<String, GrantedRequest<Receipt>>,
    cancelled: CancellationToken,
}

struct GrantedRequest<Receipt> {
    handle: String,
    expires_at: u32,
    receipt: Option<Receipt>,
}

impl<Account, Receipt> Drop for Grant<Account, Receipt> {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

impl<Account: Copy + Eq, Receipt: Copy> Grant<Account, Receipt> {
    pub(crate) fn new(
        grant: &WalletConnectGrant,
        policy: &Policy,
        address: Account,
    ) -> Result<Self, String> {
        let permissions = grant.permissions(policy)?;
        Ok(Self {
            expires_at: grant.expires_at,
            address,
            peer: Peer(grant.verified_origin()?),
            chain: permissions.id,
            methods: permissions.methods.clone(),
            requests: HashMap::new(),
            cancelled: CancellationToken::new(),
        })
    }

    pub(crate) fn active(&self, now: u32) -> bool {
        self.expires_at > now && !self.cancelled.is_cancelled()
    }

    pub(crate) fn reserve(
        &mut self,
        request: &WalletConnectRequest,
        address: Account,
        now: u32,
    ) -> Result<Preparation<Account>, String> {
        if self.address != address
            || self.chain != request.chain
            || !self.methods.contains(&request.method)
        {
            return Err("This account, network or method is outside the approved session".into());
        }
        let peer = self.peer.for_request(request.verified_origin.as_deref())?;
        let expires_at = request.expires_at.min(self.expires_at);

        // Completing or rejecting a review does not free its JSON-RPC ID.
        self.requests.retain(|_, entry| entry.expires_at > now);
        if self.requests.len() >= MAX_REQUESTS_PER_GRANT || self.requests.contains_key(&request.id)
        {
            return Err("Duplicate request or session request limit reached".into());
        }
        self.requests.insert(
            request.id.clone(),
            GrantedRequest {
                handle: request.handle.clone(),
                expires_at,
                receipt: None,
            },
        );
        Ok(Preparation::new(
            request,
            address,
            peer,
            expires_at,
            self.cancelled.child_token(),
        ))
    }

    pub(crate) fn record_receipt(&mut self, id: &str, receipt: Option<Receipt>) {
        if let Some(entry) = self.requests.get_mut(id) {
            entry.receipt = receipt;
        }
    }

    /// A valid reply may have no transaction receipt. Missing authorization is an error.
    pub(crate) fn publication(
        &self,
        id: &str,
        handle: &str,
        address: Account,
        now: u32,
    ) -> Result<Option<Receipt>, String> {
        if !self.active(now) || self.address != address {
            return Err(OUTSIDE_SESSION.into());
        }
        self.requests
            .get(id)
            .filter(|entry| entry.handle == handle && entry.expires_at > now)
            .map(|entry| entry.receipt)
            .ok_or_else(|| OUTSIDE_SESSION.into())
    }
}

#[derive(Clone)]
pub struct Peer(String);

pub fn normalized_origin(origin: &str) -> Option<String> {
    if origin.len() > 512 {
        return None;
    }
    let url = url::Url::parse(origin).ok()?;
    (url.scheme() == "https"
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.origin().ascii_serialization())
}

impl Peer {
    fn for_request(&self, reported: Option<&str>) -> Result<Self, String> {
        if reported.and_then(normalized_origin).as_ref() != Some(&self.0) {
            return Err("The verified dApp domain changed or is unavailable".into());
        }
        Ok(self.clone())
    }

    pub fn sdk_reported_origin(&self) -> Option<&str> {
        Some(&self.0)
    }

    pub fn display(&self) -> String {
        format!("{} (WalletConnect Verify via isolated SDK)", self.0)
    }
}
