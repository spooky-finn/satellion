use std::time::Duration;

use alloy::{
    primitives::{Address, Bytes, Signature, U256, address},
    providers::Provider,
};
use alloy_node_bindings::Anvil;
use alloy_provider::ext::AnvilApi;
use serde_json::json;
use tokio::sync::Mutex;

use super::{
    WalletConnectConfig, WalletConnectConfigChange, WalletConnectGrant, WalletConnectOutcome,
    WalletConnectRequest, WalletConnectReview, WalletConnectState, active_address,
    approval::approve_request,
    now,
    request::{Action, PreparedRequest, prepare_request},
    state::Approval,
    transactions::parse_transaction,
};
use crate::{
    config::Config,
    eth::{
        TxBuilder, commands::submit_transfer, constants::ETH, fee_estimator::FeeMode,
        provider::checked_http_provider, transfer_builder::TransferPayload,
    },
    session::{Session, SessionAccess, SessionKeeper, SessionRevocation},
    wallet::Wallet,
};

const TOKEN: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
const SPENDER: Address = address!("2000000000000000000000000000000000000000");

fn open_recovery_db(path: &str) -> crate::db::Pool {
    use diesel::{SqliteConnection, r2d2::ConnectionManager};
    use diesel_migrations::MigrationHarness;
    let db = crate::db::Pool::builder()
        .max_size(1)
        .build(ConnectionManager::<SqliteConnection>::new(path))
        .unwrap();
    db.get()
        .unwrap()
        .run_pending_migrations(crate::db::MIGRATIONS)
        .unwrap();
    db
}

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
fn rejects_sender_chain_and_calldata_mismatches() {
    let mut tx = json!({"from": SPENDER, "to": TOKEN, "chainId": "0x1", "data": "0xab"});
    let parsed = parse_transaction(&tx, SPENDER, 1).unwrap();
    assert_eq!(parsed.input.input().unwrap().as_ref(), &[0xab]);
    assert!(parse_transaction(&tx, TOKEN, 1).is_err());
    assert!(parse_transaction(&tx, SPENDER, 8453).is_err());

    tx["input"] = json!("0xcd");
    assert!(parse_transaction(&tx, SPENDER, 1).is_err());

    tx.as_object_mut().unwrap().remove("input");
    tx["authorizationList"] = json!([]);
    assert!(parse_transaction(&tx, SPENDER, 1).is_err());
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
    assert!(original.cancelled.is_cancelled());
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
    state.finish_approval(&expired, None);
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
    let db = open_recovery_db(":memory:");
    prepare_request(&request, &config, &sk, &db).await.unwrap();
    let result = approve_request(&request.handle, &config, &sk, async |_approval| {
        tokio::time::sleep(super::request::time_remaining(deadline)).await;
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
        state.finish_approval(&approval, None);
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
async fn approves_exact_contract_call_once_on_anvil() {
    use diesel::connection::SimpleConnection;
    // Expiry has its own tests. This workflow can span a suspended desktop.
    const SESSION_LIFETIME: u32 = 24 * 60 * 60;
    let path = std::env::temp_dir().join(format!(
        "satellion-recovery-{}.sqlite",
        rand::random::<u128>()
    ));
    let open_db = || open_recovery_db(path.to_str().unwrap());
    let db = open_db();
    let mut config = Config::default();
    let anvil = Anvil::new()
        .path(config.eth.anvil_bin())
        .chain_id(1)
        .spawn();
    config.eth.rpc_url = anvil.endpoint();
    config.eth.walletconnect_project_id = "local-test".into();

    let provider = checked_http_provider(&config.eth.rpc_url, 1).await.unwrap();
    assert!(
        checked_http_provider(&config.eth.rpc_url, 8453)
            .await
            .is_err()
    );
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

    provider
        .anvil_set_balance(address, U256::from(1_000_000_000_000_000_000u64))
        .await
        .unwrap();
    provider.anvil_mine(Some(1), None).await.unwrap();
    let mut transfer = TxBuilder::new(provider.clone());
    let transfer_payload = TransferPayload {
        token: ETH.clone(),
        raw_amount: "0.001".into(),
        sender: address,
        recipient: SPENDER,
        fee_mode: FeeMode::Standard,
    };
    transfer
        .create_transfer(transfer_payload.clone())
        .await
        .unwrap();
    // Persist the approve() amount from calldata to storage slot 0.
    provider
        .anvil_set_code(
            TOKEN,
            Bytes::from_static(&[0x60, 0x24, 0x35, 0x60, 0x00, 0x55, 0x00]),
        )
        .await
        .unwrap();
    let allowance = U256::from(250);
    let mut calldata = vec![0x09, 0x5e, 0xa7, 0xb3];
    calldata.extend([0; 12]);
    calldata.extend(SPENDER.as_slice());
    calldata.extend(allowance.to_be_bytes::<32>());
    let topic = "1".repeat(64);
    let request: WalletConnectRequest = serde_json::from_value(json!({
        "topic": topic,
        "id": "2",
        "handle": "2".repeat(32),
        "chain": 1,
        "method": "eth_sendTransaction",
        "verified_origin": "https://swap.example",
        "params_json": json!([{
            "from": address, "to": TOKEN, "data": Bytes::from(calldata),
        }]).to_string(),
        "expires_at": now() + SESSION_LIFETIME,
    }))
    .unwrap();
    let session_grant = || {
        grant_with_expiry(
            &topic,
            address,
            &["eth_sendTransaction", "personal_sign"],
            now() + SESSION_LIFETIME,
        )
    };
    session_grant()
        .validate(&WalletConnectConfig::from(&config))
        .unwrap();
    session
        .walletconnect
        .authorize(session_grant(), address)
        .unwrap();
    let revocation = SessionRevocation::default();
    let sk = SessionKeeper::with_revocation(None, None, revocation.clone());
    let access = {
        let mut keeper = sk.lock().await;
        keeper.set(session);
        keeper.unexpired_session().unwrap().access().clone()
    };
    let config = Mutex::new(config);

    let mut wrong_origin = request;
    wrong_origin.verified_origin = Some("https://unrelated.example".into());
    assert!(
        prepare_request(&wrong_origin, &config, &sk, &db)
            .await
            .is_err_and(|error| error.contains("domain changed"))
    );
    let mut request = wrong_origin;
    request.verified_origin = Some("https://swap.example".into());
    let review = prepare_request(&request, &config, &sk, &db).await.unwrap();
    assert_eq!(review.spender, Some(SPENDER.to_string()));
    assert!(
        review
            .allowance
            .as_deref()
            .unwrap()
            .starts_with("0.000250 USDC")
    );
    assert!(review.fee_eth.is_some());
    async fn unexpected_confirmation(_: &Approval) -> Result<bool, String> {
        panic!("unexpected confirmation prompt");
    }
    assert!(
        approve_request(&"3".repeat(32), &config, &sk, unexpected_confirmation)
            .await
            .is_err()
    );
    let hash = approve_request(&request.handle, &config, &sk, async |approval| {
        assert!(
            approve_request(&request.handle, &config, &sk, unexpected_confirmation)
                .await
                .is_err()
        );
        let description = approval.description();
        assert!(description.contains("Allowance: 0.000250 USDC"));
        assert!(description.contains(
            "Requesting dApp: https://swap.example (wallet UI reports WalletConnect Verify match)"
        ));
        approval.ensure_active()?;
        Ok(true)
    })
    .await
    .unwrap();
    let WalletConnectOutcome::Submitted { hash } = hash else {
        panic!("expected submitted transaction");
    };
    assert!(
        approve_request(&request.handle, &config, &sk, unexpected_confirmation)
            .await
            .is_err()
    );
    provider.anvil_mine(Some(1), None).await.unwrap();
    let receipt = provider
        .get_transaction_receipt(hash.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(receipt.status());
    assert_eq!(
        provider.get_storage_at(TOKEN, U256::ZERO).await.unwrap(),
        allowance
    );
    assert_eq!(provider.get_transaction_count(address).await.unwrap(), 1);

    assert_eq!(
        submit_transfer(&mut transfer, address, &sk, &access)
            .await
            .unwrap_err(),
        "The active account or nonce changed. Estimate the transfer again."
    );
    transfer.create_transfer(transfer_payload).await.unwrap();
    let (hash, (wallet_name, account)) = submit_transfer(&mut transfer, address, &sk, &access)
        .await
        .unwrap();
    assert_eq!(wallet_name, "test-walletconnect");
    assert_eq!(account, 0);
    provider.anvil_mine(Some(1), None).await.unwrap();
    assert!(
        provider
            .get_transaction_receipt(hash)
            .await
            .unwrap()
            .unwrap()
            .status()
    );
    assert_eq!(
        provider.get_balance(SPENDER).await.unwrap(),
        U256::from(1_000_000_000_000_000u64),
    );

    let payment_request = |id: &str, target: Address, data: &Bytes| -> WalletConnectRequest {
        serde_json::from_value(json!({
            "topic": topic, "id": id, "handle": id.repeat(32 / id.len()),
            "chain": 1, "method": "eth_sendTransaction",
            "params_json": json!([{
                "from": address, "to": target, "data": data, "value": "0x7",
            }]).to_string(),
            "expires_at": now() + SESSION_LIFETIME,
        }))
        .unwrap()
    };
    let unknown = address!("3000000000000000000000000000000000000000");
    let plain_eth = payment_request("15", unknown, &Bytes::new());
    let review = prepare_request(&plain_eth, &config, &sk, &db)
        .await
        .unwrap();
    assert_eq!(review.title, "Send ETH");
    let outcome = approve_request(&plain_eth.handle, &config, &sk, async |_| {
        provider
            .anvil_set_code(unknown, Bytes::from_static(&[0]))
            .await
            .unwrap();
        Ok(true)
    })
    .await;
    assert!(
        matches!(&outcome, Err(message) if message.contains("recipient now has contract code")),
        "expected approval to reject a changed recipient, got {outcome:?}"
    );
    assert_eq!(provider.get_transaction_count(address).await.unwrap(), 2);
    assert_eq!(provider.get_balance(unknown).await.unwrap(), U256::ZERO);

    let transfer = payment_request("17", SPENDER, &Bytes::new());
    let review = prepare_request(&transfer, &config, &sk, &db).await.unwrap();
    assert_eq!(review.title, "Send ETH");
    assert!(matches!(
        approve_request(&transfer.handle, &config, &sk, async |_| Ok(true))
            .await
            .unwrap(),
        WalletConnectOutcome::Submitted { .. }
    ));
    assert_eq!(
        provider.get_balance(SPENDER).await.unwrap(),
        U256::from(1_000_000_000_000_007u64)
    );

    let depository = address!("4cd00e387622c35bddb9b4c962c136462338bc31");
    let order = alloy::primitives::B256::repeat_byte(1);
    alloy::sol! { function depositNative(address depositor, bytes32 id) external payable; }
    use alloy::sol_types::SolCall;
    let deposit: Bytes = depositNativeCall {
        depositor: address,
        id: order,
    }
    .abi_encode()
    .into();
    provider
        .anvil_set_code(depository, Bytes::from_static(&[0]))
        .await
        .unwrap();
    // Even a recognized selector is forbidden when sent to an arbitrary contract.
    // Plain ETH also executes its receive/fallback code.
    for forbidden in [
        payment_request("6", unknown, &deposit),
        payment_request("7", unknown, &Bytes::new()),
        payment_request(
            "8",
            depository,
            &Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]),
        ),
    ] {
        assert!(
            prepare_request(&forbidden, &config, &sk, &db)
                .await
                .is_err()
        );
        assert!(
            approve_request(&forbidden.handle, &config, &sk, unexpected_confirmation)
                .await
                .is_err()
        );
    }
    assert_eq!(provider.get_transaction_count(address).await.unwrap(), 3);

    let relay_deposit = |id| payment_request(id, depository, &deposit);
    // An allowed deposit still fails preparation if its execution reverts.
    provider
        .anvil_set_code(depository, Bytes::from_static(&[0x60, 0, 0x60, 0, 0xfd]))
        .await
        .unwrap();
    assert!(
        prepare_request(&relay_deposit("16"), &config, &sk, &db)
            .await
            .is_err_and(|error| error.contains("RPC could not simulate"))
    );

    // Stand in for the payable Relay depository and record the approved ETH amount.
    provider
        .anvil_set_code(depository, Bytes::from_static(&[0x34, 0x60, 0, 0x55, 0]))
        .await
        .unwrap();
    let call = relay_deposit("9");
    let review = prepare_request(&call, &config, &sk, &db).await.unwrap();
    assert_eq!(review.title, "Deposit into Relay");
    assert_eq!(
        review.target.as_deref(),
        Some(depository.to_checksum(None).as_str())
    );
    assert_eq!(review.value_eth.as_deref(), Some("0.000000000000000007"));
    assert!(review.fee_eth.is_some());
    assert!(
        review
            .fields
            .iter()
            .any(|(label, _)| label.starts_with("Simulat"))
    );
    let outcome = approve_request(&call.handle, &config, &sk, async |approval| {
        let description = approval.description();
        assert!(description.contains("Deposit amount: 0.000000000000000007 ETH"));
        assert!(description.contains(&format!("Relay order ID: {order}")));
        Ok(true)
    })
    .await
    .unwrap();
    let WalletConnectOutcome::Submitted { hash } = outcome else {
        panic!("expected submitted deposit, got {outcome:?}");
    };
    provider.anvil_mine(Some(1), None).await.unwrap();
    let receipt = provider
        .get_transaction_receipt(hash.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(receipt.status());
    assert_eq!(receipt.to, Some(depository));
    assert_eq!(
        provider
            .get_storage_at(depository, U256::ZERO)
            .await
            .unwrap(),
        U256::from(7)
    );

    let native_hash = hash.parse().unwrap();
    {
        let mut sk = sk.lock().await;
        let state = &sk.unexpired_session().unwrap().walletconnect;
        assert_eq!(
            state
                .publication(&topic, &call.id, &call.handle, address, now())
                .unwrap(),
            Some(native_hash)
        );
        for (caller, handle, timestamp) in [
            (SPENDER, call.handle.as_str(), now()),
            (address, "wrong", now()),
            (address, call.handle.as_str(), call.expires_at),
        ] {
            assert!(
                state
                    .publication(&topic, &call.id, handle, caller, timestamp)
                    .is_err()
            );
        }
    }

    // Lose the relay and native grants before publication, then reopen the
    // database like a new process. Only the account's payment history survives.
    sk.lock().await.clear_walletconnect();
    sk.lock()
        .await
        .unexpired_session()
        .unwrap()
        .walletconnect
        .authorize(session_grant(), address)
        .unwrap();
    drop(db);
    let db = open_db();
    let review = prepare_request(&relay_deposit("10"), &config, &sk, &db)
        .await
        .unwrap();
    assert!(
        review
            .fields
            .contains(&("Previous RPC status".into(), "Accepted by RPC".into()))
    );
    assert!(review.fields.contains(&(
        "Previous response".into(),
        "Relay publication unconfirmed".into()
    )));
    let other = super::retry::TransactionIntent::new(
        &db,
        1,
        SPENDER,
        &parse_transaction(
            &json!({
                "from": SPENDER, "to": depository, "data": deposit, "value": "0x7"
            }),
            SPENDER,
            1,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(other.previous_broadcast().unwrap().is_none());
    assert!(
        sk.lock()
            .await
            .unexpired_session()
            .unwrap()
            .walletconnect
            .publication(&topic, &call.id, &call.handle, address, now())
            .is_err()
    );
    assert!(
        review
            .fields
            .contains(&("Previous broadcast hash".into(), hash))
    );
    assert!(
        review
            .warning
            .unwrap()
            .contains("previous matching transaction")
    );
    assert_eq!(
        approve_request(&"10".repeat(16), &config, &sk, async |_| Ok(false))
            .await
            .unwrap(),
        WalletConnectOutcome::Rejected,
    );

    let repeat = relay_deposit("11");
    prepare_request(&repeat, &config, &sk, &db).await.unwrap();
    let repeated = approve_request(&repeat.handle, &config, &sk, async |approval| {
        assert!(approval.description().contains("Previous broadcast hash"));
        Ok(true)
    })
    .await
    .unwrap();
    assert!(matches!(repeated, WalletConnectOutcome::Submitted { .. }));
    assert_eq!(provider.get_transaction_count(address).await.unwrap(), 5);

    // The relay reports publication under the original native request handle.
    let published_hash = sk
        .lock()
        .await
        .unexpired_session()
        .unwrap()
        .walletconnect
        .publication(&topic, &repeat.id, &repeat.handle, address, now())
        .unwrap()
        .unwrap();
    super::retry::published(&db, address, published_hash).unwrap();
    let blocked = relay_deposit("12");
    let review = prepare_request(&blocked, &config, &sk, &db).await.unwrap();
    assert!(review.fields.contains(&(
        "Previous response".into(),
        "Published to relay; dApp receipt unknown".into()
    )));
    db.get().unwrap().batch_execute("CREATE TRIGGER reject_journal BEFORE INSERT ON walletconnect_broadcasts BEGIN SELECT RAISE(FAIL, 'simulated storage failure'); END;").unwrap();
    let blocked = approve_request(&blocked.handle, &config, &sk, async |_| Ok(true)).await;
    assert!(blocked.is_err_and(|message| message.contains("stopped before broadcasting")));
    assert_eq!(provider.get_transaction_count(address).await.unwrap(), 5);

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
    prepare_request(&message("3"), &config, &sk, &db)
        .await
        .unwrap();
    let rejected = approve_request(&"3".repeat(32), &config, &sk, async |_| Ok(false)).await;
    assert_eq!(rejected.unwrap(), WalletConnectOutcome::Rejected);

    prepare_request(&message("4"), &config, &sk, &db)
        .await
        .unwrap();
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
    assert!(
        prepare_request(&unverified, &config, &sk, &db)
            .await
            .is_err()
    );
    let verified = login_request("14", Some("https://swap.example"));
    let sign_in = prepare_request(&verified, &config, &sk, &db).await.unwrap();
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
    prepare_request(&message("5"), &config, &sk, &db)
        .await
        .unwrap();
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
    drop(db);
    std::fs::remove_file(path).unwrap();
}
