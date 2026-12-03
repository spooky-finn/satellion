use std::time::Duration;

use alloy::primitives::{Address, Bytes, Signature, address};
use serde_json::json;
use tokio::sync::Mutex;

use super::{
    WalletConnectConfig, WalletConnectConfigChange, WalletConnectGrant, WalletConnectOutcome,
    WalletConnectRequest, WalletConnectReview, WalletConnectState, active_address,
    approval::approve_request,
    now,
    request::{Action, PreparedRequest, prepare_request},
};
use crate::{
    config::Config,
    session::{Session, SessionAccess, SessionKeeper, SessionRevocation},
    wallet::Wallet,
};

const SPENDER: Address = address!("2000000000000000000000000000000000000000");

fn grant(topic: &str, address: Address, methods: &[&str]) -> WalletConnectGrant {
    grant_with_expiry(topic, address, methods, now() + 120)
}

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
    assert!(
        build(1, &["personal_sign", "eth_signTypedData_v4"])
            .validate(&settings)
            .is_ok()
    );
    assert!(
        build(1, &["eth_sendTransaction"])
            .validate(&settings)
            .is_err()
    );
}

#[test]
fn walletconnect_grant_replacement_discards_stale_requests() {
    let config = Config::default();
    let settings = WalletConnectConfig::from(&config);
    let access = SessionAccess::default();
    let topic = "1".repeat(64);
    let request: WalletConnectRequest = serde_json::from_value(json!({
        "topic": topic,
        "id": "2",
        "handle": "2".repeat(32),
        "chain": 1,
        "method": "personal_sign",
        "params_json": "[]",
        "expires_at": 120,
    }))
    .unwrap();
    let prepared = || PreparedRequest {
        action: Action::Message(Bytes::from_static(b"Review this message")),
        review: WalletConnectReview {
            title: "Sign message".into(),
            ..Default::default()
        },
    };
    let mut state = WalletConnectState::default();
    state
        .authorize(grant(&topic, SPENDER, &["personal_sign"]), SPENDER)
        .unwrap();
    let original = state.begin_request(&request, SPENDER, 1).unwrap();
    let claim = |state: &mut WalletConnectState| {
        state.claim_approval(&request.handle, &settings, access.clone(), 1)
    };
    assert_eq!(
        claim(&mut state).err().as_deref(),
        Some("The WalletConnect request is still being prepared")
    );

    state.disconnect(&topic);
    state
        .authorize(grant(&topic, SPENDER, &["personal_sign"]), SPENDER)
        .unwrap();
    let replacement = state.begin_request(&request, SPENDER, 1).unwrap();
    assert!(state.finish_request(&original, Ok(prepared())).is_err());
    state.finish_request(&replacement, Ok(prepared())).unwrap();
    let approval = claim(&mut state).unwrap().unwrap();
    assert!(claim(&mut state).is_err());
    assert!(state.consume_confirmation(&approval));
    assert!(!approval.cancelled.is_cancelled());
    assert!(!state.consume_confirmation(&approval));
    assert!(state.begin_request(&request, SPENDER, 1).is_err());
    state.reject(&request.handle);
    assert!(approval.cancelled.is_cancelled());
}

#[test]
fn walletconnect_expired_approval_cannot_consume_reused_request_id() {
    let config = Config::default();
    let settings = WalletConnectConfig::from(&config);
    let access = SessionAccess::default();
    let topic = "1".repeat(64);
    let request = |expires_at, handle: &str| {
        serde_json::from_value(json!({
            "topic": topic,
            "id": "2",
            "handle": handle,
            "chain": 1,
            "method": "personal_sign",
            "params_json": "[]",
            "expires_at": expires_at,
        }))
        .unwrap()
    };
    let mut state = WalletConnectState::default();
    state
        .authorize(grant(&topic, SPENDER, &["personal_sign"]), SPENDER)
        .unwrap();
    let prepare = |state: &mut WalletConnectState, expires_at, now, handle| {
        let preparation = state
            .begin_request(&request(expires_at, handle), SPENDER, now)
            .unwrap();
        let prepared = PreparedRequest {
            action: Action::Message(Bytes::from_static(b"Review this message")),
            review: WalletConnectReview::default(),
        };
        state.finish_request(&preparation, Ok(prepared)).unwrap();
    };

    let old_handle = "1".repeat(32);
    let new_handle = "2".repeat(32);
    prepare(&mut state, 120, 1, &old_handle);
    let expired = state
        .claim_approval(&old_handle, &settings, access.clone(), 1)
        .unwrap()
        .unwrap();
    prepare(&mut state, 240, 120, &new_handle);
    assert!(expired.cancelled.is_cancelled());
    assert!(!state.consume_confirmation(&expired));
    state.finish_approval(&expired);
    state.reject(&old_handle);
    assert!(
        state
            .claim_approval(&old_handle, &settings, access.clone(), 120)
            .is_err()
    );
    let replacement = state
        .claim_approval(&new_handle, &settings, access, 120)
        .unwrap()
        .unwrap();
    assert!(!replacement.cancelled.is_cancelled());
    state.reject(&new_handle);
    assert!(replacement.cancelled.is_cancelled());
    assert!(!state.consume_confirmation(&replacement));
}

