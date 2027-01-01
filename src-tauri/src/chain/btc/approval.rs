//! The webview can start review, but only the native dialog can authorize a spend.
use std::time::{Duration, Instant};

use bitcoin::{Address, Network, Transaction};

use super::{
    BitcoinWallet,
    dtos::BuildTxResponse,
    tx_builder::{BuildTxResult, sign_psbt},
};
use crate::{
    chain::spend_policy,
    chain_trait::SecureKey,
    session::{Session, SessionAccess},
};

const LIFETIME: Duration = Duration::from_secs(180);
const STALE: &str = "Bitcoin payment changed or expired. Review a fresh payment.";

pub(super) struct PendingSpend {
    pub handle: String,
    expires: Instant,
    payment: Option<BuildTxResult>,
}

impl PendingSpend {
    pub fn preview(&self) -> Result<BuildTxResponse, String> {
        let pending_tx = self.payment.as_ref().ok_or("Missing payment")?;
        Ok(BuildTxResponse {
            handle: self.handle.clone(),
            recipient: pending_tx.recipient.clone().ok_or("Missing recipient")?,
            amount: pending_tx.send_value_sat.to_string(),
            total: (pending_tx.send_value_sat + u64::from(pending_tx.fee)).to_string(),
            fee: pending_tx.fee,
        })
    }

    pub fn new(payment: BuildTxResult) -> Self {
        Self {
            handle: format!("{:032x}", rand::random::<u128>()),
            expires: Instant::now() + LIFETIME,
            payment: Some(payment),
        }
    }
}

pub(super) struct Review {
    pub access: SessionAccess,
    pub payment: BuildTxResult,
    pub details: String,
    handle: String,
    expires: Instant,
}

impl Review {
    /// Leave a marker during the OS dialog, so that account changes or another
    /// estimate invalidate it even if the original account is selected again.
    pub fn claim(session: &mut Session, handle: &str) -> Result<Self, String> {
        let access = session.access().clone();
        let wallet = &mut session.wallet.btc;
        let pending = wallet
            .pending_tx
            .as_mut()
            .filter(|p| p.handle == handle && Instant::now() < p.expires)
            .ok_or(STALE)?;
        let payment = pending.payment.take().ok_or(STALE)?;
        let expires = pending.expires;
        let details = describe(&payment, wallet.config.btc.network(), wallet.active_account)?;
        Ok(Self {
            access,
            payment,
            details,
            handle: handle.to_owned(),
            expires,
        })
    }

    pub fn live(&self) -> Result<(), String> {
        if self.access.is_cancelled() || Instant::now() >= self.expires {
            return Err(STALE.into());
        }
        Ok(())
    }

    /// Caller holds the current session's revocation lock through signing.
    pub fn sign(&self, wallet: &mut BitcoinWallet) -> Result<Transaction, String> {
        self.live()?;
        wallet
            .pending_tx
            .take_if(|p| p.handle == self.handle && p.payment.is_none())
            .ok_or(STALE)?;
        let payment = &self.payment;
        let network = wallet.config.btc.network();
        let account = wallet.active_account()?;
        if account.index != payment.change_key_path.path.account
            || network != payment.change_key_path.path.network
        {
            return Err(STALE.into());
        }
        let key = wallet.prk()?;
        for (input, data) in payment
            .psbt
            .unsigned_tx
            .input
            .iter()
            .zip(&payment.psbt.inputs)
        {
            let coin = account
                .utxo_set
                .entries
                .get(&input.previous_output)
                .ok_or(STALE)?;
            let child = coin.derivation.derive(key.expose())?;
            if data.witness_utxo.as_ref() != Some(&coin.output)
                || coin.derivation.account != account.index
                || coin.derivation.network != network
                || child.address_for(coin.derivation.purpose).script_pubkey()
                    != coin.output.script_pubkey
            {
                return Err(STALE.into());
            }
        }
        if payment.has_change() {
            let path = &payment.change_key_path.path;
            let change = path.derive(key.expose())?.taproot_address;
            if account.keychain.contains_path(path.clone())
                || change.script_pubkey() != payment.psbt.unsigned_tx.output[0].script_pubkey
            {
                return Err(STALE.into());
            }
        }
        self.live()?;
        let tx = sign_psbt(payment.psbt.clone(), &key)?;
        if tx.compute_txid() != payment.psbt.unsigned_tx.compute_txid() {
            return Err(STALE.into());
        }
        spend_policy::bitcoin(
            payment.send_value_sat,
            u64::from(payment.fee),
            tx.vsize() as u64,
        )?;
        Ok(tx)
    }
}

impl BuildTxResult {
    pub(super) fn has_change(&self) -> bool {
        self.recipient.is_none() || self.psbt.unsigned_tx.output.len() == 2
    }
}

