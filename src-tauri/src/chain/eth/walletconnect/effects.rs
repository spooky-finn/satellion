use alloy::{
    primitives::{Address, B256, U256, keccak256, utils::format_ether},
    providers::Provider,
    rpc::types::{
        Log, TransactionRequest,
        simulate::{SimBlock, SimulatePayload},
    },
    transports::TransportError,
};
use alloy_provider::DynProvider;

use super::{
    WalletConnectReview,
    assets::{allowance_amount, token_amount},
    transaction_review::ensure_mainnet,
};
use crate::eth::constants::ETH;

const MAX_DISPLAYED_EVENTS: usize = 6;

pub(super) async fn review_simulated_effects(
    provider: &DynProvider,
    tx: &TransactionRequest,
    chain: u32,
    review: &mut WalletConnectReview,
) -> Result<(), String> {
    ensure_mainnet(chain, tx)?;
    let payload = SimulatePayload::default()
        .extend(SimBlock::default().call(tx.clone()))
        .with_trace_transfers()
        .with_validation();
    let pending = provider.simulate(&payload).pending().await;
    let use_latest = pending.as_ref().is_err_and(pending_unsupported);
    let result = if use_latest {
        let from = tx.from.ok_or("Transaction sender is missing")?;
        let latest_nonce = provider.get_transaction_count(from).latest().await.ok();
        if latest_nonce.is_none() || latest_nonce != tx.nonce {
            unavailable(
                review,
                "Pending simulation unsupported; latest nonce differs or is unavailable",
            );
            return Ok(());
        }
        provider.simulate(&payload).latest().await
    } else {
        pending
    };
    match result {
        Ok(blocks) => {
            let [block] = blocks.as_slice() else {
                return Err("RPC returned an incomplete transaction simulation".into());
            };
            let [call] = block.calls.as_slice() else {
                return Err("RPC returned an incomplete transaction simulation".into());
            };
            if !call.status || call.error.is_some() {
                return Err("The finalized transaction failed RPC simulation".into());
            }
            if use_latest {
                review.fields.push((
                    "Simulation state".into(),
                    "Latest confirmed block; pending state was unavailable".into(),
                ));
            }
            append_events(&call.logs, chain, review);
            Ok(())
        }
        Err(error)
            if error.is_transport_error()
                || error.is_unsupported_feature()
                || error
                    .as_error_resp()
                    .is_some_and(|e| matches!(e.code, -32601 | -32004 | 429)) =>
        {
            unavailable(
                review,
                "Effect simulation unavailable from the configured RPC",
            );
            Ok(())
        }
        Err(_) => Err("The RPC rejected the finalized transaction simulation".into()),
    }
}

fn pending_unsupported(error: &TransportError) -> bool {
    error.as_error_resp().is_some_and(|e| {
        // Only retry an explicit block-tag capability error. Generic -32000 /
        // -32602 errors may instead describe a rejection of the transaction.
        matches!(e.code, -32602 | -32000 | -32603)
            && matches!(
                e.message.to_ascii_lowercase().trim(),
                "pending block is not supported"
                    | "pending block not supported"
                    | "pending block tag is not supported"
                    | "pending block tag not supported"
                    | "pending is not supported"
                    | "pending block not found"
            )
    })
}

fn unavailable(review: &mut WalletConnectReview, detail: &str) {
    review.fields.push(("Simulation".into(), detail.into()));
}

