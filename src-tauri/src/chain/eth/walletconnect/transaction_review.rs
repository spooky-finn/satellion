use alloy::{
    primitives::{Address, TxKind, U256, hex, keccak256},
    providers::Provider,
    rpc::types::TransactionRequest,
    sol,
    sol_types::SolCall,
};
use alloy_provider::DynProvider;

use super::{
    WalletConnectReview,
    across::validate_deposit,
    assets::{token_amount, token_info},
    relay_bridge,
};

sol! {
    function approve(address spender, uint256 value);
    function transfer(address recipient, uint256 value);
}

/// Whether approval needs a simulation of the finalized transaction.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum EffectReview {
    Decoded,
    Simulate,
}

pub(super) async fn review_transaction(
    provider: &DynProvider,
    tx: &TransactionRequest,
    review: &mut WalletConnectReview,
    chain: u32,
    address: Address,
) -> Result<EffectReview, String> {
    let Some(TxKind::Call(target)) = tx.to else {
        return Err("The transaction requires a recipient".into());
    };
    let input = tx.input.input().expect("normalized calldata");
    let value = tx.value.unwrap_or_default();
    review.target = Some(target.to_checksum(None));
    if let Some(deposit) = validate_deposit(chain, target, input, value, address)? {
        review.title = "Bridge via Across".into();
        review.fields.extend(deposit.review_fields());
        review.fields.extend(deposit.deadline_field(target).await);
        return Ok(EffectReview::Decoded);
    }
    if relay_bridge::review_deposit(review, chain, target, input, value, address).await? {
        return Ok(EffectReview::Simulate);
    }
    if token_info(chain, target).is_some()
        && review_known_token_call(review, chain, target, input, value)?
    {
        return Ok(EffectReview::Decoded);
    }

    let code = provider
        .get_code_at(target)
        .pending()
        .await
        .map_err(|_| "Could not check recipient code in pending network state")?;
    if code.is_empty() {
        if !input.is_empty() {
            return Err(
                "The transaction includes calldata but the destination has no deployed code".into(),
            );
        }
        review.title = "Send ETH".into();
        return Ok(EffectReview::Decoded);
    }

    review_unrecognized_call(review, input);
    Ok(EffectReview::Simulate)
}

fn decode_canonical<C: SolCall>(input: &[u8]) -> Option<C> {
    let call = C::abi_decode_validate(input).ok()?;
    (call.abi_encode() == input).then_some(call)
}

fn review_known_token_call(
    review: &mut WalletConnectReview,
    chain: u32,
    target: Address,
    input: &[u8],
    eth_value: U256,
) -> Result<bool, String> {
    match input.get(..4) {
        Some(selector)
            if selector == approveCall::SELECTOR || selector == transferCall::SELECTOR => {}
        _ => return Ok(false),
    }
    if !eth_value.is_zero() {
        return Err("This ERC-20 call cannot include an ETH payment".into());
    }
    if input.starts_with(&approveCall::SELECTOR) {
        let call = decode_canonical::<approveCall>(input)
            .ok_or("Invalid or noncanonical approval calldata")?;
        review.title = "Approve ERC-20 allowance".into();
        review.spender = Some(call.spender.to_checksum(None));
        review.allowance = Some(if call.value == U256::MAX {
            "Unlimited".into()
        } else {
            token_amount(chain, target, call.value)
        });
    } else {
        let call = decode_canonical::<transferCall>(input)
            .ok_or("Invalid or noncanonical transfer calldata")?;
        review.title = "Transfer ERC-20 token".into();
        review.fields.extend([
            ("Recipient".into(), call.recipient.to_checksum(None)),
            ("Amount".into(), token_amount(chain, target, call.value)),
        ]);
    }
    Ok(true)
}