#[test]
fn elapsed_request_deadline_cannot_start_preparation_under_a_live_grant() {
    let topic = "1".repeat(64);
    let mut state = WalletConnectState::default();
    state
        .authorize(grant(&topic, SPENDER, &["personal_sign"]), SPENDER)
        .unwrap();
    let request = serde_json::from_value(json!({
        "topic": topic, "id": "1", "handle": "1".repeat(32), "chain": 1,
        "method": "personal_sign", "params_json": "[]", "expires_at": 9,
    }))
    .unwrap();
    assert!(state.begin_request(&request, SPENDER, 9).is_err());
}

#[tokio::test]
async fn session_expiry_during_confirmation_prevents_signing_and_releases_capacity() {
    let mut config = Config::default();
    config.eth.walletconnect_project_id = "local-test".into();
    let wallet = Wallet::new(
        config.clone(),
        "session-expiry".into(),
        "test test test test test test test test test test test junk".into(),
        "session-expiry".into(),
        None,
    )
    .unwrap();
    let mut session = Session::new(wallet, Duration::from_secs(120));
    let address = active_address(&session).unwrap();
    let deadline = now() + 2;
    for index in 1..=16 {
        session
            .walletconnect
            .authorize(
                grant_with_expiry(
                    &format!("{index:064x}"),
                    address,
                    &["personal_sign"],
                    deadline,
                ),
                address,
            )
            .unwrap();
    }
    let topic = format!("{:064x}", 1);
    let request: WalletConnectRequest = serde_json::from_value(json!({
        "topic": topic, "id": "1", "handle": "1".repeat(32), "chain": 1,
        "method": "personal_sign", "params_json": json!(["0x616263", address]).to_string(),
        "expires_at": deadline + 120,
    }))
    .unwrap();
    let sk = SessionKeeper::with_revocation(None, None, SessionRevocation::default());
    sk.lock().await.set(session);
    let config = Mutex::new(config);
    prepare_request(&request, &config, &sk).await.unwrap();
    let result = approve_request(&request.handle, &config, &sk, async |_approval| {
        let expiry = std::time::UNIX_EPOCH + Duration::from_secs(deadline.into());
        tokio::time::sleep(
            expiry
                .duration_since(std::time::SystemTime::now())
                .unwrap_or_default(),
        )
        .await;
        Ok(true)
    })
    .await
    .unwrap();
    assert_eq!(result, WalletConnectOutcome::Expired);
    let mut sk = sk.lock().await;
    let state = &mut sk.unexpired_session().unwrap().walletconnect;
    let mut fresh = request;
    fresh.id = "2".into();
    state
        .authorize(grant(&"f".repeat(64), address, &["personal_sign"]), address)
        .unwrap();
    assert!(state.begin_request(&fresh, address, now()).is_err());
    assert!(
        state
            .authorize(
                grant_with_expiry(&"a".repeat(64), address, &["personal_sign"], deadline),
                address
            )
            .is_err()
    );
}

