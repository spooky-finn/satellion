use alloy::primitives::keccak256;
use walletconnect_core::{SavedConnections, Storage, WalletConnectGrant};

use super::{now, revocations};
use crate::db::Pool;
use crate::{
    config::Config,
    eth::walletconnect::{POLICY, active_address},
    session::Session,
    wallet::Wallet,
};

pub(crate) fn scope(config: &Config, wallet: &Wallet) -> String {
    let settings = &config.eth;
    let context = (
        wallet.eth.active_account,
        settings.walletconnect_project_id(),
        // Preserve the previous mainnet scope key without opening old testnet scopes.
        false,
        &settings.rpc_url,
    );
    keccak256(serde_json::to_vec(&context).expect("WalletConnect context is serializable"))
        .to_string()
}

fn filtered(db: &Pool, wallet: &Wallet, scope: &str) -> Result<SavedConnections, String> {
    revocations::filtered(
        db,
        wallet.walletconnect.get(scope).cloned().unwrap_or_default(),
    )
}

pub(super) fn active_grants(
    config: &Config,
    wallet: &Wallet,
    db: &Pool,
) -> Result<Vec<WalletConnectGrant>, String> {
    Ok(filtered(db, wallet, &scope(config, wallet))?
        .active_grants(&POLICY, now())
        .collect())
}

/// Restore only the exact grants shown by the native dialog. Re-read both
/// stores under the lock to catch disconnects during user interaction.
pub(crate) fn restore(
    session: &mut Session,
    scope: &str,
    db: &Pool,
    approved: &[WalletConnectGrant],
) -> Result<(Vec<String>, Storage), String> {
    let saved = filtered(db, &session.wallet, scope)?;
    if !saved
        .active_grants(&POLICY, now())
        .eq(approved.iter().cloned())
    {
        return Err("Saved WalletConnect sessions changed. Review them again.".into());
    }
    let address = active_address(session)?;
    Ok(session.walletconnect.restore(&saved, address, now()))
}