fn review_unrecognized_call(review: &mut WalletConnectReview, input: &[u8]) {
    review.title = "Review unrecognized contract call".into();
    review.warn("Token movements and permission changes can differ from the preview. Contracts can omit or forge events.");
    // ERC-20 and ERC-721 share approve(address,uint256). The calldata alone
    // establishes neither the standard nor the effects of an unknown contract.
    if input.starts_with(&approveCall::SELECTOR)
        && let Some(call) = decode_canonical::<approveCall>(input)
    {
        review.fields.extend([
            (
                "Possible spender or operator".into(),
                call.spender.to_checksum(None),
            ),
            ("Raw amount or token ID".into(), call.value.to_string()),
        ]);
    }
    if let Some(selector) = input.get(..4) {
        review
            .fields
            .push(("Function selector".into(), hex::encode_prefixed(selector)));
    }
    review
        .fields
        .push(("Calldata size".into(), format!("{} bytes", input.len())));
    review
        .fields
        .push(("Calldata Keccak-256".into(), keccak256(input).to_string()));
    if !input.is_empty() {
        review.details = Some(hex::encode_prefixed(input));
    }
}

#[cfg(test)]
mod tests {
    use alloy::{
        primitives::{Bytes, address},
        providers::RootProvider,
        rpc::types::TransactionInput,
    };
    use alloy_node_bindings::Anvil;
    use alloy_provider::ext::AnvilApi;

    use super::*;
    use crate::eth::config::EthereumConfig;

    #[tokio::test]
    async fn pending_deployment_receives_contract_review() {
        let anvil = Anvil::new()
            .path(EthereumConfig::default().anvil_bin())
            .spawn();
        let provider =
            RootProvider::<alloy::network::Ethereum>::new_http(anvil.endpoint_url()).erased();
        let sender = provider.get_accounts().await.unwrap()[0];
        provider.anvil_set_auto_mine(false).await.unwrap();
        // The fixture deploys a contract with one STOP instruction.
        let _deployment = provider
            .send_transaction(
                TransactionRequest::default()
                    .from(sender)
                    .gas_limit(100_000)
                    .input(TransactionInput::new(Bytes::from_static(&[
                        0x60, 1, 0x60, 0, 0xf3,
                    ]))),
            )
            .await
            .unwrap();
        let target = sender.create(0);
        assert!(
            provider
                .get_code_at(target)
                .latest()
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            !provider
                .get_code_at(target)
                .pending()
                .await
                .unwrap()
                .is_empty()
        );
        let tx = TransactionRequest::default()
            .to(target)
            .input(TransactionInput::new(Bytes::new()));
        let mut review = WalletConnectReview::default();
        let policy = review_transaction(&provider, &tx, &mut review, 1, sender)
            .await
            .unwrap();
        review.warning = None;
        assert_eq!(policy, EffectReview::Simulate);
        assert_eq!(review.title, "Review unrecognized contract call");
    }

    #[tokio::test]
    async fn walletconnect_reviews_relay_quote_deposits() {
        let sender = address!("03508bb71268bba25ecacc8f620e01866650532c");
        let depository = address!("4cd00e387622c35bddb9b4c962c136462338bc31");
        let provider = RootProvider::<alloy::network::Ethereum>::new_http(
            "http://127.0.0.1:1".parse().unwrap(),
        )
        .erased();

        // Steps returned by Relay for Ethereum ETH and Base USDC bridge quotes.
        let native = alloy::primitives::hex!(
            "49290c1c00000000000000000000000003508bb71268bba25ecacc8f620e01866650532ca99ad1bd3306fde8bdf91cd77b0b89041fb977e45ea7e45311e3b4c1f0fe1702"
        );
        let token = alloy::primitives::hex!(
            "e801795200000000000000000000000003508bb71268bba25ecacc8f620e01866650532c000000000000000000000000833589fcd6edb6e08f4c7c32d4f71b54bda029130000000000000000000000000000000000000000000000000000000000989680262698673137480699cee38480798d130db861fcbcf53f2927f5427059fe6430"
        );
        for (chain, calldata, value, amount, order) in [
            (
                1,
                &native[..],
                U256::from(10_000_000_000_000_000u64),
                "0.010000000000000000 ETH",
                "0xa99ad1bd3306fde8bdf91cd77b0b89041fb977e45ea7e45311e3b4c1f0fe1702",
            ),
            (
                8453,
                &token[..],
                U256::ZERO,
                "10.000000 USDC (0x833589fCD6eDb6E08f4c7C32D4f71b54bdA02913)",
                "0x262698673137480699cee38480798d130db861fcbcf53f2927f5427059fe6430",
            ),
        ] {
            let tx = TransactionRequest::default()
                .to(depository)
                .value(value)
                .input(TransactionInput::new(Bytes::copy_from_slice(calldata)));
            let mut review = WalletConnectReview::default();
            review_transaction(&provider, &tx, &mut review, chain, sender)
                .await
                .unwrap();
            assert_eq!(review.title, "Deposit into Relay");
            assert!(
                review
                    .fields
                    .contains(&("Deposit amount".into(), amount.into()))
            );
            assert!(
                review
                    .fields
                    .contains(&("Relay order ID".into(), order.into()))
            );
            assert!(review.warning.as_deref().unwrap().contains("destination"));
        }
    }

