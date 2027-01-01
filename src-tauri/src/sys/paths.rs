//! Keep the existing on-disk layout independent of the settings stored in it.
use std::{env, fs, io, path::PathBuf};

fn home() -> PathBuf {
    PathBuf::from(env::var("HOME").expect("env HOME is not set"))
}

fn data_dir() -> PathBuf {
    // A development WebView and its tooling must never implicitly open a
    // release vault, restore its sessions or reuse its network configuration.
    home().join(if cfg!(any(debug_assertions, test)) {
        ".satellion-dev"
    } else {
        ".satellion"
    })
}

pub(crate) fn ensure_data_dir() -> io::Result<()> {
    fs::create_dir_all(data_dir())
}

pub(crate) fn config_file() -> PathBuf {
    data_dir().join("config.json")
}

pub(crate) fn database() -> PathBuf {
    data_dir().join("blockchain.db")
}

pub(crate) fn wallets_dir() -> PathBuf {
    data_dir().join("wallets")
}

pub(crate) fn ensure_wallets_dir() -> io::Result<()> {
    fs::create_dir_all(wallets_dir())
}

#[cfg(not(debug_assertions))]
pub(crate) fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

pub(crate) fn anvil_bin() -> PathBuf {
    home().join(".foundry/bin/anvil")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn developer_state_is_separate_from_release_wallets() {
        let development = home().join(".satellion-dev");
        for path in [config_file(), database(), wallets_dir()] {
            assert!(path.starts_with(&development));
            assert!(!path.starts_with(home().join(".satellion")));
        }
    }
}
