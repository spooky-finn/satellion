use std::{collections::BTreeMap, fs, io, path::PathBuf, sync::Arc};

use alloy::primitives::keccak256;
use serde::{Deserialize, Serialize};
use walletconnect_core::SavedConnections;
use zeroize::Zeroize;

use crate::{
    config::{Config, constants::BlockChain},
    encryptor::{self, Envelope},
    sys::{
        fs::{atomic_write, create_private},
        paths,
    },
    wallet::{RecoveryIdentity, Wallet, WalletSecret},
    wallet_keeper::WalletKeeper,
};

#[derive(Serialize, Deserialize)]
pub struct ChainSet {
    pub bitcoin: crate::btc::persistence::WalletStored,
    pub ethereum: crate::eth::persistence::WalletStored,
}

#[derive(Serialize, Deserialize)]
pub struct WalletEntity {
    #[serde(default)]
    vault_id: Option<[u8; 16]>,
    pub name: String,
    // A v1 reader must reject v2 rather than derive the wrong wallet using the vault password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mnemonic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_words: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_passphrase: Option<String>,
    #[serde(default)]
    identity: Option<RecoveryIdentity>,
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
            (2 | 3, None, Some(_), Some(_)) => (
                self.recovery_words.take().unwrap(),
                self.recovery_passphrase.take().unwrap(),
            ),
            _ => return Err("Unsupported wallet credential format".into()),
        };
        let secret = WalletSecret::new(words, passphrase.to_owned(), recovery);
        let wallet = Wallet {
            vault_id: self.vault_id.unwrap_or_else(rand::random),
            revision: Default::default(),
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
        };
        if self.version == 3 && self.identity.as_ref() != Some(&wallet.recovery_identity()?) {
            return Err(
                "Recovery addresses differ. Check the Bitcoin network and wallet backup.".into(),
            );
        }
        Ok(wallet)
    }

    pub fn from_model(wallet: &Wallet) -> Result<Self, String> {
        if wallet.version == 1 {
            return Err("Verify a known address before saving a legacy wallet".into());
        }
        Ok(WalletEntity {
            identity: Some(wallet.recovery_identity()?),
            vault_id: Some(wallet.vault_id),
            name: wallet.name.clone(),
            mnemonic: None,
            recovery_words: Some(wallet.btc.with_secret(|s| s.mnemonic.clone())),
            recovery_passphrase: Some(wallet.btc.with_secret(|s| s.recovery_passphrase.clone())),
            chain_set: ChainSet {
                bitcoin: crate::chain::btc::persistence::WalletStored::from(&wallet.btc),
                ethereum: crate::chain::eth::persistence::WalletStored::from(&wallet.eth),
            },
            last_used_chain: u16::from(wallet.last_used_chain),
            birth_date: wallet.birth_date,
            version: 3,
            walletconnect: wallet.walletconnect.clone(),
        })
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
        known_address: &str,
    ) -> Result<Wallet, String> {
        let raw = fs::read(self.get_file_path(wallet_name)).map_err(|e| e.to_string())?;
        let data: Envelope = serde_json::from_slice(&raw).map_err(|_| "Invalid vault file")?;
        let decrypted_json = encryptor::decrypt(&data, passphrase.as_bytes())?;
        let mut wallet = Self::recover(&decrypted_json, config, passphrase, known_address)?;
        if self.get_file_path(&wallet.name) != self.get_file_path(wallet_name) {
            return Err("Vault filename differs from its authenticated name".into());
        }
        wallet.revision = std::sync::Mutex::new(Some(keccak256(&raw)));
        wallet.keeper.repository = self.clone();
        Ok(wallet)
    }

    fn recover(
        plaintext: &[u8],
        mut config: Config,
        password: &str,
        known_address: &str,
    ) -> Result<Wallet, String> {
        let read = || {
            serde_json::from_slice::<WalletEntity>(plaintext)
                .map_err(|_| "Could not read encrypted wallet data".to_owned())
        };
        let stored = read()?;
        if stored.version != 1 {
            return stored.to_model(config, password);
        }
        // Old vaults recorded neither mode nor address. Never use mutable settings
        // to choose one of two valid, unrelated sets of accounts.
        if !known_address.trim().is_empty() {
            for omit in [false, true] {
                config.security.omit_passphrase_on_private_key = omit;
                let mut candidate = read()?.to_model(config.clone(), password)?;
                if candidate.recovery_identity()?.matches(known_address) {
                    candidate.version = 3;
                    return Ok(candidate);
                }
            }
        }
        Err("Legacy wallet requires a known account 0 ETH or primary Taproot address. Check an independent backup or receiving record.".into())
    }

    fn encode(wallet: &Wallet) -> Result<Vec<u8>, String> {
        let persisted_wallet = WalletEntity::from_model(wallet)?;
        let json = serde_json::to_string(&persisted_wallet)
            .map_err(|e| format!("Could not serialize wallet: {}", e))?;
        let ciphertext = wallet.btc.with_secret(|secret| {
            encryptor::encrypt(
                json.as_bytes(),
                secret.passphrase.as_bytes(),
                persisted_wallet.version,
            )
        })?;
        serde_json::to_vec(&ciphertext).map_err(|e| e.to_string())
    }

    // Cooperating desktop instances serialize all namespace changes. A stale
    // session cannot overwrite a newly created vault, even with the same name.
    fn lock(&self) -> Result<fs::File, String> {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.directory.join(".vault.lock"))
            .map_err(|e| e.to_string())?;
        lock.try_lock()
            .map_err(|_| "Another vault operation is in progress")?;
        Ok(lock)
    }

    fn current(&self, wallet: &Wallet) -> Result<Vec<u8>, String> {
        let raw = fs::read(self.get_file_path(&wallet.name)).map_err(|e| e.to_string())?;
        if *wallet.revision.lock().unwrap() != Some(keccak256(&raw)) {
            return Err("The vault changed on disk. Unlock again before continuing.".into());
        }
        Ok(raw)
    }

    // Recheck the encrypted file at the same KDF cost as a normal unlock.
    pub(crate) fn authenticate(&self, wallet: &Wallet, password: &str) -> Result<(), String> {
        let raw = self.current(wallet)?;
        let data: Envelope = serde_json::from_slice(&raw).map_err(|_| "Invalid vault file")?;
        let _plaintext = zeroize::Zeroizing::new(encryptor::decrypt(&data, password.as_bytes())?);
        Ok(())
    }

    fn valid_name(&self, name: &str) -> Result<(), String> {
        if Self::sanitize_filename(name).is_empty()
            || name.chars().any(char::is_control)
            || name.len() > 128
        {
            return Err(
                "Choose a short wallet name with letters or numbers and no control characters"
                    .into(),
            );
        }
        Ok(())
    }

    pub fn create(&self, wallet: &Wallet) -> Result<(), String> {
        self.valid_name(&wallet.name)?;
        let bytes = Self::encode(wallet)?;
        let _lock = self.lock()?;
        create_private(&self.get_file_path(&wallet.name), &bytes)
            .map_err(|e| format!("Could not create vault without overwriting another file: {e}"))?;
        *wallet.revision.lock().unwrap() = Some(keccak256(&bytes));
        Ok(())
    }

    // Keep the revision stable across Keychain and filesystem operations.
    pub(crate) fn lock_current(&self, wallet: &Wallet) -> Result<fs::File, String> {
        let lock = self.lock()?;
        self.current(wallet)?;
        Ok(lock)
    }

    pub fn save(&self, wallet: &Wallet) -> Result<(), String> {
        let bytes = Self::encode(wallet)?;
        let _lock = self.lock_current(wallet)?;
        atomic_write(&self.get_file_path(&wallet.name), &bytes).map_err(|e| e.to_string())?;
        *wallet.revision.lock().unwrap() = Some(keccak256(&bytes));
        Ok(())
    }

    pub(crate) fn rename(
        &self,
        wallet: &mut Wallet,
        new_name: &str,
        check: impl FnOnce(&str) -> Result<(), String>,
    ) -> Result<(), String> {
        let new_name = new_name.trim();
        self.valid_name(new_name)?;
        let _lock = self.lock_current(wallet)?;
        check(&wallet.name)?;
        let old = self.get_file_path(&wallet.name);
        let new = self.get_file_path(new_name);
        let original = std::mem::replace(&mut wallet.name, new_name.to_owned());
        let result = (|| {
            let bytes = Self::encode(wallet)?;
            if old == new {
                atomic_write(&new, &bytes).map_err(|e| e.to_string())?;
            } else {
                create_private(&new, &bytes).map_err(|e| e.to_string())?;
                if let Err(error) = fs::remove_file(&old) {
                    fs::remove_file(&new)
                        .map_err(|_| "Rename failed. Both copies retained. Check your backups.")?;
                    return Err(error.to_string());
                }
            }
            *wallet.revision.lock().unwrap() = Some(keccak256(&bytes));
            Ok(())
        })();
        if result.is_err() {
            wallet.name = original;
        }
        result
    }

    pub(crate) fn delete(
        &self,
        wallet: &Wallet,
        cleanup: impl FnOnce(&str) -> Result<(), String>,
    ) -> Result<(), String> {
        let _lock = self.lock_current(wallet)?;
        cleanup(&wallet.name)?;
        fs::remove_file(self.get_file_path(&wallet.name)).map_err(|e| e.to_string())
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

    /// Get the file path for a wallet with the given name
    fn get_file_path(&self, wallet_name: &str) -> PathBuf {
        self.directory.join(format!(
            "{}.{EXTENSION}",
            Self::sanitize_filename(wallet_name)
        ))
    }

    /// Sanitize wallet name for use in filename
    pub(crate) fn sanitize_filename(name: &str) -> String {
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
    fn legacy_mode_requires_independent_address_and_new_wallets_pin_both_chains() {
        for omit in [true, false] {
            let mut config = Config::default();
            config.security.omit_passphrase_on_private_key = omit;
            let original = Wallet::new(
                config.clone(),
                "legacy".into(),
                crate::mnemonic::TEST_MNEMONIC.into(),
                "1111".into(),
                None,
            )
            .unwrap();
            let id = original.recovery_identity().unwrap();
            let mut legacy = WalletEntity::from_model(&original).unwrap();
            legacy.version = 1;
            legacy.identity = None;
            legacy.mnemonic = legacy.recovery_words.take();
            legacy.recovery_passphrase = None;
            let bytes = serde_json::to_vec(&legacy).unwrap();
            config.security.omit_passphrase_on_private_key = !omit;
            assert!(WalletRepository::recover(&bytes, config.clone(), "1111", "").is_err());
            assert!(
                WalletRepository::recover(&bytes, config.clone(), "1111", "unrelated").is_err()
            );
            let migrated =
                WalletRepository::recover(&bytes, config.clone(), "1111", &id.ethereum).unwrap();
            let mut pinned = WalletEntity::from_model(&migrated).unwrap();
            assert!(pinned.identity.as_ref() == Some(&id));
            pinned.identity.as_mut().unwrap().bitcoin.clear();
            assert!(pinned.to_model(config, "1111").is_err());
        }
    }

    #[test]
    fn explicit_recovery_survives_reopen_and_import_with_another_vault_password() {
        use crate::wallet_keeper::{CreationFlow, RecoveryMethod};

        let directory =
            std::env::temp_dir().join(format!("satellion-setup-{:032x}", rand::random::<u128>()));
        fs::create_dir(&directory).unwrap();
        let keeper = WalletKeeper {
            repository: WalletRepository { directory },
        };
        let mut identities = Vec::new();
        for method in [
            RecoveryMethod::WordsOnly,
            RecoveryMethod::WithPassphrase(" extra ".to_string()),
        ] {
            let mut config = Config::default();
            config.security.omit_passphrase_on_private_key =
                matches!(method, RecoveryMethod::WithPassphrase(_));
            let name = format!("wallet_{}", identities.len());
            let wallet = keeper
                .create(
                    config.clone(),
                    crate::mnemonic::TEST_MNEMONIC,
                    "first fixture password",
                    &method,
                    &name,
                    CreationFlow::Generation,
                )
                .unwrap();
            let expected = wallet.recovery_identity().unwrap();
            config.security.omit_passphrase_on_private_key =
                !config.security.omit_passphrase_on_private_key;
            let reopened = keeper
                .repository
                .load(config.clone(), &name, "first fixture password", "")
                .unwrap();
            assert!(reopened.recovery_identity().unwrap() == expected);
            let imported = keeper
                .create(
                    config,
                    crate::mnemonic::TEST_MNEMONIC,
                    "second fixture password",
                    &method,
                    &format!("{name}_import"),
                    CreationFlow::Import,
                )
                .unwrap();
            assert!(imported.recovery_identity().unwrap() == expected);
            identities.push(expected);
        }
        assert_ne!(identities[0].ethereum, identities[1].ethereum);
        assert_ne!(identities[0].bitcoin, identities[1].bitcoin);
        fs::remove_dir_all(keeper.repository.directory).unwrap();
    }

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
            let entity = WalletEntity::from_model(&wallet).unwrap();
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
        repository.create(&wallet).unwrap();
        let stale = repository
            .load(config.clone(), "Wallet_1", "1111", "")
            .unwrap();
        assert_eq!(stale.vault_id, wallet.vault_id);
        repository.authenticate(&wallet, "1111").unwrap();
        assert!(repository.authenticate(&wallet, "wrong").is_err());
        assert!(repository.create(&stale).is_err());
        wallet.birth_date = Some(42);
        repository.save(&wallet).unwrap();
        assert_eq!(repository.ls().unwrap(), ["Wallet_1"]);
        let loaded = repository.load(config, &wallet.name, "1111", "").unwrap();
        assert_eq!(loaded.birth_date, Some(42));
        loaded
            .btc
            .with_secret(|secret| assert_eq!(secret.mnemonic, mnemonic));
        assert!(
            repository
                .delete(&stale, |_| panic!("stale session ran cleanup"))
                .is_err()
        );
        assert!(repository.save(&stale).is_err());
        assert!(
            repository
                .rename(&mut wallet, "Renamed", |_| Err(
                    "Keychain unavailable".into()
                ))
                .is_err()
        );
        assert_eq!(wallet.name, "Wallet 1");
        repository
            .rename(&mut wallet, "Renamed", |_| Ok(()))
            .unwrap();
        assert_eq!(
            repository
                .load(Config::default(), "Renamed", "1111", "")
                .unwrap()
                .vault_id,
            wallet.vault_id
        );
        assert!(
            repository
                .delete(&wallet, |_| Err("cleanup failed".into()))
                .is_err()
        );
        assert_eq!(repository.ls().unwrap(), ["Renamed"]);
        repository.delete(&wallet, |_| Ok(())).unwrap();
        fs::remove_file(repository.directory.join(".vault.lock")).unwrap();
        // Fails if replacement left a temporary file behind.
        fs::remove_dir(repository.directory).unwrap();
    }
}
