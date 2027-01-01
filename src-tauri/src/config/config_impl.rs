use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use specta::Type;

use crate::chain::{btc::config::BitcoinConfig, eth::config::EthereumConfig};

#[derive(Debug, Clone, Serialize, Deserialize, Type, JsonSchema)]
#[serde(default)]
#[schemars(title = "Network")]
pub struct TorConfig {
    /// Route connections through Tor for enhanced privacy
    #[schemars(title = "Tor Network")]
    pub enabled: bool,
    /// SOCKS5 proxy address. Tor must be running locally.
    /// Bitcoin routes Electrum connections through this proxy;
    /// Ethereum routes the configured RPC URL through this proxy.
    #[schemars(title = "SOCKS5 Proxy")]
    pub socks5_proxy: String,
}

impl Default for TorConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            socks5_proxy: "socks5://127.0.0.1:9050".to_string(),
        }
    }
}

/// Security and access settings
#[derive(Debug, Clone, Serialize, Deserialize, Type, JsonSchema)]
#[schemars(title = "Security")]
pub struct ConfigSecurity {
    /// Derive private keys without including the wallet passphrase
    #[schemars(skip)]
    pub omit_passphrase_on_private_key: bool,

    /// Lock on device inactivity (macOS) or elapsed time (other platforms). Every session ends within one hour.
    #[schemars(title = "Session Timeout (minutes)", range(min = 1, max = 60))]
    pub session_inactivity_timeout_mins: u32,
}

impl Default for ConfigSecurity {
    fn default() -> Self {
        Self {
            omit_passphrase_on_private_key: false,
            session_inactivity_timeout_mins: 30,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, Type, JsonSchema)]
#[serde(default)]
pub struct Config {
    pub eth: EthereumConfig,
    pub btc: BitcoinConfig,
    pub tor: TorConfig,
    pub security: ConfigSecurity,
}

impl Config {
    pub fn session_inactivity_timeout(&self) -> Duration {
        Duration::from_mins(self.security.session_inactivity_timeout_mins as u64)
    }

    pub fn xprk_passphrase<'a>(&self, passphrase: &'a str) -> &'a str {
        if self.security.omit_passphrase_on_private_key {
            ""
        } else {
            passphrase
        }
    }
}
