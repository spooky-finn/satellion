use alloy::{
    consensus::TxEip1559,
    primitives::{Address, TxKind, U256, utils::format_ether},
    providers::Provider,
    rpc::types::{TransactionInput, TransactionRequest},
};
use alloy_provider::DynProvider;
use serde_json::Value;

use super::{
    WalletConnectReview, effects,
    policy::MAINNET_ID,
    retry::{PreviousBroadcast, TransactionIntent},
    transaction_review::{self, TransactionPolicy},
    usdt0,
};
use crate::{db::Pool, eth::provider::checked_http_provider};

/// A frozen payment and the exact recovery history shown to the user. Never
/// refresh fees, calldata or nonce in place after native confirmation.
pub(super) struct PreparedTransaction {
    tx: TransactionRequest,
    previous_broadcast: Option<PreviousBroadcast>,
    pub(super) policy: TransactionPolicy,
    pub(super) intent: TransactionIntent,
}

impl PreparedTransaction {
    pub(super) async fn prepare(
        value: &Value,
        url: &str,
        chain: u32,
        address: Address,
        db: &Pool,
        review: &mut WalletConnectReview,
    ) -> Result<Self, String> {
        let tx = parse_transaction(value, address, chain)?;
        let intent = TransactionIntent::new(db, chain, address, &tx)
            .ok_or("Could not identify the prepared transaction")?;
        // Lookup precedes estimation: a previous send may itself have made
        // this request fail (stale nonce, insufficient funds, expired quote).
        let previous_broadcast = intent.previous_broadcast()?;
        let (tx, fee, policy) = prepare_payment(tx, url, chain, address, review)
            .await
            .map_err(|error| match &previous_broadcast {
                Some(previous) => previous.preparation_error(&error),
                None => error,
            })?;
        review.value_eth = Some(format_ether(tx.value.unwrap_or_default()));
        review.fee_eth = Some(format_ether(fee));
        if let Some(previous) = &previous_broadcast {
            previous.review(review);
        }
        Ok(Self {
            tx,
            policy,
            intent,
            previous_broadcast,
        })
    }

    /// Run inside the shared submission queue, after any earlier send has
    /// updated the journal and pending nonce, but before acquiring the signer.
    pub(super) async fn revalidate(
        &self,
        url: &str,
        chain: u32,
        address: Address,
    ) -> Result<(DynProvider, TxEip1559), String> {
        transaction_review::ensure_mainnet(chain, &self.tx)?;
        if self.previous_broadcast != self.intent.previous_broadcast()? {
            return Err("Matching payment history changed. Review a fresh request.".into());
        }
        let provider = checked_http_provider(url, chain).await?;
        let nonce = provider
            .get_transaction_count(address)
            .pending()
            .await
            .map_err(|_| "Could not get the pending nonce for this account")?;
        if self.tx.nonce != Some(nonce) {
            return Err("The account nonce changed. Review a fresh transaction request.".into());
        }
        let tx = self
            .tx
            .clone()
            .build_1559()
            .map_err(|_| "Could not build the approved Ethereum transaction")?;
        match self.policy {
            TransactionPolicy::NativeTransfer => {
                let TxKind::Call(recipient) = tx.to else {
                    return Err("The ETH transfer requires a recipient".into());
                };
                transaction_review::ensure_plain_recipient(&provider, recipient).await?;
            }
            TransactionPolicy::Allowance {
                token,
                spender,
                current,
            } if transaction_review::read_allowance(&provider, token, address, spender).await?
                != current =>
            {
                return Err("The allowance changed. Review a fresh request.".into());
            }
            TransactionPolicy::Usdt0Bridge => usdt0::recheck_send(&provider, &self.tx).await?,
            TransactionPolicy::UnverifiedRelay => {
                return Err("Relay settlement is unverifiable".into());
            }
            _ => {}
        }
        Ok((provider, tx))
    }
}

