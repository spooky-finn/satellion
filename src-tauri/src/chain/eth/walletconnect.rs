//! Ethereum mainnet policy, native review and execution for WalletConnect.
use alloy::primitives::Address;

use crate::{
    chain_trait::SecureKey,
    session::Session,
    walletconnect::{WalletConnectConfig, now},
};

mod approval;
mod assets;
mod clear_review;
mod effects;
mod permit;
mod policy;
mod relay_bridge;
mod replay;
mod request;
mod retry;
mod review;
mod transaction_review;
mod transactions;
mod typed_data;
mod usdt0;

#[cfg(test)]
pub(crate) mod tests;

pub(crate) use approval::{WalletConnectOutcome, approve_request};
pub(crate) use policy::{MAINNET_ID, POLICY};
pub(crate) use request::{PreparedRequest, prepare_request};
pub(crate) use retry::published;
pub(crate) use review::WalletConnectReview;

pub(crate) fn active_address(session: &Session) -> Result<Address, String> {
    Ok(session.wallet.eth.prk()?.expose().address())
}