#[test]
fn request_verification_requires_matching_sdk_origins_and_normalizes_default_ports() {
    let topic = "1".repeat(64);
    let mut state = WalletConnectState::default();
    state
        .authorize(grant(&topic, SPENDER, &["personal_sign"]), SPENDER)
        .unwrap();
    let mut request: WalletConnectRequest = serde_json::from_value(json!({
        "topic": topic, "id": "1", "handle": "1".repeat(32), "chain": 1,
        "method": "personal_sign", "params_json": "[]", "expires_at": now() + 60,
        "verified_origin": "https://SWAP.example:443",
    }))
    .unwrap();
    let settings = Config::default();
    let display = |state: &mut WalletConnectState, request: &WalletConnectRequest| {
        let preparation = state.begin_request(request, SPENDER, now()).unwrap();
        let prepared_origin = preparation.peer.sdk_reported_origin().map(str::to_owned);
        let prepared = PreparedRequest {
            action: Action::Message(Bytes::from_static(b"test")),
            review: WalletConnectReview::default(),
        };
        state.finish_request(&preparation, Ok(prepared)).unwrap();
        let approval = state
            .claim_approval(
                &request.handle,
                &WalletConnectConfig::from(&settings),
                SessionAccess::default(),
                now(),
            )
            .unwrap()
            .unwrap();
        state.finish_approval(&approval);
        assert_eq!(
            prepared_origin.as_deref(),
            approval.peer.sdk_reported_origin()
        );
        approval.peer.display()
    };
    let peer = display(&mut state, &request);
    assert!(peer.contains("https://swap.example"));
    assert!(peer.contains("wallet UI reports WalletConnect Verify match"));
    request.id = "2".into();
    request.verified_origin = None;
    assert!(display(&mut state, &request).contains("unverified"));
    state.disconnect(&topic);
    let metadata_claim = serde_json::from_value(json!({
        "topic": topic, "address": SPENDER, "origin": "https://swap.example", "verified": true,
        "expires_at": now() + 120, "chains": [{"id": 1, "methods": ["personal_sign"], "events": []}],
    })).unwrap();
    state.authorize(metadata_claim, SPENDER).unwrap();
    request.verified_origin = Some("https://swap.example".into());
    assert!(display(&mut state, &request).contains("unverified"));
}

