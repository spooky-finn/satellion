use std::{collections::BTreeMap, fs, io, path::PathBuf, sync::Arc};

use serde::{Deserialize, Serialize};
use walletconnect_core::SavedConnections;
use zeroize::Zeroize;

use crate::{
    config::{Config, constants::BlockChain},
    encryptor::{self, Envelope},
    sys::{fs::atomic_write, paths},
    wallet::{Wallet, WalletSecret},
    wallet_keeper::WalletKeeper,
};

#[derive(Serialize, Deserialize)]
pub struct ChainSet {
    pub bitcoin: crate::btc::persistence::WalletStored,
    pub ethereum: crate::eth::persistence::WalletStored,
}

#[derive(Serialize, Deserialize)]
pub struct WalletEntity {
    pub name: String,
    // A v1 reader must reject v2 rather than derive the wrong wallet using the vault password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mnemonic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_words: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_passphrase: Option<String>,
    pub chain_set: ChainSet,
    pub last_used_chain: u16,
    pub birth_date: Option<u64>,
    pub version: u16,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    walletconnect: BTreeMap<String, SavedConnections>,
}

impl Drop for WalletEntity {
    fn drop(&mut self) {
        self.mnemonic.zeroize();
        self.recovery_words.zeroize();
        self.recovery_passphrase.zeroize();
    }
}

impl WalletEntity {
    pub fn to_model(mut self, config: Config, passphrase: &str) -> Result<Wallet, String> {
        let (words, recovery) = match (
            self.version,
            &self.mnemonic,
            &self.recovery_words,
            &self.recovery_passphrase,
        ) {
            (1, Some(_), None, None) => (
                self.mnemonic.take().unwrap(),
                config.xprk_passphrase(passphrase).to_owned(),
            ),
            (2, None, Some(_), Some(_)) => (
                self.recovery_words.take().unwrap(),
                self.recovery_passphrase.take().unwrap(),
            ),
            _ => return Err("Unsupported wallet credential format".into()),
        };
        let secret = WalletSecret::new(words, passphrase.to_owned(), recovery);
        Ok(Wallet {
            keeper: WalletKeeper::default(),
            name: self.name.clone(),
            btc: crate::chain::btc::BitcoinWallet::from_dto(
                self.chain_set.bitcoin.clone(),
                config.clone(),
                Arc::clone(&secret),
            ),
            eth: crate::chain::eth::EthereumWallet::from_dto(
                self.chain_set.ethereum.clone(),
                config.clone(),
                secret,
            )?,
            last_used_chain: BlockChain::from(self.last_used_chain),
            birth_date: self.birth_date,
            config,
            version: self.version,
            walletconnect: std::mem::take(&mut self.walletconnect),
        })
    }

    pub fn from_model(wallet: &Wallet) -> Self {
        WalletEntity {
            name: wallet.name.clone(),
            mnemonic: (wallet.version == 1).then(|| wallet.btc.with_secret(|s| s.mnemonic.clone())),
            recovery_words: (wallet.version == 2)
                .then(|| wallet.btc.with_secret(|s| s.mnemonic.clone())),
            recovery_passphrase: (wallet.version == 2)
                .then(|| wallet.btc.with_secret(|s| s.recovery_passphrase.clone())),
            chain_set: ChainSet {
                bitcoin: crate::chain::btc::persistence::WalletStored::from(&wallet.btc),
                ethereum: crate::chain::eth::persistence::WalletStored::from(&wallet.eth),
            },
            last_used_chain: u16::from(wallet.last_used_chain),
            birth_date: wallet.birth_date,
            version: wallet.version,
            walletconnect: wallet.walletconnect.clone(),
        }
    }
}

const EXTENSION: &str = "satellion";

#[derive(Clone)]
pub struct WalletRepository {
    directory: PathBuf,
}

impl Default for WalletRepository {
    fn default() -> Self {
        Self {
            directory: paths::wallets_dir(),
        }
    }
}

impl WalletRepository {
    pub fn load(
        &self,
        config: Config,
        wallet_name: &str,
        passphrase: &str,
    ) -> Result<Wallet, String> {
        let data = self
            .get(wallet_name)
            .map_err(|e| format!("Could not load wallet from disk: {}", e))?;
        let decrypted_json = encryptor::decrypt(&data, passphrase.as_bytes())?;
        let w = serde_json::from_slice::<WalletEntity>(&decrypted_json)
            .map_err(|e| format!("fail to parse json wallet into struct {}", e))?;
        let mut wallet = w.to_model(config, passphrase)?;
        wallet.keeper.repository = self.clone();
        Ok(wallet)
    }

