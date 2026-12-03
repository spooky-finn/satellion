// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::time::Duration;

use satellion_lib::{
    chain::eth,
    codegen,
    config::Config,
    db,
    event_emitter::EventEmitter,
    repository::TxRepository,
    session::{SessionKeeper, SessionRevocation},
    system, utils,
    wallet_keeper::WalletKeeper,
};
use tauri::Manager;
use tokio::sync::Mutex;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
#[tokio::main]
pub async fn main() {
    utils::tracing::init();
    db::initialize();
    let db = db::connect();
    let tx_repository = TxRepository::new(db.clone());
    let wallet_keeper = WalletKeeper::default();
    let config = Config::new();
    let tor = system::tor::start_blocking(&config.tor);

    let eth_provider = eth::select_provider(config.clone());
    let eth_batch_provider = eth::new_provider_batched(eth_provider.clone());
    let erc20_retriever = eth::Erc20Retriever::new(eth_provider.clone());
    let tx_builder = eth::TxBuilder::new(eth_batch_provider);
    let price_feed = eth::PriceFeed::new(eth_provider.clone());

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(db.clone())
        .manage(tx_repository)
        .manage(wallet_keeper)
        .manage(eth_provider.clone())
        .manage(erc20_retriever)
        .manage(price_feed)
        .manage(Mutex::new(config))
        .manage(tor)
        .manage(Mutex::new(tx_builder))
        .manage(eth::SubmissionQueue::default())
        .setup(move |app| {
            let event_emitter = EventEmitter::new(app.handle().clone());
            let revocation = SessionRevocation::default();
            let sk = SessionKeeper::with_revocation(
                Some(event_emitter.clone()),
                Some(Duration::from_mins(1)),
                revocation.clone(),
            );
            app.manage(sk.clone());
            app.manage(revocation.clone());

            let app_handle = app.handle();
            system::session_monitor::init(app_handle, sk, revocation, event_emitter.into());

            #[cfg(debug_assertions)]
            if enable_devtools() {
                let window = app.get_webview_window("main").unwrap();
                window.open_devtools();
                window.close_devtools();
            }

            tracing::info!("app started");
            Ok(())
        })
        .invoke_handler(codegen::handlers().invoke_handler())
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn enable_devtools() -> bool {
    std::env::var("DEVTOOLS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}