    #[tokio::test]
    async fn walletconnect_reviews_unknown_approval_without_assuming_token_standard() {
        let address = address!("1000000000000000000000000000000000000000");
        let target = address!("2000000000000000000000000000000000000000");
        let call = approveCall {
            spender: address,
            value: U256::from(7),
        };
        let tx = TransactionRequest::default()
            .to(target)
            .input(TransactionInput::new(call.abi_encode().into()));
        let anvil = Anvil::new()
            .path(EthereumConfig::default().anvil_bin())
            .spawn();
        let provider =
            RootProvider::<alloy::network::Ethereum>::new_http(anvil.endpoint_url()).erased();
        provider
            .anvil_set_code(target, Bytes::from_static(&[0]))
            .await
            .unwrap();
        let mut review = WalletConnectReview::default();
        review_transaction(&provider, &tx, &mut review, 1, address)
            .await
            .unwrap();
        assert_eq!(review.title, "Review unrecognized contract call");
        assert!(
            review
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("can differ from the preview"))
        );
        assert!(review.spender.is_none());
        assert!(review.allowance.is_none());
        assert!(review.fields.contains(&(
            "Possible spender or operator".into(),
            "0x1000000000000000000000000000000000000000".into()
        )));
        assert!(
            review
                .fields
                .contains(&("Raw amount or token ID".into(), "7".into()))
        );
        assert!(
            review
                .fields
                .contains(&("Function selector".into(), "0x095ea7b3".into()))
        );
    }

    #[tokio::test]
    async fn walletconnect_reviews_known_token_transfer_with_recipient_and_amount() {
        let sender = address!("1000000000000000000000000000000000000000");
        let recipient = address!("2000000000000000000000000000000000000000");
        let token = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let mut calldata = vec![0xa9, 0x05, 0x9c, 0xbb];
        calldata.extend([0; 12]);
        calldata.extend(recipient.as_slice());
        calldata.extend(U256::from(1_234_567).to_be_bytes::<32>());

        let tx = TransactionRequest::default()
            .to(token)
            .input(TransactionInput::new(calldata.clone().into()));
        let provider = RootProvider::<alloy::network::Ethereum>::new_http(
            "http://127.0.0.1:1".parse().unwrap(),
        )
        .erased();
        let mut review = WalletConnectReview::default();
        review_transaction(&provider, &tx, &mut review, 1, sender)
            .await
            .unwrap();
        assert_eq!(review.title, "Transfer ERC-20 token");
        assert!(review.warning.is_none());
        assert!(
            review
                .fields
                .contains(&("Recipient".into(), recipient.to_string()))
        );
        assert!(review.fields.contains(&(
            "Amount".into(),
            "1.234567 USDC (0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48)".into(),
        )));

        calldata.push(0);
        let malformed = tx.input(TransactionInput::new(calldata.into()));
        assert!(
            review_transaction(&provider, &malformed, &mut review, 1, sender)
                .await
                .is_err_and(|error| error.contains("transfer calldata"))
        );
    }
}