fn parse_transaction(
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
    transaction_review::ensure_mainnet(chain, &tx)?;
    if tx.from != Some(address) {
        return Err("Transaction sender differs from the approved session".into());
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
    tx.chain_id = Some(u64::from(MAINNET_ID));
    tx.transaction_type = Some(2);
    Ok(tx)
}

async fn prepare_payment(
    tx: TransactionRequest,
    url: &str,
    chain: u32,
    address: Address,
    review: &mut WalletConnectReview,
) -> Result<(TransactionRequest, U256, TransactionPolicy), String> {
    let provider = checked_http_provider(url, chain).await?;
    let policy =
        transaction_review::review_transaction(&provider, &tx, review, chain, address).await?;
    if policy == TransactionPolicy::UnverifiedRelay {
        return Err("Relay deposits require independently verified destination terms".into());
    }
    let (tx, fee) = estimate_transaction(&provider, tx, policy).await?;
    if policy == TransactionPolicy::Usdt0Bridge {
        effects::review_simulated_effects(&provider, &tx, chain, review).await?;
    }
    Ok((tx, fee, policy))
}

async fn estimate_transaction(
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
    let nonce = nonce.map_err(|_| "Could not get the pending nonce for this account")?;
    if tx.nonce.is_some_and(|requested| requested != nonce) {
        return Err("The dApp requested a nonce that does not match the account".into());
    }
    let gas = gas.map_err(|error| {
        if policy == TransactionPolicy::Usdt0Bridge
            && let Some(message) = usdt0::stale_fee_message(&error)
        {
            return message;
        }
        "RPC could not simulate the transaction. Check the balance and contract parameters.".into()
    })?;
    let fees = fees.map_err(|_| "Could not estimate EIP-1559 fees")?;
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

#[cfg(test)]
mod tests {
    use alloy::providers::RootProvider;
    use alloy_node_bindings::Anvil;
    use alloy_provider::ext::AnvilApi;

    use super::*;
    use crate::sys::paths;

    #[test]
    fn rejects_sender_chain_and_calldata_mismatches() {
        use serde_json::json;
        let mut tx = json!({"from": Address::ZERO, "to": Address::repeat_byte(1), "chainId": "0x1", "data": "0xab"});
        let parsed = parse_transaction(&tx, Address::ZERO, MAINNET_ID).unwrap();
        assert_eq!(parsed.input.input().unwrap().as_ref(), &[0xab]);
        assert!(parse_transaction(&tx, Address::repeat_byte(1), MAINNET_ID).is_err());
        assert!(parse_transaction(&tx, Address::ZERO, 8453).is_err());

        tx["input"] = json!("0xcd");
        assert!(parse_transaction(&tx, Address::ZERO, MAINNET_ID).is_err());

        tx.as_object_mut().unwrap().remove("input");
        tx["authorizationList"] = json!([]);
        assert!(parse_transaction(&tx, Address::ZERO, MAINNET_ID).is_err());
    }

    #[test]
    fn rejects_non_mainnet_sessions_even_with_matching_or_omitted_chain_id() {
        use serde_json::json;
        for chain in [8453, 84532, 11155111] {
            let mut tx = json!({"from": Address::ZERO, "to": Address::repeat_byte(1)});
            assert!(parse_transaction(&tx, Address::ZERO, chain).is_err());
            tx["chainId"] = json!(format!("{chain:#x}"));
            assert!(parse_transaction(&tx, Address::ZERO, chain).is_err());
            assert!(parse_transaction(&tx, Address::ZERO, MAINNET_ID).is_err());
        }
    }

    #[test]
    fn mixed_fee_families_are_rejected_before_estimation() {
        use serde_json::json;
        let tx = |fees: Value| {
            let mut body = json!({"from": Address::ZERO, "to": Address::ZERO});
            body.as_object_mut()
                .unwrap()
                .extend(fees.as_object().unwrap().clone());
            parse_transaction(&body, Address::ZERO, MAINNET_ID)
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
            .path(paths::anvil_bin())
            .chain_id(u64::from(MAINNET_ID))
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
                let tx = parse_transaction(&body, sender, MAINNET_ID).unwrap();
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
            let tx = parse_transaction(&body, sender, MAINNET_ID).unwrap();
            assert!(
                estimate_transaction(&provider, tx, TransactionPolicy::NativeTransfer)
                    .await
                    .is_err()
            );
        }
    }
}
