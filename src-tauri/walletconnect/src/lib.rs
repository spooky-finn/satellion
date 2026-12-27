//! WalletConnect protocol state, independent of the WebView, wallet keys and RPC.
//! The wallet supplies its single-network policy and keeps the prepared action
//! opaque to the protocol. SDK storage alone never grants signing authority.

mod grant;
pub mod relay;
mod request;
mod sessions;
mod storage;

pub use grant::{Peer, Policy, WalletConnectChainGrant, WalletConnectGrant};
pub use request::WalletConnectRequest;
pub use sessions::{Claim, Preparation, Sessions};
pub use storage::{SavedConnections, Storage, session_checkpoint};
