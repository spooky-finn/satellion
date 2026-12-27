use std::{fs, io, path::Path};

use super::Config;
use crate::system::paths;

impl Config {
    pub fn new() -> Self {
        paths::ensure_wallets_dir().expect("Failed to create wallets directory");
        Self::load().unwrap_or_default()
    }

    pub fn load() -> Result<Self, Box<dyn std::error::Error>> {
        Self::load_from(&paths::config_file())
    }

    fn load_from(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let raw = match fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                tracing::warn!(
                    "Config file not found at {}, creating default config",
                    path.display()
                );
                let config = Self::default();
                config.save_to(path)?;
                return Ok(config);
            }
            Err(e) => return Err(e.into()),
        };

        // A malformed file may contain recoverable settings. Never overwrite it on load.
        Ok(serde_json::from_str(&raw).unwrap_or_else(|e| {
            tracing::error!("fail to deserialize config {e}");
            Self::default()
        }))
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&paths::config_file())
    }

    fn save_to(&self, path: &Path) -> Result<(), String> {
        let payload = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to stringify config: {e}"))?;
        fs::write(path, payload)
            .map_err(|e| format!("failed to save config to {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_missing_config_but_preserves_malformed_settings() {
        let path =
            std::env::temp_dir().join(format!("satellion-{:032x}.json", rand::random::<u128>()));
        let mut config = Config::load_from(&path).unwrap();
        assert!(path.is_file());
        config.security.session_inactivity_timeout_mins = 45;
        config.save_to(&path).unwrap();
        assert_eq!(
            Config::load_from(&path)
                .unwrap()
                .security
                .session_inactivity_timeout_mins,
            45
        );

        fs::write(&path, "{unfinished").unwrap();
        Config::load_from(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{unfinished");
        fs::remove_file(path).unwrap();
    }
}
