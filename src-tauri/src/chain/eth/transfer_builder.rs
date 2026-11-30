//! Ethereum transaction builder module.
//!
//! This module provides functionality for building and sending token transfers
//! to the Ethereum network, including both ETH transfers and ERC20 token
//! transfers. It includes utilities for gas estimation, balance checking, and
//! transaction signing/broadcasting.
use alloy::{
    consensus::{SignableTransaction, TxEnvelope},
    network::{TransactionBuilder, TxSignerSync},
    primitives::{
        Address, FixedBytes, TxKind, U256,
        utils::{format_ether, format_units},
    },
    providers::Provider,
    rpc::types::TransactionRequest,
    sol_types::SolCall,
};
use alloy_provider::{DynProvider, utils::Eip1559Estimation};
use alloy_signer_local::PrivateKeySigner;

use crate::eth::{
    constants::ETH,
    erc20_retriver::{Erc20Contract::transferCall, new_contract_api},
    fee_estimator::{FeeEstimator, FeeMode},
    provider::broadcast_signed,
    token::Token,
};

/// Custom error type for balance checking failures.
#[derive(Debug, PartialEq)]
pub enum TransferBuilderError {
    /// Insufficient ETH balance for the requested transfer amount.
    ///
    /// # Fields
    /// - `current_balance`: User's current ETH balance in formatted string
    ///   (e.g., "0.5")
    /// - `max_sendable`: Maximum ETH amount that can be sent after deducting
    ///   gas fees
    InsufficientEther {
        current_balance: String,
        max_sendable: String,
    },
    /// Insufficient ETH balance to even pay for gas fees.
    ///
    /// This error occurs when the user's ETH balance is lower than the
    /// estimated gas fees required to execute any transaction.
    ///
    /// # Fields
    /// - `current_balance`: User's current ETH balance in formatted string
    ///   (e.g., "0.00001")
    /// - `estimated_fee`: Estimated gas fees required for the transaction
    InsufficientGas {
        current_balance: String,
        estimated_fee: String,
    },
    /// Insufficient ERC20 token balance for the requested transfer.
    InsufficientTokens,
    /// Network or API error when querying account balance.
    NodeQuery(String),
    /// Error parsing amount strings into numeric values.
    AmountParse(String),
}

impl std::fmt::Display for TransferBuilderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransferBuilderError::InsufficientEther { max_sendable, .. } => {
                write!(
                    f,
                    "Insufficient ETH: you can send a maximum of {}",
                    max_sendable
                )
            }
            TransferBuilderError::InsufficientGas {
                current_balance,
                estimated_fee,
            } => {
                write!(
                    f,
                    "Insufficient ether for gas: ETH balance is {}, but estimated fee cost is {}",
                    current_balance, estimated_fee
                )
            }
            TransferBuilderError::InsufficientTokens => {
                write!(f, "Not enough tokens")
            }
            TransferBuilderError::NodeQuery(msg) => {
                write!(f, "Failed to query node: {}", msg)
            }
            TransferBuilderError::AmountParse(msg) => {
                write!(f, "Failed to parse amount: {}", msg)
            }
        }
    }
}

impl std::error::Error for TransferBuilderError {}

const ETH_CHAIN_ID: u64 = 1;

#[derive(Debug, Clone)]
pub struct TransferPayload {
    pub token: Token,
    pub raw_amount: String,
    pub sender: Address,
    pub recipient: Address,
    pub fee_mode: FeeMode,
}

