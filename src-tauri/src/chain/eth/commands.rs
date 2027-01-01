use alloy::{
    eips::{BlockId, BlockNumberOrTag},
    primitives::utils::format_units,
    providers::Provider,
};
use alloy_provider::{DynProvider, ext::AnvilApi};
use specta::specta;

use crate::{
    chain_trait::{AssetTracker, SecureKey},
    config::BlockChain,
    eth::{
        self, PriceFeed, SubmissionQueue,
        constants::{ETH, ETH_USD_PRICE_FEED},
        dtos::{
            EthereumActiveAccountView, NetworkStatus, TokenBalance, TrackedTokenInfo,
            TransferEstimation, TransferRequest, WalletBalance,
        },
        erc20_retriver::Erc20Retriever,
        transfer_builder::TransferPayload,
        wallet::parse_addres,
    },
    native_approval,
    repository::{EthChainData, NewTx, TxDirection, TxRepository, TxStatus},
    session::SK,
    utils,
};

#[specta]
#[tauri::command]
#[tracing::instrument(name = "ethereum_account_info", skip_all, err)]
pub async fn ethereum_account_info(
    sk: tauri::State<'_, SK>,
) -> Result<EthereumActiveAccountView, String> {
    let mut sk = sk.lock().await;
    let wallet = sk.wallet()?;
    let prk = wallet.eth.prk()?;
    let account = wallet.eth.active_account()?;

    Ok(EthereumActiveAccountView {
        index: account.index,
        address: prk.expose().address().to_string(),
    })
}

#[specta]
#[tauri::command]
#[tracing::instrument(name = "get_network_status", skip_all, err)]
pub async fn get_network_status(
    provider: tauri::State<'_, DynProvider>,
) -> Result<NetworkStatus, String> {
    let block = provider
        .get_block(BlockId::Number(BlockNumberOrTag::Latest))
        .await
        .map_err(|e| e.to_string())?;
    if block.is_none() {
        return Err("Block not found".to_string());
    }
    let block = block.unwrap();
    Ok(NetworkStatus {
        block_number: block.header.number.to_string(),
        block_hash: block.header.hash.to_string(),
        base_fee_per_gas: block.header.base_fee_per_gas.map(|fee| fee.to_string()),
    })
}

#[specta]
#[tauri::command]
#[tracing::instrument(name = "get_wallet_balance", skip_all, err)]
pub async fn get_wallet_balance(
    address: String,
    provider: tauri::State<'_, DynProvider>,
    erc20_retriever: tauri::State<'_, Erc20Retriever>,
    tx_repository: tauri::State<'_, TxRepository>,
    sk: tauri::State<'_, SK>,
) -> Result<WalletBalance, String> {
    let mut sk = sk.lock().await;
    let wallet = sk.wallet()?;

    let provider = provider.inner();
    eth::require_chain(provider, 1).await?;
    let address = parse_addres(&address)?;
    let wei_balance = provider
        .get_balance(address)
        .await
        .map_err(|e| e.to_string())?;

    let token_balances = erc20_retriever
        .balances(address, wallet.eth.active_tracked_tokens()?.to_vec())
        .await
        .map_err(|e| e.to_string())?;

    let mut token_balances: Vec<TokenBalance> = token_balances
        .iter()
        .map(|b| TokenBalance {
            balance: b.token.get_balance(b.balance).to_string(),
            symbol: b.token.symbol.clone(),
            decimals: b.token.decimals,
            address: b.token.address.to_string(),
        })
        .collect();
    let eth = eth::constants::ETH.clone();

    let eth_balance = format_units(wei_balance, "ether").map_err(|e| e.to_string())?;
    token_balances.push(TokenBalance {
        balance: eth_balance,
        symbol: eth.symbol.clone(),
        decimals: eth.decimals,
        address: eth.address.to_string(),
    });

    wallet.persist()?;
    let name = wallet.name.clone();
    let account = wallet.eth.active_account as i32;
    let access = sk.unexpired_session()?.access().clone();
    drop(sk);
    // Receipt checks are best-effort and must not hold the wallet lock.
    tokio::select! {
        biased;
        _ = access.cancelled() => return Err("Wallet locked".into()),
        result = tokio::time::timeout(std::time::Duration::from_secs(2),
            reconcile_receipts(provider, &tx_repository, &name, account, address)) => {
                if !matches!(result, Ok(Ok(()))) {
                    tracing::warn!("Some transaction receipts remain unresolved");
                }
            }
    }
    Ok(WalletBalance {
        wei: wei_balance.to_string(),
        tokens: token_balances,
    })
}

