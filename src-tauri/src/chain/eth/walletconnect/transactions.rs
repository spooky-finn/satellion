use alloy::{
    consensus::SignableTransaction,
    primitives::{Address, TxKind, U256, address, utils::format_ether},
    providers::Provider,
    rpc::types::{TransactionInput, TransactionRequest},
    sol,
    sol_types::SolCall,
};
use alloy_provider::DynProvider;
use serde_json::Value;

use super::transaction_review::TransactionPolicy;

const GAS_PRICE_ORACLE: Address = address!("420000000000000000000000000000000000000f");

sol! {
    function getL1Fee(bytes unsignedTransaction) external view returns (uint256);
}

pub(super) fn parse_transaction(
    value: &Value,
    address: Address,
    chain: u32,
) -> Result<TransactionRequest, String> {
    const FIELDS: &[&str] = &[
        "from",
        "to",
        "value",
        "data",
        "input",
        "chainId",
        "gas",
        "gasLimit",
        "gasPrice",
        "maxFeePerGas",
        "maxPriorityFeePerGas",
        "nonce",
        "type",
        "accessList",
    ];
    let mut fields = value
        .as_object()
        .ok_or("Expected a transaction object")?
        .clone();
    if fields.keys().any(|field| !FIELDS.contains(&field.as_str())) {
        return Err("The transaction uses unsupported fields".into());
    }
    if fields.contains_key("gasPrice")
        && (fields.contains_key("maxFeePerGas") || fields.contains_key("maxPriorityFeePerGas"))
    {
        return Err("Use either gasPrice or EIP-1559 fee fields".into());
    }
    if let Some(gas_limit) = fields.remove("gasLimit") {
        if fields.get("gas").is_some_and(|gas| gas != &gas_limit) {
            return Err("The transaction contains conflicting gas limits".into());
        }
        fields.insert("gas".into(), gas_limit);
    }
    let mut tx: TransactionRequest = serde_json::from_value(Value::Object(fields))
        .map_err(|_| "Invalid Ethereum transaction parameters")?;
    if tx.from != Some(address) || tx.chain_id.is_some_and(|id| id != u64::from(chain)) {
        return Err("Transaction sender or network differs from the approved session".into());
    }
    if !matches!(tx.to, Some(TxKind::Call(_))) || tx.transaction_type.is_some_and(|kind| kind != 2)
    {
        return Err("Only EIP-1559 transactions to an existing address are supported".into());
    }
    let input = tx
        .input
        .try_into_unique_input()
        .map_err(|_| "The transaction contains conflicting calldata")?;
    tx.input = TransactionInput::new(input.unwrap_or_default());
    tx.chain_id = Some(u64::from(chain));
    tx.transaction_type = Some(2);
    Ok(tx)
}

pub(super) async fn estimate_transaction(
    provider: &DynProvider,
    mut tx: TransactionRequest,
    policy: TransactionPolicy,
) -> Result<(TransactionRequest, U256), String> {
    let requested_gas = if policy == TransactionPolicy::NativeTransfer {
        // No execution gas is needed for an empty-calldata payment. Keeping
        // this ceiling in the signed envelope also covers later code changes.
        let access_cost = tx.access_list.as_ref().map_or(0, |list| {
            2_400 * list.len() as u64 + 1_900 * list.storage_keys_count() as u64
        });
        let intrinsic = 21_000 + access_cost;
        if tx.gas.is_some_and(|limit| limit < intrinsic) {
            return Err("The requested gas limit is below the intrinsic transfer cost".into());
        }
        tx.gas = Some(intrinsic);
        tx.gas
    } else {
        tx.gas.take()
    };
    let legacy_fee_hint = tx.gas_price.take();
    let from = tx.from.ok_or("Transaction sender is missing")?;
    let (gas, fees, nonce) = tokio::join!(
        provider.estimate_gas(tx.clone()),
        provider.estimate_eip1559_fees(),
        provider.get_transaction_count(from).pending(),
    );
    let gas = gas.map_err(
        |_| "RPC could not simulate the transaction. Check the balance and contract parameters.",
    )?;
    let fees = fees.map_err(|_| "Could not estimate EIP-1559 fees")?;
    let nonce = nonce.map_err(|_| "Could not get the pending nonce for this account")?;
    if tx.nonce.is_some_and(|requested| requested != nonce) {
        return Err("The dApp requested a nonce that does not match the account".into());
    }
    let gas_limit = requested_gas.unwrap_or_else(|| gas.saturating_add(gas / 5));
    if gas_limit < gas {
        return Err("The requested gas limit is below the simulation estimate".into());
    }
    let max_fee = tx
        .max_fee_per_gas
        .or(legacy_fee_hint)
        .unwrap_or(fees.max_fee_per_gas);
    let priority_fee = tx
        .max_priority_fee_per_gas
        .unwrap_or(fees.max_priority_fee_per_gas.min(max_fee));
    if priority_fee > max_fee {
        return Err("The priority fee exceeds the maximum gas price".into());
    }
    tx.gas = Some(gas_limit);
    tx.max_fee_per_gas = Some(max_fee);
    tx.max_priority_fee_per_gas = Some(priority_fee);
    tx.nonce = Some(nonce);
    Ok((tx, U256::from(gas_limit) * U256::from(max_fee)))
}

