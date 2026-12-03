use std::collections::HashMap;

use alloy::primitives::Address;
use serde::Deserialize;
use specta::Type;

use super::{METHODS, WalletConnectConfig};

const MAX_GRANTS: usize = 16;

#[derive(Default)]
pub(crate) struct WalletConnectState {
    grants: HashMap<String, WalletConnectGrant>,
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
        if let Some(reported) = &self.sdk_verified_origin {
            let origin = self.origin.as_deref().and_then(normalized_origin);
            if origin.is_none() || normalized_origin(reported) != origin {
                return Err("Conflicting WalletConnect proposal domain".into());
            }
        }
        Ok(())
    }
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
        self.grants.retain(|_, grant| grant.expires_at > now);
        if grant.expires_at <= now {
            return Err("The WalletConnect session expired".into());
        }
        if self.grants.len() >= MAX_GRANTS || self.grants.contains_key(&grant.topic) {
            return Err("Disconnect a WalletConnect session before connecting another".into());
        }
        self.grants.insert(grant.topic.clone(), grant);
        Ok(())
    }

    pub(super) fn disconnect(&mut self, topic: &str) {
        self.grants.remove(topic);
    }
}
