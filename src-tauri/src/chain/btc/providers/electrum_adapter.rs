use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};

use bitcoin::{
    TxOut, Txid,
    block::Header,
    consensus::deserialize,
    hashes::{Hash, sha256},
    hex::FromHex,
};
use serde::Deserialize;
use serde_json::json;

use crate::chain::btc::{
    account::AddressPathMap, config::BitcoinConfig, providers::electrum_client::ElectrumClient,
    utxo::Utxo,
};

pub struct ElectrumAdapter {
    client: ElectrumClient,
}

impl ElectrumAdapter {
    pub fn new(config: BitcoinConfig) -> Self {
        Self {
            client: ElectrumClient::new(config),
        }
    }

    pub fn new_tor(proxy: &str) -> Self {
        Self {
            client: ElectrumClient::new_tor(proxy),
        }
    }

    pub async fn estimate_fee(&self, blocks: u32) -> Result<f64, String> {
        let raw = self
            .client
            .request("blockchain.estimatefee", vec![json!(blocks)])
            .await?;
        raw.as_f64()
            .map(|btc_per_kb| btc_per_kb * 100_000.0)
            .ok_or_else(|| "invalid fee response".to_string())
    }

    pub async fn network_status(&self) -> Result<(u32, String), String> {
        let raw = self
            .client
            .request("blockchain.headers.subscribe", vec![])
            .await?;
        let tip: RawHeaderSubscription =
            serde_json::from_value(raw).map_err(|e| format!("parse header subscription: {e}"))?;
        let header_bytes =
            Vec::<u8>::from_hex(&tip.hex).map_err(|e| format!("parse block header hex: {e}"))?;
        let header: Header =
            deserialize(&header_bytes).map_err(|e| format!("parse block header: {e}"))?;

        Ok((tip.height, header.block_hash().to_string()))
    }

    /// Batch query the activity flag for the given addresses. Uses
    /// `blockchain.scripthash.get_history` (much smaller payload than
    /// `listunspent` for empty addresses) and returns one boolean per input
    /// address, in the same order.
    pub async fn batch_has_activity(
        &self,
        addresses: &[bitcoin::Address],
    ) -> Result<Vec<bool>, String> {
        if addresses.is_empty() {
            return Ok(vec![]);
        }
        let calls: Vec<_> = addresses
            .iter()
            .map(|a| {
                (
                    "blockchain.scripthash.get_history",
                    vec![json!(scripthash(a))],
                )
            })
            .collect();
        let results = self.client.batch(calls).await?;
        results
            .into_iter()
            .map(|r| {
                r.as_array()
                    .map(|a| !a.is_empty())
                    .ok_or_else(|| "get_history: expected array".to_string())
            })
            .collect()
    }

    pub async fn get_utxos(&self, address_path_map: AddressPathMap) -> Result<Vec<Utxo>, String> {
        let addresses: Vec<_> = address_path_map.keys().collect();
        let calls: Vec<_> = addresses
            .iter()
            .map(|a| {
                (
                    "blockchain.scripthash.listunspent",
                    vec![json!(scripthash(a))],
                )
            })
            .collect();

        let results = self.client.batch(calls).await?;
        let mut all = Vec::new();

        for (address, raw) in addresses.iter().zip(results) {
            let utxos: Vec<RawUtxo> =
                serde_json::from_value(raw).map_err(|e| format!("parse utxos: {e}"))?;
            let derivation = address_path_map[*address].clone();
            for u in utxos {
                let txid = Txid::from_str(&u.tx_hash).map_err(|e| format!("txid: {e}"))?;
                all.push(Utxo {
                    tx_id: txid,
                    vout: u.tx_pos,
                    output: TxOut {
                        value: bitcoin::Amount::from_sat(u.value),
                        script_pubkey: address.script_pubkey(),
                    },
                    derivation: derivation.clone(),
                    height: u.height,
                });
            }
        }
        // The listunspent response is only an index. Check the referenced
        // transactions before trusting amounts or deriving signing inputs.
        let mut seen = HashSet::new();
        let mut transactions = HashSet::new();
        for coin in &all {
            if !seen.insert((coin.tx_id, coin.vout)) {
                return Err("Duplicate Electrum output".into());
            }
            transactions.insert(coin.tx_id);
        }
        let ids: Vec<_> = transactions.into_iter().collect();
        let mut previous = HashMap::new();
        for chunk in ids.chunks(8) {
            let raw = self
                .client
                .batch(
                    chunk
                        .iter()
                        .map(|id| ("blockchain.transaction.get", vec![json!(id.to_string())]))
                        .collect(),
                )
                .await?;
            for (id, value) in chunk.iter().zip(raw) {
                let hex = value.as_str().ok_or("Invalid previous transaction")?;
                let tx: bitcoin::Transaction = bitcoin::consensus::encode::deserialize_hex(hex)
                    .map_err(|_| "Invalid previous transaction")?;
                if tx.compute_txid() != *id {
                    return Err("Previous transaction ID mismatch".into());
                }
                previous.insert(*id, tx);
            }
        }
        for coin in &all {
            if previous
                .get(&coin.tx_id)
                .and_then(|tx| tx.output.get(coin.vout as usize))
                != Some(&coin.output)
            {
                return Err("Electrum output does not match its previous transaction".into());
            }
        }
        Ok(all)
    }

    pub async fn broadcast_tx(&self, tx: &bitcoin::Transaction) -> Result<String, String> {
        let hex = bitcoin::consensus::encode::serialize_hex(tx);
        let raw = self
            .client
            .request("blockchain.transaction.broadcast", vec![json!(hex)])
            .await?;
        let expected = tx.compute_txid();
        if raw.as_str().and_then(|s| s.parse::<Txid>().ok()) != Some(expected) {
            return Err(format!(
                "Broadcast uncertain. Check transaction {expected} before retrying."
            ));
        }
        Ok(expected.to_string())
    }
}

#[derive(Deserialize)]
struct RawUtxo {
    tx_hash: String,
    tx_pos: u32,
    value: u64,
    height: u32,
}

#[derive(Deserialize)]
struct RawHeaderSubscription {
    height: u32,
    hex: String,
}

fn scripthash(address: &bitcoin::Address) -> String {
    let script = address.script_pubkey();
    let mut hash = sha256::Hash::hash(script.as_bytes()).to_byte_array();
    hash.reverse();
    hash.iter().map(|b| format!("{b:02x}")).collect()
}