impl TransferPayload {
    fn amount(&self) -> Result<U256, TransferBuilderError> {
        let invalid = || {
            TransferBuilderError::AmountParse(format!(
                "Enter a positive amount representable with {} decimal places",
                self.token.decimals,
            ))
        };
        let (whole, fraction) = self
            .raw_amount
            .split_once('.')
            .unwrap_or((&self.raw_amount, ""));
        if !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
        {
            return Err(invalid());
        }
        let fraction = fraction.trim_end_matches('0');
        let scale = usize::from(self.token.decimals);
        if fraction.len() > scale {
            return Err(invalid());
        }
        let mut digits = whole.trim_start_matches('0').to_owned();
        digits.push_str(fraction);
        digits.extend(std::iter::repeat_n('0', scale - fraction.len()));
        U256::from_str_radix(&digits, 10)
            .ok()
            .filter(|n| !n.is_zero())
            .ok_or_else(invalid)
    }
}

#[derive(Debug)]
pub struct TransactionMetadata {
    pub estimated_gas: u64,
    pub estimator: Eip1559Estimation,
    pub fee_ceiling: U256,
}

/// Native approval and history use the same decoded transaction.
#[derive(Debug)]
pub(crate) struct PendingTxMeta {
    pub sender: Address,
    pub recipient: Address,
    pub amount: U256,
    pub token: Token,
    pub gas_limit: u64,
    pub max_fee_per_gas: u128,
    pub max_priority_fee_per_gas: u128,
    pub nonce: u64,
}

pub struct TxBuilder {
    provider: DynProvider,
    fee_estimator: FeeEstimator,
    transfer_builder_factory: TransferBuilderFactory,
    pending: Option<(TransactionRequest, Token)>,
}

impl TxBuilder {
    pub fn new(provider: DynProvider) -> Self {
        Self {
            fee_estimator: FeeEstimator::new(provider.clone()),
            provider,
            pending: None,
            transfer_builder_factory: TransferBuilderFactory,
        }
    }

    async fn get_tx_count(&self, address: Address) -> Result<u64, TransferBuilderError> {
        self.provider
            .get_transaction_count(address)
            .pending()
            .await
            .map_err(|e| TransferBuilderError::NodeQuery(e.to_string()))
    }

    /// Method creates transafer transaction for Ether or ERC20 tokens and store
    /// it in the session
    pub async fn create_transfer(
        &mut self,
        req: TransferPayload,
    ) -> Result<TransactionMetadata, TransferBuilderError> {
        self.discard_pending();
        let amount = req.amount()?;
        let nonce = self.get_tx_count(req.sender).await?;
        let ctx = TransferContext {
            provider: self.provider.clone(),
            nonce,
            amount,
        };
        let transfer_builder = self
            .transfer_builder_factory
            .create_builder(req.token.address);
        let tx_base = transfer_builder.build_transaction(&req, &ctx).await?;
        let Build {
            transaction,
            metadata,
        } = self.calc_gas(tx_base, req.fee_mode).await?;
        transfer_builder
            .check_balance(&req, &ctx, metadata.estimated_gas, metadata.estimator)
            .await?;
        self.pending = Some((transaction, req.token));
        Ok(metadata)
    }

    pub async fn sign_and_send_tx(
        &mut self,
        signer: &PrivateKeySigner,
    ) -> Result<FixedBytes<32>, String> {
        let nonce = self.pending_nonce(signer.address()).await?;
        let envelope = self.sign_pending_tx(signer, nonce)?;
        broadcast_signed(&self.provider, envelope).await
    }

