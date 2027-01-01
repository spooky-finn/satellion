//! WalletConnect IPC boundary. The relay owns transport, not permission to sign.
use tauri::{AppHandle, State};
use tokio::sync::Mutex;
use walletconnect_core::{SavedConnections, WalletConnectGrant, WalletConnectRequest};

use super::{
    RelayHost, WalletConnectConfig, now, persistence, revocations, settings::WalletConnectSettings,
};
use crate::{
    config::Config,
    db::Pool,
    eth::{
        SubmissionQueue,
        walletconnect::{
            self as ethereum, POLICY, WalletConnectOutcome, WalletConnectReview, active_address,
        },
    },
    session::SK,
};

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_settings(
    db: State<'_, Pool>,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
) -> Result<WalletConnectSettings, String> {
    let config = config.lock().await;
    let mut settings = WalletConnectConfig::from(&*config).settings();
    if WalletConnectConfig::enabled(&config).is_ok() {
        let mut sk = sk.lock().await;
        let session = sk.unexpired_session()?;
        settings.saved = persistence::active_grants(&config, &session.wallet, &db)?;
    }
    Ok(settings)
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_authorize(
    db: State<'_, Pool>,
    grant: WalletConnectGrant,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
    hosts: State<'_, RelayHost>,
) -> Result<(), String> {
    let config = config.lock().await;
    WalletConnectConfig::enabled(&config)?;
    grant.permissions(&POLICY)?;

    let topic = grant.topic.clone();
    let (access, origin, storage) = hosts.take_checkpoint(&topic).await?;
    if grant.verified_origin()? != origin {
        return Err("WalletConnect grant origin differs from approved proposal".into());
    }
    access
        .with_session(&config, &sk, |session, scope| {
            let grant = POLICY
                .live_grant(&storage, grant, now())
                .ok_or("WalletConnect session expired or permissions changed")?;
            let address = active_address(session)?;
            if revocations::revoked(&db, &topic)? {
                return Err("This WalletConnect session was revoked".into());
            }
            let mut grants = persistence::active_grants(&config, &session.wallet, &db)?;
            session
                .walletconnect
                .authorize(grant.clone(), address, now())?;
            grants.push(grant);
            let saved = SavedConnections::new(grants, storage);
            if let Err(error) = persistence::save(&mut session.wallet, scope.to_owned(), saved) {
                session.walletconnect.disconnect(&topic);
                return Err(error);
            }
            Ok(())
        })
        .await
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_disconnect(
    db: State<'_, Pool>,
    topic: String,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
) -> Result<(), String> {
    let config = config.lock().await;
    let mut sk = sk.lock().await;
    let session = sk.unexpired_session()?;
    // A failed disk write must not allow an in-flight approval to proceed.
    session.walletconnect.disconnect(&topic);
    let scope = persistence::scope(&config, &session.wallet);
    if let Some(mut saved) = session.wallet.walletconnect.get(&scope).cloned()
        && saved.disconnect(&topic)
    {
        let recorded = revocations::record(&db, [topic.as_str()]);
        // Attempt both durable writes even if one store is temporarily unavailable.
        persistence::save(&mut session.wallet, scope, saved)?;
        recorded?;
    }
    Ok(())
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_disconnect_all(
    app: AppHandle,
    db: State<'_, Pool>,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
    hosts: State<'_, RelayHost>,
) -> Result<bool, String> {
    let access = {
        let config = config.lock().await;
        super::relay_host::RelayAccess::capture(&config, &sk).await?
    };
    if !crate::native_approval::confirm(
        &app,
        "Disconnect all WalletConnect sessions?",
        "Remove all saved dApp sessions across every account and RPC configuration in this wallet. On-chain token allowances will remain active.",
        "Disconnect all",
        || Ok(()),
    )
    .await?
    {
        return Ok(false);
    }
    let config = config.lock().await;
    access.with_session(&config, &sk, |_, _| Ok(())).await?;
    let retired = hosts.retire(None, &sk).await;
    access
        .with_session(&config, &sk, |session, _| {
            session.walletconnect = super::new_state();
            let previous = std::mem::take(&mut session.wallet.walletconnect);
            let recorded =
                revocations::record(&db, previous.values().flat_map(SavedConnections::topics));
            if let Err(error) = session.wallet.persist() {
                session.wallet.walletconnect = previous;
                return Err(error);
            }
            recorded?;
            retired?;
            Ok(true)
        })
        .await
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_prepare(
    request: WalletConnectRequest,
    hosts: State<'_, RelayHost>,
    db: State<'_, Pool>,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
) -> Result<WalletConnectReview, String> {
    let sdk_expiry = hosts.take_request(&request).await?;
    ethereum::prepare_request(&request, sdk_expiry, &config, &sk, &db).await
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_reject(handle: String, sk: State<'_, SK>) -> Result<(), String> {
    if let Ok(session) = sk.lock().await.unexpired_session() {
        session.walletconnect.reject(&handle);
    }
    Ok(())
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_approve(
    submissions: State<'_, SubmissionQueue>,
    handle: String,
    app: AppHandle,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
) -> Result<WalletConnectOutcome, String> {
    ethereum::approve_request(&handle, &config, &sk, &submissions, async |approval| {
        approval.confirm(&app).await
    })
    .await
}

/// Record relay publication for the transaction approved under this request handle.
#[specta::specta]
#[tauri::command]
pub async fn walletconnect_publication(
    topic: String,
    id: String,
    handle: String,
    published: bool,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
    db: State<'_, Pool>,
) -> Result<(), String> {
    let config = config.lock().await;
    WalletConnectConfig::enabled(&config)?;
    let mut sk = sk.lock().await;
    let session = sk.unexpired_session()?;
    let address = active_address(session)?;
    let hash = session
        .walletconnect
        .publication(&topic, &id, &handle, address, now())?;
    if published && let Some(hash) = hash {
        ethereum::published(&db, address, hash)?;
    }
    Ok(())
}
