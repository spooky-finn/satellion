use std::time::Duration;

#[cfg(target_os = "linux")]
use tauri::Manager;
use tauri::{
    AppHandle, Webview, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
    utils::config::BackgroundThrottlingPolicy, webview::NewWindowResponse,
};
use tokio_util::sync::CancellationToken;

pub(super) fn label(context: &str) -> String {
    format!("wc-relay-{context}")
}

enum Teardown {
    CloseWebview,
    DestroyWindow,
    AwaitDestroyed,
}

impl Teardown {
    fn issue<E>(
        &mut self,
        close: impl FnOnce() -> Result<(), E>,
        destroy: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        if matches!(self, Self::CloseWebview) {
            close()?;
            *self = Self::DestroyWindow;
        }
        if matches!(self, Self::DestroyWindow) {
            destroy()?;
            *self = Self::AwaitDestroyed;
        }
        Ok(())
    }
}

pub(super) struct RelayWindow {
    window: WebviewWindow,
    destroyed: CancellationToken,
    teardown: Teardown,
}

impl RelayWindow {
    pub(super) fn open(app: &AppHandle, context: &str) -> Result<Self, String> {
        let builder =
            WebviewWindowBuilder::new(app, label(context), WebviewUrl::App("relay.html".into()))
                .visible(false)
                .focused(false)
                .focusable(false)
                .skip_taskbar(true)
                .incognito(true)
                // Keep processing WebSocket messages while the window is hidden.
                .background_throttling(BackgroundThrottlingPolicy::Disabled)
                .devtools(false)
                .on_new_window(|_, _| NewWindowResponse::Deny)
                .on_download(|_, _| false);

        // Tauri caches GTK protocol registrations by data directory. Each ephemeral
        // WebKit context needs its own key to register the app and IPC schemes.
        #[cfg(target_os = "linux")]
        let builder = builder.data_directory(
            app.path()
                .app_cache_dir()
                .map_err(|e| e.to_string())?
                .join("wc-relay")
                .join(context),
        );
        let window = builder.build().map_err(|e| e.to_string())?;
        let destroyed = CancellationToken::new();
        let closed = destroyed.clone();
        window.on_window_event(move |event| {
            if matches!(event, WindowEvent::Destroyed) {
                closed.cancel();
            }
        });
        Ok(Self {
            window,
            destroyed,
            teardown: Teardown::CloseWebview,
        })
    }

    pub(super) fn label(&self) -> &str {
        self.window.label()
    }

    pub(super) fn is_destroyed(&self) -> bool {
        self.destroyed.is_cancelled()
    }

    pub(super) async fn destroy(&mut self) -> Result<(), String> {
        if self.is_destroyed() {
            return Ok(());
        }
        // Wry queues both operations on the UI thread. Only Destroyed confirms
        // the queue drained, even if a previous wait timed out.
        self.teardown
            .issue(
                || AsRef::<Webview>::as_ref(&self.window).close(),
                || {
                    if self.destroyed.is_cancelled() {
                        return Ok(());
                    }
                    self.window.destroy()
                },
            )
            .map_err(|e| e.to_string())?;
        tokio::time::timeout(Duration::from_secs(8), self.destroyed.cancelled())
            .await
            .map_err(|_| "The WalletConnect WebView did not close. Try again.".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::Teardown;

    #[test]
    fn teardown_retries_only_unfinished_steps() {
        let mut teardown = Teardown::CloseWebview;
        assert_eq!(
            teardown.issue(|| Err("close"), || panic!("destroy before close")),
            Err("close")
        );
        assert!(matches!(teardown, Teardown::CloseWebview));
        assert_eq!(teardown.issue(|| Ok(()), || Err("destroy")), Err("destroy"));
        assert!(matches!(teardown, Teardown::DestroyWindow));

        let no_close = || -> Result<(), &'static str> { panic!("repeated close") };
        assert_eq!(teardown.issue(no_close, || Ok(())), Ok(()));
        assert!(matches!(teardown, Teardown::AwaitDestroyed));
        assert_eq!(
            teardown.issue(no_close, || panic!("repeated destroy")),
            Ok(())
        );
    }
}
