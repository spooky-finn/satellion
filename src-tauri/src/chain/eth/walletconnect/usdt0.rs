use alloy::{
    primitives::{
        Address, B256, U256, address,
        utils::{format_ether, format_units},
    },
    providers::Provider,
    rpc::types::TransactionRequest,
    sol,
    transports::TransportError,
};
use alloy_provider::DynProvider;

use super::{
    WalletConnectReview, assets::token_amount, policy::MAINNET_ID,
    transaction_review::decode_canonical,
};
use crate::eth::constants::USDT;

// USDT0's Ethereum OFT Adapter and its LayerZero endpoint ID for HyperEVM.
pub(super) const ETHEREUM_ADAPTER: Address = address!("6c96de32cea08842dcc4058c14d3aaad7fa41dee");
const HYPEREVM_EID: u32 = 30367;

sol! {
    struct SendParam {
        uint32 dstEid;
        bytes32 to;
        uint256 amountLD;
        uint256 minAmountLD;
        bytes extraOptions;
        bytes composeMsg;
        bytes oftCmd;
    }

    struct MessagingFee {
        uint256 nativeFee;
        uint256 lzTokenFee;
    }

    function send(SendParam sendParam, MessagingFee fee, address refundAddress) external payable;
    error LZ_InsufficientFee(uint256 requiredNative, uint256 suppliedNative, uint256 requiredLzToken, uint256 suppliedLzToken);
}

pub(super) fn stale_fee_message(error: &TransportError) -> Option<String> {
    let fee = error
        .as_error_resp()?
        .as_decoded_error::<LZ_InsufficientFee>()?;
    // The same error covers a shortfall in either fee currency. Never describe
    // an LZ-token requirement as an expired ETH quote.
    if fee.requiredLzToken > fee.suppliedLzToken {
        return Some("LayerZero requires an additional token fee. Only ETH fees are supported. Refresh the quote in USDT0 and try again.".into());
    }
    if fee.requiredNative <= fee.suppliedNative {
        return None;
    }
    Some(format!(
        "LayerZero requires {} ETH and the quote provides {} ETH. Refresh the quote in USDT0 and try again.",
        format_ether(fee.requiredNative),
        format_ether(fee.suppliedNative),
    ))
}

/// Recheck the exact reviewed call after confirmation and before signing.
pub(super) async fn recheck_send(
    provider: &DynProvider,
    tx: &TransactionRequest,
) -> Result<(), String> {
    provider.call(tx.clone()).pending().await.map(|_| ()).map_err(|error| {
        stale_fee_message(&error).unwrap_or_else(|| {
            "Could not verify the USDT0 transfer against pending Ethereum state. Refresh the quote and try again.".into()
        })
    })
}

pub(super) fn review_send(
    review: &mut WalletConnectReview,
    chain: u32,
    target: Address,
    input: &[u8],
    value: U256,
    sender: Address,
) -> Result<bool, String> {
    if chain != MAINNET_ID || target != ETHEREUM_ADAPTER {
        return Ok(false);
    }
    let call = decode_canonical::<sendCall>(input)
        .ok_or("Only canonical USDT0 OFT send calls are supported")?;
    let params = call.sendParam;
    if params.dstEid != HYPEREVM_EID {
        return Err("The USDT0 bridge is supported from Ethereum to HyperEVM".into());
    }
    if !params.composeMsg.is_empty() || !params.oftCmd.is_empty() {
        return Err("Only direct USDT0 transfers are supported".into());
    }
    let recipient = Address::from_word(params.to);
    if params.to[..12] != [0; 12] || recipient.is_zero() {
        return Err("Invalid HyperEVM recipient".into());
    }
    if params.amountLD.is_zero() || params.minAmountLD > params.amountLD {
        return Err("Invalid USDT0 bridge amount or minimum received".into());
    }
    if call.refundAddress != sender || call.fee.nativeFee != value || !call.fee.lzTokenFee.is_zero()
    {
        return Err("Invalid USDT0 bridge fee or refund address".into());
    }
    let options = ExecutorOptions::decode(&params.extraOptions, params.to)?;

    review.title = "Bridge via USDT0".into();
    review.fields.extend([
        (
            "Amount".into(),
            token_amount(chain, USDT.address, params.amountLD),
        ),
        ("Destination".into(), "HyperEVM (999)".into()),
        ("Final recipient".into(), recipient.to_checksum(None)),
        (
            "Minimum received".into(),
            format!(
                "{} USDT0",
                format_units(params.minAmountLD, USDT.decimals).expect("valid USDT0 decimals")
            ),
        ),
        (
            "LayerZero fee budget (ETH value)".into(),
            format!("{} ETH", format_ether(value)),
        ),
        (
            "LayerZero fee refund address".into(),
            sender.to_checksum(None),
        ),
    ]);
    if params.minAmountLD.is_zero() {
        review.warn("This bridge transaction specifies no minimum receive amount.");
    }
    if let Some(amount) = options.native_drop {
        review.fields.push((
            "Requested destination gas drop".into(),
            format!("{} HYPE", format_ether(U256::from(amount))),
        ));
    }
    if let Some(gas) = options.receive_gas {
        review
            .fields
            .push(("Extra destination execution gas".into(), gas.to_string()));
    }
    Ok(true)
}

#[derive(Default)]
struct ExecutorOptions {
    receive_gas: Option<u128>,
    native_drop: Option<u128>,
}