    pub(crate) fn review_pending(&self) -> Result<(PendingTxMeta, String), String> {
        let (tx, token) = self.pending.as_ref().ok_or("Transaction not prepared")?;
        let chain = tx.chain_id.ok_or("Transaction network is unavailable")?;
        let sender = tx.from.ok_or("Transfer sender is unavailable")?;
        let Some(TxKind::Call(target)) = tx.to else {
            return Err("Transfer target is unavailable".into());
        };
        let input = tx
            .input
            .input()
            .map(|bytes| bytes.as_ref())
            .unwrap_or_default();
        let value = tx.value.unwrap_or_default();
        let (recipient, amount, asset) = if token.address == ETH.address {
            if !input.is_empty() {
                return Err("Unexpected calldata for an ETH transfer".into());
            }
            (target, value, "ETH".into())
        } else {
            if target != token.address || !value.is_zero() {
                return Err("Token transfer target or ETH value changed".into());
            }
            let call = transferCall::abi_decode_validate(input)
                .map_err(|_| "Invalid token transfer calldata")?;
            if call.abi_encode() != input {
                return Err("Invalid token transfer calldata".into());
            }
            (
                call._to,
                call._value,
                format!("token at {}", target.to_checksum(None)),
            )
        };
        if amount.is_zero() {
            return Err("Transfer amount must be positive".into());
        }
        let meta = PendingTxMeta {
            sender,
            recipient,
            amount,
            token: token.clone(),
            gas_limit: tx.gas.ok_or("Missing gas limit")?,
            max_fee_per_gas: tx.max_fee_per_gas.ok_or("Missing maximum fee")?,
            max_priority_fee_per_gas: tx.max_priority_fee_per_gas.ok_or("Missing priority fee")?,
            nonce: tx.nonce.ok_or("Missing transfer nonce")?,
        };
        let fee = format_ether(U256::from(meta.gas_limit) * U256::from(meta.max_fee_per_gas));
        let display_amount = token.get_balance(amount).normalized().to_plain_string();
        let details = format!(
            "Network chain ID: {chain}\nFrom: {}\nTo: {}\nSend: {display_amount} {asset}\nExecution fee cap: {fee} ETH",
            sender.to_checksum(None),
            recipient.to_checksum(None),
        );
        Ok((meta, details))
    }

    pub(crate) async fn pending_nonce(&self, sender: Address) -> Result<u64, String> {
        if self.pending.is_none() {
            return Err("Transaction not prepared".into());
        }
        self.get_tx_count(sender).await.map_err(|e| e.to_string())
    }

    pub(crate) fn sign_pending_tx(
        &mut self,
        signer: &PrivateKeySigner,
        nonce: u64,
    ) -> Result<TxEnvelope, String> {
        let (tx, _) = self.pending.take().ok_or("Transaction not prepared")?;
        // Check if the transaction is complete and return an error if not
        let is_complete = tx.complete_1559();
        if let Err(err) = is_complete {
            let messages = err.to_vec().join(", ");
            return Err(format!("Transaction is incomplete: {}", messages));
        }
        let sender = signer.address();
        if tx.from != Some(sender) || tx.nonce != Some(nonce) {
            return Err(
                "The active account or nonce changed. Estimate the transfer again.".to_string(),
            );
        }

        let mut tx_eip1559 = tx.build_1559().map_err(|e| e.to_string())?;
        let signature = signer
            .sign_transaction_sync(&mut tx_eip1559)
            .map_err(|e| format!("Failed to sign transaction: {e}"))?;

        Ok(TxEnvelope::Eip1559(tx_eip1559.into_signed(signature)))
    }

    pub(super) fn provider(&self) -> &DynProvider {
        &self.provider
    }

    pub fn discard_pending(&mut self) {
        self.pending = None;
    }

    async fn calc_gas(
        &self,
        tx: TransactionRequest,
        fee_mode: FeeMode,
    ) -> Result<Build, TransferBuilderError> {
        let estimated_gas = self
            .provider
            .estimate_gas(tx.clone())
            .await
            .map_err(|e| TransferBuilderError::NodeQuery(e.to_string()))?;

        let fees_estimator =
            self.fee_estimator.calc_fees().await.map_err(|e| {
                TransferBuilderError::NodeQuery(format!("failed to calc fee {}", e))
            })?;
        let estimator = *fees_estimator.get(fee_mode);

        let final_tx = tx
            .with_max_fee_per_gas(estimator.max_fee_per_gas)
            .with_max_priority_fee_per_gas(estimator.max_priority_fee_per_gas)
            .with_gas_limit(estimated_gas);

        Ok(Build {
            transaction: final_tx.clone(),
            metadata: TransactionMetadata {
                estimator,
                estimated_gas,
                fee_ceiling: U256::from(estimated_gas) * U256::from(estimator.max_fee_per_gas),
            },
        })
    }
}