    pub fn save(&self, wallet: &Wallet) -> Result<(), String> {
        let persisted_wallet = WalletEntity::from_model(wallet);
        let json = serde_json::to_string(&persisted_wallet)
            .map_err(|e| format!("Could not serialize wallet: {}", e))?;
        let ciphertext = wallet.btc.with_secret(|secret| {
            encryptor::encrypt(
                json.as_bytes(),
                secret.passphrase.as_bytes(),
                wallet.version,
            )
        })?;
        self.insert(&wallet.name, ciphertext)
            .map_err(|e| format!("fail to save wallet on disk {}", e))?;
        Ok(())
    }

    pub fn rename(&self, wallet: &mut Wallet, new_name: &str) -> Result<(), String> {
        let new_name = new_name.trim().to_string();
        if new_name.is_empty() {
            return Err("Wallet name cannot be empty".to_string());
        }

        let old_name = wallet.name.clone();
        let old_sanitized = self.sanitize_filename(&old_name);
        let new_sanitized = self.sanitize_filename(&new_name);

        if old_sanitized != new_sanitized && self.get_file_path(&new_name).exists() {
            return Err(format!("A wallet named '{}' already exists", new_name));
        }

        wallet.name = new_name;
        self.save(wallet)?;

        if old_sanitized != new_sanitized {
            self.delete(&old_name).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn ls(&self) -> io::Result<Vec<String>> {
        let mut wallet_names = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let path = entry.path();

            if path.extension().and_then(|s| s.to_str()) != Some(EXTENSION) {
                continue;
            }
            let wname = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Unknown")
                .to_string();
            wallet_names.push(wname);
        }
        wallet_names.sort();
        Ok(wallet_names)
    }

    fn insert(&self, wallet_name: &str, data: Envelope) -> io::Result<()> {
        let content =
            serde_json::to_vec(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write(&self.get_file_path(wallet_name), &content)
    }

    fn get(&self, wallet_name: &str) -> io::Result<Envelope> {
        let content = fs::read_to_string(self.get_file_path(wallet_name))?;
        let data = serde_json::from_str::<Envelope>(&content)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(data)
    }

    pub fn delete(&self, wallet_name: &str) -> io::Result<()> {
        fs::remove_file(self.get_file_path(wallet_name))
    }

    /// Get the file path for a wallet with the given name
    fn get_file_path(&self, wallet_name: &str) -> PathBuf {
        self.directory.join(format!(
            "{}.{EXTENSION}",
            self.sanitize_filename(wallet_name)
        ))
    }

    /// Sanitize wallet name for use in filename
    fn sanitize_filename(&self, name: &str) -> String {
        name.chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
            .trim_matches('_')
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_changes_leave_both_accounts_unchanged() {
        for recovery in ["", "abc"] {
            let wallet = Wallet::with_credentials(
                Config::default(),
                "vault".into(),
                crate::mnemonic::TEST_MNEMONIC.into(),
                "long vault password".into(),
                recovery.into(),
                None,
            )
            .unwrap();
            let entity = WalletEntity::from_model(&wallet);
            let json = serde_json::to_string(&entity).unwrap();
            assert!(!json.contains("long vault password"));
            assert!(!json.contains("\"mnemonic\""));
            let reopened = entity
                .to_model(Config::default(), "other vault password")
                .unwrap();
            assert_eq!(
                wallet.eth.addresses().unwrap(),
                reopened.eth.addresses().unwrap()
            );
            assert_eq!(
                wallet.btc.unlock().unwrap().active_account.address,
                reopened.btc.unlock().unwrap().active_account.address
            );
        }
    }

    #[test]
    fn replacing_an_encrypted_wallet_preserves_the_secret_and_latest_state() {
        let directory =
            std::env::temp_dir().join(format!("satellion-wallet-{:032x}", rand::random::<u128>()));
        fs::create_dir(&directory).unwrap();
        let repository = WalletRepository { directory };
        let config = Config::default();
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let mut wallet = Wallet::new(
            config.clone(),
            "Wallet 1".into(),
            mnemonic.into(),
            "1111".into(),
            None,
        )
        .unwrap();
        repository.save(&wallet).unwrap();
        wallet.birth_date = Some(42);
        repository.save(&wallet).unwrap();
        assert_eq!(repository.ls().unwrap(), ["Wallet_1"]);
        let loaded = repository.load(config, &wallet.name, "1111").unwrap();
        assert_eq!(loaded.birth_date, Some(42));
        loaded
            .btc
            .with_secret(|secret| assert_eq!(secret.mnemonic, mnemonic));
        repository.delete(&wallet.name).unwrap();
        // Fails if replacement left a temporary file behind.
        fs::remove_dir(repository.directory).unwrap();
    }
}
