//! WalletConnect protocol state, independent of the WebView, wallet keys and RPC.
//! The wallet supplies its single-network policy and keeps the prepared action
//! opaque to the protocol. SDK storage alone never grants signing authority.

mod grant;
pub mod relay;
mod request;
mod sessions;
mod storage;

#[cfg(test)]
mod tests;

pub use grant::{Peer, Policy, WalletConnectChainGrant, WalletConnectGrant, normalized_origin};
pub use request::{Claim, Preparation, WalletConnectRequest};
pub use sessions::Sessions;
pub use storage::{SavedConnections, Storage, session_checkpoint};
