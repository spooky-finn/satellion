//! The native WebView label selects the relay. Hold locks in configuration →
//! host → wallet → revocation order, including the final IPC handoff.
mod access;
mod bridge;
mod evidence;
mod window;

#[cfg(test)]
mod tests;

use tauri::{AppHandle, Manager, State, Webview, WindowEvent, ipc::Channel};
use tokio::sync::Mutex;
use walletconnect_core::{
    Storage, WalletConnectRequest,
    relay::{RelayCommand, RelayMessage},
};

pub(crate) use access::RelayAccess;
use bridge::RelayBridge;
use window::RelayWindow;

use super::WalletConnectConfig;
use crate::{config::Config, session::SK};

struct Host {
    window: RelayWindow,
    access: RelayAccess,
    // Retirement drops both channels and unclaimed keys before attempting teardown.
    bridge: Option<RelayBridge>,
}

impl Host {
    fn active<'a>(
        current: &'a mut Option<Self>,
        label: Option<&str>,
    ) -> Result<(&'a RelayAccess, &'a mut RelayBridge), String> {
        let host = current
            .as_mut()
            .filter(|host| label.is_none_or(|label| host.window.label() == label))
            .ok_or("Inactive WalletConnect host")?;
        if host.access.revoked() || host.window.is_destroyed() {
            return Err("WalletConnect host was revoked".into());
        }
        let bridge = host
            .bridge
            .as_mut()
            .ok_or("WalletConnect host was revoked")?;
        Ok((&host.access, bridge))
    }
}

#[derive(Default)]
pub struct RelayHost(Mutex<Option<Host>>);

impl RelayHost {
    pub(super) async fn take_checkpoint(
        &self,
        topic: &str,
    ) -> Result<(RelayAccess, String, Storage), String> {
        let mut current = self.0.lock().await;
        let (access, bridge) = Host::active(&mut current, None)?;
        let (origin, storage) = bridge.take_checkpoint(topic)?;
        Ok((access.clone(), origin, storage))
    }

    pub(super) async fn take_request(&self, request: &WalletConnectRequest) -> Result<(), String> {
        let mut current = self.0.lock().await;
        Host::active(&mut current, None)?.1.take_request(request)
    }

    /// Policy changes hold the config lock until destruction is acknowledged.
    /// A failed close retains only the handle needed to retry, never live IPC.
    pub(crate) async fn retire(&self, label: Option<&str>, sk: &SK) -> Result<(), String> {
        let mut current = self.0.lock().await;
        let Some(host) = current.as_mut() else {
            return Ok(());
        };
        if label.is_some_and(|label| host.window.label() != label) {
            return Ok(());
        }
        host.bridge = None;
        host.access.clear_grants(sk).await;
        host.window.destroy().await?;
        *current = None;
        Ok(())
    }
}

#[tauri::command]
pub async fn walletconnect_host_open(
    app: AppHandle,
    hosts: State<'_, RelayHost>,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
    context: String,
    events: Channel<RelayMessage>,
) -> Result<(), String> {
    if context.len() != 32 || !context.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid WalletConnect context".into());
    }
    let config = config.lock().await;
    WalletConnectConfig::enabled(&config)?;
    // A reloaded main window has lost its old context. Never overlap SDK hosts.
    hosts.retire(None, &sk).await?;
    let mut current = hosts.0.lock().await;
    let access = RelayAccess::capture(&config, &sk).await?;
    *current = Some(Host {
        window: RelayWindow::open(&app, &context)?,
        access,
        bridge: Some(RelayBridge::new(events)),
    });
    Ok(())
}

#[tauri::command]
pub async fn walletconnect_host_listen(
    webview: Webview,
    hosts: State<'_, RelayHost>,
    channel: Channel<RelayCommand>,
) -> Result<(), String> {
    let mut current = hosts.0.lock().await;
    let (_, bridge) = Host::active(&mut current, Some(webview.label()))?;
    bridge.listen(channel)
}

#[tauri::command]
pub async fn walletconnect_host_message(
    webview: Webview,
    hosts: State<'_, RelayHost>,
    message: RelayMessage,
) -> Result<bool, String> {
    let mut current = hosts.0.lock().await;
    let (_, bridge) = Host::active(&mut current, Some(webview.label()))?;
    bridge.forward(message)
}

#[tauri::command]
pub async fn walletconnect_host_send(
    app: AppHandle,
    hosts: State<'_, RelayHost>,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
    context: String,
    command: RelayCommand,
) -> Result<(), String> {
    let label = window::label(&context);
    let consent = if let RelayCommand::Approve { id, args } = &command {
        let (access, approval) = {
            let config = config.lock().await;
            WalletConnectConfig::enabled(&config)?;
            let mut current = hosts.0.lock().await;
            let (access, bridge) = Host::active(&mut current, Some(&label))?;
            let address = access
                .with_session(&config, &sk, |session, _| {
                    Ok(crate::eth::walletconnect::active_address(session)?.to_checksum(None))
                })
                .await?;
            (access.clone(), bridge.proposal(*id, args, address)?)
        };
        // Release every lock while the user decides. The exact proposal Arc
        // must still be live on this host when we hand the approval to the SDK.
        if !crate::native_approval::confirm(
            &app,
            "Connect WalletConnect dApp?",
            &approval.description(),
            "Connect",
            || {
                if access.revoked() {
                    Err("WalletConnect host was revoked".into())
                } else {
                    Ok(())
                }
            },
        )
        .await?
        {
            return Err("Connection declined".into());
        }
        Some(approval)
    } else {
        None
    };
    let config = config.lock().await;
    let mut current = hosts.0.lock().await;
    let (access, bridge) = Host::active(&mut current, Some(&label))?;
    bridge
        .send(command, consent, async |command, channel| {
            access
                .dispatch(command, &config, &sk, |cmd| {
                    channel.send(cmd).map_err(|e| e.to_string())
                })
                .await
        })
        .await
}

#[tauri::command]
pub async fn walletconnect_host_dispose(
    hosts: State<'_, RelayHost>,
    sk: State<'_, SK>,
    context: String,
) -> Result<(), String> {
    hosts.retire(Some(&window::label(&context)), &sk).await
}

pub fn install(app: tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry> {
    let wallet_commands = crate::codegen::handlers().invoke_handler();
    let relay_commands: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
        walletconnect_host_open,
        walletconnect_host_send,
        walletconnect_host_dispose,
        walletconnect_host_listen,
        walletconnect_host_message
    ];
    app.manage(RelayHost::default())
        .on_window_event(|window, event| {
            if window.label() == "main" && matches!(event, WindowEvent::Destroyed) {
                window.app_handle().exit(0);
            }
        })
        .invoke_handler(move |invoke| {
            if invoke.message.command().starts_with("walletconnect_host_") {
                relay_commands(invoke)
            } else {
                wallet_commands(invoke)
            }
        })
}