/// Logs are contract-reported events, not verified balance or allowance
/// changes.
fn append_events(logs: &[Log], chain: u32, review: &mut WalletConnectReview) {
    let effects = logs.iter().filter_map(|log| describe_event(log, chain));
    let mut displayed = 0;
    for effect in effects {
        if displayed == MAX_DISPLAYED_EVENTS {
            review
                .fields
                .push(("Simulation".into(), "More events were omitted".into()));
            return;
        }
        displayed += 1;
        review
            .fields
            .push((format!("Simulated event {displayed}"), effect));
    }
    if displayed == 0 {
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
    // eth_simulateV1 reserves this emitter for synthetic native transfers.
    if asset == ETH.address && (!transfer || !token_id.is_empty()) {
        return None;
    }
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
    // ERC-20 and ERC-721 share the signatures, but only the latter indexes
    // the third argument. An indexed token ID is never a decimal allowance.
    let amount = match token_id {
        [] => {
            let word = <[u8; 32]>::try_from(data).ok()?;
            let amount = U256::from_be_bytes(word);
            if asset == ETH.address {
                format!("{} ETH", format_ether(amount))
            } else if !transfer {
                allowance_amount(chain, asset, amount)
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
    Some(if transfer {
        format!("Transfer: {amount}\nFrom: {from}\nTo: {to}")
    } else {
        format!("Approval: {amount}\nOwner: {from}\nSpender: {to}")
    })
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{LogData, address};

    use super::{super::policy::MAINNET_ID, *};

    #[tokio::test]
    async fn simulation_rejection_cannot_degrade_to_unavailable() {
        use alloy::{providers::ProviderBuilder, transports::mock::Asserter};
        let replies = Asserter::new();
        replies.push_failure_msg("insufficient funds for gas * price + value");
        let provider = ProviderBuilder::default()
            .connect_mocked_client(replies)
            .erased();
        let tx = TransactionRequest {
            from: Some(Address::ZERO),
            nonce: Some(0),
            ..Default::default()
        };
        assert!(
            review_simulated_effects(
                &provider,
                &tx,
                MAINNET_ID,
                &mut WalletConnectReview::default()
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn simulation_distinguishes_capability_errors_fallback_and_reverts() {
        use alloy::{
            providers::ProviderBuilder,
            rpc::types::{
                Block,
                simulate::{SimCallResult, SimulatedBlock},
            },
            transports::mock::Asserter,
        };
        let tx = TransactionRequest {
            from: Some(Address::ZERO),
            nonce: Some(0),
            ..Default::default()
        };
        for (unsupported, pending_block, status) in [
            (true, false, true),
            (true, true, true),
            (false, true, true),
            (false, true, false),
            (false, false, false),
        ] {
            let replies = Asserter::new();
            if pending_block {
                replies.push_failure_msg("pending block is not supported");
                replies.push_success(&"0x0");
            }
            if unsupported {
                replies.push_failure(
                    serde_json::from_value(
                        serde_json::json!({"code":-32601, "message":"method not found"}),
                    )
                    .unwrap(),
                );
            } else {
                let block: SimulatedBlock<Block> = SimulatedBlock {
                    inner: Block::default(),
                    calls: vec![SimCallResult {
                        status,
                        ..Default::default()
                    }],
                };
                replies.push_success(&[block]);
            }
            let provider = ProviderBuilder::default()
                .connect_mocked_client(replies.clone())
                .erased();
            let mut review = WalletConnectReview::default();
            let res = review_simulated_effects(&provider, &tx, MAINNET_ID, &mut review).await;
            assert_eq!(res.is_ok(), unsupported || status, "{res:?}");
            assert_eq!(
                review
                    .fields
                    .iter()
                    .any(|(_, v)| v.contains("unavailable from")),
                unsupported
            );
            assert_eq!(
                review.fields.iter().any(|(k, _)| k == "Simulation state"),
                pending_block && !unsupported && status
            );
            assert!(replies.read_q().is_empty());
        }
    }

    #[test]
    fn simulated_approvals_are_not_transfers_or_native_payments() {
        let owner = address!("1000000000000000000000000000000000000000");
        let spender = address!("2000000000000000000000000000000000000000");
        let log = |asset, signature: &str, amount: U256| Log {
            inner: alloy::primitives::Log {
                address: asset,
                data: LogData::new_unchecked(
                    vec![keccak256(signature), owner.into_word(), spender.into_word()],
                    amount.to_be_bytes::<32>().to_vec().into(),
                ),
            },
            ..Default::default()
        };
        let approval = "Approval(address,address,uint256)";
        let token = crate::eth::constants::USDC.address;
        assert_eq!(
            describe_event(&log(token, approval, U256::MAX), MAINNET_ID),
            Some(format!(
                "Approval: Unlimited USDC ({token})\nOwner: {owner}\nSpender: {spender}"
            ))
        );
        assert_eq!(
            describe_event(&log(ETH.address, approval, U256::MAX), MAINNET_ID),
            None
        );
        let transfer = log(ETH.address, "Transfer(address,address,uint256)", U256::ONE);
        assert_eq!(
            describe_event(&transfer, MAINNET_ID),
            Some(format!(
                "Transfer: 0.000000000000000001 ETH\nFrom: {owner}\nTo: {spender}"
            ))
        );
    }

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
        append_events(&[log], MAINNET_ID, &mut review);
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
