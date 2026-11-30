use alloy::{
    primitives::{Address, B256, U256, address, keccak256, utils::format_ether},
    providers::Provider,
    rpc::types::{
        Log, TransactionRequest,
        simulate::{SimBlock, SimulatePayload},
    },
};
use alloy_provider::DynProvider;

use super::{WalletConnectReview, assets::token_amount};

const MAX_DISPLAYED_EVENTS: usize = 6;
// eth_simulateV1 uses this emitter for synthetic ETH transfer events.
const ETH: Address = address!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");

pub(super) async fn review_simulated_effects(
    provider: &DynProvider,
    tx: &TransactionRequest,
    chain: u32,
    review: &mut WalletConnectReview,
) -> Result<(), String> {
    let payload = SimulatePayload::default()
        .extend(SimBlock::default().call(tx.clone()))
        .with_trace_transfers()
        .with_validation();
    let result = match provider.simulate(&payload).pending().await {
        Ok(blocks) => Some(blocks),
        Err(_) => {
            let from = tx.from.ok_or("Transaction sender is missing")?;
            let latest_nonce = provider.get_transaction_count(from).latest().await.ok();
            if latest_nonce.is_some() && latest_nonce == tx.nonce {
                provider.simulate(&payload).latest().await.ok()
            } else {
                None
            }
        }
    };
    if let Some(blocks) = result
        && let [block] = blocks.as_slice()
        && let [call] = block.calls.as_slice()
    {
        if !call.status {
            return Err("The finalized transaction failed RPC simulation".into());
        }
        append_events(&call.logs, chain, review);
    } else {
        review.fields.push((
            "Simulation".into(),
            "Effect simulation unavailable from the configured RPC".into(),
        ));
    }
    Ok(())
}

fn append_events(logs: &[Log], chain: u32, review: &mut WalletConnectReview) {
    let mut effects = logs.iter().filter_map(|log| describe_event(log, chain));
    for (index, effect) in effects.by_ref().take(MAX_DISPLAYED_EVENTS).enumerate() {
        review
            .fields
            .push((format!("Simulated event {}", index + 1), effect));
    }
    if effects.next().is_some() {
        review
            .fields
            .push(("Simulation".into(), "More events were omitted".into()));
    } else if !review
        .fields
        .iter()
        .any(|(label, _)| label == "Simulated event 1")
    {
        review.fields.push((
            "Simulation".into(),
            "No recognized transfer or approval events".into(),
        ));
    }
}

fn indexed_address(topic: &B256) -> Option<Address> {
    (topic[..12] == [0; 12]).then(|| Address::from_word(*topic))
}

fn describe_event(log: &Log, chain: u32) -> Option<String> {
    let [signature, from, to, token_id @ ..] = log.topics() else {
        return None;
    };
    let from = indexed_address(from)?.to_checksum(None);
    let to = indexed_address(to)?.to_checksum(None);
    let asset = log.address();
    let data = log.data().data.as_ref();
    let transfer = *signature == keccak256("Transfer(address,address,uint256)");
    if !transfer && *signature != keccak256("Approval(address,address,uint256)") {
        if *signature == keccak256("ApprovalForAll(address,address,bool)")
            && token_id.is_empty()
            && let Ok(word) = <[u8; 32]>::try_from(data)
            && word[..31] == [0; 31]
            && word[31] <= 1
        {
            let action = if word[31] == 1 { "granted" } else { "revoked" };
            return Some(format!(
                "Operator access {action}\nOwner: {from}\nOperator: {to}\nContract: {asset}"
            ));
        }
        return None;
    }
    let amount = match token_id {
        [] => {
            let word = <[u8; 32]>::try_from(data).ok()?;
            let amount = U256::from_be_bytes(word);
            if transfer && asset == ETH {
                format!("{} ETH", format_ether(amount))
            } else if !transfer && amount == U256::MAX {
                format!("Unlimited ({asset})")
            } else {
                token_amount(chain, asset, amount)
            }
        }
        [token_id] if data.is_empty() => {
            format!(
                "Token ID {} ({asset})",
                U256::from_be_slice(token_id.as_slice())
            )
        }
        _ => return None,
    };
    let action = if transfer { "Transfer" } else { "Approval" };
    Some(format!("{action}: {amount}\nFrom: {from}\nTo: {to}"))
}

#[cfg(test)]
mod tests {
    use alloy::primitives::LogData;

    use super::*;

    #[test]
    fn walletconnect_simulation_reports_operator_permission_events() {
        let operator = address!("3000000000000000000000000000000000000000");
        let owner = address!("4000000000000000000000000000000000000000");
        let collection = address!("5000000000000000000000000000000000000000");
        let log = Log {
            inner: alloy::primitives::Log {
                address: collection,
                data: LogData::new_unchecked(
                    vec![
                        keccak256("ApprovalForAll(address,address,bool)"),
                        owner.into_word(),
                        operator.into_word(),
                    ],
                    U256::from(1).to_be_bytes::<32>().to_vec().into(),
                ),
            },
            ..Default::default()
        };
        let mut review = WalletConnectReview::default();
        append_events(&[log], 1, &mut review);
        assert_eq!(
            review.fields,
            vec![(
                "Simulated event 1".into(),
                format!(
                    "Operator access granted\nOwner: {owner}\nOperator: {operator}\nContract: {collection}"
                )
            )],
        );
    }
}