/// Reconcile positive evidence only. Absence is not proof a payment failed.
/// A mined receipt (including a revert) consumes the sender's nonce.
pub(super) async fn reconcile_receipts(
    provider: &DynProvider,
    repo: &TxRepository,
    wallet: &str,
    account: i32,
    address: alloy::primitives::Address,
) -> Result<(), String> {
    use futures::StreamExt;
    let sender = address.to_string();
    let rows = repo.unresolved(wallet, BlockChain::Ethereum, account)?;
    let pending: Vec<_> = rows
        .iter()
        .filter(|row| row.from_address.as_deref() == Some(&sender))
        .filter_map(|row| {
            Some((
                row.tx_hash.parse::<alloy::primitives::B256>().ok()?,
                serde_json::from_str::<EthChainData>(&row.chain_data)
                    .ok()?
                    .nonce,
            ))
        })
        .collect();
    let mut checks = futures::stream::iter(pending.iter().copied())
        .map(|(hash, nonce)| async move {
            let receipt = provider.get_transaction_receipt(hash).await.ok()??;
            if receipt.transaction_hash != hash
                || receipt.from != address
                || receipt.block_hash.is_none()
            {
                return None;
            }
            let height = i64::try_from(receipt.block_number?).ok()?;
            Some((hash, nonce, height, receipt.status()))
        })
        .buffer_unordered(4);
    while let Some(observation) = checks.next().await {
        let Some((hash, nonce, height, success)) = observation else {
            continue;
        };
        let status = if success {
            TxStatus::Confirmed
        } else {
            TxStatus::Failed
        };
        repo.update_status(
            wallet,
            BlockChain::Ethereum,
            &hash.to_string(),
            status,
            Some(height),
            Some(utils::now() as i64),
        )?;
        for (other, _) in pending
            .iter()
            .filter(|(other, n)| *other != hash && *n == nonce)
        {
            repo.update_status(
                wallet,
                BlockChain::Ethereum,
                &other.to_string(),
                TxStatus::Replaced,
                None,
                None,
            )?;
        }
    }
    Ok(())
}

#[specta]
#[tauri::command]
#[tracing::instrument(name = "estimate_transfer", skip_all, err)]
pub async fn estimate_transfer(
    req: TransferRequest,
    tx_builder: tauri::State<'_, tokio::sync::Mutex<eth::TxBuilder>>,
    sk: tauri::State<'_, SK>,
    price_feed: tauri::State<'_, PriceFeed>,
) -> Result<TransferEstimation, String> {
    let TransferRequest {
        amount,
        fee_mode,
        recipient,
        token_address,
    } = req;
    let mut sk = sk.lock().await;
    let wallet = sk.wallet()?;
    let prk = wallet.eth.prk()?;
    let sender = prk.expose().address();
    let recipient = parse_addres(&recipient)?;
    let token_address = parse_addres(&token_address)?;

    let token = if token_address != ETH.address {
        let tracked_tokens = wallet.eth.active_tracked_tokens()?;
        if let Some(t) = tracked_tokens.iter().find(|t| t.address == token_address) {
            t.clone()
        } else {
            return Err(format!(
                "Token with address '{}' not found in tracked tokens.",
                token_address
            ));
        }
    } else {
        ETH.clone()
    };

    let mut builder = tx_builder.try_lock().map_err(|e| e.to_string())?;
    let res = builder
        .create_transfer(TransferPayload {
            token,
            raw_amount: amount,
            sender,
            recipient,
            fee_mode,
        })
        .await
        .map_err(|e| e.to_string())?;

    let eth_price = price_feed.get_price(ETH_USD_PRICE_FEED).await?;

    let fee_in_eth = format_units(res.fee_ceiling, "ether").map_err(|e| e.to_string())?;
    let eth_price_f64: f64 = eth_price
        .parse()
        .map_err(|_| "Failed to parse ETH price".to_string())?;
    let fee_in_eth_f64: f64 = fee_in_eth
        .parse()
        .map_err(|_| "Failed to parse fee".to_string())?;
    let fee_in_usd = eth_price_f64 * fee_in_eth_f64;

    let fee_ceiling_u64 = res.fee_ceiling.saturating_to::<u64>() / 10u64.pow(9);
    Ok(TransferEstimation {
        estimated_gas: res.estimated_gas.to_string(),
        max_fee_per_gas: res.estimator.max_fee_per_gas.to_string(),
        fee_ceiling: fee_ceiling_u64.to_string(),
        fee_in_usd,
    })
}

