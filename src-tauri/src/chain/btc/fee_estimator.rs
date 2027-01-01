use crate::chain::btc::providers::btc_node::BtcNode;

/// Target confirmation depth (in blocks) for the standard fee tier.
/// When a per-tx `FeeMode` picker (mirror of the Ethereum side) is added,
/// this becomes the target for the "Standard" variant.
pub const STANDARD_FEE_TARGET_BLOCKS: u16 = 2;

/// Floor for the sat/vB fee rate. Mainnet's default min relay fee is 1 sat/vB,
/// so anything below this wouldn't be relayed anyway.
pub const MIN_FEE_RATE_SAT_VB: f64 = 1.0;

/// Fee lookup must follow the exact same route as wallet synchronization.
/// A failing Tor connection must not open an independent clearnet client.
pub async fn estimate_fee_rate(server: &BtcNode) -> Result<f64, String> {
    let rate = server
        .estimate_fee(u32::from(STANDARD_FEE_TARGET_BLOCKS))
        .await?;
    checked_rate(rate)
}

fn checked_rate(rate: f64) -> Result<f64, String> {
    // Electrum reports an unavailable quote as a negative sentinel.
    if !rate.is_finite() || rate <= 0.0 {
        return Err("Invalid Bitcoin fee estimate".into());
    }
    Ok(rate.max(MIN_FEE_RATE_SAT_VB))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_estimates_cannot_turn_into_minimum_fee_quotes() {
        for rate in [-1.0, 0.0, f64::NAN, f64::INFINITY] {
            assert!(checked_rate(rate).is_err());
        }
        assert_eq!(checked_rate(0.5).unwrap(), MIN_FEE_RATE_SAT_VB);
        assert_eq!(checked_rate(3.5).unwrap(), 3.5);
    }
}
