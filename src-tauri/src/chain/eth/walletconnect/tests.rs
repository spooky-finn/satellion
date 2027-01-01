use std::time::Duration;

use alloy::{
    primitives::{Address, Bytes, Signature, U256, address},
    providers::Provider,
};
use alloy_node_bindings::{Anvil, AnvilInstance};
use alloy_provider::{DynProvider, ext::AnvilApi};
use diesel::connection::SimpleConnection;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{
    WalletConnectOutcome, WalletConnectReview, active_address, approval::Approval,
    approval::approve_request, now, request::prepare_request,
};
use crate::walletconnect::RelayAccess;
use crate::{
    config::Config,
    eth::{
        SubmissionQueue, TxBuilder, constants::ETH, fee_estimator::FeeMode,
        provider::checked_http_provider, transfer_builder::TransferPayload,
    },
    session::{SK, Session, SessionKeeper, SessionRevocation},
    sys::{clock, paths},
    wallet::Wallet,
};
use walletconnect_core::{WalletConnectGrant, WalletConnectRequest, relay::RelayCommand};

const TOKEN: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
pub(crate) const SPENDER: Address = address!("2000000000000000000000000000000000000000");

pub(super) fn open_recovery_db(path: &str) -> crate::db::Pool {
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

pub(crate) fn grant(topic: &str, address: Address, methods: &[&str]) -> WalletConnectGrant {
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

#[tokio::test]
async fn session_expiry_during_confirmation_prevents_signing_and_releases_capacity() {
    let submissions = SubmissionQueue::default();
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
                now(),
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
    let result = approve_request(
        &request.handle,
        &config,
        &sk,
        &submissions,
        async |_approval| {
            tokio::time::sleep(clock::until_unix_seconds(deadline)).await;
            Ok(true)
        },
    )
    .await
    .unwrap();
    assert_eq!(result, WalletConnectOutcome::Expired);
    let mut sk = sk.lock().await;
    let state = &mut sk.unexpired_session().unwrap().walletconnect;
    let mut fresh = request;
    fresh.id = "2".into();
    state
        .authorize(
            grant(&"f".repeat(64), address, &["personal_sign"]),
            address,
            now(),
        )
        .unwrap();
    assert!(state.begin_request(&fresh, address, now()).is_err());
    assert!(
        state
            .authorize(
                grant_with_expiry(&"a".repeat(64), address, &["personal_sign"], deadline),
                address,
                now()
            )
            .is_err()
    );
}

const SESSION_LIFETIME: u32 = 24 * 60 * 60;

/// A real unlocked wallet, with only the native confirmation dialog replaced.
/// Message signing deliberately needs neither Anvil nor a persistent database.
struct TestWallet {
    address: Address,
    sk: SK,
    config: Mutex<Config>,
    submissions: SubmissionQueue,
    revocation: SessionRevocation,
    db: crate::db::Pool,
}

impl TestWallet {
    async fn new(mut config: Config, db: crate::db::Pool) -> Self {
        config.eth.walletconnect_project_id = "local-test".into();
        let wallet = Wallet::new(
            config.clone(),
            "test-walletconnect".into(),
            "test test test test test test test test test test test junk".into(),
            "test-walletconnect".into(),
            None,
        )
        .unwrap();
        let session = Session::new(wallet, Duration::from_secs(SESSION_LIFETIME.into()));
        let address = active_address(&session).unwrap();
        let revocation = SessionRevocation::default();
        let sk = SessionKeeper::with_revocation(None, None, revocation.clone());

        sk.lock().await.set(session);
        let wallet = Self {
            address,
            sk,
            config: Mutex::new(config),
            submissions: SubmissionQueue::default(),
            revocation,
            db,
        };
        wallet.authorize().await;
        wallet
    }

    async fn authorize(&self) {
        let grant = grant_with_expiry(
            &"1".repeat(64),
            self.address,
            &[
                "eth_sendTransaction",
                "personal_sign",
                "eth_signTypedData_v4",
                "wallet_switchEthereumChain",
            ],
            now() + SESSION_LIFETIME,
        );
        let mut sk = self.sk.lock().await;
        sk.unexpired_session()
            .unwrap()
            .walletconnect
            .authorize(grant, self.address, now())
            .unwrap();
    }

    fn request(&self, id: u64, method: &str, params: Value) -> WalletConnectRequest {
        serde_json::from_value(json!({
            "topic": "1".repeat(64), "id": id.to_string(), "handle": format!("{id:032x}"),
            "chain": 1, "method": method, "verified_origin": "https://swap.example",
            "params_json": params.to_string(), "expires_at": now()+SESSION_LIFETIME,
        }))
        .unwrap()
    }

    fn payment(&self, id: u64, to: Address, data: &Bytes) -> WalletConnectRequest {
        self.request(
            id,
            "eth_sendTransaction",
            json!([{
                "from": self.address, "to": to, "data": data, "value": "0x7"
            }]),
        )
    }

    async fn prepare(&self, request: &WalletConnectRequest) -> Result<WalletConnectReview, String> {
        prepare_request(request, &self.config, &self.sk, &self.db).await
    }

    async fn approve(
        &self,
        request: &WalletConnectRequest,
        confirm: impl AsyncFnOnce(&Approval) -> Result<bool, String>,
    ) -> Result<WalletConnectOutcome, String> {
        approve_request(
            &request.handle,
            &self.config,
            &self.sk,
            &self.submissions,
            confirm,
        )
        .await
    }

    async fn submit(&self, request: &WalletConnectRequest) -> String {
        let outcome = self.approve(request, async |_| Ok(true)).await.unwrap();
        let WalletConnectOutcome::Submitted { hash } = outcome else {
            panic!("expected submission: {outcome:?}")
        };
        hash
    }
}

async fn funded_wallet(db: crate::db::Pool) -> (AnvilInstance, DynProvider, TestWallet) {
    let mut config = Config::default();
    let anvil = Anvil::new().path(paths::anvil_bin()).chain_id(1).spawn();
    config.eth.rpc_url = anvil.endpoint();
    let provider = checked_http_provider(&config.eth.rpc_url, 1).await.unwrap();

    let wallet = TestWallet::new(config, db).await;
    let address = wallet.address;
    provider
        .anvil_set_balance(address, U256::from(1_000_000_000_000_000_000u64))
        .await
        .unwrap();
    provider.anvil_mine(Some(1), None).await.unwrap();

    (anvil, provider, wallet)
}

async fn unexpected_confirmation(_: &Approval) -> Result<bool, String> {
    panic!("unexpected confirmation prompt")
}

#[tokio::test]
async fn allowance_is_single_use_and_invalidates_an_ordinary_transfer_nonce() {
    let (anvil, provider, wallet) = funded_wallet(open_recovery_db(":memory:")).await;
    assert!(
        checked_http_provider(&anvil.endpoint(), 8453)
            .await
            .is_err()
    );
    let address = wallet.address;
    let submissions = &wallet.submissions;
    let sk = &wallet.sk;
    let access = sk
        .lock()
        .await
        .unexpired_session()
        .unwrap()
        .access()
        .clone();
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

    let mut request = wallet.request(
        2,
        "eth_sendTransaction",
        json!([{
            "from": address, "to": TOKEN, "data": Bytes::from(calldata),
        }]),
    );
    request.verified_origin = Some("https://unrelated.example".into());
    assert!(
        wallet
            .prepare(&request)
            .await
            .is_err_and(|e| e.contains("domain changed"))
    );
    request.verified_origin = Some("https://swap.example".into());
    let review = wallet.prepare(&request).await.unwrap();
    assert_eq!(review.spender, Some(SPENDER.to_string()));
    assert!(
        review
            .allowance
            .as_deref()
            .unwrap()
            .starts_with("0.000250 USDC")
    );
    assert!(review.fee_eth.is_some());

    let other = wallet.payment(3, SPENDER, &Bytes::new());
    assert!(
        wallet
            .approve(&other, unexpected_confirmation)
            .await
            .is_err()
    );
    let outcome = wallet
        .approve(&request, async |approval| {
            assert!(
                wallet
                    .approve(&request, unexpected_confirmation)
                    .await
                    .is_err()
            );
            let description = approval.description();
            let mut lines = description.lines();
            assert!(
                lines
                    .next()
                    .unwrap()
                    .starts_with("Allowance: 0.000250 USDC")
            );
            assert_eq!(lines.next().unwrap(), format!("Spender: {SPENDER}"));
            assert!(description.contains(
            "Requesting dApp: https://swap.example (wallet UI reports WalletConnect Verify match)"
        ));
            approval.ensure_active()?;
            Ok(true)
        })
        .await
        .unwrap();
    let WalletConnectOutcome::Submitted { hash } = outcome else {
        panic!("expected submission")
    };
    assert!(
        wallet
            .approve(&request, unexpected_confirmation)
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
        submissions
            .submission(&access, None)
            .submit_transfer(&mut transfer, address, sk, |_, _, _| unreachable!())
            .await
            .unwrap_err(),
        "The active account or nonce changed. Estimate the transfer again."
    );
    transfer
        .create_transfer(transfer_payload.clone())
        .await
        .unwrap();
    let err = submissions
        .submission(&access, None)
        .submit_transfer(
            &mut transfer,
            address,
            sk,
            |_, _, _| Err("disk full".into()),
        )
        .await
        .unwrap_err();
    assert_eq!(err, "disk full");
    assert_eq!(
        provider
            .get_transaction_count(address)
            .pending()
            .await
            .unwrap(),
        1
    );
    transfer.create_transfer(transfer_payload).await.unwrap();
    use crate::config::BlockChain;
    use crate::repository::{NewTx, TxDirection, TxQuery, TxRepository, TxStatus};
    let repo = TxRepository::new(open_recovery_db(":memory:"));
    let (hash, (wallet_name, account)) = submissions
        .submission(&access, None)
        .submit_transfer(&mut transfer, address, sk, |hash, name, index| {
            let mut tx = NewTx {
                wallet_name: name.into(),
                chain: BlockChain::Ethereum,
                account_index: index as i32,
                tx_hash: hash.to_string(),
                direction: TxDirection::Outgoing,
                status: TxStatus::Uncertain,
                from_address: Some(address.to_string()),
                to_address: Some(SPENDER.to_string()),
                amount: "1000000000000000".into(),
                fee: None,
                block_height: None,
                chain_data: json!({"nonce":1,"token_address":ETH.address.to_string(),"token_symbol":"ETH","token_decimals":18,"gas_limit":"21000","max_fee_per_gas":"1000000000","max_priority_fee_per_gas":"100000000"}),
                created_at: 1,
            };
            repo.stage(tx.clone())?;
            tx.tx_hash = alloy::primitives::B256::ZERO.to_string();
            repo.stage(tx)
        })
        .await
        .unwrap();
    assert_eq!(wallet_name, "test-walletconnect");
    assert_eq!(account, 0);
    provider.anvil_mine(Some(1), None).await.unwrap();
    crate::eth::commands::reconcile_receipts(&provider, &repo, &wallet_name, 0, address)
        .await
        .unwrap();
    let history = repo
        .list(&TxQuery {
            wallet_name,
            account_index: 0,
            chain: BlockChain::Ethereum,
            limit: None,
        })
        .unwrap();
    assert_eq!(history.len(), 2);
    for row in history {
        assert_eq!(
            row.status,
            if row.tx_hash == hash.to_string() {
                TxStatus::Confirmed
            } else {
                TxStatus::Replaced
            }
        );
    }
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
}

#[tokio::test]
async fn plain_payment_rechecks_recipient_code_before_signing() {
    let (_anvil, provider, wallet) = funded_wallet(open_recovery_db(":memory:")).await;
    let recipient = address!("3000000000000000000000000000000000000000");
    let payment = wallet.payment(1, recipient, &Bytes::new());
    assert_eq!(wallet.prepare(&payment).await.unwrap().title, "Send ETH");
    let result = wallet
        .approve(&payment, async |_| {
            provider
                .anvil_set_code(recipient, Bytes::from_static(&[0]))
                .await
                .unwrap();
            Ok(true)
        })
        .await;
    assert!(result.is_err_and(|message| message.contains("recipient has contract code")));
    assert_eq!(
        provider
            .get_transaction_count(wallet.address)
            .await
            .unwrap(),
        0
    );
    let transfer = wallet.payment(2, SPENDER, &Bytes::new());
    wallet.prepare(&transfer).await.unwrap();
    wallet.submit(&transfer).await;
    assert_eq!(provider.get_balance(SPENDER).await.unwrap(), U256::from(7));
}

#[tokio::test]
async fn relay_deposit_recovers_unpublished_hash_after_restart() {
    let path = std::env::temp_dir().join(format!(
        "satellion-recovery-{}.sqlite",
        rand::random::<u128>()
    ));
    let open_db = || open_recovery_db(path.to_str().unwrap());

    let (_anvil, provider, mut wallet) = funded_wallet(open_db()).await;
    let address = wallet.address;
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

    let call = wallet.payment(1, depository, &deposit);
    // An allowed selector still needs a successful simulation.
    provider
        .anvil_set_code(depository, Bytes::from_static(&[0x60, 0, 0x60, 0, 0xfd]))
        .await
        .unwrap();

    assert!(
        wallet
            .prepare(&call)
            .await
            .is_err_and(|error| error.contains("RPC could not simulate"))
    );
    // Stand in for the payable Relay depository and record the approved ETH amount.
    provider
        .anvil_set_code(depository, Bytes::from_static(&[0x34, 0x60, 0, 0x55, 0]))
        .await
        .unwrap();

    let call = wallet.payment(2, depository, &deposit);
    let review = wallet.prepare(&call).await.unwrap();
    let topic = &call.topic;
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
    let outcome = wallet
        .approve(&call, async |approval| {
            let description = approval.description();
            assert!(
                description
                    .starts_with("Deposit amount: 0.000000000000000007 ETH\nRelay depositor: ")
            );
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
        let mut sk = wallet.sk.lock().await;
        let state = &sk.unexpired_session().unwrap().walletconnect;
        assert_eq!(
            state
                .publication(topic, &call.id, &call.handle, address, now())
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
                    .publication(topic, &call.id, handle, caller, timestamp)
                    .is_err()
            );
        }
    }

    wallet.sk.lock().await.clear_walletconnect();
    drop(wallet.db);
    wallet.db = open_db();
    wallet.authorize().await;
    let stale = wallet.request(
        3,
        "eth_sendTransaction",
        json!([{
            "from":address,"to":depository,"data":deposit,"value":"0x7","nonce":"0x0"
        }]),
    );
    let error = wallet.prepare(&stale).await.err().expect("stale nonce");
    assert!(error.contains("nonce") && error.contains(&hash));
    let repeat = wallet.payment(4, depository, &deposit);
    let review = wallet.prepare(&repeat).await.unwrap();
    assert!(
        review
            .fields
            .contains(&("Previous RPC status".into(), "Accepted by RPC".into()))
    );
    assert!(review.fields.contains(&(
        "Previous response".into(),
        "Relay publication unconfirmed".into()
    )));
    assert!(
        wallet
            .sk
            .lock()
            .await
            .unexpired_session()
            .unwrap()
            .walletconnect
            .publication(topic, &call.id, &call.handle, address, now())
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

    let outcome = wallet
        .approve(&repeat, async |approval| {
            assert!(approval.description().contains("Previous broadcast hash"));
            Ok(true)
        })
        .await
        .unwrap();
    assert!(matches!(outcome, WalletConnectOutcome::Submitted { .. }));
    assert_eq!(provider.get_transaction_count(address).await.unwrap(), 2);
    // The relay reports publication under the original native request handle.
    let published_hash = wallet
        .sk
        .lock()
        .await
        .unexpired_session()
        .unwrap()
        .walletconnect
        .publication(topic, &repeat.id, &repeat.handle, address, now())
        .unwrap()
        .unwrap();
    super::retry::published(&wallet.db, address, published_hash).unwrap();

    let blocked = wallet.payment(5, depository, &deposit);
    let review = wallet.prepare(&blocked).await.unwrap();
    assert!(review.fields.contains(&(
        "Previous response".into(),
        "Published to relay; dApp receipt unknown".into()
    )));

    drop(wallet);
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn changed_history_or_failed_journal_write_stops_broadcast() {
    let (_anvil, provider, wallet) = funded_wallet(open_recovery_db(":memory:")).await;
    let first = wallet.payment(1, SPENDER, &Bytes::new());
    wallet.prepare(&first).await.unwrap();
    let changed = wallet
        .approve(&first, async |approval| {
            let super::request::Action::Transaction(tx) = &approval.claim.prepared.action else {
                unreachable!()
            };
            tx.intent
                .record(alloy::primitives::B256::repeat_byte(1), 0)?;
            Ok(true)
        })
        .await;
    assert!(changed.is_err_and(|error| error.contains("history changed")));
    let second = wallet.payment(2, SPENDER, &Bytes::new());
    wallet.prepare(&second).await.unwrap();
    wallet
        .db
        .get()
        .unwrap()
        .batch_execute(
            "CREATE TRIGGER reject_journal BEFORE INSERT ON walletconnect_broadcasts
         BEGIN SELECT RAISE(FAIL, 'simulated storage failure'); END;",
        )
        .unwrap();
    let blocked = wallet.approve(&second, async |_| Ok(true)).await;
    assert!(blocked.is_err_and(|e| e.contains("stopped before broadcasting")));
    assert_eq!(
        provider
            .get_transaction_count(wallet.address)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn requests_and_switch_targets_are_mainnet_only() {
    let wallet = TestWallet::new(Config::default(), open_recovery_db(":memory:")).await;
    let switch = |chain: u32| {
        wallet.request(
            u64::from(chain),
            "wallet_switchEthereumChain",
            json!([{"chainId": format!("0x{chain:x}")}]),
        )
    };
    for chain in [8453, 84532, 11155111] {
        let mut request = wallet.request(2, "personal_sign", json!(["0x616263", wallet.address]));
        request.chain = chain;
        assert!(
            wallet
                .prepare(&request)
                .await
                .is_err_and(|error| error.contains("mainnet"))
        );
        let request = switch(chain);
        assert!(
            wallet
                .prepare(&request)
                .await
                .is_err_and(|error| error.contains("mainnet"))
        );
    }
    let request = switch(1);
    assert_eq!(
        wallet.prepare(&request).await.unwrap().switch_chain,
        Some(1)
    );
    assert_eq!(
        wallet.approve(&request, async |_| Ok(true)).await.unwrap(),
        WalletConnectOutcome::ChainSwitched { chain: 1 }
    );
}

#[tokio::test]
async fn personal_sign_respects_rejection_and_revocation() {
    let wallet = TestWallet::new(Config::default(), open_recovery_db(":memory:")).await;
    let message_bytes = Bytes::from_static(b"WalletConnect approval test");
    let message = |id| wallet.request(id, "personal_sign", json!([message_bytes, wallet.address]));
    let rejected = message(1);
    wallet.prepare(&rejected).await.unwrap();
    assert_eq!(
        wallet
            .approve(&rejected, async |_| Ok(false))
            .await
            .unwrap(),
        WalletConnectOutcome::Rejected
    );
    let request = message(2);
    wallet.prepare(&request).await.unwrap();
    let result = wallet.approve(&request, async |_| Ok(true)).await.unwrap();
    let WalletConnectOutcome::Signature { signature } = result else {
        panic!("expected signature");
    };
    let signature: Signature = signature.parse().unwrap();
    assert_eq!(
        signature.recover_address_from_msg(&message_bytes).unwrap(),
        wallet.address
    );

    let interrupted = message(3);
    wallet.prepare(&interrupted).await.unwrap();
    assert!(
        wallet
            .approve(&interrupted, async |approval| {
                wallet.revocation.revoke();
                assert!(approval.ensure_active().is_err());
                Ok(true)
            })
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sign_in_requires_matching_origin_and_a_live_handle_to_publish() {
    let wallet = TestWallet::new(Config::default(), open_recovery_db(":memory:")).await;
    let address = wallet.address;
    // Exercise the full grant → preview → EIP-191 signature path with the
    // original bytes, including the explicit scheme and default HTTPS port.
    let login = format!(
        "https://swap.example:443 wants you to sign in with your Ethereum account:\n{}\n\n\nURI: https://swap.example/login\nVersion: 1\nChain ID: 1\nNonce: AbCd0123\nIssued At: 2025-02-17T18:00:00Z",
        address.to_checksum(None)
    );

    let params = json!([Bytes::copy_from_slice(login.as_bytes()), address]);
    let mut unverified = wallet.request(13, "personal_sign", params.clone());
    unverified.verified_origin = None;
    assert!(wallet.prepare(&unverified).await.is_err());
    let verified = wallet.request(14, "personal_sign", params);
    let sign_in = wallet.prepare(&verified).await.unwrap();
    assert!(
        sign_in
            .fields
            .contains(&("Relying party".into(), "https://swap.example".into()))
    );

    let signed = wallet.approve(&verified, async |_| Ok(true)).await.unwrap();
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

    let topic = &verified.topic;
    let config = &*wallet.config.lock().await;
    let sk = &wallet.sk;
    let response_command = |handle: &str| -> RelayCommand {
        serde_json::from_value(json!({
            "type": "respond", "id": 7,
            "args": {"topic": topic, "response": {"id": 14, "jsonrpc":"2.0", "result": signature}},
            "fingerprint": "test", "handle": handle,
        }))
        .unwrap()
    };
    let relay = RelayAccess::capture(config, sk).await.unwrap();
    relay
        .dispatch(response_command(&verified.handle), config, sk, |_| Ok(()))
        .await
        .unwrap();
    assert!(
        relay
            .dispatch(response_command("stale"), config, sk, |_| panic!(
                "stale handle dispatched"
            ))
            .await
            .is_err()
    );
    let mut changed = config.clone();
    changed.eth.rpc_url.push_str("/other");
    assert!(
        relay
            .dispatch(
                response_command(&verified.handle),
                &changed,
                sk,
                |_| panic!("wrong network dispatched")
            )
            .await
            .is_err()
    );
    wallet.revocation.revoke();
    assert!(
        relay
            .dispatch(response_command(&verified.handle), config, sk, |_| panic!(
                "locked session dispatched"
            ))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn typed_data_signature_matches_the_reviewed_large_integer() {
    let wallet = TestWallet::new(Config::default(), open_recovery_db(":memory:")).await;
    let address = wallet.address;
    let typed = json!({
        "types": {"Order": [{"name": "quantity", "type": "uint256"}]},
        "primaryType": "Order", "domain": {"chainId": 1},
        "message": {"quantity": "9007199254740993"}
    });
    let digest = serde_json::from_value::<alloy_dyn_abi::eip712::TypedData>(typed.clone())
        .unwrap()
        .eip712_signing_hash()
        .unwrap();

    let order = wallet.request(1, "eth_signTypedData_v4", json!([address, typed]));
    let order_review = wallet.prepare(&order).await.unwrap();
    assert!(order_review.details.unwrap().contains("9007199254740993"));
    let signed = wallet.approve(&order, async |_| Ok(true)).await.unwrap();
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
}
