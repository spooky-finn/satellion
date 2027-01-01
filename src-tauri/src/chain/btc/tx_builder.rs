use bitcoin::{
    Address, OutPoint, Sequence, Transaction, TxIn, TxOut, Witness,
    absolute::LockTime,
    address::NetworkChecked,
    bip32::{KeySource, Xpriv},
    key::Secp256k1,
    psbt::Psbt,
    transaction::Version,
};
use miniscript::psbt::PsbtExt;

use crate::{
    chain::btc::{
        Prk,
        account::{Account, UtxoSelectionStrategy},
        config::BitcoinConfig,
        key_derivation::{Change, KeyDerivationPath, LabeledKeyDerivationPath, Proposal},
    },
    chain_trait::SecureKey,
};

const UTXO_DUST_VALUE: u64 = 330;

pub struct BuildPsbtParams<'a> {
    pub sweep: bool,
    pub send_value_sat: u64,
    pub recipient: Address<NetworkChecked>,
    pub utxo_selection_method: UtxoSelectionStrategy,
    pub miner_fee_vbytes: f64,
    pub config: BitcoinConfig,
    pub account: &'a Account,
    pub xpriv: &'a Xpriv,
}

#[derive(Debug, Clone)]
pub struct BuildTxResult {
    pub psbt: Psbt,
    pub change_key_path: LabeledKeyDerivationPath,
    pub fee: u32,
    /// Resolved recipient address (None for CPFP-style txs with no external
    /// payee).
    pub recipient: Option<String>,
    /// Amount paid to the recipient in satoshis (0 for CPFP).
    pub send_value_sat: u64,
}

const MIN_RELAY_FEE: u32 = 16;

/// A payment always has a recipient output and may also have internal change.
pub fn build_psbt(p: &BuildPsbtParams) -> Result<BuildTxResult, String> {
    let set = &p.account.utxo_set;
    let utxos = match &p.utxo_selection_method {
        UtxoSelectionStrategy::Manual(ids) => set.select_manual(ids)?,
        UtxoSelectionStrategy::Auto if p.sweep => {
            return Err("Select inputs explicitly for a sweep".into());
        }
        UtxoSelectionStrategy::Auto => {
            // Include fees in the selection target. Raise the target if covering it
            // requires additional inputs. Bound retries for fragmented wallets.
            let mut count = 1;
            let mut selected = vec![];
            for _ in 0..8 {
                let target = p
                    .send_value_sat
                    .checked_add(estimated_fee(count, 2, p.miner_fee_vbytes)?)
                    .ok_or("Invalid amount")?;
                selected = set.select_automatically(target);
                if selected.len() <= count {
                    break;
                }
                count = selected.len();
            }
            selected
        }
    };
    if utxos.is_empty() {
        return Err("Select inputs covering the amount and miner fee".into());
    }
    let total_input = utxos
        .iter()
        .try_fold(0u64, |sum, u| sum.checked_add(u.output.value.to_sat()))
        .ok_or("Invalid input total")?;
    let amounts = resolve_amounts(
        total_input,
        utxos.len(),
        p.send_value_sat,
        p.miner_fee_vbytes,
        p.sweep,
        p.recipient.script_pubkey().minimal_non_dust().to_sat(),
    )?;
    let output_count = if amounts.has_change { 2 } else { 1 };

    let input: Vec<TxIn> = utxos
        .iter()
        .map(|utxo| TxIn {
            previous_output: OutPoint {
                txid: utxo.tx_id,
                vout: utxo.vout,
            },
            script_sig: bitcoin::ScriptBuf::new(),
            // Signal opt-in RBF so the user can replace the tx via fee-bump
            // before it confirms (BIP125).
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: Witness::new(),
        })
        .collect();

    let mut output: Vec<TxOut> = Vec::with_capacity(output_count);

    let change_index = p.account.keychain.next_unused_index(Change::Internal);
    let change_key_path = KeyDerivationPath::new(
        Proposal::Taproot,
        p.config.network(),
        p.account.index,
        Change::Internal,
        change_index,
    );

    if amounts.has_change {
        let change_child_key = change_key_path
            .derive(p.xpriv)
            .map_err(|e| format!("failed to derive change key: {e}"))?;
        output.push(TxOut {
            value: bitcoin::Amount::from_sat(amounts.change_value_sat),
            script_pubkey: change_child_key.taproot_address.script_pubkey(),
        });
    }

    // Create the recipient output
    output.push(TxOut {
        value: bitcoin::Amount::from_sat(amounts.send_value_sat),
        script_pubkey: p.recipient.script_pubkey(),
    });

    // Create PSBT from unsigned transaction
    let mut psbt = Psbt::from_unsigned_tx(Transaction {
        version: Version::TWO,
        lock_time: LockTime::ZERO,
        input,
        output,
    })
    .map_err(|e| format!("Failed to create PSBT: {e}"))?;

    // Add witness UTXOs and BIP32 derivation info to inputs
    let secp = Secp256k1::new();
    let master_fingerprint = p.xpriv.fingerprint(&secp);

    for (i, utxo) in utxos.iter().enumerate() {
        // Add witness UTXO
        psbt.inputs[i].witness_utxo = Some(utxo.output.clone());

        // Derive key and add BIP32 derivation info
        let child = utxo
            .derivation
            .derive(p.xpriv)
            .map_err(|e| format!("failed to derive child key: {e}"))?;
        let xonly_pubkey = child.keypair.x_only_public_key().0;

        let derivation_path = utxo.derivation.to_path()?;
        let key_source: KeySource = (master_fingerprint, derivation_path);

        // Add to tap_key_origins for Taproot inputs
        psbt.inputs[i]
            .tap_key_origins
            .insert(xonly_pubkey, (vec![], key_source));

        // Taproot internal key (BIP86 key-path spend)
        psbt.inputs[i].tap_internal_key = Some(xonly_pubkey);
    }

    Ok(BuildTxResult {
        fee: amounts.fee,
        psbt,
        change_key_path: LabeledKeyDerivationPath {
            label: "Change".to_string(),
            path: change_key_path,
        },
        recipient: Some(p.recipient.to_string()),
        send_value_sat: amounts.send_value_sat,
    })
}

