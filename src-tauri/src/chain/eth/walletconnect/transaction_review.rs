use alloy::{
    primitives::{Address, TxKind, U256},
    providers::Provider,
    rpc::types::TransactionRequest,
    sol,
    sol_types::SolCall,
};
use alloy_provider::DynProvider;

use super::{
    WalletConnectReview,
    assets::{allowance_amount, token_amount, token_info},
    policy::MAINNET_ID,
    relay_bridge, usdt0,
};
use crate::eth::{constants::USDT, erc20_retriver::new_contract_api};

sol! {
    function approve(address spender, uint256 value);
    function transfer(address recipient, uint256 value);
}

/// Determines the gas limit, simulation and pre-sign checks for a reviewed
/// call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransactionPolicy {
    NativeTransfer,
    Decoded,
    Allowance {
        token: Address,
        spender: Address,
        current: U256,
    },
    /// Relay calldata does not describe settlement. Show origin-chain events
    /// only.
    UnverifiedRelay,
    Usdt0Bridge,
}

pub(super) fn ensure_mainnet(chain: u32, tx: &TransactionRequest) -> Result<(), String> {
    if chain != MAINNET_ID || tx.chain_id.is_some_and(|id| id != u64::from(MAINNET_ID)) {
        return Err("WalletConnect transactions require Ethereum mainnet".into());
    }
    Ok(())
}

pub(super) async fn review_transaction(
    provider: &DynProvider,
    tx: &TransactionRequest,
    review: &mut WalletConnectReview,
    chain: u32,
    address: Address,
) -> Result<TransactionPolicy, String> {
    ensure_mainnet(chain, tx)?;
    let Some(TxKind::Call(target)) = tx.to else {
        return Err("The transaction requires a recipient".into());
    };
    let input = tx.input.input().expect("normalized calldata");
    let value = tx.value.unwrap_or_default();
    review.target = Some(target.to_checksum(None));

    if relay_bridge::review_deposit(review, chain, target, input, value, address).await? {
        return Ok(TransactionPolicy::UnverifiedRelay);
    }
    if usdt0::review_send(review, chain, target, input, value, address)? {
        return Ok(TransactionPolicy::Usdt0Bridge);
    }
    if token_info(chain, target).is_some() {
        return review_known_token_call(provider, address, review, chain, target, input, value)
            .await;
    }

    if !input.is_empty() {
        return Err(
            "Only supported token and bridge contract calls are allowed on this network".into(),
        );
    }
    ensure_plain_recipient(provider, target).await?;
    review.title = "Send ETH".into();
    Ok(TransactionPolicy::NativeTransfer)
}

/// Checked at review and again before signing: the pending state can change
/// while the native prompt is open.
pub(super) async fn ensure_plain_recipient(
    provider: &DynProvider,
    target: Address,
) -> Result<(), String> {
    // Precompiles can execute without account bytecode. Exclude the entire
    // low system-address range from the plain-transfer path.
    if target.as_slice()[..18] == [0; 18] {
        return Err("A system address cannot receive a plain WalletConnect ETH transfer".into());
    }
    let code = provider
        .get_code_at(target)
        .pending()
        .await
        .map_err(|_| "Could not check recipient code in pending network state")?;
    if !code.is_empty() {
        return Err("The ETH recipient has contract code. The transfer was blocked.".into());
    }
    Ok(())
}

/// ABI validation alone can accept trailing bytes or alternative offsets.
/// Protocol-specific attribution suffixes must be checked and removed first.
pub(super) fn decode_canonical<C: SolCall>(input: &[u8]) -> Option<C> {
    let call = C::abi_decode_validate(input).ok()?;
    (call.abi_encode() == input).then_some(call)
}

// The sole supported spender consumes USDT for the supported HyperEVM route.
// Limit outstanding authority across sessions and never layer a second grant
// over an existing one. A zero reset must remain available to any spender.
const MAX_USDT_ALLOWANCE: u64 = 1_000 * 1_000_000;

fn check_allowance(token: Address, spender: Address, value: U256) -> Result<(), String> {
    if !value.is_zero()
        && (token != USDT.address
            || spender != usdt0::ETHEREUM_ADAPTER
            || value > U256::from(MAX_USDT_ALLOWANCE))
    {
        return Err("Only USDT allowances up to 1,000 USDT for the USDT0 adapter or zero revocations are supported".into());
    }
    Ok(())
}

pub(super) async fn read_allowance(
    provider: &DynProvider,
    token: Address,
    owner: Address,
    spender: Address,
) -> Result<U256, String> {
    new_contract_api(provider.clone(), token)
        .allowance(owner, spender)
        .block(alloy::eips::BlockId::pending())
        .call()
        .await
        .map_err(|_| "Cannot verify the current ERC-20 allowance".into())
}

