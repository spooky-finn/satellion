use serde::{Deserialize, Serialize};
use serde_json::Value;
use specta::Type;

#[derive(Clone, Deserialize, Serialize, Type)]
pub struct WalletConnectGrant {
    pub topic: String,
    pub address: String,
    origin: Option<String>,
    sdk_verified_origin: Option<String>,
    pub expires_at: u32,
    chains: Vec<WalletConnectChainGrant>,
}

#[derive(Clone, Deserialize, Serialize, Type)]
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
    /// Never silently narrow a multichain grant: the peer still holds the
    /// originally negotiated session and must pair again for mainnet only.
    pub fn permissions(&self, policy: &Policy) -> Result<&WalletConnectChainGrant, String> {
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

#[derive(Clone)]
pub struct Peer {
    origin: Option<String>,
    sdk_match: bool,
}

fn normalized_origin(origin: &str) -> Option<String> {
    if origin.len() > 512 {
        return None;
    }
    let url = url::Url::parse(origin).ok()?;
    (matches!(url.scheme(), "https" | "http")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.origin().ascii_serialization())
}

impl Peer {
    pub(crate) fn from_grant(grant: &WalletConnectGrant) -> Result<Self, String> {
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

    pub(crate) fn for_request(&self, reported: Option<&str>) -> Result<Self, String> {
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
    pub fn sdk_reported_origin(&self) -> Option<&str> {
        self.origin.as_deref().filter(|_| self.sdk_match)
    }

    pub fn display(&self) -> String {
        match (&self.origin, self.sdk_reported_origin()) {
            (_, Some(origin)) => format!("{origin} (wallet UI reports WalletConnect Verify match)"),
            (Some(origin), None) => format!("{origin} (unverified domain)"),
            (None, None) => "Unknown domain (unverified)".into(),
        }
    }
}
