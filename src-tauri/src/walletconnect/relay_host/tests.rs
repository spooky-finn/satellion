use std::time::Duration;

use serde_json::{Value, json};
use tauri::ipc::{Channel, InvokeResponseBody};
use walletconnect_core::{
    Storage, WalletConnectRequest,
    relay::{RelayCommand, RelayMessage},
};

use super::{RelayAccess, RelayBridge};
use crate::{
    config::Config,
    eth::walletconnect::{active_address, tests::grant},
    session::{Session, SessionKeeper},
    wallet::Wallet,
    walletconnect::now,
};

fn session(config: &Config) -> Session {
    let wallet = Wallet::new(
        config.clone(),
        "relay-host".into(),
        "test test test test test test test test test test test junk".into(),
        "relay-host".into(),
        None,
    )
    .unwrap();
    Session::new(wallet, Duration::from_secs(120))
}

fn approval(topic: &str) -> RelayMessage {
    RelayMessage::Approved {
        id: 2,
        session: json!({"topic": topic}),
        storage: Storage::from([
            (
                "wc@2:core:0.3//keychain".into(),
                json!({(topic): "cd".repeat(32)}),
            ),
            (
                "wc@2:client:0.3//session".into(),
                json!([{"topic": topic, "expiry": now() + 60}]),
            ),
        ]),
    }
}

#[tokio::test]
async fn only_initialized_channels_can_handoff_a_checkpoint_once() {
    let topic = "ab".repeat(32);
    let mut bridge = RelayBridge::new(Channel::new(|body| {
        let InvokeResponseBody::Json(message) = body else {
            panic!("expected JSON")
        };
        let message: Value = serde_json::from_str(&message).unwrap();
        assert!(message.get("storage").is_none());
        Ok(())
    }));
    bridge.listen(Channel::new(|_| Ok(()))).unwrap();
    assert!(bridge.listen(Channel::new(|_| Ok(()))).is_err());
    let init = || RelayCommand::Init {
        id: 1,
        project: "fixture".into(),
        storage: Storage::new(),
        topics: Vec::new(),
    };
    assert!(
        bridge
            .send(init(), async |_, _| Err("handoff failed".into()))
            .await
            .is_err()
    );
    assert!(bridge.forward(approval(&topic)).is_err());
    bridge
        .send(init(), async |cmd, channel| {
            channel.send(cmd).map_err(|e| e.to_string())
        })
        .await
        .unwrap();
    assert!(
        bridge
            .send(init(), async |_, _| panic!("repeated init"))
            .await
            .is_err()
    );
    assert!(bridge.forward(RelayMessage::Ready).is_err());

    assert!(bridge.forward(approval(&topic)).unwrap());
    assert!(bridge.take_checkpoint("unrelated").is_err());
    let storage = bridge.take_checkpoint(&topic).unwrap();
    assert_eq!(storage["wc@2:core:0.3//keychain"][&topic], "cd".repeat(32));
    assert!(bridge.take_checkpoint(&topic).is_err());

    bridge.forward(approval(&topic)).unwrap();
    bridge
        .forward(RelayMessage::SessionEnded {
            topic: topic.clone(),
        })
        .unwrap();
    assert!(bridge.take_checkpoint(&topic).is_err());
}

#[tokio::test]
async fn retired_host_cannot_publish_or_clear_grants_in_a_reopened_wallet() {
    let config = Config::default();
    let sk = SessionKeeper::new(None, None);
    sk.lock().await.set(session(&config));
    let old = RelayAccess::capture(&config, &sk).await.unwrap();

    // Same account, project, request and handle; only the wallet generation differs.
    let mut reopened = session(&config);
    let address = active_address(&reopened).unwrap();
    let topic = "ab".repeat(32);
    let handle = "1".repeat(32);
    let request = WalletConnectRequest {
        topic: topic.clone(),
        id: "1".into(),
        handle: handle.clone(),
        chain: 1,
        method: "personal_sign".into(),
        verified_origin: None,
        params_json: "[]".into(),
        expires_at: now() + 60,
    };
    reopened
        .walletconnect
        .authorize(grant(&topic, address, &["personal_sign"]), address, now())
        .unwrap();
    reopened
        .walletconnect
        .begin_request(&request, address, now())
        .unwrap();
    sk.lock().await.set(reopened);
    let current = RelayAccess::capture(&config, &sk).await.unwrap();
    let reply = || RelayCommand::Respond {
        id: 2,
        args: json!({"topic": topic, "response": {"id": 1, "result": "reply"}}),
        fingerprint: Some("test".into()),
        handle: Some(handle.clone()),
    };
    assert!(
        old.dispatch(reply(), &config, &sk, |_| panic!("stale host published"))
            .await
            .is_err()
    );
    old.clear_grants(&sk).await;
    current
        .dispatch(reply(), &config, &sk, |_| Ok(()))
        .await
        .unwrap();
}