fn describe(payment: &BuildTxResult, network: Network, account: u32) -> Result<String, String> {
    let tx = &payment.psbt.unsigned_tx;
    let fee = payment
        .psbt
        .fee()
        .map_err(|_| "Cannot establish Bitcoin fee")?
        .to_sat();
    if fee != u64::from(payment.fee)
        || tx.input.is_empty()
        || tx.input.len() != payment.psbt.inputs.len()
        || !matches!(
            (payment.recipient.is_some(), tx.output.len()),
            (true, 1 | 2) | (false, 1)
        )
    {
        return Err(STALE.into());
    }
    // Minimum witness for the supported key-path spends. Also check the
    // exact serialized size before returning a signed transaction.
    let vbytes = (tx.weight().to_wu() + 2 + 66 * tx.input.len() as u64).div_ceil(4);
    spend_policy::bitcoin(payment.send_value_sat, fee, vbytes)?;
    let rate = fee as f64 / vbytes as f64;
    let mut lines = vec![format!(
        "Network: {network}\nAccount: {account}\nMiner fee: {fee} sat\nEstimated rate: {rate:.2} sat/vB"
    )];
    for (index, output) in tx.output.iter().enumerate() {
        let address = Address::from_script(&output.script_pubkey, network)
            .map_err(|_| "Unsupported output")?
            .to_string();
        let value = output.value.to_sat();
        if index == 0 && payment.has_change() {
            lines.push(format!("Wallet change: {value} sat\n{address}"));
        } else {
            if payment.send_value_sat != value || payment.recipient.as_ref() != Some(&address) {
                return Err(STALE.into());
            }
            lines.push(format!("Recipient: {value} sat\n{address}"));
        }
    }
    for (input, data) in tx.input.iter().zip(&payment.psbt.inputs) {
        let amount = data.witness_utxo.as_ref().ok_or(STALE)?.value.to_sat();
        lines.push(format!("Input: {amount} sat\n{}", input.previous_output));
    }
    lines.push(format!("Transaction ID: {}", tx.compute_txid()));
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        btc::{
            account::UtxoSelectionStrategy,
            fee_bump::{BuildCpfpParams, build_cpfp_psbt},
            tx_builder::{BuildPsbtParams, build_psbt},
            utxo::Utxo,
        },
        config::Config,
        mnemonic::TEST_MNEMONIC,
        wallet::Wallet,
    };
    use bitcoin::{Amount, TxOut, Txid, hashes::Hash};

    fn fixture(bump: bool) -> (Session, String) {
        let mut wallet = Wallet::new(
            Config::default(),
            "test".into(),
            TEST_MNEMONIC.into(),
            "fixture".into(),
            None,
        )
        .unwrap();
        let btc = &mut wallet.btc;
        let key = btc.prk().unwrap();
        let config = btc.config.btc.clone();
        let account = btc.get_active_account_mut().unwrap();
        let (child, derivation) = account.main_key(&key, config.network()).unwrap();
        let tx_id = Txid::all_zeros();
        account.utxo_set.replace_all(vec![Utxo {
            tx_id,
            vout: 0,
            height: 0,
            derivation,
            output: TxOut {
                value: Amount::from_sat(50000),
                script_pubkey: child.taproot_address.script_pubkey(),
            },
        }]);
        let payment = if bump {
            build_cpfp_psbt(&BuildCpfpParams {
                parent_tx_id: tx_id,
                target_fee_rate_sat_vb: 2.,
                config,
                account,
                xpriv: key.expose(),
            })
            .unwrap()
        } else {
            build_psbt(&BuildPsbtParams {
                sweep: false,
                send_value_sat: 10000,
                recipient: child.taproot_address,
                utxo_selection_method: UtxoSelectionStrategy::Auto,
                miner_fee_vbytes: 2.,
                config,
                account,
                xpriv: key.expose(),
            })
            .unwrap()
        };
        let pending = PendingSpend::new(payment);
        let handle = pending.handle.clone();
        btc.pending_tx = Some(pending);
        (Session::new(wallet, Duration::from_secs(600)), handle)
    }

    #[test]
    fn payment_and_fee_bump_review_are_single_use_and_match_the_signed_transaction() {
        for bump in [false, true] {
            let (mut session, handle) = fixture(bump);
            assert!(Review::claim(&mut session, "unrelated").is_err());
            let review = Review::claim(&mut session, &handle).unwrap();
            assert!(Review::claim(&mut session, &handle).is_err());
            let tx = review.sign(&mut session.wallet.btc).unwrap();
            assert!(review.details.contains(&tx.compute_txid().to_string()));
            assert!(review.details.contains("Wallet change"));
            assert_eq!(review.details.contains("Recipient: 10000 sat"), !bump);
            assert!(review.sign(&mut session.wallet.btc).is_err());
        }
    }

    #[test]
    fn expired_replaced_and_unavailable_spends_fail_closed() {
        let (mut session, handle) = fixture(false);
        let mut review = Review::claim(&mut session, &handle).unwrap();
        review.expires = Instant::now();
        assert!(review.sign(&mut session.wallet.btc).is_err());
        let (mut session, handle) = fixture(true);
        let review = Review::claim(&mut session, &handle).unwrap();
        session.wallet.btc.switch_account(1);
        session.wallet.btc.switch_account(0);
        assert!(review.sign(&mut session.wallet.btc).is_err());
        let (mut session, handle) = fixture(false);
        let review = Review::claim(&mut session, &handle).unwrap();
        session
            .wallet
            .btc
            .get_active_account_mut()
            .unwrap()
            .utxo_set
            .entries
            .clear();
        assert!(review.sign(&mut session.wallet.btc).is_err());
    }
}
