use alloy::primitives::{Address, Bytes};
use serde_json::Value;
use tokio::sync::Mutex;
use walletconnect_core::{Preparation, WalletConnectRequest};

use super::{
    WalletConnectConfig, WalletConnectReview, active_address, now, policy::MAINNET_ID,
    transactions::PreparedTransaction, typed_data,
};
use crate::{config::Config, db::Pool, session::SK, sys::clock};

pub(super) enum Action {
    Transaction(Box<PreparedTransaction>),
    Message { bytes: Bytes, expires_at: u32 },
    TypedData(super::permit::Revocation),
    SwitchChain(u32),
}

/// Kept together in Rust so approval never reconstructs an action from UI fields.
pub(crate) struct PreparedRequest {
    pub(super) action: Action,
    pub(super) review: WalletConnectReview,
}

pub(crate) async fn prepare_request(
    request: &WalletConnectRequest,
    sdk_expiry: u32,
    config: &Mutex<Config>,
    sk: &SK,
    db: &Pool,
) -> Result<WalletConnectReview, String> {
    let (url, preparation, access) = {
        let config = config.lock().await;
        let settings = WalletConnectConfig::enabled(&config)?;
        let url = settings.rpc_url(request.chain)?.to_owned();
        let mut sk = sk.lock().await;
        let session = sk.unexpired_session()?;
        let access = session.access().clone();
        let address = active_address(session)?;
        let preparation = session
            .walletconnect
            .begin_request(request, address, now())?;
        (url, preparation, access)
    };

    let prepared = tokio::select! {
        biased;
        _ = access.cancelled() => Err("The wallet locked during request preparation".into()),
        _ = preparation.cancelled.cancelled() => return Err("WalletConnect request was cancelled during preparation".into()),
        _ = tokio::time::sleep(clock::until_unix_seconds(preparation.expires_at)) => Err("The WalletConnect request expired".into()),
        result = prepare_action(request,sdk_expiry, &url, &preparation, db) => result,
    };
    let config = config.lock().await;
    let settings = WalletConnectConfig::enabled(&config)?;
    let mut sk = sk.lock().await;
    let prepared = if settings.rpc_url(request.chain)? != url || preparation.expires_at <= now() {
        Err("The WalletConnect request expired or its network changed".into())
    } else {
        prepared
    };
    let state = &mut sk.unexpired_session()?.walletconnect;
    state.finish_request(&preparation, prepared, |action| action.review.clone())
}

async fn prepare_action(
    request: &WalletConnectRequest,
    sdk_expiry: u32,
    url: &str,
    preparation: &Preparation<Address>,
    db: &Pool,
) -> Result<PreparedRequest, String> {
    let address = preparation.address;
    // A shorter WebView or session deadline must not shorten the replay window.
    super::replay::reserve(db, ("request", &request.topic, &request.id), sdk_expiry)?;
    let params: Vec<Value> = serde_json::from_str(&request.params_json)
        .map_err(|_| "Invalid WalletConnect parameters")?;
    let mut review = WalletConnectReview::default();
    let action = match (request.method.as_str(), &params[..]) {
        ("eth_sendTransaction", [transaction]) => {
            let payment = PreparedTransaction::prepare(
                transaction,
                url,
                request.chain,
                address,
                db,
                &mut review,
            )
            .await?;
            Action::Transaction(Box::new(payment))
        }
        ("personal_sign", [message, from]) => {
            check_signer(from, address)?;
            let message: Bytes = message
                .as_str()
                .ok_or("Expected a hex-encoded message")?
                .parse()
                .map_err(|_| "Invalid hex-encoded message")?;
            let login = typed_data::review_message(
                &message,
                preparation.peer.sdk_reported_origin(),
                address,
                request.chain,
                &mut review,
            )?;
            super::replay::reserve(
                db,
                ("siwe", login.origin, address, login.nonce),
                login.expires_at,
            )?;
            Action::Message {
                bytes: message,
                expires_at: login.expires_at,
            }
        }
        ("eth_signTypedData_v4", [from, payload]) => {
            check_signer(from, address)?;
            let revoke =
                super::permit::Revocation::review(payload, request.chain, address, &mut review)?;
            revoke.check_state(url).await?;
            Action::TypedData(revoke)
        }
        ("wallet_switchEthereumChain", [params]) => {
            let id = params
                .get("chainId")
                .and_then(Value::as_str)
                .and_then(|id| id.strip_prefix("0x"))
                .and_then(|id| u32::from_str_radix(id, 16).ok())
                .filter(|id| *id == MAINNET_ID)
                .ok_or("WalletConnect supports only Ethereum mainnet")?;
            review.title = "Switch network".into();
            review.switch_chain = Some(id);
            Action::SwitchChain(id)
        }
        _ => return Err("Unsupported WalletConnect request or parameters".into()),
    };
    Ok(PreparedRequest { action, review })
}

fn check_signer(value: &Value, address: Address) -> Result<(), String> {
    if value
        .as_str()
        .and_then(|value| value.parse::<Address>().ok())
        != Some(address)
    {
        return Err("The requested signer does not match the approved account".into());
    }
    Ok(())
}