impl ExecutorOptions {
    fn decode(input: &[u8], recipient: B256) -> Result<Self, String> {
        const INVALID: &str = "Invalid or unsupported USDT0 executor options";
        let mut options = Self::default();
        if input.is_empty() {
            return Ok(options);
        }
        // Type 3 sizes include the kind byte, not the worker or size bytes.
        // Accept at most one of each supported option: repeated options can be
        // additive, so displaying just the last value would understate the request.
        let mut remaining = input.strip_prefix(&[0, 3]).ok_or(INVALID)?;
        while !remaining.is_empty() {
            let [1, size_hi, size_lo, tail @ ..] = remaining else {
                return Err(INVALID.into());
            };
            let size = u16::from_be_bytes([*size_hi, *size_lo]);
            let (entry, rest) = tail.split_at_checked(usize::from(size)).ok_or(INVALID)?;
            match entry {
                [1, gas @ ..] if gas.len() == 16 && options.receive_gas.is_none() => {
                    options.receive_gas =
                        Some(u128::from_be_bytes(gas.try_into().map_err(|_| INVALID)?));
                }
                [2, payload @ ..] if payload.len() == 48 && options.native_drop.is_none() => {
                    let (amount, receiver) = payload.split_first_chunk::<16>().ok_or(INVALID)?;
                    if receiver != recipient.as_slice() {
                        return Err("Destination gas must go to the USDT0 recipient".into());
                    }
                    options.native_drop = Some(u128::from_be_bytes(*amount));
                }
                _ => return Err(INVALID.into()),
            }
            remaining = rest;
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use alloy::{
        network::Ethereum,
        primitives::Bytes,
        providers::RootProvider,
        rpc::client::RpcClient,
        sol_types::{SolCall, SolError},
        transports::mock::Asserter,
    };

    use super::*;

    #[tokio::test]
    async fn pending_usdt0_call_rejects_a_stale_fee_after_review() {
        let rpc = Asserter::new();
        let provider = RootProvider::<Ethereum>::new(RpcClient::mocked(rpc.clone())).erased();
        let submitted_fee = U256::from(21_878_765_296_898u64);
        let tx = TransactionRequest::default()
            .to(ETHEREUM_ADAPTER)
            .value(submitted_fee);
        rpc.push_success(&Bytes::new());
        assert_eq!(recheck_send(&provider, &tx).await, Ok(()));

        let reject_fee = |required_native, required_token| {
            let error = LZ_InsufficientFee {
                requiredNative: required_native,
                suppliedNative: submitted_fee,
                requiredLzToken: required_token,
                suppliedLzToken: U256::ZERO,
            };
            rpc.push_failure(
                serde_json::from_value(serde_json::json!({
                    "code": 3,
                    "message": "execution reverted",
                    "data": Bytes::from(error.abi_encode()),
                }))
                .unwrap(),
            );
        };
        reject_fee(U256::from(34_994_189_650_030u64), U256::ZERO);
        let message = recheck_send(&provider, &tx).await.unwrap_err();
        assert!(message.contains("Refresh the quote in USDT0"));
        assert!(message.contains("0.000034994189650030 ETH"));
        assert!(message.contains("0.000021878765296898 ETH"));

        reject_fee(submitted_fee, U256::ONE);
        let message = recheck_send(&provider, &tx).await.unwrap_err();
        assert!(message.contains("additional token fee"));
        assert!(!message.contains("quote provides"));
    }

    #[test]
    fn walletconnect_usdt0_accepts_sends_without_a_gas_drop_and_rejects_opaque_calls() {
        let sender = address!("1000000000000000000000000000000000000000");
        let recipient = address!("2000000000000000000000000000000000000000");
        let value = U256::from(50_000_000_000_000u64);
        let call = sendCall {
            sendParam: SendParam {
                dstEid: 30367,
                to: recipient.into_word(),
                amountLD: U256::from(10_000_000),
                minAmountLD: U256::from(10_000_000),
                extraOptions: Bytes::from_static(&[0, 3]),
                composeMsg: Bytes::new(),
                oftCmd: Bytes::new(),
            },
            fee: MessagingFee {
                nativeFee: value,
                lzTokenFee: U256::ZERO,
            },
            refundAddress: sender,
        };
        let review = |chain, input: &[u8], value| {
            review_send(
                &mut WalletConnectReview::default(),
                chain,
                ETHEREUM_ADAPTER,
                input,
                value,
                sender,
            )
        };
        let calldata = call.abi_encode();
        assert_eq!(review(MAINNET_ID, &calldata, value), Ok(true));
        for chain in [8453, 84532, 11155111] {
            assert_eq!(review(chain, &calldata, value), Ok(false));
        }
        assert!(review(MAINNET_ID, &calldata, value + U256::ONE).is_err());

        let invalid_params = [
            SendParam {
                dstEid: 30110,
                ..call.sendParam.clone()
            },
            SendParam {
                to: B256::repeat_byte(1),
                ..call.sendParam.clone()
            },
            SendParam {
                composeMsg: Bytes::from_static(&[1]),
                ..call.sendParam.clone()
            },
            SendParam {
                extraOptions: Bytes::from_static(&[0, 3, 1, 0, 49, 2]),
                ..call.sendParam.clone()
            },
        ];
        for send_param in invalid_params {
            let invalid = sendCall {
                sendParam: send_param,
                ..call.clone()
            };
            assert!(review(MAINNET_ID, &invalid.abi_encode(), value).is_err());
        }

        let mut native_drop = vec![0, 3, 1, 0, 49, 2];
        native_drop.extend_from_slice(&30_000_000_000_000u128.to_be_bytes());
        native_drop.extend_from_slice(sender.into_word().as_slice());
        assert!(ExecutorOptions::decode(&native_drop, recipient.into_word()).is_err());

        let mut noncanonical = calldata;
        noncanonical.push(0);
        assert!(review(MAINNET_ID, &noncanonical, value).is_err());
    }
}