#[tokio::test]
async fn signs_reviewed_messages_only_with_a_live_approval() {
    const SESSION_LIFETIME: u32 = 24 * 60 * 60;
    let config = Config::default();
    let wallet = Wallet::new(
        config.clone(),
        "test-walletconnect".into(),
        "test test test test test test test test test test test junk".into(),
        "test-walletconnect".into(),
        None,
    )
    .unwrap();
    let mut session = Session::new(wallet, Duration::from_secs(SESSION_LIFETIME.into()));
    let address = active_address(&session).unwrap();

    let topic = "1".repeat(64);
    let grant = grant_with_expiry(
        &topic,
        address,
        &["personal_sign", "eth_signTypedData_v4"],
        now() + SESSION_LIFETIME,
    );
    grant.validate(&WalletConnectConfig::from(&config)).unwrap();
    session.walletconnect.authorize(grant, address).unwrap();
    let revocation = SessionRevocation::default();
    let sk = SessionKeeper::with_revocation(None, None, revocation.clone());
    sk.lock().await.set(session);
    let config = Mutex::new(config);

    let message_bytes = Bytes::from_static(b"WalletConnect approval test");
    let message = |id: &str| {
        serde_json::from_value(json!({
            "topic": topic,
            "id": id,
            "handle": id.repeat(32),
            "chain": 1,
            "method": "personal_sign",
            "params_json": json!([message_bytes, address]).to_string(),
            "expires_at": now() + SESSION_LIFETIME,
        }))
        .unwrap()
    };
    prepare_request(&message("3"), &config, &sk).await.unwrap();
    let rejected = approve_request(&"3".repeat(32), &config, &sk, async |_| Ok(false)).await;
    assert_eq!(rejected.unwrap(), WalletConnectOutcome::Rejected);

    prepare_request(&message("4"), &config, &sk).await.unwrap();
    let result = approve_request(&"4".repeat(32), &config, &sk, async |approval| {
        approval.ensure_active()?;
        Ok(true)
    })
    .await
    .unwrap();
    let WalletConnectOutcome::Signature { signature } = result else {
        panic!("expected signature");
    };
    let signature: Signature = signature.parse().unwrap();
    assert_eq!(
        signature.recover_address_from_msg(&message_bytes).unwrap(),
        address
    );

    // Exercise the full grant → preview → EIP-191 signature path with the
    // original bytes, including the explicit scheme and default HTTPS port.
    let login = format!(
        "https://swap.example:443 wants you to sign in with your Ethereum account:\n{}\n\n\nURI: https://swap.example/login\nVersion: 1\nChain ID: 1\nNonce: AbCd0123\nIssued At: 2025-02-17T18:00:00Z",
        address.to_checksum(None)
    );
    let login_request = |id: &str, origin: Option<&str>| -> WalletConnectRequest {
        serde_json::from_value(json!({
            "topic": topic, "id": id, "handle": format!("{id:0>32}"),
            "chain": 1, "method": "personal_sign", "verified_origin": origin,
            "params_json": json!([Bytes::copy_from_slice(login.as_bytes()), address]).to_string(),
            "expires_at": now() + SESSION_LIFETIME,
        }))
        .unwrap()
    };
    let unverified = login_request("13", None);
    assert!(prepare_request(&unverified, &config, &sk).await.is_err());
    let verified = login_request("14", Some("https://swap.example"));
    let sign_in = prepare_request(&verified, &config, &sk).await.unwrap();
    assert!(
        sign_in
            .fields
            .contains(&("Relying party".into(), "https://swap.example".into()))
    );
    let signed = approve_request(&verified.handle, &config, &sk, async |_| Ok(true))
        .await
        .unwrap();
    let WalletConnectOutcome::Signature { signature } = signed else {
        panic!("expected a sign-in signature");
    };
    assert_eq!(
        signature
            .parse::<Signature>()
            .unwrap()
            .recover_address_from_msg(login.as_bytes())
            .unwrap(),
        address
    );

    let typed = json!({
        "types": {"Order": [{"name": "quantity", "type": "uint256"}]},
        "primaryType": "Order", "domain": {"chainId": 1},
        "message": {"quantity": "9007199254740993"}
    });
    let digest = serde_json::from_value::<alloy_dyn_abi::eip712::TypedData>(typed.clone())
        .unwrap()
        .eip712_signing_hash()
        .unwrap();
    let order: WalletConnectRequest = serde_json::from_value(json!({
        "topic": topic, "id": "101", "handle": "f".repeat(32), "chain": 1,
        "method": "eth_signTypedData_v4", "params_json": json!([address, typed]).to_string(),
        "expires_at": now() + SESSION_LIFETIME,
    }))
    .unwrap();
    let order_review = prepare_request(&order, &config, &sk).await.unwrap();
    assert!(order_review.details.unwrap().contains("9007199254740993"));
    let signed = approve_request(&order.handle, &config, &sk, async |_| Ok(true))
        .await
        .unwrap();
    let WalletConnectOutcome::Signature {
        signature: order_signature,
    } = signed
    else {
        panic!("expected a typed-data signature");
    };
    assert_eq!(
        order_signature
            .parse::<Signature>()
            .unwrap()
            .recover_address_from_prehash(&digest)
            .unwrap(),
        address
    );

    let response_command = |handle: &str| -> crate::relay_host::RelayCommand {
        serde_json::from_value(json!({
            "type": "respond", "id": 7,
            "args": {"topic": topic, "response": {"id": 14, "jsonrpc":"2.0", "result": signature}},
            "fingerprint": "test", "handle": handle,
        }))
        .unwrap()
    };
    response_command(&verified.handle)
        .dispatch(&*config.lock().await, &sk, |_| Ok(()))
        .await
        .unwrap();
    assert!(
        response_command("stale")
            .dispatch(&*config.lock().await, &sk, |_| panic!(
                "stale handle dispatched"
            ))
            .await
            .is_err()
    );
    prepare_request(&message("5"), &config, &sk).await.unwrap();
    let interrupted = approve_request(&"5".repeat(32), &config, &sk, async |approval| {
        revocation.revoke();
        assert!(approval.ensure_active().is_err());
        Ok(true)
    })
    .await;
    assert!(interrupted.is_err());
    assert!(
        response_command(&verified.handle)
            .dispatch(&*config.lock().await, &sk, |_| panic!(
                "locked session dispatched"
            ))
            .await
            .is_err()
    );
}
