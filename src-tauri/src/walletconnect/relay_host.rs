//! The network-owning WalletKit WebView has a separate ephemeral data store.
//! Its native identity selects the destination. IPC callers cannot choose
//! another WebView or a wallet command through this bridge. Only Rust and the
//! relay exchange SDK storage; the wallet UI receives session summaries.
use std::time::Duration;

use serde_json::Value;
use tauri::{
    AppHandle, Manager, State, Webview, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    WindowEvent, ipc::Channel, utils::config::BackgroundThrottlingPolicy,
    webview::NewWindowResponse,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::{WalletConnectConfig, now, persistence};
use crate::{
    config::Config,
    eth::walletconnect::active_address,
    session::{SK, SessionAccess},
};
use walletconnect_core::{
    Storage,
    relay::{RelayCommand, RelayMessage, exceeds_limit},
    session_checkpoint,
};

/// Keep the native session and revocation locks through the channel send.
pub(crate) async fn dispatch(
    command: RelayCommand,
    config: &Config,
    sk: &SK,
    send: impl FnOnce(RelayCommand) -> Result<(), String>,
) -> Result<(), String> {
    let Some(publication) = command.publication()? else {
        return send(command);
    };
    WalletConnectConfig::enabled(config)?;
    let mut keeper = sk.lock().await;
    let access = keeper.unexpired_session()?.access().clone();
    keeper.with_current_session(&access, |session| {
        session.walletconnect.publication(
            &publication.topic,
            &publication.id,
            &publication.handle,
            active_address(session)?,
            now(),
        )?;
        send(command)
    })
}

enum RelayLink {
    Waiting,
    Connected {
        channel: Channel<RelayCommand>,
        init_sent: bool,
    },
    Retiring,
}

struct Host {
    window: WebviewWindow,
    wallet: Channel<RelayMessage>,
    relay: RelayLink,
    destroyed: CancellationToken,
    access: SessionAccess,
    scope: String,
    // Approval is serialized by the wallet UI. Authorization consumes this once.
    checkpoint: Option<(String, Storage)>,
}

impl Host {
    fn ensure_active(&self) -> Result<(), String> {
        if self.access.is_cancelled()
            || self.destroyed.is_cancelled()
            || matches!(self.relay, RelayLink::Retiring)
        {
            return Err("WalletConnect host was revoked".into());
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct RelayHost(Mutex<Option<Host>>);

impl RelayHost {
    pub(crate) async fn take_checkpoint(
        &self,
        topic: &str,
    ) -> Result<(SessionAccess, String, Storage), String> {
        let mut current = self.0.lock().await;
        let host = current.as_mut().ok_or("Inactive WalletConnect host")?;
        host.ensure_active()?;
        let (_, storage) = host
            .checkpoint
            .take_if(|(approved, _)| approved == topic)
            .ok_or("The WalletConnect session has no saved relay keys")?;
        Ok((host.access.clone(), host.scope.clone(), storage))
    }

    /// Caller holds the configuration lock when changing network policy.
    /// Keep the handle on failure so a retry must still prove destruction.
    pub(crate) async fn retire(&self, label: Option<&str>, sk: &SK) -> Result<(), String> {
        let mut current = self.0.lock().await;
        let Some(host) = current.as_mut() else {
            return Ok(());
        };
        if label.is_some_and(|label| host.window.label() != label) {
            return Ok(());
        }
        // Even a failed destroy must leave the host unable to resume IPC.
        host.relay = RelayLink::Retiring;
        host.checkpoint = None;
        {
            // Revoke live grants even if destruction fails, but never clear a
            // replacement wallet session while retrying an old teardown.
            let mut keeper = sk.lock().await;
            if !host.access.is_cancelled() {
                keeper.clear_walletconnect();
            }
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
    WalletConnectConfig::enabled(&config)?;
    // A reloaded main window has lost its previous channel and context ID.
    // Retire its host before handing the replacement a new pair of channels.
    hosts.retire(None, &sk).await?;
    let mut current = hosts.0.lock().await;
    let (access, scope) = {
        let mut sk = sk.lock().await;
        let session = sk.unexpired_session()?;
        (
            session.access().clone(),
            persistence::scope(&config, &session.wallet),
        )
    };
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
    // The relay must keep processing WebSocket messages with its window hidden.
    .background_throttling(BackgroundThrottlingPolicy::Disabled)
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
        relay: RelayLink::Waiting,
        destroyed,
        access,
        scope,
        checkpoint: None,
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
    host.ensure_active()?;
    if !matches!(host.relay, RelayLink::Waiting) {
        return Err("Already registered".into());
    }
    host.relay = RelayLink::Connected {
        channel,
        init_sent: false,
    };
    host.wallet
        .send(RelayMessage::Ready)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn walletconnect_host_message(
    webview: Webview,
    hosts: State<'_, RelayHost>,
    mut message: RelayMessage,
) -> Result<bool, String> {
    if matches!(message, RelayMessage::Ready) {
        return Err("Unexpected handshake".into());
    }
    let mut current = hosts.0.lock().await;
    let host = current
        .as_mut()
        .filter(|h| h.window.label() == webview.label())
        .ok_or("Inactive WalletConnect host")?;
    host.ensure_active()?;
    if !matches!(
        host.relay,
        RelayLink::Connected {
            init_sent: true,
            ..
        }
    ) {
        return Err("WalletConnect host is not initialized".into());
    }
    match &message {
        RelayMessage::Diagnostic { stage } => {
            tracing::info!(?stage, "WalletConnect relay stage");
            return Ok(true);
        }
        RelayMessage::Request { .. } => tracing::info!("WalletConnect request reached native IPC"),
        RelayMessage::InvalidRequest { .. } => {
            tracing::info!("WalletConnect request failed validation or IPC encoding")
        }
        _ => {}
    }
    if exceeds_limit(&message)? {
        if matches!(message, RelayMessage::Request { .. }) {
            return Ok(false);
        }
        return Err("WalletConnect message exceeds size limit".into());
    }
    let checkpoint = if let RelayMessage::Approved {
        session, storage, ..
    } = &mut message
    {
        let topic = session
            .get("topic")
            .and_then(Value::as_str)
            .ok_or("Missing WalletConnect topic")?;
        if session_checkpoint(storage, topic, now()).is_none() {
            return Err("Missing WalletConnect session checkpoint".into());
        }
        // Storage is skipped when serializing the wallet message above.
        if exceeds_limit(storage)? {
            return Err("WalletConnect checkpoint exceeds size limit".into());
        }
        Some((topic.to_owned(), std::mem::take(storage)))
    } else {
        None
    };
    if let RelayMessage::SessionEnded { topic } = &message {
        host.checkpoint.take_if(|(approved, _)| approved == topic);
    }
    host.wallet.send(message).map_err(|e| e.to_string())?;
    if let Some(checkpoint) = checkpoint {
        host.checkpoint = Some(checkpoint);
    }
    Ok(true)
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
    let mut current = hosts.0.lock().await;
    let host = current
        .as_mut()
        .filter(|h| h.window.label() == format!("wc-relay-{context}"))
        .ok_or("Inactive WalletConnect host")?;
    host.ensure_active()?;
    let RelayLink::Connected { channel, init_sent } = &mut host.relay else {
        return Err("Inactive WalletConnect host".into());
    };
    let send = |cmd| channel.send(cmd).map_err(|e| e.to_string());
    if let RelayCommand::Init { id, project, .. } = command {
        if *init_sent {
            return Err("WalletConnect host already initialized".into());
        }
        let settings = WalletConnectConfig::enabled(&config)?;
        if project != settings.project_id() {
            return Err("WalletConnect project changed".into());
        }
        // Keep the revocation lock through the handoff of saved relay keys.
        sk.lock()
            .await
            .with_current_session(&host.access, |session| {
                if host.scope != persistence::scope(&config, &session.wallet) {
                    return Err("WalletConnect account or network changed".into());
                }
                let (topics, storage) = persistence::restore(session, &host.scope)?;
                send(RelayCommand::Init {
                    id,
                    project,
                    storage,
                    topics,
                })
            })?;
        *init_sent = true;
        return Ok(());
    }
    if !*init_sent {
        return Err("WalletConnect host is not initialized".into());
    }
    dispatch(command, &config, &sk, send).await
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
