use alloy::primitives::{Address, B256, Bytes};
use serde::Deserialize;
use serde_json::Value;
use specta::Type;
use tokio::sync::Mutex;

use super::{
    WalletConnectConfig, WalletConnectReview, active_address, now, state::Preparation, typed_data,
};
use crate::{config::Config, session::SK};

pub(super) const METHODS: &[&str] = &["personal_sign", "eth_signTypedData_v4"];

const MAX_REQUEST_BYTES: usize = 128 * 1024;
const MAX_REQUEST_LIFETIME: u32 = 7 * 24 * 60 * 60;

#[derive(Deserialize, Type)]
pub struct WalletConnectRequest {
    pub(super) topic: String,
    pub(super) id: String,
    pub(super) handle: String,
    pub(super) chain: u32,
    pub(super) method: String,
    pub(super) verified_origin: Option<String>,
    params_json: String,
    pub(super) expires_at: u32,
}

impl WalletConnectRequest {
    fn validate(&self, now: u32) -> Result<(), String> {
        if self.expires_at <= now
            || self.expires_at.saturating_sub(now) > MAX_REQUEST_LIFETIME
            || self.id.parse::<u64>().is_err()
            || self.handle.len() != 32
            || !self.handle.bytes().all(|byte| byte.is_ascii_hexdigit())
            || self.params_json.len() > MAX_REQUEST_BYTES
        {
            return Err("Invalid or expired WalletConnect request".into());
        }
        Ok(())
    }
}

pub(super) enum Action {
    Message(Bytes),
    TypedData(B256),
}

pub(super) struct PreparedRequest {
    pub(super) action: Action,
    pub(super) review: WalletConnectReview,
}

pub(super) async fn prepare_request(
    request: &WalletConnectRequest,
    config: &Mutex<Config>,
    sk: &SK,
) -> Result<WalletConnectReview, String> {
    let config = config.lock().await;
    let settings = WalletConnectConfig::enabled(&config)?;
    settings.rpc_url(request.chain)?;
    let mut keeper = sk.lock().await;
    let session = keeper.unexpired_session()?;
    let address = active_address(session)?;
    request.validate(now())?;
    let preparation = session
        .walletconnect
        .begin_request(request, address, now())?;
    let prepared = prepare_action(request, &preparation);
    session.walletconnect.finish_request(&preparation, prepared)
}

fn prepare_action(
    request: &WalletConnectRequest,
    preparation: &Preparation,
) -> Result<PreparedRequest, String> {
    let address = preparation.address;
    let params: Vec<Value> = serde_json::from_str(&request.params_json)
        .map_err(|_| "Invalid WalletConnect parameters")?;
    let mut review = WalletConnectReview::default();
    let action = match (request.method.as_str(), &params[..]) {
        ("personal_sign", [message, from]) => {
            check_signer(from, address)?;
            let message: Bytes = message
                .as_str()
                .ok_or("Expected a hex-encoded message")?
                .parse()
                .map_err(|_| "Invalid hex-encoded message")?;
            typed_data::review_message(
                &message,
                preparation.peer.sdk_reported_origin(),
                address,
                request.chain,
                &mut review,
            )?;
            Action::Message(message)
        }
        ("eth_signTypedData_v4", [from, payload]) => {
            check_signer(from, address)?;
            Action::TypedData(typed_data::review_typed_data(
                payload,
                request.chain,
                &mut review,
            )?)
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
