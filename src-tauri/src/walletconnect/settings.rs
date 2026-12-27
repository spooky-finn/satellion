use serde::Serialize;
use specta::Type;

use crate::eth::walletconnect::{MAINNET_ID, POLICY};
use crate::{config::Config, eth::config::EthereumConfig};
use walletconnect_core::WalletConnectGrant;

#[derive(Serialize, Type)]
pub struct WalletConnectSettings {
    project_id: String,
    disabled_reason: Option<String>,
    chains: Vec<WalletConnectChain>,
    methods: Vec<String>,
    pub(super) saved: Vec<WalletConnectGrant>,
}

#[derive(Serialize, Type)]
struct WalletConnectChain {
    id: u32,
    name: &'static str,
}

const MAINNET: WalletConnectChain = WalletConnectChain {
    id: MAINNET_ID,
    name: "Ethereum",
};

#[derive(Debug, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum WalletConnectConfigChange {
    Unchanged,
    ResetAndNotify,
    ResetOffline,
}

/// The settings that determine whether existing WalletConnect grants remain
/// valid.
#[derive(PartialEq, Eq)]
pub(crate) struct WalletConnectConfig<'a> {
    ethereum: &'a EthereumConfig,
    tor_enabled: bool,
}

impl<'a> From<&'a Config> for WalletConnectConfig<'a> {
    fn from(config: &'a Config) -> Self {
        Self {
            ethereum: &config.eth,
            tor_enabled: config.tor.enabled,
        }
    }
}

impl<'a> WalletConnectConfig<'a> {
    pub(crate) fn change_to(&self, next: &Self) -> WalletConnectConfigChange {
        if self == next {
            WalletConnectConfigChange::Unchanged
        } else if next.tor_enabled {
            WalletConnectConfigChange::ResetOffline
        } else {
            WalletConnectConfigChange::ResetAndNotify
        }
    }

    fn disabled_reason(&self) -> Option<&'static str> {
        if self.tor_enabled {
            Some("WalletConnect is unavailable while Tor is enabled.")
        } else if self.ethereum.anvil {
            Some("WalletConnect is unavailable in Anvil mode.")
        } else {
            None
        }
    }

    pub(crate) fn enabled(config: &'a Config) -> Result<Self, String> {
        let settings = Self::from(config);
        match settings.disabled_reason() {
            Some(reason) => Err(reason.into()),
            None => Ok(settings),
        }
    }

    pub(crate) fn rpc_url(&self, chain: u32) -> Result<&'a str, String> {
        if chain != MAINNET_ID {
            return Err("WalletConnect supports only Ethereum mainnet".into());
        }
        Ok(&self.ethereum.rpc_url)
    }

    pub(super) fn project_id(&self) -> &str {
        self.ethereum.walletconnect_project_id()
    }

    pub(super) fn settings(&self) -> WalletConnectSettings {
        WalletConnectSettings {
            project_id: self.project_id().to_string(),
            disabled_reason: self.disabled_reason().map(str::to_string),
            chains: vec![MAINNET],
            methods: POLICY
                .methods
                .iter()
                .map(|method| method.to_string())
                .collect(),
            saved: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_mainnet_is_advertised_and_routable() {
        let mut config = Config::default();
        config.eth.rpc_url = "https://rpc.example".into();
        let settings = WalletConnectConfig::enabled(&config).unwrap();
        assert!(matches!(
            settings.settings().chains.as_slice(),
            [WalletConnectChain { id: MAINNET_ID, .. }]
        ));
        assert_eq!(settings.rpc_url(MAINNET_ID).unwrap(), config.eth.rpc_url);
        for chain in [0, 8453, 84532, 11155111] {
            assert!(settings.rpc_url(chain).is_err());
        }
        config.tor.enabled = true;
        assert!(WalletConnectConfig::enabled(&config).is_err());
    }

    #[test]
    fn config_changes_reset_walletconnect_without_notifying_when_tor_is_enabled() {
        let current = Config::default();
        let settings = WalletConnectConfig::from(&current);
        let mut unrelated = current.clone();
        unrelated.tor.socks5_proxy = "socks5://127.0.0.1:9051".into();
        unrelated.security.session_inactivity_timeout_mins += 1;
        assert_eq!(
            settings.change_to(&WalletConnectConfig::from(&unrelated)),
            WalletConnectConfigChange::Unchanged
        );

        for ethereum in [
            json!({"rpc_url": "https://rpc.example"}),
            json!({"anvil": true}),
            json!({"walletconnect_project_id": "other-project"}),
        ] {
            let mut next = current.clone();
            next.eth = serde_json::from_value(ethereum).unwrap();
            assert_eq!(
                settings.change_to(&WalletConnectConfig::from(&next)),
                WalletConnectConfigChange::ResetAndNotify
            );
        }

        let mut tor = current.clone();
        tor.tor.enabled = true;
        let tor_settings = WalletConnectConfig::from(&tor);
        assert_eq!(
            settings.change_to(&tor_settings),
            WalletConnectConfigChange::ResetOffline
        );
        assert_eq!(
            tor_settings.change_to(&settings),
            WalletConnectConfigChange::ResetAndNotify
        );
    }
}
