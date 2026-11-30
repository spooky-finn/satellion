use alloy::primitives::Address;
use serde::Serialize;
use specta::Type;

use super::{settings::network_name, state::Peer};

#[derive(Clone, Default, Serialize, Type)]
pub struct WalletConnectReview {
    pub(super) title: String,
    pub(super) warning: Option<String>,
    pub(super) target: Option<String>,
    pub(super) value_eth: Option<String>,
    pub(super) fee_eth: Option<String>,
    pub(super) spender: Option<String>,
    pub(super) allowance: Option<String>,
    pub(super) details: Option<String>,
    pub(super) switch_chain: Option<u32>,
    pub(super) fields: Vec<(String, String)>,
}

impl WalletConnectReview {
    pub(super) fn warn(&mut self, warning: &str) {
        if let Some(existing) = &mut self.warning {
            existing.push('\n');
            existing.push_str(warning);
        } else {
            self.warning = Some(warning.into());
        }
    }

    pub(super) fn description(
        &self,
        peer: &Peer,
        address: Address,
        chain: u32,
        show_details: bool,
    ) -> String {
        let mut lines = vec![
            format!("Requesting dApp: {}", peer.display()),
            format!("WalletConnect account: {}", address.to_checksum(None)),
            format!("Network: {} ({chain})", network_name(chain)),
        ];
        if let Some(warning) = &self.warning {
            lines.push(warning.clone());
        }
        let value_eth = self.value_eth.as_ref().map(|value| format!("{value} ETH"));
        let fee_eth = self.fee_eth.as_ref().map(|fee| format!("{fee} ETH"));
        let switch_chain = self
            .switch_chain
            .map(|chain| format!("{} ({chain})", network_name(chain)));
        for (label, value) in [
            ("Contract or recipient", self.target.as_deref()),
            ("ETH value", value_eth.as_deref()),
            ("Execution fee cap", fee_eth.as_deref()),
            ("Spender", self.spender.as_deref()),
            ("Allowance", self.allowance.as_deref()),
            ("Switch to", switch_chain.as_deref()),
        ] {
            if let Some(value) = value {
                lines.push(format!("{label}: {value}"));
            }
        }
        lines.extend(
            self.fields
                .iter()
                .map(|(label, value)| format!("{label}: {value}")),
        );
        if show_details && let Some(details) = &self.details {
            lines.push(details.clone());
        }
        lines.join("\n")
    }
}
