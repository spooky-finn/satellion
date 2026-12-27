use serde::Deserialize;
use specta::Type;

const MAX_REQUEST_BYTES: usize = 128 * 1024;
const MAX_REQUEST_LIFETIME: u32 = 7 * 24 * 60 * 60;

#[derive(Deserialize, Type)]
pub struct WalletConnectRequest {
    pub topic: String,
    pub id: String,
    pub handle: String,
    pub chain: u32,
    pub method: String,
    pub verified_origin: Option<String>,
    pub params_json: String,
    pub expires_at: u32,
}

impl WalletConnectRequest {
    pub(crate) fn validate(&self, now: u32) -> Result<(), String> {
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