pub fn sign_psbt(mut psbt: Psbt, prk: &Prk) -> Result<Transaction, String> {
    let secp = Secp256k1::new();

    psbt.sign(prk.expose(), &secp)
        .map_err(|e| format!("Failed to sign PSBT: {:?}", e))?;

    psbt.finalize_mut(&secp)
        .map_err(|_| "fail to finalize tx".to_string())?;

    psbt.extract_tx().map_err(|e| e.to_string())
}

struct ResolvedAmounts {
    send_value_sat: u64,
    change_value_sat: u64,
    has_change: bool,
    fee: u32,
}

fn estimated_fee(inputs: usize, outputs: usize, rate: f64) -> Result<u64, String> {
    let fee = (estimate_taproot_vbytes(inputs, outputs) as f64 * rate).ceil();
    if !fee.is_finite() || fee <= 0.0 || fee > u32::MAX as f64 {
        return Err("Invalid fee rate".into());
    }
    Ok((fee as u64).max(u64::from(MIN_RELAY_FEE)))
}

fn resolve_amounts(
    total_input: u64,
    input_count: usize,
    requested_send_value: u64,
    miner_fee_vbytes: f64,
    sweep: bool,
    recipient_dust: u64,
) -> Result<ResolvedAmounts, String> {
    let fee = estimated_fee(input_count, if sweep { 1 } else { 2 }, miner_fee_vbytes)?;
    let available = total_input
        .checked_sub(fee)
        .ok_or("Insufficient funds for miner fee")?;
    let send_value_sat = if sweep {
        if requested_send_value != total_input {
            return Err("Sweep input total changed".into());
        }
        available
    } else {
        requested_send_value
    };
    if send_value_sat < recipient_dust || send_value_sat == 0 {
        return Err("Recipient output is below the dust threshold".into());
    }
    let remainder = available
        .checked_sub(send_value_sat)
        .ok_or("Insufficient funds for payment and fee. Select more inputs or explicitly sweep.")?;
    let has_change = remainder >= UTXO_DUST_VALUE;
    let change_value_sat = if has_change { remainder } else { 0 };
    let actual_fee = total_input - send_value_sat - change_value_sat;
    Ok(ResolvedAmounts {
        fee: actual_fee
            .try_into()
            .map_err(|_| "Miner fee exceeds supported range")?,
        send_value_sat,
        change_value_sat,
        has_change,
    })
}

pub fn estimate_taproot_vbytes(input_count: usize, output_count: usize) -> u64 {
    // 10.5 (overhead) + 57.25 per input + 43 per output
    // We multiply by 4 to work in Weight Units (integers) and divide at the end
    // to avoid floating point math inaccuracies.
    let weight_units = 42 + (229 * input_count as u64) + (172 * output_count as u64);
    // vBytes is Weight / 4, rounded up to the nearest integer
    weight_units.div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_payment_never_becomes_an_implicit_sweep() {
        assert!(resolve_amounts(10000, 1, 10000, 1., false, 330).is_err());
        let swept = resolve_amounts(10000, 1, 10000, 1., true, 330).unwrap();
        assert_eq!((swept.send_value_sat, swept.fee), (9889, 111));
        assert!(resolve_amounts(10001, 1, 10000, 1., true, 330).is_err());
        assert!(resolve_amounts(440, 1, 440, 1., true, 330).is_err());
        assert!(resolve_amounts(10000, 1, 545, 1., false, 546).is_err());
    }
    #[test]
    fn actual_fee_includes_omitted_change() {
        for remainder in [0, 1, 100, 329, 330] {
            let input = 10154 + remainder;
            let a = resolve_amounts(input, 1, 10000, 1., false, 330).unwrap();
            assert_eq!(a.send_value_sat, 10000);
            assert_eq!(a.has_change, remainder >= 330);
            assert_eq!(a.fee as u64, input - a.send_value_sat - a.change_value_sat);
            assert_eq!(
                a.fee as u64,
                if remainder >= 330 {
                    154
                } else {
                    154 + remainder
                }
            );
        }
    }
}
