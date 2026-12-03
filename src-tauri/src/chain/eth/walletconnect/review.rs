use alloy::primitives::Address;
use serde::Serialize;
use specta::Type;

use super::{settings::network_name, state::Peer};

#[derive(Clone, Default, Serialize, Type)]
pub struct WalletConnectReview {
    pub(super) title: String,
    pub(super) target: Option<String>,
    pub(super) details: Option<String>,
    pub(super) fields: Vec<(String, String)>,
}

impl WalletConnectReview {
    pub(super) fn description(&self, peer: &Peer, address: Address, chain: u32) -> String {
        let mut fields = vec![
            ("Requesting dApp", peer.display()),
            ("Network", format!("{} ({chain})", network_name(chain))),
            ("WalletConnect account", address.to_checksum(None)),
        ];
        if let Some(contract) = &self.target {
            fields.push(("Verifying contract", contract.clone()));
        }
        fields.extend(
            self.fields
                .iter()
                .map(|(label, value)| (label.as_str(), value.clone())),
        );
        let mut lines: Vec<_> = fields
            .into_iter()
            .map(|(label, value)| format!("{label}: {value}"))
            .collect();
        if let Some(details) = &self.details {
            lines.push(details.clone());
        }
        lines.join("\n")
    }
}
