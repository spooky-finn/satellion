use alloy::{
    eips::{BlockId, BlockNumberOrTag},
    primitives::{
        Address, B256,
        utils::{format_units, parse_units},
    },
    providers::Provider,
};
use alloy_provider::{DynProvider, ext::AnvilApi};
use specta::specta;

use crate::{
    chain_trait::{AccountIndex, AssetTracker, SecureKey},
    config::BlockChain,
    eth::{
        self, PriceFeed,
        constants::{ETH, ETH_USD_PRICE_FEED},
        dtos::{
            EthereumActiveAccountView, NetworkStatus, TokenBalance, TrackedTokenInfo,
            TransferEstimation, TransferRequest, WalletBalance,
        },
        erc20_retriver::Erc20Retriever,
        submission::submit_transaction,
        transfer_builder::TransferPayload,
        wallet::parse_addres,
    },
    native_approval,
    repository::{EthChainData, NewTx, TxDirection, TxRepository, TxStatus},
    session::{SK, SessionAccess},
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
    sk: tauri::State<'_, SK>,
) -> Result<WalletBalance, String> {
    let mut sk = sk.lock().await;
    let wallet = sk.wallet()?;

    let provider = provider.inner();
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
    Ok(WalletBalance {
        wei: wei_balance.to_string(),
        tokens: token_balances,
    })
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
    app: tauri::AppHandle,
    builder: tauri::State<'_, tokio::sync::Mutex<eth::TxBuilder>>,
    sk: tauri::State<'_, SK>,
    tx_repository: tauri::State<'_, TxRepository>,
) -> Result<String, String> {
    let mut builder = builder.try_lock().map_err(|e| e.to_string())?;
    let (sender, details) = builder.review_pending()?;
    let access = sk.lock().await.unexpired_session()?.access().clone();
    match native_approval::confirm(&app, "Send Ethereum transaction", &details, "Send", || {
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
    let (hash, (wallet_name, account)) =
        submit_transfer(&mut builder, sender, &sk, &access).await?;
    let hash_str = hash.to_string();

    if let Some(meta) = builder.take_pending_meta() {
        let chain_data = EthChainData {
            nonce: meta.nonce,
            token_address: meta.payload.token.address.to_string(),
            token_symbol: meta.payload.token.symbol.clone(),
            token_decimals: meta.payload.token.decimals,
            max_fee_per_gas: meta.metadata_max_fee_per_gas.to_string(),
            max_priority_fee_per_gas: meta.metadata_max_priority_fee_per_gas.to_string(),
            gas_limit: meta.metadata_estimated_gas.to_string(),
        };
        let fee_wei = meta.metadata_estimated_gas as u128 * meta.metadata_max_fee_per_gas;
        let _ = tx_repository.insert(NewTx {
            wallet_name,
            chain: BlockChain::Ethereum,
            account_index: account as i32,
            tx_hash: hash_str.clone(),
            direction: TxDirection::Outgoing,
            status: TxStatus::Pending,
            from_address: Some(meta.payload.sender.to_string()),
            to_address: Some(meta.payload.recipient.to_string()),
            amount: parse_units(&meta.payload.raw_amount, meta.payload.token.decimals)
                .map(|u| u.get_absolute().try_into().unwrap_or(i64::MAX))
                .unwrap_or(0),
            fee: Some(fee_wei.min(i32::MAX as u128) as i32),
            block_height: None,
            chain_data: serde_json::to_value(chain_data).unwrap_or_default(),
            created_at: utils::now() as i64,
        });
    }

    Ok(hash_str)
}

pub(super) async fn submit_transfer(
    builder: &mut eth::TxBuilder,
    sender: Address,
    sk: &SK,
    access: &SessionAccess,
) -> Result<(B256, (String, AccountIndex)), String> {
    submit_transaction(
        access,
        None,
        async {
            let nonce = builder.pending_nonce(sender).await?;
            let (signed, context) = sk.lock().await.with_current_session(access, |session| {
                let key = session.wallet.eth.prk()?;
                let signed = builder.sign_pending_tx(key.expose(), nonce)?;
                Ok((
                    signed,
                    (
                        session.wallet.name.clone(),
                        session.wallet.eth.active_account,
                    ),
                ))
            })?;
            Ok((builder.provider().clone(), signed, context))
        },
        |_| Ok(()),
    )
    .await
    .map_err(|error| error.to_string())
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
