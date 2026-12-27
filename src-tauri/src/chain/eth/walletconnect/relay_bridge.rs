use alloy::{
    primitives::{Address, B256, U256, address, hex, utils::format_ether},
    sol,
    sol_types::SolCall,
};

use super::{
    WalletConnectReview,
    assets::token_amount,
    clear_review::{self, ReencodedCalldata},
    policy::MAINNET_ID,
    transaction_review::decode_canonical,
};

// Relay's settlement Depository on Ethereum mainnet.
const DEPOSITORY: Address = address!("4cd00e387622c35bddb9b4c962c136462338bc31");
const ERC8021_MARKER: [u8; 16] = hex!("80218021802180218021802180218021");

sol! {
    function depositNative(address depositor, bytes32 id) external payable;
    function depositErc20(address depositor, address token, uint256 amount, bytes32 id) external;
}

pub(super) async fn review_deposit(
    review: &mut WalletConnectReview,
    chain: u32,
    target: Address,
    input: &[u8],
    value: U256,
    sender: Address,
) -> Result<bool, String> {
    if chain != MAINNET_ID || target != DEPOSITORY {
        return Ok(false);
    }
    let (depositor, order, amount, canonical_calldata) =
        if input.starts_with(&depositNativeCall::SELECTOR) {
            let call = decode_deposit::<depositNativeCall>(input, 4 + 2 * 32)?;
            if value.is_zero() {
                return Err("A native Relay deposit requires an ETH amount".into());
            }
            (
                call.depositor,
                call.id,
                format!("{} ETH", format_ether(value)),
                ReencodedCalldata::from_call(&call),
            )
        } else if input.starts_with(&depositErc20Call::SELECTOR) {
            let call = decode_deposit::<depositErc20Call>(input, 4 + 4 * 32)?;
            if call.token.is_zero() || call.amount.is_zero() || !value.is_zero() {
                return Err("Invalid asset or amount for a Relay token deposit".into());
            }
            (
                call.depositor,
                call.id,
                token_amount(chain, call.token, call.amount),
                ReencodedCalldata::from_call(&call),
            )
        } else {
            return Err("Only supported Relay deposit contract calls are allowed".into());
        };
    if order == B256::ZERO {
        return Err("A Relay deposit requires an order ID".into());
    }
    // A zero depositor credits msg.sender, not the destination recipient.
    let credited_account = if depositor.is_zero() {
        sender
    } else {
        depositor
    };
    review.title = "Deposit into Relay".into();
    review.warn("Confirm the destination network, recipient, and receive amount in Relay. The wallet cannot verify those details from the order ID.");
    if credited_account != sender {
        review.warn("This transaction names a different Relay depositor.");
    }
    review.fields.extend([
        ("Deposit amount".into(), amount),
        ("Relay depositor".into(), credited_account.to_checksum(None)),
    ]);
    let descriptor = include_str!("descriptors/relay-depository.json");
    let order_id = order.to_string();
    let order_field = clear_review::field(descriptor, chain, target, &canonical_calldata)
        .await
        .filter(|(label, value)| label == "Relay order ID" && value == &order_id)
        .unwrap_or_else(|| ("Relay order ID".into(), order_id));
    review.fields.push(order_field);
    Ok(true)
}

fn decode_deposit<C: SolCall>(input: &[u8], size: usize) -> Result<C, String> {
    let (abi, suffix) = input
        .split_at_checked(size)
        .ok_or("Invalid Relay deposit calldata")?;
    if !suffix.is_empty() && !is_builder_code(suffix) {
        return Err("Unknown Relay deposit calldata suffix".into());
    }
    decode_canonical(abi).ok_or_else(|| "Invalid or noncanonical Relay deposit calldata".into())
}

fn is_builder_code(suffix: &[u8]) -> bool {
    let Some(body) = suffix.strip_suffix(&ERC8021_MARKER) else {
        return false;
    };
    let valid_codes = |size: u8, code: &[u8]| {
        size != 0 && usize::from(size) == code.len() && code.iter().all(u8::is_ascii_graphic)
    };
    // ERC-8021 schema zero puts the length after the codes. Relay's builder
    // code guide also provides an example that puts the length first.
    matches!(body, [code @ .., size, 0] if valid_codes(*size, code))
        || matches!(body, [size, code @ .., 0] if valid_codes(*size, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn walletconnect_relay_descriptor_renders_order_id_only_on_mainnet() {
        let order = B256::repeat_byte(1);
        let encoded = ReencodedCalldata::from_call(&depositNativeCall {
            depositor: Address::ZERO,
            id: order,
        });
        let descriptor = include_str!("descriptors/relay-depository.json");
        assert_eq!(
            clear_review::field(descriptor, MAINNET_ID, DEPOSITORY, &encoded).await,
            Some(("Relay order ID".into(), order.to_string())),
        );
        for chain in [8453, 84532, 11155111] {
            assert!(
                clear_review::field(descriptor, chain, DEPOSITORY, &encoded)
                    .await
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn walletconnect_relay_validates_target_value_and_builder_suffix() {
        let sender = address!("1000000000000000000000000000000000000000");
        let mut input = depositNativeCall {
            depositor: Address::ZERO,
            id: B256::repeat_byte(1),
        }
        .abi_encode();
        let mut relay_example = input.clone();
        relay_example.extend_from_slice(b"\x07bc_demo\x00");
        relay_example.extend_from_slice(&ERC8021_MARKER);
        input.extend_from_slice(b"bc_b7k3p9da\x0b\x00");
        input.extend_from_slice(&ERC8021_MARKER);
        let mut review = WalletConnectReview::default();
        let value = U256::from(7);
        assert!(
            review_deposit(&mut review, MAINNET_ID, DEPOSITORY, &input, value, sender)
                .await
                .unwrap()
        );
        assert!(
            review_deposit(
                &mut WalletConnectReview::default(),
                MAINNET_ID,
                DEPOSITORY,
                &relay_example,
                value,
                sender
            )
            .await
            .unwrap()
        );
        assert!(
            review
                .fields
                .contains(&("Relay depositor".into(), sender.to_string()))
        );
        for chain in [8453, 84532, 11155111] {
            assert!(
                !review_deposit(&mut review, chain, DEPOSITORY, &input, value, sender)
                    .await
                    .unwrap()
            );
        }
        assert!(
            !review_deposit(&mut review, MAINNET_ID, sender, &input, value, sender)
                .await
                .unwrap()
        );
        assert!(
            review_deposit(
                &mut review,
                MAINNET_ID,
                DEPOSITORY,
                &input,
                U256::ZERO,
                sender
            )
            .await
            .is_err()
        );
        input.push(0);
        assert!(
            review_deposit(&mut review, MAINNET_ID, DEPOSITORY, &input, value, sender)
                .await
                .is_err_and(|error| error.contains("calldata suffix"))
        );
    }
}
