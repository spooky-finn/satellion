//! Per-payment policy kept outside WebView-writable configuration.
use std::{env, sync::LazyLock};

use alloy::{
    consensus::{SignableTransaction, TxEip1559},
    primitives::U256,
    rpc::types::TransactionRequest,
};

const MAX_BTC_FEE_SAT: u64 = 100_000;
const MAX_SAT_VB: u64 = 500;
const MAX_ETH_FEE_WEI: u128 = 50_000_000_000_000_000;
const MAX_GAS_PRICE_WEI: u128 = 300_000_000_000;
const MAX_TIP_WEI: u128 = 10_000_000_000;

type Limit = Result<Option<U256>, String>;
static BTC_LIMIT: LazyLock<Limit> = LazyLock::new(|| read_limit("SATELLION_MAX_BTC_SAT"));
static ETH_LIMIT: LazyLock<Limit> = LazyLock::new(|| read_limit("SATELLION_MAX_ETH_WEI"));

fn read_limit(name: &str) -> Limit {
    match env::var(name) {
        Err(env::VarError::NotPresent) => Ok(None),
        Ok(text) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => {
            U256::from_str_radix(&text, 10)
                .map(Some)
                .map_err(|_| format!("Invalid {name}"))
        }
        _ => Err(format!("{name} must be an unsigned decimal integer")),
    }
}

fn check_limit(value: U256, fee: U256, limit: &Limit) -> Result<(), String> {
    let total = value.checked_add(fee).ok_or("Payment total overflow")?;
    if let Some(max) = limit.as_ref().map_err(Clone::clone)?
        && total > *max
    {
        return Err(
            "Payment including fees exceeds the local per-transaction spending limit".into(),
        );
    }
    Ok(())
}

pub fn bitcoin(sent: u64, fee: u64, vbytes: u64) -> Result<(), String> {
    if fee == 0 || fee > MAX_BTC_FEE_SAT || fee > vbytes.saturating_mul(MAX_SAT_VB) {
        return Err(format!(
            "Bitcoin fees must be positive and at most {MAX_BTC_FEE_SAT} sat and {MAX_SAT_VB} sat/vB"
        ));
    }
    check_limit(U256::from(sent), U256::from(fee), &BTC_LIMIT)
}

pub fn ethereum(tx: &TxEip1559) -> Result<(), String> {
    let fee = u128::from(tx.gas_limit)
        .checked_mul(tx.max_fee_per_gas)
        .ok_or("Ethereum fee overflow")?;
    if tx.gas_limit == 0
        || tx.max_fee_per_gas == 0
        || tx.max_fee_per_gas > MAX_GAS_PRICE_WEI
        || tx.max_priority_fee_per_gas > tx.max_fee_per_gas
        || tx.max_priority_fee_per_gas > MAX_TIP_WEI
        || fee > MAX_ETH_FEE_WEI
    {
        return Err(
            "Ethereum fee limits are 0.05 ETH total, 300 gwei per gas and 10 gwei priority per gas"
                .into(),
        );
    }
    check_limit(tx.value, U256::from(fee), &ETH_LIMIT)
}

/// Decode the same EIP-1559 envelope used by the signer for direct and WC sends.
pub fn ethereum_details(request: &TransactionRequest) -> Result<String, String> {
    let tx = request
        .clone()
        .build_1559()
        .map_err(|_| "Incomplete Ethereum envelope")?;
    ethereum(&tx)?;
    let access =
        serde_json::to_string(&tx.access_list).map_err(|_| "Cannot display access list")?;
    Ok(format!(
        "Nonce: {}\nGas limit: {}\nMaximum fee per gas: {} wei\nPriority fee per gas: {} wei\nAccess list: {}\nSigning hash: {}",
        tx.nonce,
        tx.gas_limit,
        tx.max_fee_per_gas,
        tx.max_priority_fee_per_gas,
        access,
        tx.signature_hash()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_include_the_fee_and_reject_overflow_or_invalid_settings() {
        let cap = Ok(Some(U256::from(100)));
        assert!(check_limit(U256::from(90), U256::from(10), &cap).is_ok());
        assert!(check_limit(U256::from(91), U256::from(10), &cap).is_err());
        assert!(check_limit(U256::MAX, U256::from(1), &Ok(None)).is_err());
        assert!(check_limit(U256::ZERO, U256::ZERO, &Err("invalid".into())).is_err());
    }

    #[test]
    fn bitcoin_limits_rate_and_total_independently() {
        assert!(bitcoin(0, 100000, 200).is_ok());
        assert!(bitcoin(0, 100001, 500).is_err());
        assert!(bitcoin(0, 50001, 100).is_err());
        assert!(bitcoin(0, 0, 100).is_err());
    }

    #[test]
    fn ethereum_bounds_rate_priority_and_worst_case_fee() {
        let mut tx = TxEip1559 {
            gas_limit: 500000,
            max_fee_per_gas: 100_000_000_000,
            max_priority_fee_per_gas: MAX_TIP_WEI,
            ..Default::default()
        };
        assert!(ethereum(&tx).is_ok());
        tx.gas_limit += 1;
        assert!(ethereum(&tx).is_err());
        tx.gas_limit = 21000;
        tx.max_priority_fee_per_gas += 1;
        assert!(ethereum(&tx).is_err());
        tx.max_priority_fee_per_gas = 0;
        tx.max_fee_per_gas = MAX_GAS_PRICE_WEI + 1;
        assert!(ethereum(&tx).is_err());
        tx.max_fee_per_gas = u128::MAX;
        assert!(ethereum(&tx).is_err());
    }
}