#[derive(Debug)]
pub struct Build {
    pub transaction: TransactionRequest,
    pub metadata: TransactionMetadata,
}

#[derive(Debug, Clone)]
pub struct TransferContext {
    pub amount: U256,
    pub provider: DynProvider,
    pub nonce: u64,
}

pub trait TransferBuilder {
    fn build_transaction(
        &self,
        req: &TransferPayload,
        ctx: &TransferContext,
    ) -> impl Future<Output = Result<TransactionRequest, TransferBuilderError>> + Send;
}

/// Trait for checking if accounts have sufficient balance for transfers.
///
/// This trait defines a common interface for balance validation across
/// different asset types (ETH and ERC20 tokens). Implementations should verify
/// that the sender has enough balance to cover both the transfer amount and
/// associated gas fees.
pub trait BalanceChecker {
    /// Checks if the sender has sufficient balance for the requested transfer.
    ///
    /// This method validates that the sender's account balance is sufficient to
    /// cover the requested transfer amount plus any associated transaction
    /// fees. The specific validation logic depends on the asset type being
    /// transferred.
    fn check_balance(
        &self,
        _req: &TransferPayload,
        _ctx: &TransferContext,
        _estimated_gas: u64,
        _estimator: Eip1559Estimation,
    ) -> impl Future<Output = Result<(), TransferBuilderError>> + Send {
        async { Ok(()) }
    }
}

pub enum TransferBuilderType {
    Ether(EtherTransferBuilder),
    Token(TokenTransferBuilder),
}

impl TransferBuilder for TransferBuilderType {
    async fn build_transaction(
        &self,
        req: &TransferPayload,
        ctx: &TransferContext,
    ) -> Result<TransactionRequest, TransferBuilderError> {
        match self {
            TransferBuilderType::Ether(b) => b.build_transaction(req, ctx).await,
            TransferBuilderType::Token(b) => b.build_transaction(req, ctx).await,
        }
    }
}

impl BalanceChecker for TransferBuilderType {
    async fn check_balance(
        &self,
        req: &TransferPayload,
        ctx: &TransferContext,
        estimated_gas: u64,
        estimator: Eip1559Estimation,
    ) -> Result<(), TransferBuilderError> {
        match self {
            TransferBuilderType::Ether(b) => {
                b.check_balance(req, ctx, estimated_gas, estimator).await
            }
            TransferBuilderType::Token(b) => {
                b.check_balance(req, ctx, estimated_gas, estimator).await
            }
        }
    }
}

pub struct TransferBuilderFactory;

impl TransferBuilderFactory {
    pub fn create_builder(&self, token_address: Address) -> TransferBuilderType {
        if token_address == ETH.address {
            TransferBuilderType::Ether(EtherTransferBuilder)
        } else {
            TransferBuilderType::Token(TokenTransferBuilder {})
        }
    }
}

pub struct EtherTransferBuilder;

impl TransferBuilder for EtherTransferBuilder {
    async fn build_transaction(
        &self,
        req: &TransferPayload,
        ctx: &TransferContext,
    ) -> Result<TransactionRequest, TransferBuilderError> {
        let tx = TransactionRequest::default()
            .with_from(req.sender)
            .with_to(req.recipient)
            .with_value(ctx.amount)
            .with_chain_id(ETH_CHAIN_ID)
            .with_nonce(ctx.nonce);
        Ok(tx)
    }
}

