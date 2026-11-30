use alloy::primitives::Address;
use tauri::{AppHandle, State};
use tokio::sync::Mutex;

use crate::{
    chain_trait::SecureKey,
    config::Config,
    db::Pool,
    native_approval,
    session::{SK, Session},
    utils,
};

mod across;
mod approval;
mod assets;
mod clear_review;
mod effects;
mod relay_bridge;
mod request;
mod retry;
mod review;
mod settings;
mod state;
mod transaction_review;
mod transactions;
mod typed_data;

#[cfg(test)]
mod tests;

pub use approval::WalletConnectOutcome;
pub use request::WalletConnectRequest;
pub use review::WalletConnectReview;
pub(crate) use settings::WalletConnectConfig;
pub use settings::{WalletConnectConfigChange, WalletConnectSettings};
pub use state::WalletConnectGrant;
pub(crate) use state::WalletConnectState;

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_settings(
    config: State<'_, Mutex<Config>>,
) -> Result<WalletConnectSettings, String> {
    let config = config.lock().await;
    Ok(WalletConnectConfig::from(&*config).settings())
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_authorize(
    grant: WalletConnectGrant,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
) -> Result<(), String> {
    let config = config.lock().await;
    let settings = WalletConnectConfig::enabled(&config)?;
    grant.validate(&settings)?;

    let mut sk = sk.lock().await;
    let session = sk.unexpired_session()?;
    let address = active_address(session)?;
    session.walletconnect.authorize(grant, address)
}

#[specta::specta]
#[tauri::command]
pub async fn walletconnect_disconnect(topic: String, sk: State<'_, SK>) -> Result<(), String> {
    if let Ok(session) = sk.lock().await.unexpired_session() {
        session.walletconnect.disconnect(&topic);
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
    request::prepare_request(&request, &config, &sk, &db).await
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
    handle: String,
    app: AppHandle,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
) -> Result<WalletConnectOutcome, String> {
    approval::approve_request(&handle, &config, &sk, async |approval| {
        let review = &approval.prepared.review;
        if !native_approval::confirm(
            &app,
            &review.title,
            &approval.description(),
            if review.warning.is_some() {
                "Continue"
            } else {
                "Approve"
            },
            || approval.ensure_active(),
        )
        .await?
        {
            return Ok(false);
        }
        if let Some(warning) = &review.warning {
            return native_approval::confirm(
                &app,
                "Acknowledge transaction risk",
                &format!("Requesting dApp: {}\n{warning}", approval.peer.display()),
                "Accept risk and approve",
                || approval.ensure_active(),
            )
            .await;
        }
        Ok(true)
    })
    .await
}

pub(crate) async fn dispatch_publication(
    config: &Config,
    sk: &SK,
    topic: &str,
    id: &str,
    handle: &str,
    send: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    WalletConnectConfig::enabled(config)?;
    let mut keeper = sk.lock().await;
    let access = keeper.unexpired_session()?.access().clone();
    keeper.with_current_session(&access, |session| {
        let address = active_address(session)?;
        session
            .walletconnect
            .publication(topic, id, handle, address, now())?;
        send()
    })
}

/// Check the original native grant before publishing a sensitive response.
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
        retry::published(&db, address, hash)?;
    }
    Ok(())
}

fn now() -> u32 {
    utils::now() as u32
}

fn active_address(session: &Session) -> Result<Address, String> {
    Ok(session.wallet.eth.prk()?.expose().address())
}
