use std::{collections::BTreeMap, sync::Arc};

use shush_rs::{ExposeSecret, SecretBox};
use walletconnect_core::SavedConnections;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{
    chain::btc,
    config::{Config, constants::BlockChain},
    eth, mnemonic,
    wallet_keeper::WalletKeeper,
};

#[derive(ZeroizeOnDrop, Zeroize)]
pub struct WalletSecret {
    pub(crate) mnemonic: String,
    pub(crate) passphrase: String,
    pub(crate) recovery_passphrase: String,
}

pub type Secretik = Arc<SecretBox<WalletSecret>>;

impl WalletSecret {
    pub fn new(mnemonic: String, passphrase: String, recovery_passphrase: String) -> Secretik {
        Arc::new(shush_rs::SecretBox::new(Box::new(Self {
            mnemonic,
            passphrase,
            recovery_passphrase,
        })))
    }
}

pub struct Wallet {
    pub(crate) vault_id: [u8; 16],
    pub(crate) revision: std::sync::Mutex<Option<alloy::primitives::B256>>,
    pub name: String,
    pub last_used_chain: BlockChain,
    pub birth_date: Option<u64>,
    pub version: u16,
    pub(crate) walletconnect: BTreeMap<String, SavedConnections>,

    pub btc: btc::BitcoinWallet,
    pub eth: eth::EthereumWallet,

    pub keeper: WalletKeeper,
    pub config: Config,
}

impl Wallet {
    pub fn new(
        config: Config,
        name: String,
        mnemonic: String,
        passphrase: String,
        birth_date: Option<u64>,
    ) -> Result<Self, String> {
        let recovery = config.xprk_passphrase(&passphrase).to_owned();
        Self::with_credentials(config, name, mnemonic, passphrase, recovery, birth_date)
    }

    pub(crate) fn with_credentials(
        config: Config,
        name: String,
        mnemonic: String,
        passphrase: String,
        recovery_passphrase: String,
        birth_date: Option<u64>,
    ) -> Result<Self, String> {
        let secret = WalletSecret::new(mnemonic, passphrase, recovery_passphrase);
        mnemonic::validate(&secret.expose_secret().mnemonic)?;
        Ok(Wallet {
            vault_id: rand::random(),
            revision: Default::default(),
            name,
            last_used_chain: BlockChain::Bitcoin,
            birth_date,
            version: 3,
            walletconnect: BTreeMap::new(),
            btc: btc::BitcoinWallet::new(config.clone(), Arc::clone(&secret)),
            eth: eth::EthereumWallet::new(config.clone(), secret),
            keeper: WalletKeeper::default(),
            config,
        })
    }

    pub(crate) fn recovery_identity(&self) -> Result<RecoveryIdentity, String> {
        use crate::chain_trait::SecureKey;
        let (key, path) = self
            .btc
            .get_account(0)?
            .main_key(&self.btc.prk()?, self.config.btc.network())?;
        Ok(RecoveryIdentity {
            bitcoin_path: path.to_string(),
            bitcoin: key.taproot_address.to_string(),
            ethereum_path: "m/44'/60'/0'/0/0".into(),
            ethereum: self
                .eth
                .build_account_prk(0)?
                .expose()
                .address()
                .to_checksum(None),
        })
    }

    pub fn persist(&self) -> Result<(), String> {
        self.keeper.repository.save(self)
    }

    pub fn mutate_btc<F, T>(&mut self, f: F) -> Result<T, String>
    where
        F: FnOnce(&mut btc::BitcoinWallet) -> Result<T, String>,
    {
        let res = f(&mut self.btc)?;
        self.persist()?;
        Ok(res)
    }

    pub fn mutate_eth<F>(&mut self, f: F) -> Result<(), String>
    where
        F: FnOnce(&mut eth::EthereumWallet) -> Result<(), String>,
    {
        f(&mut self.eth)?;
        self.persist()
    }
}

/// Encrypted together with recovery material. Stable through account switches.
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(crate) struct RecoveryIdentity {
    bitcoin_path: String,
    pub bitcoin: String,
    ethereum_path: String,
    pub ethereum: String,
}

impl RecoveryIdentity {
    pub fn matches(&self, address: &str) -> bool {
        self.bitcoin == address.trim() || self.ethereum.eq_ignore_ascii_case(address.trim())
    }
}
