//! Desktop integration. The protocol crate owns grants and request lifetimes;
//! only the unlocked wallet can supply an account, an action or a receipt.

use alloy::primitives::{Address, B256};
use walletconnect_core::Sessions;

use crate::{
    eth::walletconnect::{POLICY, PreparedRequest},
    sys::clock,
};

pub(crate) mod commands;
mod persistence;
mod relay_host;
mod revocations;
mod settings;

#[cfg(test)]
pub(crate) use relay_host::RelayAccess;
pub use relay_host::{RelayHost, install};
pub(crate) use settings::WalletConnectConfig;
pub use settings::WalletConnectConfigChange;

pub(crate) type WalletConnectState = Sessions<Address, PreparedRequest, B256>;

pub(crate) fn new_state() -> WalletConnectState {
    Sessions::new(&POLICY)
}

pub(crate) fn now() -> u32 {
    clock::unix_seconds() as u32
}
