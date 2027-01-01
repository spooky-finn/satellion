use aes_gcm::aead::OsRng;
use alloy_signer_local::coins_bip39::{English, Mnemonic, Wordlist};

pub fn new() -> Result<String, String> {
    let mut rng = OsRng;
    let mnemnonic = Mnemonic::<English>::new_with_count(&mut rng, 12)
        .map_err(|_| "Could not generate recovery phrase".to_owned())?;
    Ok(mnemnonic.to_phrase())
}

pub fn validate(mnemonic: &str) -> Result<bool, String> {
    Mnemonic::<English>::new_from_phrase(mnemonic)
        .map(|_| true)
        .map_err(|_| "Invalid recovery phrase".to_owned())
}

pub fn word_list() -> &'static [&'static str] {
    English::get_all()
}

pub static TEST_MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_does_not_echo_recovery_material() {
        for words in ["invalid-test-marker".to_owned(), ["abandon"; 12].join(" ")] {
            assert_eq!(validate(&words).unwrap_err(), "Invalid recovery phrase");
        }
        assert!(validate(TEST_MNEMONIC).is_ok());
    }
}
