//! The network-owning WalletKit WebView has a separate ephemeral data store.
//! Its native identity selects the destination. IPC callers cannot choose
//! another WebView or a wallet command through this bridge.
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{
    AppHandle, Manager, State, Webview, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    WindowEvent, ipc::Channel, webview::NewWindowResponse,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::{config::Config, session::SK};

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RelayCommand {
    Init {
        id: u64,
        project: String,
    },
    Pair {
        id: u64,
        args: Value,
    },
    Approve {
        id: u64,
        args: Value,
    },
    Reject {
        id: u64,
        args: Value,
    },
    Respond {
        id: u64,
        args: Value,
        fingerprint: Option<String>,
        #[serde(skip_serializing)]
        handle: Option<String>,
    },
    Emit {
        id: u64,
        args: Value,
    },
    Disconnect {
        id: u64,
        topic: String,
    },
    Notify {
        id: u64,
    },
}

impl RelayCommand {
    /// Hold native grant and session revocation locks through the channel send.
    pub(crate) async fn dispatch(
        self,
        config: &Config,
        sk: &SK,
        send: impl FnOnce(Self) -> Result<(), String>,
    ) -> Result<(), String> {
        if let Self::Respond { args, handle, .. } = &self {
            let response = args
                .get("response")
                .and_then(Value::as_object)
                .ok_or("Invalid WalletConnect response")?;
            if response.contains_key("result")
                || response.get("error").and_then(|e| e.get("data")).is_some()
            {
                let topic = args
                    .get("topic")
                    .and_then(Value::as_str)
                    .ok_or("Missing response topic")?
                    .to_owned();
                let id = response
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or("Missing response ID")?
                    .to_string();
                let handle = handle
                    .clone()
                    .ok_or("Missing WalletConnect request handle")?;
                return crate::eth::walletconnect::dispatch_publication(
                    config,
                    sk,
                    &topic,
                    &id,
                    &handle,
                    || send(self),
                )
                .await;
            }
        }
        send(self)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RelayMessage {
    Ready,
    Ok { id: u64 },
    Approved { id: u64, session: Value },
    Error { id: u64 },
    ChangedRequest { id: u64 },
    Proposal { event: Value },
    Request { event: Value, expiry: u64 },
    InvalidRequest { topic: String, id: u64, expiry: u64 },
    SessionEnded { topic: String },
    ProposalExpired { id: u64 },
}

struct Host {
    window: WebviewWindow,
    wallet: Channel<RelayMessage>,
    relay: Option<Channel<RelayCommand>>,
    destroyed: CancellationToken,
}

#[derive(Default)]
pub struct RelayHost(Mutex<Option<Host>>);

impl RelayHost {
    /// Caller holds the configuration lock when changing network policy.
    /// Keep the handle on failure so a retry must still prove destruction.
    pub(crate) async fn retire(&self, label: Option<&str>, sk: &SK) -> Result<(), String> {
        let mut current = self.0.lock().await;
        let Some(host) = current.as_ref() else {
            return Ok(());
        };
        if label.is_some_and(|label| host.window.label() != label) {
            return Ok(());
        }
        if !host.destroyed.is_cancelled() {
            // Wry dispatches WebView close and window destruction on its UI
            // thread. Drop the browser first; Destroyed acknowledges the queue.
            AsRef::<Webview>::as_ref(&host.window)
                .close()
                .map_err(|e| e.to_string())?;
            host.window.destroy().map_err(|e| e.to_string())?;
            tokio::time::timeout(Duration::from_secs(8), host.destroyed.cancelled())
                .await
                .map_err(|_| "The WalletConnect WebView did not close. Try again.")?;
        }
        sk.lock().await.clear_walletconnect();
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
    // Serialize creation with policy persistence, including IPC already in flight.
    let config = config.lock().await;
    if config.tor.enabled || config.eth.anvil {
        return Err("Direct WalletConnect networking is disabled.".into());
    }
    // A reloaded main window has lost its previous channel and context ID.
    // Retire its host before handing the replacement a new pair of channels.
    hosts.retire(None, &sk).await?;
    let mut current = hosts.0.lock().await;
    let builder = WebviewWindowBuilder::new(
        &app,
        format!("wc-relay-{context}"),
        WebviewUrl::App("relay.html".into()),
    )
    .visible(false)
    .focused(false)
    .focusable(false)
    .skip_taskbar(true)
    .incognito(true)
    .devtools(false)
    .on_new_window(|_, _| NewWindowResponse::Deny)
    .on_download(|_, _| false);
    // Tauri caches GTK protocol registrations by data directory. Give each
    // incognito WebView its own key so Wry installs the app and IPC schemes
    // on its new ephemeral WebKit context, including after a second open.
    #[cfg(target_os = "linux")]
    let builder = builder.data_directory(
        app.path()
            .app_cache_dir()
            .map_err(|e| e.to_string())?
            .join("wc-relay")
            .join(&context),
    );
    let window = builder.build().map_err(|e| e.to_string())?;
    let destroyed = CancellationToken::new();
    let closed = destroyed.clone();
    window.on_window_event(move |event| {
        if matches!(event, WindowEvent::Destroyed) {
            closed.cancel();
        }
    });
    *current = Some(Host {
        window,
        wallet: events,
        relay: None,
        destroyed,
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
    let host = current
        .as_mut()
        .filter(|h| h.window.label() == webview.label())
        .ok_or("Inactive WalletConnect host")?;
    if host.relay.is_some() {
        return Err("Already registered".into());
    }
    host.relay = Some(channel);
    host.wallet
        .send(RelayMessage::Ready)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn walletconnect_host_message(
    webview: Webview,
    hosts: State<'_, RelayHost>,
    message: RelayMessage,
) -> Result<bool, String> {
    if matches!(message, RelayMessage::Ready) {
        return Err("Unexpected handshake".into());
    }
    let current = hosts.0.lock().await;
    let host = current
        .as_ref()
        .filter(|h| h.window.label() == webview.label() && h.relay.is_some())
        .ok_or("Inactive WalletConnect host")?;
    if serde_json::to_vec(&message)
        .map_err(|e| e.to_string())?
        .len()
        > 512 * 1024
    {
        if matches!(message, RelayMessage::Request { .. }) {
            return Ok(false);
        }
        return Err("WalletConnect message exceeds size limit".into());
    }
    host.wallet
        .send(message)
        .map(|()| true)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn walletconnect_host_send(
    hosts: State<'_, RelayHost>,
    config: State<'_, Mutex<Config>>,
    sk: State<'_, SK>,
    context: String,
    command: RelayCommand,
) -> Result<(), String> {
    let config = config.lock().await;
    let current = hosts.0.lock().await;
    let relay = current
        .as_ref()
        .filter(|h| h.window.label() == format!("wc-relay-{context}"))
        .and_then(|h| h.relay.as_ref())
        .ok_or("Inactive WalletConnect host")?;
    command
        .dispatch(&config, &sk, |cmd| {
            relay.send(cmd).map_err(|e| e.to_string())
        })
        .await
}

#[tauri::command]
pub async fn walletconnect_host_dispose(
    hosts: State<'_, RelayHost>,
    sk: State<'_, SK>,
    context: String,
) -> Result<(), String> {
    hosts
        .retire(Some(&format!("wc-relay-{context}")), &sk)
        .await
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