pub(super) fn save(
    wallet: &mut Wallet,
    scope: String,
    mut saved: SavedConnections,
) -> Result<(), String> {
    saved.prune(&POLICY, now());
    let previous = if saved.is_empty() {
        wallet.walletconnect.remove(&scope)
    } else {
        wallet.walletconnect.insert(scope.clone(), saved)
    };
    if let Err(error) = wallet.persist() {
        if let Some(previous) = previous {
            wallet.walletconnect.insert(scope, previous);
        } else {
            wallet.walletconnect.remove(&scope);
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{encryptor, persistence::WalletEntity};
    use serde_json::json;

    use crate::eth::walletconnect::tests::{SPENDER, grant};
    const SDK_SESSIONS: &str = "wc@2:client:0.3//session";
    const SDK_KEYCHAIN: &str = "wc@2:core:0.3//keychain";

    #[test]
    fn a_multichain_checkpoint_or_grant_requires_fresh_pairing() {
        let topic = "ab".repeat(32);
        let address = SPENDER;
        let grant = grant(&topic, address, &["personal_sign"]);
        let mut storage = Storage::from([
            (SDK_KEYCHAIN.into(), json!({ (&topic): "cd".repeat(32) })),
            (
                SDK_SESSIONS.into(),
                json!([{
                    "topic": topic, "expiry": now() + 60,
                    "namespaces": {"eip155": {
                        "chains": ["eip155:1"], "accounts": [format!("eip155:1:{address}")],
                        "methods": ["personal_sign"], "events": []
                    }}
                }]),
            ),
        ]);
        assert!(POLICY.live_grant(&storage, grant.clone(), now()).is_some());
        let mut broader = serde_json::to_value(&grant).unwrap();
        broader["chains"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id": 8453, "methods": ["personal_sign"], "events": []}));
        assert!(
            POLICY
                .live_grant(&storage, serde_json::from_value(broader).unwrap(), now())
                .is_none()
        );
        storage.get_mut(SDK_SESSIONS).unwrap()[0]["namespaces"]["eip155"]["chains"] =
            json!(["eip155:1", "eip155:8453"]);
        assert!(POLICY.live_grant(&storage, grant, now()).is_none());
    }

    #[test]
    fn saved_walletconnect_connections_round_trip_and_remain_account_scoped() {
        let config = Config::default();
        let passphrase = "walletconnect-test";
        let wallet = Wallet::new(
            config.clone(), "WalletConnect fixture".into(),
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about".into(),
            passphrase.into(), None,
        ).unwrap();
        let initial_scope = scope(&config, &wallet);
        let topic = "ab".repeat(32);
        let key = "cd".repeat(32);
        let session = Session::new(wallet, std::time::Duration::from_secs(120));
        let address = active_address(&session).unwrap();
        let mut wallet = session.wallet;
        let grant = grant(&topic, address, &["personal_sign"]);
        let expiry = now() + 60;
        let stored = SavedConnections::new(
            vec![grant],
            Storage::from([
                (
                    SDK_SESSIONS.into(),
                    json!([{
                        "topic": topic, "expiry": expiry,
                        "namespaces": {"eip155": {
                            "chains": ["eip155:1"], "accounts": [format!("eip155:1:{address}")],
                            "methods": ["personal_sign"], "events": []
                        }}
                    }]),
                ),
                (SDK_KEYCHAIN.into(), json!({ (&topic): key })),
            ]),
        );
        // A valid SDK namespace is insufficient if the wallet switched accounts.
        let (topics, storage) = crate::walletconnect::new_state().restore(&stored, SPENDER, now());
        assert!(topics.is_empty() && storage.is_empty());
        wallet.walletconnect.insert(initial_scope.clone(), stored);
        let mut entity = serde_json::to_value(WalletEntity::from_model(&wallet)).unwrap();
        let envelope = encryptor::encrypt(
            &serde_json::to_vec(&entity).unwrap(),
            passphrase.as_bytes(),
            1,
        )
        .unwrap();
        assert!(!serde_json::to_string(&envelope).unwrap().contains(&key));
        let plaintext = encryptor::decrypt(&envelope, passphrase.as_bytes()).unwrap();
        let reopened = serde_json::from_slice::<WalletEntity>(&plaintext)
            .unwrap()
            .to_model(config.clone(), passphrase)
            .unwrap();
        let path =
            std::env::temp_dir().join(format!("wc-revocations-{}.sqlite", rand::random::<u128>()));
        let open = || crate::eth::walletconnect::tests::open_recovery_db(path.to_str().unwrap());
        let db = open();
        let grants = active_grants(&config, &reopened, &db).unwrap();
        assert_eq!(grants[0].expires_at, expiry);
        let mut session = Session::new(reopened, std::time::Duration::from_secs(120));
        assert!(restore(&mut session, &initial_scope, &db, &[]).is_err());
        let (topics, storage) = restore(&mut session, &initial_scope, &db, &grants).unwrap();
        assert_eq!(topics, [topic.as_str()]);
        assert_eq!(storage[SDK_KEYCHAIN][&topic], key);
        // Simulate a failed wallet write by keeping the original encrypted
        // checkpoint. The independent journal still survives SQLite reopen.
        session.walletconnect.disconnect(&topic);
        revocations::record(&db, [topic.as_str()]).unwrap();
        drop(db);
        let db = open();
        assert!(restore(&mut session, &initial_scope, &db, &grants).is_err());
        let (topics, storage) = restore(&mut session, &initial_scope, &db, &[]).unwrap();
        assert!(topics.is_empty() && storage.is_empty());
        assert!(
            active_grants(&config, &session.wallet, &db)
                .unwrap()
                .is_empty()
        );
        let mut reopened = session.wallet;
        reopened.eth.create_account("Other account".into());
        assert!(active_grants(&config, &reopened, &db).unwrap().is_empty());
        drop(db);
        std::fs::remove_file(path).unwrap();

        let saved = reopened.walletconnect.get_mut(&initial_scope).unwrap();
        assert!(saved.disconnect(&topic));
        assert!(saved.is_empty());

        entity.as_object_mut().unwrap().remove("walletconnect");
        let older: WalletEntity = serde_json::from_value(entity).unwrap();
        assert!(
            older
                .to_model(config, passphrase)
                .unwrap()
                .walletconnect
                .is_empty()
        );
    }
}
