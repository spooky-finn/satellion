use std::time::Duration;

use alloy::{
    consensus::TxEnvelope, primitives::B256, providers::RootProvider, rpc::client::RpcClient,
};
use alloy_provider::{DynProvider, Provider, ProviderBuilder};
use tauri::Url;

#[cfg(test)]
use crate::eth::config::EthereumConfig;
use crate::{config::Config, sys::paths};

pub(super) async fn broadcast_signed(
    provider: &DynProvider,
    tx: TxEnvelope,
) -> Result<B256, String> {
    let expected = *tx.tx_hash();
    let pending = provider.send_tx_envelope(tx).await.map_err(|_| {
        format!("RPC did not confirm broadcast. Check transaction {expected} before retrying.")
    })?;
    if pending.tx_hash() != &expected {
        return Err(format!(
            "RPC returned an unexpected hash. Check transaction {expected} before retrying."
        ));
    }
    Ok(expected)
}

pub(super) async fn checked_http_provider(url: &str, chain: u32) -> Result<DynProvider, String> {
    let provider = http_provider(url, None)?;
    require_chain(&provider, chain).await?;
    Ok(provider)
}

pub(crate) fn endpoint(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "Invalid Ethereum RPC URL")?;
    let local_test = cfg!(test)
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost"));
    if (url.scheme() != "https" && !local_test)
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("Use an HTTPS Ethereum RPC URL without user information or fragment".into());
    }
    Ok(url)
}

pub(crate) fn tor_address(proxy: &str) -> Result<std::net::SocketAddr, String> {
    proxy
        .strip_prefix("socks5://")
        .and_then(|s| s.parse::<std::net::SocketAddr>().ok())
        .filter(|s| s.ip().is_loopback() && s.port() != 0)
        .ok_or_else(|| "Tor requires a local SOCKS5 address and port".to_owned())
}

fn http_provider(raw: &str, proxy: Option<&str>) -> Result<DynProvider, String> {
    let url = endpoint(raw)?;
    let mut client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(12));
    if let Some(proxy) = proxy {
        let address = tor_address(proxy)?;
        client = client.proxy(
            reqwest::Proxy::all(format!("socks5h://{address}")).map_err(|_| "Invalid Tor proxy")?,
        );
    }
    let client = client
        .build()
        .map_err(|_| "Could not start the Ethereum RPC client")?;
    Ok(RootProvider::new(RpcClient::new_http_with_client(client, url)).erased())
}

pub(crate) async fn require_chain(provider: &DynProvider, chain: u32) -> Result<(), String> {
    let actual_chain = provider
        .get_chain_id()
        .await
        .map_err(|_| "Could not verify the network of the Ethereum RPC")?;
    if actual_chain != u64::from(chain) {
        return Err(format!(
            "Ethereum RPC reports chain {actual_chain}; expected {chain}"
        ));
    }
    Ok(())
}

pub fn select_provider(config: Config) -> Result<DynProvider, String> {
    if config.eth.anvil {
        if !cfg!(debug_assertions) || config.tor.enabled {
            return Err("Anvil requires a development build without Tor".into());
        }
        return Ok(new_provider_anvil());
    }
    http_provider(
        &config.eth.rpc_url,
        config
            .tor
            .enabled
            .then_some(config.tor.socks5_proxy.as_str()),
    )
}

#[cfg(test)]
pub fn new_provider(config: EthereumConfig) -> DynProvider {
    http_provider(&config.rpc_url, None).expect("valid test provider")
}

pub fn new_provider_batched(provider: DynProvider) -> DynProvider {
    ProviderBuilder::new()
        .layer(alloy::providers::layers::CallBatchLayer::new().wait(Duration::from_millis(50)))
        .connect_provider(provider)
        .erased()
}

/// May panic if anvil is not installed
pub fn new_provider_anvil() -> DynProvider {
    let rpc_url = "https://reth-ethereum.ithaca.xyz/rpc";
    ProviderBuilder::new()
        .connect_anvil_with_config(|anvil| anvil.fork(rpc_url).path(paths::anvil_bin()))
        .erased()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_rejects_insecure_or_ambiguous_endpoints() {
        assert!(endpoint("https://rpc.example/path").is_ok());
        for url in [
            "http://rpc.example",
            "file:///tmp/rpc",
            "https://user@rpc.example",
            "https://rpc.example/#fragment",
        ] {
            assert!(endpoint(url).is_err());
        }
    }

    #[tokio::test]
    async fn rejects_a_different_live_chain() {
        let anvil = alloy_node_bindings::Anvil::new()
            .path(paths::anvil_bin())
            .chain_id(42)
            .spawn();
        let provider = http_provider(&anvil.endpoint(), None).unwrap();
        assert!(require_chain(&provider, 1).await.is_err());
        require_chain(&provider, 42).await.unwrap();
    }
}
