use alloy::primitives::Address;
use serde_json::json;

use super::{
    WalletConnectConfig, WalletConnectConfigChange, WalletConnectGrant, WalletConnectState, now,
};
use crate::config::Config;

fn grant_with_expiry(
    topic: &str,
    address: Address,
    methods: &[&str],
    expiry: u32,
) -> WalletConnectGrant {
    serde_json::from_value(json!({
        "topic": topic,
        "address": address,
        "origin": "https://swap.example",
        "sdk_verified_origin": "https://swap.example",
        "expires_at": expiry,
        "chains": [{"id": 1, "methods": methods, "events": []}],
    }))
    .unwrap()
}

#[test]
fn testnet_and_tor_settings_are_enforced() {
    let mut config: Config = serde_json::from_value(json!({"eth": {"anvil": false}})).unwrap();
    let settings = WalletConnectConfig::enabled(&config).unwrap();
    assert!(settings.rpc_url(8453).is_ok());
    assert!(settings.rpc_url(84532).is_err());

    config.eth.walletconnect_testnets = true;
    let settings = WalletConnectConfig::from(&config);
    assert!(settings.rpc_url(1).is_err());
    assert!(settings.rpc_url(84532).is_ok());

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
        json!({"walletconnect_testnets": true}),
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

#[test]
fn grant_is_bound_to_account_expiry_and_topic() {
    let account = Address::ZERO;
    let topic = "1".repeat(64);
    let future = now() + 120;
    let grant = || grant_with_expiry(&topic, account, &[], future);
    let mut state = WalletConnectState::default();

    assert!(state.authorize(grant(), Address::repeat_byte(1)).is_err());
    assert!(
        state
            .authorize(grant_with_expiry(&topic, account, &[], now()), account)
            .is_err()
    );
    state.authorize(grant(), account).unwrap();
    assert!(state.authorize(grant(), account).is_err());
    state.disconnect(&topic);
    state.authorize(grant(), account).unwrap();
}

#[test]
fn pairing_grants_match_the_available_networks_and_methods() {
    let config = Config::default();
    let settings = WalletConnectConfig::from(&config);
    let build = |chain: u32, methods: &[&str]| {
        serde_json::from_value::<WalletConnectGrant>(json!({
            "topic": "1".repeat(64), "address": Address::ZERO, "expires_at": now() + 120,
            "chains": [{"id": chain, "methods": methods, "events": ["chainChanged"]}],
        }))
        .unwrap()
    };
    assert!(build(1, &[]).validate(&settings).is_ok());
    assert!(build(8453, &[]).validate(&settings).is_ok());
    assert!(build(84532, &[]).validate(&settings).is_err());
    assert!(build(1, &["personal_sign"]).validate(&settings).is_err());
}
