use alloy::primitives::{Address, U256, address, utils::format_units};

pub(super) fn wrapped_eth(chain: u32) -> Address {
    match chain {
        1 => address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
        11155111 => address!("fff9976782d46cc05630d1f6ebab18b2324d6b14"),
        _ => address!("4200000000000000000000000000000000000006"),
    }
}

pub(super) fn token_info(chain: u32, token: Address) -> Option<(&'static str, u8)> {
    if token == wrapped_eth(chain) {
        return Some(("WETH", 18));
    }
    let usdc = match chain {
        1 => address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"),
        8453 => address!("833589fcd6edb6e08f4c7c32d4f71b54bda02913"),
        11155111 => address!("1c7d4b196cb0c7b01d743fbc6116a902379c7238"),
        84532 => address!("036cbd53842c5426634e7929541ec2318f3dcf7e"),
        _ => return None,
    };
    (token == usdc).then_some(("USDC", 6))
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
