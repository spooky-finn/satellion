use alloy::primitives::{Address, U256, address, utils::format_units};

use super::policy::MAINNET_ID;
use crate::eth::constants::{USDC, USDT};

const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

/// This registry also authorizes direct ERC-20 calls. Never infer support from
/// an address on another chain or from token-supplied metadata.
pub(super) fn token_info(chain: u32, token: Address) -> Option<(&'static str, u8)> {
    if chain != MAINNET_ID {
        return None;
    }
    if token == WETH {
        return Some(("WETH", 18));
    }
    if token == USDT.address {
        return Some((USDT.symbol.as_str(), USDT.decimals));
    }
    (token == USDC.address).then_some((USDC.symbol.as_str(), USDC.decimals))
}

/// Only recognized ERC-20 allowances use the unlimited convention. The same
/// word in a transfer, bridge quote or unknown contract log is a raw quantity.
pub(super) fn allowance_amount(chain: u32, token: Address, amount: U256) -> String {
    if amount == U256::MAX
        && let Some((symbol, _)) = token_info(chain, token)
    {
        return format!("Unlimited {symbol} ({token})");
    }
    token_amount(chain, token, amount)
}

pub(super) fn token_amount(chain: u32, token: Address, amount: U256) -> String {
    match token_info(chain, token) {
        Some((symbol, decimals)) => {
            let amount = format_units(amount, decimals).expect("valid token decimals");
            format!("{amount} {symbol} ({token})")
        }
        None => format!("{amount} base units ({token})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_and_unlimited_allowances_are_chain_specific() {
        let token = USDC.address;
        assert_eq!(token_info(MAINNET_ID, WETH), Some(("WETH", 18)));
        for chain in [10, 8453, 84532, 11155111] {
            for asset in [WETH, USDT.address, USDC.address] {
                assert_eq!(token_info(chain, asset), None);
            }
        }
        assert_eq!(
            allowance_amount(MAINNET_ID, token, U256::MAX),
            format!("Unlimited USDC ({token})")
        );
        assert_eq!(
            allowance_amount(8453, token, U256::MAX),
            format!("{} base units ({token})", U256::MAX)
        );
        assert_eq!(
            token_amount(MAINNET_ID, token, U256::MAX),
            format!(
                "115792089237316195423570985008687907853269984665640564039457584007913129.639935 USDC ({token})"
            )
        );
    }
}
