use alloy::{
    primitives::{Address, I256, U256, utils::format_units},
    sol,
};
use alloy_provider::DynProvider;

sol!(
    #[sol(rpc)]
    ChainlinkPriceFeed,
    "src/chain/eth/abi/chainlink.json"
);

#[derive(Clone)]
pub struct PriceFeed {
    provider: DynProvider,
}

impl PriceFeed {
    pub fn new(provider: DynProvider) -> Self {
        Self { provider }
    }

    pub async fn get_price(&self, contract_address: Address) -> Result<String, String> {
        let contract = ChainlinkPriceFeed::ChainlinkPriceFeedInstance::new(
            contract_address,
            self.provider.clone(),
        );

        let decimals = contract
            .decimals()
            .call()
            .await
            .map_err(|_| "Price scale unavailable")?;
        let round = contract
            .latestRoundData()
            .call()
            .await
            .map_err(|_| "Price unavailable")?;
        if round.roundId.is_zero() || round.answeredInRound < round.roundId {
            return Err("Incomplete price round".into());
        }
        checked_quote(round.answer, decimals, round.updatedAt, crate::utils::now())
    }
}

// BTC/USD and ETH/USD are fixed mainnet feeds. Reject old or incompatible
// observations instead of inferring a scale from a token or the UI.
fn checked_quote(answer: I256, decimals: u8, updated: U256, now: u64) -> Result<String, String> {
    const MAX_AGE_SECONDS: u64 = 3600;
    let updated = u64::try_from(updated).map_err(|_| "Invalid price timestamp")?;
    if decimals != 8
        || answer <= I256::ZERO
        || updated == 0
        || updated > now
        || now - updated > MAX_AGE_SECONDS
    {
        return Err("Fiat quote unavailable or stale".into());
    }
    format_units(answer.into_raw(), decimals).map_err(|_| "Invalid fiat quote".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fiat_requires_a_fresh_positive_round_with_the_expected_scale() {
        let price = I256::try_from(150_000_000).unwrap();
        assert_eq!(
            checked_quote(price, 8, U256::from(400), 4000).unwrap(),
            "1.50000000"
        );
        for updated in [0, 399, 4001] {
            assert!(checked_quote(price, 8, U256::from(updated), 4000).is_err());
        }
        assert!(checked_quote(price, 6, U256::from(400), 4000).is_err());
        for invalid in [I256::ZERO, -price] {
            assert!(checked_quote(invalid, 8, U256::from(400), 4000).is_err());
        }
    }
}
