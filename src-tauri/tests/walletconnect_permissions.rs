// Use the app's compiled permissions and actual IPC dispatcher with harmless
// command bodies. No wallet, account, network or signing key is opened.
use tauri::{
    WebviewWindowBuilder,
    ipc::CallbackFn,
    test::{INVOKE_KEY, get_ipc_response, mock_builder},
    webview::InvokeRequest,
};

#[test]
fn relay_webview_can_only_use_its_message_bridge() {
    let app = mock_builder()
        .invoke_handler(|invoke| {
            invoke.resolver.resolve(true);
            true
        })
        .build(tauri::generate_context!())
        .unwrap();
    let relay = WebviewWindowBuilder::new(&app, "wc-relay-abc", Default::default())
        .build()
        .unwrap();
    let main = WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let invoke = |view: &_, name: &str| {
        get_ipc_response(
            view,
            InvokeRequest {
                cmd: name.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: Default::default(),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.into(),
            },
        )
    };
    for cmd in [
        "get_config_schema",
        "build_tx",
        "broadcast_tx",
        "execute_transfer",
        "walletconnect_settings",
        "walletconnect_authorize",
        "walletconnect_disconnect",
        "walletconnect_prepare",
        "walletconnect_reject",
        "walletconnect_approve",
        "walletconnect_publication",
        "walletconnect_host_open",
        "walletconnect_host_send",
        "walletconnect_host_dispose",
    ] {
        assert!(invoke(&relay, cmd).is_err(), "relay reached {cmd}");
        assert!(invoke(&main, cmd).is_ok(), "main lost {cmd}");
    }
    for cmd in ["walletconnect_host_listen", "walletconnect_host_message"] {
        assert!(invoke(&relay, cmd).is_ok(), "relay needs {cmd}");
        assert!(
            invoke(&main, cmd).is_err(),
            "main impersonated relay with {cmd}"
        );
    }
    for cmd in [
        "plugin:event|emit",
        "plugin:webview|create_webview_window",
        "plugin:opener|open_url",
        "new_unlisted_command",
    ] {
        assert!(invoke(&relay, cmd).is_err(), "relay reached {cmd}");
    }
}
