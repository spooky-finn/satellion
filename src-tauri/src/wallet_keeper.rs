use serde::Deserialize;
use specta::Type;

use crate::{config::Config, persistence, utils, wallet::Wallet};

#[derive(Type, PartialEq, Deserialize)]
pub enum CreationFlow {
    Import,
    Generation,
}

/// The caller must explicitly opt into words alone, even during import.
#[derive(Type, Deserialize, zeroize::ZeroizeOnDrop)]
pub enum RecoveryMethod {
    WordsOnly,
    WithPassphrase(String),
}

impl RecoveryMethod {
    fn passphrase(&self) -> Result<&str, String> {
        match self {
            Self::WordsOnly => Ok(""),
            Self::WithPassphrase(value) if value.is_empty() => {
                Err("Enter the BIP39 passphrase or select recovery words only".into())
            }
            Self::WithPassphrase(value) => Ok(value),
        }
    }
}

#[derive(Default)]
pub struct WalletKeeper {
    pub repository: persistence::WalletRepository,
}

impl WalletKeeper {
    pub fn ls(&self) -> Result<Vec<String>, std::io::Error> {
        self.repository.ls()
    }

    pub fn create(
        &self,
        config: Config,
        mnemonic: &str,
        passphrase: &str,
        recovery_method: &RecoveryMethod,
        name: &str,
        flow: CreationFlow,
    ) -> Result<Wallet, String> {
        let recovery_passphrase = recovery_method.passphrase()?;
        validate_password(passphrase, recovery_passphrase)?;
        let name = if name.is_empty() {
            self.gen_wallet_default_name()?
        } else {
            name.to_string()
        };
        let birth_date = match flow {
            CreationFlow::Import => None,
            CreationFlow::Generation => Some(utils::now()),
        };
        let wallet = Wallet::with_credentials(
            config,
            name,
            mnemonic.to_string(),
            passphrase.to_string(),
            recovery_passphrase.to_string(),
            birth_date,
        )?;
        self.repository.create(&wallet)?;
        Ok(wallet)
    }

    fn gen_wallet_default_name(&self) -> Result<String, String> {
        let existing_wallets = self.repository.ls().map_err(|e| e.to_string())?;

        let mut max_ordinal = 0;
        for wallet_name in existing_wallets {
            if !wallet_name.starts_with("Wallet_") {
                continue;
            }

            if let Some(ordinal_str) = wallet_name.strip_prefix("Wallet_")
                && let Ok(ordinal) = ordinal_str.parse::<u32>()
            {
                max_ordinal = max_ordinal.max(ordinal);
            }
        }

        let next_ordinal = max_ordinal + 1;
        Ok(format!("Wallet_{}", next_ordinal))
    }
}

fn validate_password(password: &str, recovery: &str) -> Result<(), String> {
    use crate::config::MIN_PASSPHRASE_LEN;
    if password.trim().chars().count() < MIN_PASSPHRASE_LEN {
        return Err(format!(
            "Use at least {MIN_PASSPHRASE_LEN} characters for the vault password"
        ));
    }
    if password == recovery {
        return Err("Choose a vault password distinct from the recovery passphrase".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_method_requires_an_explicit_variant_and_preserves_spaces() {
        for invalid in ["null", r#""""#, "{}", r#"{"WithPassphrase":null}"#] {
            assert!(serde_json::from_str::<RecoveryMethod>(invalid).is_err());
        }
        let words: RecoveryMethod = serde_json::from_str(r#""WordsOnly""#).unwrap();
        assert_eq!(words.passphrase().unwrap(), "");
        let extra: RecoveryMethod =
            serde_json::from_str(r#"{"WithPassphrase":" exact value "}"#).unwrap();
        assert_eq!(extra.passphrase().unwrap(), " exact value ");
        assert!(
            RecoveryMethod::WithPassphrase(String::new())
                .passphrase()
                .is_err()
        );
    }

    #[test]
    fn creation_policy_is_independent_of_recovery_credentials() {
        for flow in [CreationFlow::Generation, CreationFlow::Import] {
            let result = WalletKeeper::default().create(
                Config::default(),
                "",
                "🔐🔐🔐🔐",
                &RecoveryMethod::WordsOnly,
                "test",
                flow,
            );
            assert!(result.err().unwrap().contains("vault password"));
        }
        let password = "long vault password";
        assert!(validate_password(password, password).is_err());
        assert!(validate_password(password, "").is_ok());
        assert!(validate_password(password, "abc").is_ok());
        assert!(validate_password("                  ", "").is_err());
    }
}
