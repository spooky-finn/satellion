//! Keep the existing on-disk layout independent of the settings stored in it.
use std::{env, fs, io, path::PathBuf};

fn home() -> PathBuf {
    PathBuf::from(env::var("HOME").expect("env HOME is not set"))
}

fn data_dir() -> PathBuf {
    home().join(".satellion")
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
