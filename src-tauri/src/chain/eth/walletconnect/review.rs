use alloy::primitives::Address;
use serde::Serialize;
use specta::Type;
use walletconnect_core::Peer;

use super::{policy::MAINNET_ID, request::Action, transaction_review::TransactionPolicy};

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
        action: &Action,
    ) -> String {
        let mut fields = vec![
            ("Requesting dApp", peer.display()),
            ("Network", format!("{} ({chain})", network_name(chain))),
            ("WalletConnect account", address.to_checksum(None)),
        ];
        if let Some(warning) = &self.warning {
            fields.push(("Risk", warning.clone()));
        }
        let (target_label, value_label) = match action {
            Action::Transaction(tx) if tx.policy == TransactionPolicy::NativeTransfer => {
                ("To", "Send")
            }
            Action::TypedData(_) => ("Verifying contract", "ETH value"),
            _ => ("Contract", "ETH value"),
        };
        let value_eth = self.value_eth.as_ref().map(|value| format!("{value} ETH"));
        let fee_eth = self.fee_eth.as_ref().map(|fee| format!("{fee} ETH"));
        let switch_chain = self
            .switch_chain
            .map(|chain| format!("{} ({chain})", network_name(chain)));
        for (label, value) in [
            (target_label, self.target.as_deref()),
            (value_label, value_eth.as_deref()),
            ("Execution fee cap", fee_eth.as_deref()),
            ("Spender", self.spender.as_deref()),
            ("Allowance", self.allowance.as_deref()),
            ("Switch to", switch_chain.as_deref()),
        ] {
            if let Some(value) = value {
                fields.push((label, value.to_owned()));
            }
        }
        fields.extend(
            self.fields
                .iter()
                .map(|(label, value)| (label.as_str(), value.clone())),
        );
        if matches!(action, Action::Transaction(_)) {
            // Lead with the decoded payment terms. Preserve the order of all remaining fields.
            fields.sort_by_key(|(label, _)| match *label {
                "Send" | "Amount" | "Deposit amount" | "Allowance" => 0,
                "To" | "Recipient" | "Final recipient" | "Relay depositor" | "Spender" => 1,
                _ => 2,
            });
        }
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

fn network_name(chain: u32) -> &'static str {
    if chain == MAINNET_ID {
        "Ethereum"
    } else {
        "Unknown network"
    }
}