impl BalanceChecker for EtherTransferBuilder {
    /// Checks ETH balance for transfers, accounting for both transfer amount
    /// and gas fees.
    ///
    /// This implementation validates that the sender has sufficient ETH to
    /// cover:
    /// 1. The requested transfer amount
    /// 2. Maximum estimated gas fees (gas_limit × max_fee_per_gas)
    ///
    /// If the balance is insufficient for gas fees alone, returns
    /// `InsufficientForGas`. If the balance covers gas fees but not the
    /// full transfer, returns `InsufficientEth` with the maximum amount
    /// that can be sent.
    async fn check_balance(
        &self,
        req: &TransferPayload,
        ctx: &TransferContext,
        estimated_gas: u64,
        estimator: Eip1559Estimation,
    ) -> Result<(), TransferBuilderError> {
        let balance = ctx
            .provider
            .get_balance(req.sender)
            .await
            .map_err(|e| TransferBuilderError::NodeQuery(e.to_string()))?;
        let fee_ceiling = U256::from(estimated_gas) * U256::from(estimator.max_fee_per_gas);
        let total_required = ctx.amount.saturating_add(fee_ceiling);

        if balance < total_required {
            let possible_send_amount = balance.saturating_sub(fee_ceiling);
            return Err(TransferBuilderError::InsufficientEther {
                current_balance: format_units(balance, "ether")
                    .map_err(|e| TransferBuilderError::AmountParse(e.to_string()))?,
                max_sendable: format_units(possible_send_amount, "ether")
                    .map_err(|e| TransferBuilderError::AmountParse(e.to_string()))?,
            });
        }
        Ok(())
    }
}

pub struct TokenTransferBuilder;

impl TransferBuilder for TokenTransferBuilder {
    async fn build_transaction(
        &self,
        req: &TransferPayload,
        ctx: &TransferContext,
    ) -> Result<TransactionRequest, TransferBuilderError> {
        let contract = new_contract_api(ctx.provider.clone(), req.token.address);
        let transfer_call = contract.transfer(req.recipient, ctx.amount);
        let tx = transfer_call
            .into_transaction_request()
            .with_from(req.sender)
            .with_chain_id(ETH_CHAIN_ID)
            .with_nonce(ctx.nonce);
        Ok(tx)
    }
}