pub(super) async fn estimate_l1_fee(
    provider: &DynProvider,
    tx: &TransactionRequest,
) -> Option<String> {
    let transaction = tx.clone().build_1559().ok()?;
    let calldata = getL1FeeCall {
        unsignedTransaction: transaction.encoded_for_signing().into(),
    };
    let call = TransactionRequest::default()
        .to(GAS_PRICE_ORACLE)
        .input(TransactionInput::new(calldata.abi_encode().into()));
    let output = provider.call(call).await.ok()?;
    getL1FeeCall::abi_decode_returns_validate(&output)
        .ok()
        .map(format_ether)
}

#[cfg(test)]
mod tests {
    use alloy::{primitives::Bytes, providers::RootProvider};
    use alloy_node_bindings::Anvil;
    use alloy_provider::ext::AnvilApi;

    use super::*;
    use crate::eth::config::EthereumConfig;

    #[test]
    fn mixed_fee_families_are_rejected_before_estimation() {
        use serde_json::json;
        let tx = |fees: Value| {
            let mut body = json!({"from": Address::ZERO, "to": Address::ZERO});
            body.as_object_mut()
                .unwrap()
                .extend(fees.as_object().unwrap().clone());
            parse_transaction(&body, Address::ZERO, 1)
        };
        assert!(tx(json!({"gasPrice": "0x2"})).is_ok());
        assert!(tx(json!({"maxFeePerGas":"0x2", "maxPriorityFeePerGas":"0x1"})).is_ok());
        for field in ["maxFeePerGas", "maxPriorityFeePerGas"] {
            assert!(tx(json!({"gasPrice":"0x2", field: "0x1"})).is_err());
        }
    }

    #[tokio::test]
    async fn walletconnect_plain_transfers_have_only_intrinsic_gas() {
        use alloy::primitives::B256;
        use serde_json::json;
        let anvil = Anvil::new()
            .path(EthereumConfig::default().anvil_bin())
            .chain_id(1)
            .spawn();
        let provider =
            RootProvider::<alloy::network::Ethereum>::new_http(anvil.endpoint_url()).erased();
        provider.anvil_mine(Some(1), None).await.unwrap();
        let accounts = provider.get_accounts().await.unwrap();
        let (sender, recipient) = (accounts[0], accounts[1]);
        for (access_list, expected) in [
            (json!([]), 21_000u64),
            (
                json!([{"address": recipient, "storageKeys": [B256::ZERO]}]),
                25_300u64,
            ),
        ] {
            let mut body =
                json!({"from":sender, "to":recipient, "value":"0x1", "accessList":access_list});
            for supplied in [false, true] {
                if supplied {
                    body["gas"] = json!("0x186a0");
                }
                let tx = parse_transaction(&body, sender, 1).unwrap();
                let (tx, fee) =
                    estimate_transaction(&provider, tx, TransactionPolicy::NativeTransfer)
                        .await
                        .unwrap();
                assert_eq!(tx.gas, Some(expected));
                assert_eq!(
                    fee,
                    U256::from(expected) * U256::from(tx.max_fee_per_gas.unwrap())
                );
            }
            body["gas"] = json!("0x51ff");
            let tx = parse_transaction(&body, sender, 1).unwrap();
            assert!(
                estimate_transaction(&provider, tx, TransactionPolicy::NativeTransfer)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn walletconnect_base_fee_uses_the_gas_price_oracle() {
        let anvil = Anvil::new()
            .path(EthereumConfig::default().anvil_bin())
            .spawn();
        let provider =
            RootProvider::<alloy::network::Ethereum>::new_http(anvil.endpoint_url()).erased();
        let tx = TransactionRequest {
            to: Some(TxKind::Call(Address::ZERO)),
            chain_id: Some(8453),
            gas: Some(21_000),
            max_fee_per_gas: Some(7),
            max_priority_fee_per_gas: Some(1),
            nonce: Some(5),
            ..Default::default()
        };
        assert_eq!(estimate_l1_fee(&provider, &tx).await, None);
        provider
            .anvil_set_code(
                GAS_PRICE_ORACLE,
                Bytes::from_static(&[0x60, 7, 0x60, 0, 0x52, 0x60, 32, 0x60, 0, 0xf3]),
            )
            .await
            .unwrap();
        assert_eq!(
            estimate_l1_fee(&provider, &tx).await.as_deref(),
            Some("0.000000000000000007")
        );
    }
}