#[specta]
#[tauri::command]
#[tracing::instrument(name = "execute_transfer", skip_all, err)]
pub async fn execute_transfer(
    submissions: tauri::State<'_, SubmissionQueue>,
    app: tauri::AppHandle,
    builder: tauri::State<'_, tokio::sync::Mutex<eth::TxBuilder>>,
    sk: tauri::State<'_, SK>,
    tx_repository: tauri::State<'_, TxRepository>,
) -> Result<String, String> {
    let mut builder = builder.try_lock().map_err(|e| e.to_string())?;
    let (meta, mut details) = builder.review_pending()?;
    let access = {
        let mut keeper = sk.lock().await;
        let session = keeper.unexpired_session()?;
        tx_repository.warn_on_retry(
            &mut details,
            &session.wallet.name,
            BlockChain::Ethereum,
            session.wallet.eth.active_account as i32,
            Some(&meta.recipient.to_string()),
            meta.amount.to_string(),
        )?;
        session.access().clone()
    };
    if meta.token.address != ETH.address {
        let decimals =
            eth::erc20_retriver::new_contract_api(builder.provider().clone(), meta.token.address)
                .decimals()
                .call()
                .await
                .map_err(|_| "Could not confirm token scale")?;
        if decimals != meta.token.decimals {
            builder.discard_pending();
            return Err("Token decimals changed. Check the asset before sending.".into());
        }
    }
    let action = if meta.token.address == ETH.address {
        "Send ETH"
    } else {
        "Send tokens"
    };
    match native_approval::confirm(&app, "Review transfer", &details, action, || {
        if access.is_cancelled() {
            return Err("The wallet locked before approval".into());
        }
        Ok(())
    })
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            builder.discard_pending();
            return Err("User rejected the wallet action".into());
        }
        Err(error) => {
            builder.discard_pending();
            return Err(error);
        }
    }
    let (hash, (wallet_name, _)) = submissions
        .submission(&access, None)
        .submit_transfer(
            &mut builder,
            meta.sender,
            &sk,
            |hash, wallet_name, account| {
                let chain_data = EthChainData {
                    nonce: meta.nonce,
                    token_address: meta.token.address.to_string(),
                    token_symbol: meta.token.symbol.clone(),
                    token_decimals: meta.token.decimals,
                    amount_base_units: meta.amount.to_string(),
                    max_fee_per_gas: meta.max_fee_per_gas.to_string(),
                    max_priority_fee_per_gas: meta.max_priority_fee_per_gas.to_string(),
                    gas_limit: meta.gas_limit.to_string(),
                };
                let fee_wei = u128::from(meta.gas_limit)
                    .checked_mul(meta.max_fee_per_gas)
                    .ok_or("Fee overflow")?;
                tx_repository.stage(NewTx {
                    wallet_name: wallet_name.to_owned(),
                    chain: BlockChain::Ethereum,
                    account_index: account as i32,
                    tx_hash: hash.to_string(),
                    direction: TxDirection::Outgoing,
                    status: TxStatus::Uncertain,
                    from_address: Some(meta.sender.to_string()),
                    to_address: Some(meta.recipient.to_string()),
                    amount: meta.amount.to_string(),
                    fee: Some(fee_wei.to_string()),
                    block_height: None,
                    chain_data: serde_json::to_value(chain_data)
                        .map_err(|_| "Cannot encode Ethereum history")?,
                    created_at: utils::now() as i64,
                })
            },
        )
        .await?;
    let hash_str = hash.to_string();
    tx_repository.accepted(&wallet_name, BlockChain::Ethereum, &hash_str);
    Ok(hash_str)
}

#[specta]
#[tauri::command]
#[tracing::instrument(name = "track_token", skip_all, err)]
pub async fn track_token(
    address: String,
    erc20_retriever: tauri::State<'_, Erc20Retriever>,
    sk: tauri::State<'_, SK>,
) -> Result<TrackedTokenInfo, String> {
    let mut sk = sk.lock().await;
    let wallet = sk.wallet()?;

    let address = parse_addres(&address)?;
    let token_info = erc20_retriever
        .token_info(address)
        .await
        .map_err(|e| format!("Failed to fetch token info: {}", e))?;

    wallet.mutate_eth(|eth| {
        eth.track(crate::eth::token::Token {
            address,
            symbol: token_info.symbol.clone(),
            decimals: token_info.decimals as u8,
        })?;
        Ok(())
    })?;

    Ok(TrackedTokenInfo {
        chain: BlockChain::Ethereum,
        symbol: token_info.symbol,
        decimals: token_info.decimals as i32,
    })
}

#[specta]
#[tauri::command]
#[tracing::instrument(name = "untrack_token", skip_all, err)]
pub async fn untrack_token(token_address: String, sk: tauri::State<'_, SK>) -> Result<(), String> {
    let mut sk = sk.lock().await;
    let wallet = sk.wallet()?;

    let address = parse_addres(&token_address)?;
    let token = wallet
        .eth
        .get_tracked_token(address)
        .ok_or("Token with this address hasn't been tracked")?
        .clone();

    wallet.mutate_eth(|eth| {
        eth.untrack(token)?;
        Ok(())
    })?;
    Ok(())
}

#[specta]
#[tauri::command]
#[tracing::instrument(name = "anvil_set_initial_balances", skip_all, err)]
pub async fn anvil_set_initial_balances(
    address: String,
    provider: tauri::State<'_, DynProvider>,
) -> Result<String, String> {
    use alloy::primitives::utils::{parse_ether, parse_units};

    use crate::eth::constants::USDT;

    let p = provider.inner();
    let addr = parse_addres(&address)?;
    let token = USDT.clone();

    p.anvil_set_balance(addr, parse_ether("10").unwrap())
        .await
        .map_err(|e| format!("Failed to set ETH balance: {}", e))?;
    p.anvil_deal_erc20(
        addr,
        token.address,
        parse_units("9999999", token.decimals)
            .unwrap()
            .get_absolute(),
    )
    .await
    .map_err(|e| format!("Failed to set USDT balance: {}", e))?;

    Ok("Initial balances set successfully: 10 ETH and 9,999,999 USDT".to_string())
}