impl BalanceChecker for TokenTransferBuilder {
    /// Checks ERC20 token balance and ETH balance for gas fees.
    ///
    /// If the user has insufficient ETH for gas fees, it returns
    /// `InsufficientForGas`. If the user has insufficient tokens, it
    /// returns `InsufficientTokens`.
    async fn check_balance(
        &self,
        req: &TransferPayload,
        ctx: &TransferContext,
        estimated_gas: u64,
        estimator: Eip1559Estimation,
    ) -> Result<(), TransferBuilderError> {
        let contract = new_contract_api(ctx.provider.clone(), req.token.address);
        let token_balance = contract
            .balanceOf(req.sender)
            .call()
            .await
            .map_err(|e| TransferBuilderError::NodeQuery(e.to_string()))?;
        if token_balance < ctx.amount {
            return Err(TransferBuilderError::InsufficientTokens);
        }
        let eth_balance = ctx
            .provider
            .get_balance(req.sender)
            .await
            .map_err(|e| TransferBuilderError::NodeQuery(e.to_string()))?;

        let fee_ceiling = U256::from(estimated_gas) * U256::from(estimator.max_fee_per_gas);
        if eth_balance < fee_ceiling {
            return Err(TransferBuilderError::InsufficientGas {
                current_balance: format_units(eth_balance, "ether")
                    .map_err(|e| TransferBuilderError::AmountParse(e.to_string()))?,
                estimated_fee: format_units(fee_ceiling, "ether")
                    .map_err(|e| TransferBuilderError::AmountParse(e.to_string()))?,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy::{
        primitives::utils::{parse_ether, parse_units},
        providers::ProviderBuilder,
        signers::k256::ecdsa::SigningKey,
    };
    use alloy_provider::{PendingTransactionConfig, ext::AnvilApi};
    use alloy_signer_local::LocalSigner;

    use super::*;
    use crate::eth::{
        config::EthereumConfig,
        constants::{ETH, USDT},
    };

    fn get_estimator() -> Eip1559Estimation {
        Eip1559Estimation {
            max_fee_per_gas: 20000000000u128,         // 20 gwei
            max_priority_fee_per_gas: 2000000000u128, // 2 gwei
        }
    }
    const ESTIMATED_GAS: u64 = 21000u64;

    #[test]
    fn erc20_with_eth_symbol_uses_token_builder() {
        let token = Token::new(USDT.address, "ETH".into(), 6);
        assert!(matches!(
            TransferBuilderFactory.create_builder(token.address),
            TransferBuilderType::Token(_)
        ));
    }

    #[tokio::test]
    async fn inexact_or_nonpositive_amount_fails_before_rpc() {
        use alloy::providers::RootProvider;
        let provider = RootProvider::<alloy::network::Ethereum>::new_http(
            "http://127.0.0.1:1".parse().unwrap(),
        )
        .erased();
        let mut builder = TxBuilder::new(provider);
        for (token, raw) in [
            (&*ETH, "-1"),
            (&*ETH, "0"),
            (&*ETH, "0.0000000000000000001"),
            (&*USDT, "1.2345678"),
            (&*USDT, "-1.2"),
        ] {
            let result = builder
                .create_transfer(TransferPayload {
                    token: token.clone(),
                    raw_amount: raw.into(),
                    sender: Address::ZERO,
                    recipient: Address::ZERO,
                    fee_mode: FeeMode::Standard,
                })
                .await;
            assert!(
                matches!(result, Err(TransferBuilderError::AmountParse(_))),
                "{raw}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn ordinary_review_uses_amount_and_recipient_from_signed_token_calldata() {
        use crate::eth::erc20_retriver::Erc20Contract::transferCall;
        use alloy::{
            consensus::Transaction, primitives::Bytes, providers::RootProvider,
            rpc::types::TransactionInput, sol_types::SolCall,
        };
        let anvil = alloy_node_bindings::Anvil::new()
            .path(EthereumConfig::default().anvil_bin())
            .chain_id(1)
            .spawn();
        let provider =
            RootProvider::<alloy::network::Ethereum>::new_http(anvil.endpoint_url()).erased();
        let signer = PrivateKeySigner::random();
        let sender = signer.address();
        let recipient = Address::repeat_byte(0xab);
        provider
            .anvil_set_balance(sender, U256::from(10).pow(U256::from(18)))
            .await
            .unwrap();
        // Return an ample token balance to the builder's balanceOf call.
        provider
            .anvil_set_code(
                USDT.address,
                Bytes::from_static(&[
                    0x63, 0xff, 0xff, 0xff, 0xff, 0x60, 0, 0x52, 0x60, 32, 0x60, 0, 0xf3,
                ]),
            )
            .await
            .unwrap();
        provider.anvil_mine(Some(1), None).await.unwrap();
        let mut builder = TxBuilder::new(provider);
        builder
            .create_transfer(TransferPayload {
                token: USDT.clone(),
                raw_amount: "1.234567".into(),
                sender,
                recipient,
                fee_mode: FeeMode::Standard,
            })
            .await
            .unwrap();
        let (_, original) = builder.review_pending().unwrap();
        assert!(original.contains("1.234567"));
        assert!(original.contains(&recipient.to_checksum(None)));
        let different = transferCall {
            _to: Address::repeat_byte(0xcd),
            _value: U256::from(7654321),
        };
        builder.pending.as_mut().unwrap().0.input =
            TransactionInput::new(different.abi_encode().into());
        let (_, details) = builder.review_pending().unwrap();
        let signed = builder.sign_pending_tx(&signer, 0).unwrap();
        let call = transferCall::abi_decode_validate(signed.input()).unwrap();
        assert_eq!(call._to, different._to);
        assert_eq!(call._value, U256::from(7654321));
        assert!(details.contains(&call._to.to_checksum(None)));
        assert!(details.contains("7.654321"));
        assert!(!details.contains("1.234567"));
    }

    struct TestContext {
        provider: DynProvider,
        ctx: TransferContext,
        alice: LocalSigner<SigningKey>,
        bob: LocalSigner<SigningKey>,
        token: Token,
        builder: TxBuilder,
    }

    async fn test_context(alice_balance: &str) -> TestContext {
        let config = EthereumConfig::default();
        let fork_url =
            std::env::var("SATELLION_TEST_ETH_RPC_URL").unwrap_or(config.rpc_url.clone());
        let provider = ProviderBuilder::new()
            .connect_anvil_with_config(|anvil| {
                anvil
                    .fork(fork_url)
                    .path(config.anvil_bin())
                    .timeout(30_000)
            })
            .erased();
        let ctx = TransferContext {
            provider: provider.clone(),
            nonce: 0,
            amount: U256::ZERO,
        };
        let alice = LocalSigner::random();
        let bob = LocalSigner::random();
        if alice_balance != "0" {
            provider
                .anvil_set_balance(alice.address(), parse_ether(alice_balance).unwrap())
                .await
                .unwrap();
        }
        let builder = TxBuilder::new(provider.clone());
        TestContext {
            provider,
            ctx,
            alice,
            bob,
            token: USDT.clone(),
            builder,
        }
    }

    #[tokio::test]
    async fn test_send_eth() {
        let TestContext {
            provider,
            alice,
            bob,
            mut builder,
            ..
        } = test_context("1").await;
        let raw_amount = "0.01".to_string(); // 0.01 ETH
        builder
            .create_transfer(TransferPayload {
                token: ETH.clone(),
                raw_amount,
                sender: alice.address(),
                recipient: bob.address(),
                fee_mode: FeeMode::Standard,
            })
            .await
            .unwrap();
        let tx_hash = builder
            .sign_and_send_tx(&alice)
            .await
            .expect("failed to send tx");
        provider
            .watch_pending_transaction(PendingTransactionConfig::new(tx_hash))
            .await
            .unwrap();
        let bob_balance = provider
            .get_balance(bob.address())
            .await
            .expect("failed to get bob balance");
        assert_eq!(bob_balance, parse_ether("0.01").unwrap());
    }

    #[tokio::test]
    async fn test_send_tokens() {
        let TestContext {
            token,
            provider,
            alice,
            bob,
            ..
        } = test_context("0.1").await;
        let mut builder = TxBuilder::new(provider.clone());
        let erc20_retriver = crate::eth::erc20_retriver::Erc20Retriever::new(provider.clone());
        let amount = "100.000000";
        provider
            .anvil_deal_erc20(
                alice.address(),
                token.address,
                parse_units(amount, token.decimals).unwrap().get_absolute(),
            )
            .await
            .unwrap();
        builder
            .create_transfer(TransferPayload {
                token: USDT.clone(),
                raw_amount: amount.to_string(),
                sender: alice.address(),
                recipient: bob.address(),
                fee_mode: FeeMode::Standard,
            })
            .await
            .unwrap();
        let tx_hash = builder.sign_and_send_tx(&alice).await.unwrap();
        let _tx_receipt = provider
            .watch_pending_transaction(PendingTransactionConfig::new(tx_hash))
            .await
            .unwrap();
        let balance = erc20_retriver
            .balances(bob.address(), vec![USDT.clone()])
            .await
            .unwrap();
        let token_balance = &balance[0];
        let recepien_balance = token_balance
            .token
            .get_balance(token_balance.balance)
            .to_string();
        assert_eq!(recepien_balance, amount);
    }

    #[tokio::test]
    async fn test_insufficient_token_balance_error() {
        let TestContext {
            token,
            provider,
            ctx,
            alice,
            bob,
            ..
        } = test_context("1").await;
        let deal_amount = "100";
        let transfer_amount = "1000";
        provider
            .anvil_deal_erc20(
                alice.address(),
                token.address,
                parse_units(deal_amount, token.decimals)
                    .unwrap()
                    .get_absolute(),
            )
            .await
            .unwrap();
        let req = TransferPayload {
            token: token.clone(),
            raw_amount: transfer_amount.to_string(),
            sender: alice.address(),
            recipient: bob.address(),
            fee_mode: FeeMode::Standard,
        };
        let ctx = TransferContext {
            amount: req.amount().unwrap(),
            ..ctx
        };
        let result = TokenTransferBuilder
            .check_balance(&req, &ctx, ESTIMATED_GAS, get_estimator())
            .await;
        match result {
            Ok(_) => panic!(
                "Expected balance check to fail with InsufficientTokens error, but it succeeded"
            ),
            Err(e) => {
                assert_eq!(e, TransferBuilderError::InsufficientTokens);
            }
        }
    }

    #[tokio::test]
    async fn test_token_transfer_insufficient_eth_for_gas_fees() {
        let TestContext {
            provider,
            token,
            ctx,
            alice,
            bob,
            ..
        } = test_context("0").await;
        let token_builder = TokenTransferBuilder;
        let deal_amount = "1000";
        let transfer_amount = "100";
        provider
            .anvil_deal_erc20(
                alice.address(),
                token.address,
                parse_units(deal_amount, token.decimals)
                    .unwrap()
                    .get_absolute(),
            )
            .await
            .unwrap();
        let req = TransferPayload {
            token: token.clone(),
            raw_amount: transfer_amount.to_string(),
            sender: alice.address(),
            recipient: bob.address(),
            fee_mode: FeeMode::Standard,
        };
        let ctx = TransferContext {
            amount: req.amount().unwrap(),
            ..ctx
        };
        let result = token_builder
            .check_balance(&req, &ctx, ESTIMATED_GAS, get_estimator())
            .await;
        match result {
            Ok(_) => panic!(
                "Expected balance check to fail with InsufficientForGas error due to zero ETH, but it succeeded"
            ),
            Err(e) => {
                match e {
                    TransferBuilderError::InsufficientGas {
                        current_balance,
                        estimated_fee,
                    } => {
                        // Verify we have zero balance but need fees
                        let balance_f64: f64 = current_balance.parse().unwrap();
                        let fee_f64: f64 = estimated_fee.parse().unwrap();
                        assert_eq!(balance_f64, 0.0, "Balance should be zero");
                        assert!(fee_f64 > 0.0, "Fee should be positive");
                    }
                    other => panic!("Expected InsufficientForGas error, but got: {:?}", other),
                }
            }
        }
    }

    #[tokio::test]
    async fn test_insufficient_ether_balance_error() {
        let TestContext {
            ctx, alice, bob, ..
        } = test_context("0.5").await;
        let req = TransferPayload {
            token: ETH.clone(),
            raw_amount: "1.0".to_string(), // 1 ETH transfer
            sender: alice.address(),
            recipient: bob.address(),
            fee_mode: FeeMode::Standard,
        };
        let ctx = TransferContext {
            amount: req.amount().unwrap(),
            ..ctx
        };
        let result = EtherTransferBuilder
            .check_balance(&req, &ctx, ESTIMATED_GAS, get_estimator())
            .await;
        match result {
            Ok(_) => panic!(
                "Expected balance check to fail with InsufficientEth error, but it succeeded"
            ),
            Err(e) => {
                match e {
                    TransferBuilderError::InsufficientEther { max_sendable, .. } => {
                        // Verify the max sendable amount is reasonable (should be less than 0.5 ETH
                        // minus gas fees)
                        let max_sendable_f64: f64 = max_sendable.parse().unwrap();
                        assert!(
                            max_sendable_f64 < 0.5,
                            "Max sendable should be less than 0.5 ETH"
                        );
                        assert!(max_sendable_f64 > 0.0, "Max sendable should be positive");
                    }
                    other => panic!("Expected InsufficientEth error, but got: {:?}", other),
                }
            }
        }
    }
}
