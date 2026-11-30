use alloy::{
    primitives::{Address, B256, U256, address, utils::format_ether},
    sol,
    sol_types::SolCall,
};

use super::{
    assets::{token_amount, wrapped_eth},
    clear_review::{self, ReencodedCalldata},
    settings::network_name,
};

sol! {
    function deposit(
        bytes32 depositor, bytes32 recipient, bytes32 inputToken, bytes32 outputToken,
        uint256 inputAmount, uint256 outputAmount, uint256 destinationChainId,
        bytes32 exclusiveRelayer, uint32 quoteTimestamp, uint32 fillDeadline,
        uint32 exclusivityParameter, bytes message
    );
    function depositV3(
        address depositor, address recipient, address inputToken, address outputToken,
        uint256 inputAmount, uint256 outputAmount, uint256 destinationChainId,
        address exclusiveRelayer, uint32 quoteTimestamp, uint32 fillDeadline,
        uint32 exclusivityParameter, bytes message
    );
    function depositNative(
        address spokePool, address depositor, bytes32 recipient, address inputToken,
        uint256 inputAmount, bytes32 outputToken, uint256 outputAmount, uint256 destinationChainId,
        bytes32 exclusiveRelayer, uint32 quoteTimestamp, uint32 fillDeadline,
        uint32 exclusivityParameter, bytes message
    );
}

// Across deployment registry: across-protocol/contracts/broadcast/deployed-addresses.json.
fn across_contracts(chain: u32) -> (Address, Address) {
    let mainnet_periphery = address!("4e9ef0a5fe749079dd11e68aad5d75fccfaaf9af");
    let testnet_periphery = address!("10d8b8daa26d307489803e10477de69c0492b610");
    match chain {
        1 => (
            address!("5c7bcd6e7de5423a257d81b442095a1a6ced35c5"),
            mainnet_periphery,
        ),
        8453 => (
            address!("09aea4b2242abc8bb4bb78d537a67a245a7bec64"),
            mainnet_periphery,
        ),
        11155111 => (
            address!("5ef6c01e11889d86803e0b23e3cb3f9e9d97b662"),
            testnet_periphery,
        ),
        84532 => (
            address!("82b564983ae7274c86695917bbf8c99ecb6f0f8f"),
            testnet_periphery,
        ),
        _ => unreachable!("validated WalletConnect chain"),
    }
}

struct Deposit {
    depositor: Address,
    recipient: Address,
    input_token: Address,
    output_token: Address,
    input_amount: U256,
    output_amount: U256,
    destination: U256,
    canonical_calldata: ReencodedCalldata,
}

fn evm_address(word: B256) -> Result<Address, String> {
    if word[..12] != [0; 12] {
        return Err("Across address is outside the supported EVM address format".into());
    }
    Ok(Address::from_word(word))
}

fn decode_deposit<C: SolCall>(input: &[u8]) -> Result<C, String> {
    // Across app and integrator attribution suffixes are outside the ABI payload.
    let end = input.len() - (input.len() - 4) % 32;
    if !matches!(
        &input[end..],
        [] | [0x73, 0xc0, 0xde] | [0x1d, 0xc0, 0xde, _, _]
    ) {
        return Err("Unknown Across calldata suffix".into());
    }
    let call = C::abi_decode_validate(&input[..end]).map_err(|_| "Invalid Across calldata")?;
    if call.abi_encode() != input[..end] {
        return Err("Noncanonical Across calldata".into());
    }
    Ok(call)
}

fn plain_deposit(message: &[u8]) -> Result<(), String> {
    if message.is_empty() {
        Ok(())
    } else {
        Err("Across deposits that execute destination calldata are unsupported".into())
    }
}

fn across_deposit(chain: u32, target: Address, input: &[u8]) -> Result<Option<Deposit>, String> {
    let (pool, periphery) = across_contracts(chain);
    if target == pool && input.starts_with(&depositCall::SELECTOR) {
        let call = decode_deposit::<depositCall>(input)?;
        plain_deposit(&call.message)?;
        return Ok(Some(Deposit {
            depositor: evm_address(call.depositor)?,
            recipient: evm_address(call.recipient)?,
            input_token: evm_address(call.inputToken)?,
            output_token: evm_address(call.outputToken)?,
            input_amount: call.inputAmount,
            output_amount: call.outputAmount,
            destination: call.destinationChainId,
            canonical_calldata: ReencodedCalldata::from_call(&call),
        }));
    }
    if target == pool && input.starts_with(&depositV3Call::SELECTOR) {
        let call = decode_deposit::<depositV3Call>(input)?;
        plain_deposit(&call.message)?;
        return Ok(Some(Deposit {
            depositor: call.depositor,
            recipient: call.recipient,
            input_token: call.inputToken,
            output_token: call.outputToken,
            input_amount: call.inputAmount,
            output_amount: call.outputAmount,
            destination: call.destinationChainId,
            canonical_calldata: ReencodedCalldata::from_call(&call),
        }));
    }
    if target == periphery && input.starts_with(&depositNativeCall::SELECTOR) {
        let call = decode_deposit::<depositNativeCall>(input)?;
        plain_deposit(&call.message)?;
        if call.spokePool != pool {
            return Err("Across deposit does not target the official SpokePool".into());
        }
        return Ok(Some(Deposit {
            depositor: call.depositor,
            recipient: evm_address(call.recipient)?,
            input_token: call.inputToken,
            output_token: evm_address(call.outputToken)?,
            input_amount: call.inputAmount,
            output_amount: call.outputAmount,
            destination: call.destinationChainId,
            canonical_calldata: ReencodedCalldata::from_call(&call),
        }));
    }
    Ok(None)
}