async fn review_known_token_call(
    provider: &DynProvider,
    owner: Address,
    review: &mut WalletConnectReview,
    chain: u32,
    target: Address,
    input: &[u8],
    eth_value: U256,
) -> Result<TransactionPolicy, String> {
    if !eth_value.is_zero() {
        return Err("This ERC-20 call cannot include an ETH payment".into());
    }
    if input.starts_with(&approveCall::SELECTOR) {
        let call = decode_canonical::<approveCall>(input)
            .ok_or("Invalid or noncanonical approval calldata")?;
        check_allowance(target, call.spender, call.value)?;
        let current = read_allowance(provider, target, owner, call.spender).await?;
        if !call.value.is_zero() && !current.is_zero() {
            return Err("Revoke the existing allowance and confirm it is cleared before approving a new one".into());
        }
        review.title = if call.value.is_zero() {
            "Revoke ERC-20 allowance"
        } else {
            "Approve USDT0 allowance"
        }
        .into();
        review.fields.push((
            "Current allowance".into(),
            allowance_amount(chain, target, current),
        ));
        review.spender = Some(call.spender.to_checksum(None));
        review.allowance = Some(allowance_amount(chain, target, call.value));
        return Ok(TransactionPolicy::Allowance {
            token: target,
            spender: call.spender,
            current,
        });
    } else if input.starts_with(&transferCall::SELECTOR) {
        let call = decode_canonical::<transferCall>(input)
            .ok_or("Invalid or noncanonical transfer calldata")?;
        review.title = "Transfer ERC-20 token".into();
        review.fields.extend([
            ("Recipient".into(), call.recipient.to_checksum(None)),
            ("Amount".into(), token_amount(chain, target, call.value)),
        ]);
    } else {
        return Err("Only ERC-20 transfer and approve contract calls are supported".into());
    }
    Ok(TransactionPolicy::Decoded)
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
    use crate::sys::paths;

    #[tokio::test]
    async fn denies_native_transfer_to_pending_deployment() {
        let anvil = Anvil::new().path(paths::anvil_bin()).spawn();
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
        assert!(
            review_transaction(&provider, &tx, &mut review, MAINNET_ID, sender)
                .await
                .is_err_and(|error| error.contains("recipient has contract code"))
        );
    }

    #[tokio::test]
    async fn walletconnect_reviews_relay_quote_deposits() {
        let sender = address!("03508bb71268bba25ecacc8f620e01866650532c");
        let depository = address!("4cd00e387622c35bddb9b4c962c136462338bc31");
        let provider = RootProvider::<alloy::network::Ethereum>::new_http(
            "http://127.0.0.1:1".parse().unwrap(),
        )
        .erased();

        // Relay deposit calldata for ETH and mainnet USDC.
        let native = alloy::primitives::hex!(
            "49290c1c00000000000000000000000003508bb71268bba25ecacc8f620e01866650532ca99ad1bd3306fde8bdf91cd77b0b89041fb977e45ea7e45311e3b4c1f0fe1702"
        );
        let token = alloy::primitives::hex!(
            "e801795200000000000000000000000003508bb71268bba25ecacc8f620e01866650532c000000000000000000000000a0b86991c6218b36c1d19d4a2e9eb0ce3606eb480000000000000000000000000000000000000000000000000000000000989680262698673137480699cee38480798d130db861fcbcf53f2927f5427059fe6430"
        );
        for (calldata, value, amount, order) in [
            (
                &native[..],
                U256::from(10_000_000_000_000_000u64),
                "0.010000000000000000 ETH",
                "0xa99ad1bd3306fde8bdf91cd77b0b89041fb977e45ea7e45311e3b4c1f0fe1702",
            ),
            (
                &token[..],
                U256::ZERO,
                "10.000000 USDC (0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48)",
                "0x262698673137480699cee38480798d130db861fcbcf53f2927f5427059fe6430",
            ),
        ] {
            let tx = TransactionRequest::default()
                .to(depository)
                .value(value)
                .input(TransactionInput::new(Bytes::copy_from_slice(calldata)));
            let mut review = WalletConnectReview::default();
            let policy = review_transaction(&provider, &tx, &mut review, MAINNET_ID, sender)
                .await
                .unwrap();
            assert_eq!(policy, TransactionPolicy::UnverifiedRelay);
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
    async fn denies_unknown_contracts_and_unsupported_methods_before_rpc() {
        let sender = address!("1000000000000000000000000000000000000000");
        let unknown = address!("2000000000000000000000000000000000000000");
        let usdc = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let usdt = address!("dac17f958d2ee523a2206206994597c13d831ec7");
        let relay = address!("4cd00e387622c35bddb9b4c962c136462338bc31");

        let approve = approveCall {
            spender: sender,
            value: U256::from(7),
        }
        .abi_encode();
        let provider = RootProvider::<alloy::network::Ethereum>::new_http(
            "http://127.0.0.1:1".parse().unwrap(),
        )
        .erased();
        for chain in [8453, 84532, 11155111] {
            for (target, data) in [
                (usdt, approve.clone()),
                (usdc, approve.clone()),
                (unknown, vec![]),
            ] {
                let tx = TransactionRequest::default()
                    .to(target)
                    .input(TransactionInput::new(data.into()));
                let mut review = WalletConnectReview::default();
                assert!(
                    review_transaction(&provider, &tx, &mut review, chain, sender)
                        .await
                        .is_err_and(|error| error.contains("Ethereum mainnet"))
                );
            }
        }
        for (target, data) in [
            (unknown, approve),
            (usdc, vec![1, 2, 3, 4]),
            (relay, vec![1, 2, 3, 4]),
            (usdc, vec![]),
            (relay, vec![]),
            (usdt, vec![]),
        ] {
            let tx = TransactionRequest::default()
                .to(target)
                .input(TransactionInput::new(data.into()));
            let mut review = WalletConnectReview::default();
            assert!(
                review_transaction(&provider, &tx, &mut review, MAINNET_ID, sender)
                    .await
                    .is_err_and(|error| error.contains("contract calls")),
                "target {target}"
            );
        }
        let precompile = address!("0000000000000000000000000000000000000100");
        let tx = TransactionRequest::default()
            .to(precompile)
            .input(TransactionInput::new(Bytes::new()));
        assert!(
            review_transaction(
                &provider,
                &tx,
                &mut WalletConnectReview::default(),
                MAINNET_ID,
                sender
            )
            .await
            .is_err_and(|error| error.contains("system address"))
        );
    }

    #[tokio::test]
    async fn walletconnect_reviews_usdt0_bridge_to_hyperevm_with_gas() {
        let sender = address!("1000000000000000000000000000000000000000");
        let target = address!("6c96de32cea08842dcc4058c14d3aaad7fa41dee");
        // ABI-encoded send for 10 USDT with a custom recipient and a 0.00003 HYPE drop.
        let input: Bytes = concat!(
            "0xc7c7f5b3",
            "0000000000000000000000000000000000000000000000000000000000000080",
            "00000000000000000000000000000000000000000000000000002d79883d2000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000001000000000000000000000000000000000000000",
            "000000000000000000000000000000000000000000000000000000000000769f",
            "0000000000000000000000002000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000989680",
            "0000000000000000000000000000000000000000000000000000000000986f70",
            "00000000000000000000000000000000000000000000000000000000000000e0",
            "0000000000000000000000000000000000000000000000000000000000000140",
            "0000000000000000000000000000000000000000000000000000000000000160",
            "0000000000000000000000000000000000000000000000000000000000000036",
            "000301003102000000000000000000001b48eb57e00000000000000000000000",
            "0000200000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
        )
        .parse()
        .unwrap();
        let tx = TransactionRequest::default()
            .to(target)
            .value(U256::from(50_000_000_000_000u64))
            .input(TransactionInput::new(input));
        let provider = RootProvider::<alloy::network::Ethereum>::new_http(
            "http://127.0.0.1:1".parse().unwrap(),
        )
        .erased();
        let mut review = WalletConnectReview::default();
        let policy = review_transaction(&provider, &tx, &mut review, MAINNET_ID, sender)
            .await
            .unwrap();

        assert_eq!(policy, TransactionPolicy::Usdt0Bridge);
        assert_eq!(review.title, "Bridge via USDT0");
        for (label, value) in [
            ("Destination", "HyperEVM (999)"),
            (
                "Final recipient",
                "0x2000000000000000000000000000000000000000",
            ),
            ("Minimum received", "9.990000 USDT0"),
            (
                "Requested destination gas drop",
                "0.000030000000000000 HYPE",
            ),
            (
                "LayerZero fee budget (ETH value)",
                "0.000050000000000000 ETH",
            ),
        ] {
            assert!(
                review.fields.contains(&(label.into(), value.into())),
                "{label}"
            );
        }
    }

    #[test]
    fn only_bounded_adapter_allowances_or_revocations_are_allowed() {
        let adapter = usdt0::ETHEREUM_ADAPTER;
        let cap = U256::from(MAX_USDT_ALLOWANCE);
        let other = Address::repeat_byte(1);
        assert!(check_allowance(USDT.address, adapter, cap).is_ok());
        for value in [cap + U256::ONE, U256::MAX] {
            assert!(check_allowance(USDT.address, adapter, value).is_err());
        }
        assert!(check_allowance(USDT.address, other, U256::ONE).is_err());
        assert!(check_allowance(other, adapter, U256::ONE).is_err());
        assert!(check_allowance(other, other, U256::ZERO).is_ok());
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
        review_transaction(&provider, &tx, &mut review, MAINNET_ID, sender)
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
            review_transaction(&provider, &malformed, &mut review, MAINNET_ID, sender)
                .await
                .is_err_and(|error| error.contains("transfer calldata"))
        );
    }
}
