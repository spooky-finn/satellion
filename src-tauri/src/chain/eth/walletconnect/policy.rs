//! Ethereum is the only permitted network. Check the negotiated namespace,
//! not the namespaces originally requested by the dApp.
use serde_json::Value;
use walletconnect_core::{Policy, WalletConnectChainGrant};

pub(crate) const MAINNET_ID: u32 = 1;
pub(crate) const POLICY: Policy = Policy {
    chain_id: MAINNET_ID,
    methods: &[
        "eth_sendTransaction",
        "personal_sign",
        "eth_signTypedData_v4",
        "wallet_switchEthereumChain",
    ],
    events: &["accountsChanged", "chainChanged"],
    matches_namespace: |namespaces, address, permissions| {
        mainnet_scope(namespaces, address, permissions).is_some()
    },
};

fn mainnet_scope(
    namespaces: &Value,
    expected_address: &str,
    permissions: &WalletConnectChainGrant,
) -> Option<()> {
    let namespaces = namespaces.as_object()?;
    let (key, scope) = namespaces.iter().next()?;
    if namespaces.len() != 1 || !matches!(key.as_str(), "eip155" | "eip155:1") {
        return None;
    }
    if let Some(chains) = scope.get("chains")
        && !matches!(chains.as_array()?.as_slice(), [chain] if chain == "eip155:1")
    {
        return None;
    }
    let [account] = scope["accounts"].as_array()?.as_slice() else {
        return None;
    };
    let address = account.as_str()?.strip_prefix("eip155:1:")?;
    if !address.eq_ignore_ascii_case(expected_address) {
        return None;
    }
    for (key, expected) in [
        ("methods", &permissions.methods),
        ("events", &permissions.events),
    ] {
        let actual = scope[key].as_array()?;
        if actual.len() != expected.len()
            || !expected.iter().all(|item| actual.iter().any(|v| v == item))
            || !actual.iter().all(|v| expected.iter().any(|item| v == item))
        {
            return None;
        }
    }
    Some(())
}