pub(super) struct ValidatedDeposit {
    deposit: Deposit,
    destination: u32,
    origin: u32,
    value: U256,
}

pub(super) fn validate_deposit(
    chain: u32,
    target: Address,
    input: &[u8],
    value: U256,
    address: Address,
) -> Result<Option<ValidatedDeposit>, String> {
    let Some(deposit) = across_deposit(chain, target, input)? else {
        return Ok(None);
    };
    let destination: u32 = deposit
        .destination
        .try_into()
        .map_err(|_| "Unsupported bridge destination")?;
    if !matches!(
        (chain, destination),
        (1, 8453) | (8453, 1) | (11155111, 84532) | (84532, 11155111)
    ) {
        return Err("Bridge destination is outside the enabled network pair".into());
    }
    if deposit.depositor != address
        || deposit.recipient.is_zero()
        || deposit.input_token.is_zero()
        || deposit.output_token.is_zero()
        || deposit.input_amount.is_zero()
        || deposit.output_amount.is_zero()
        || (!value.is_zero()
            && (value != deposit.input_amount || deposit.input_token != wrapped_eth(chain)))
    {
        return Err(
            "Across deposit has inconsistent assets, amount, recipient or refund address".into(),
        );
    }
    Ok(Some(ValidatedDeposit {
        deposit,
        destination,
        origin: chain,
        value,
    }))
}

impl ValidatedDeposit {
    pub(super) async fn deadline_field(&self, target: Address) -> Option<(String, String)> {
        let descriptor = if target == across_contracts(self.origin).0 {
            include_str!("descriptors/across-spoke-pool.json")
        } else {
            include_str!("descriptors/across-periphery.json")
        };
        clear_review::field(
            descriptor,
            self.origin,
            target,
            &self.deposit.canonical_calldata,
        )
        .await
    }

    pub(super) fn review_fields(&self) -> [(String, String); 4] {
        let deposit = &self.deposit;
        let destination = self.destination;
        let value = self.value;
        [
            (
                "Final recipient".into(),
                deposit.recipient.to_checksum(None),
            ),
            (
                "Destination".into(),
                format!("{} ({destination})", network_name(destination)),
            ),
            (
                "Send".into(),
                if value.is_zero() {
                    token_amount(self.origin, deposit.input_token, deposit.input_amount)
                } else {
                    format!("{} ETH", format_ether(value))
                },
            ),
            (
                "Quoted output".into(),
                if deposit.output_token == wrapped_eth(destination) {
                    format!(
                        "{} ETH (WETH for contract recipients)",
                        format_ether(deposit.output_amount)
                    )
                } else {
                    token_amount(destination, deposit.output_token, deposit.output_amount)
                },
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use alloy::{
        primitives::Bytes,
        providers::{Provider, RootProvider},
        rpc::types::{TransactionInput, TransactionRequest},
    };

    use super::*;
    use crate::eth::walletconnect::{WalletConnectReview, transaction_review::review_transaction};

    #[tokio::test]
    async fn walletconnect_reviews_actual_across_native_deposit_fields() {
        let origin = 11155111;
        let destination = 84532;
        let (spoke_pool, periphery) = across_contracts(origin);
        let depositor = address!("1000000000000000000000000000000000000000");
        let recipient = address!("2000000000000000000000000000000000000000");
        let amount = U256::from(100_000_000_000_000u64);
        let call = depositNativeCall {
            spokePool: spoke_pool,
            depositor,
            recipient: recipient.into_word(),
            inputToken: wrapped_eth(origin),
            inputAmount: amount,
            outputToken: wrapped_eth(destination).into_word(),
            outputAmount: U256::from(98_900_000_000_000u64),
            destinationChainId: U256::from(destination),
            exclusiveRelayer: B256::ZERO,
            quoteTimestamp: 0,
            fillDeadline: 3600,
            exclusivityParameter: 0,
            message: Bytes::new(),
        };
        let mut data = call.abi_encode();
        assert_eq!(data[..4], [0x60, 0x9e, 0xa0, 0x81]);
        data.extend([0x73, 0xc0, 0xde]);
        let mut tx = TransactionRequest::default()
            .to(periphery)
            .value(amount)
            .input(TransactionInput::new(data.into()));
        let provider = RootProvider::<alloy::network::Ethereum>::new_http(
            "http://127.0.0.1:1".parse().unwrap(),
        )
        .erased();
        let mut review = WalletConnectReview::default();
        review_transaction(&provider, &tx, &mut review, origin, depositor)
            .await
            .unwrap();
        assert_eq!(review.title, "Bridge via Across");
        assert!(
            review
                .fields
                .contains(&("Final recipient".into(), recipient.to_checksum(None)))
        );
        assert!(
            review
                .fields
                .contains(&("Destination".into(), "Base Sepolia (84532)".into()))
        );
        assert!(
            review.fields.iter().any(
                |(label, value)| label == "Fill deadline (UTC)" && value.contains("1970-01-01")
            )
        );
        assert!(
            review
                .fields
                .iter()
                .any(|(label, value)| label == "Quoted output" && value.starts_with("0.0000989"))
        );

        tx.to = Some(alloy::primitives::TxKind::Call(recipient));
        assert!(
            review_transaction(&provider, &tx, &mut review, origin, depositor)
                .await
                .is_err()
        );
        tx.to = Some(alloy::primitives::TxKind::Call(periphery));
        tx.value = Some(U256::ONE);
        assert!(
            review_transaction(&provider, &tx, &mut review, origin, depositor)
                .await
                .is_err()
        );
    }
}
