//! WalletConnect IPC boundary. The relay owns transport, not permission to sign.
use tauri::{AppHandle, State};
use tokio::sync::Mutex;
use walletconnect_core::{SavedConnections, WalletConnectGrant, WalletConnectRequest};

use super::{RelayHost, WalletConnectConfig, now, persistence, settings::WalletConnectSettings};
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
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
) -> Result<WalletConnectSettings, String> {
    let config = config.lock().await;
    let mut settings = WalletConnectConfig::from(&*config).settings();
    if WalletConnectConfig::enabled(&config).is_ok() {
        let mut sk = sk.lock().await;
        let session = sk.unexpired_session()?;
        settings.saved = persistence::active_grants(&config, &session.wallet);
    }
    Ok(settings)
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_authorize(
    grant: WalletConnectGrant,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
    hosts: State<'_, RelayHost>,
) -> Result<(), String> {
    let config = config.lock().await;
    WalletConnectConfig::enabled(&config)?;
    grant.permissions(&POLICY)?;

    let topic = grant.topic.clone();
    let (access, scope, storage) = hosts.take_checkpoint(&topic).await?;
    sk.lock().await.with_current_session(&access, |session| {
        if scope != persistence::scope(&config, &session.wallet) {
            return Err("WalletConnect account or network changed".into());
        }
        let grant = POLICY
            .live_grant(&storage, grant, now())
            .ok_or("WalletConnect session expired or permissions changed")?;
        let address = active_address(session)?;
        session
            .walletconnect
            .authorize(grant.clone(), address, now())?;
        let mut grants = persistence::active_grants(&config, &session.wallet);
        grants.push(grant);
        let saved = SavedConnections::new(grants, storage);
        if let Err(error) = persistence::save(&mut session.wallet, scope, saved) {
            session.walletconnect.disconnect(&topic);
            return Err(error);
        }
        Ok(())
    })
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_disconnect(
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
        persistence::save(&mut session.wallet, scope, saved)?;
    }
    Ok(())
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_prepare(
    request: WalletConnectRequest,
    db: State<'_, Pool>,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
) -> Result<WalletConnectReview, String> {
    ethereum::prepare_request(&request, &config, &sk, &db).await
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
