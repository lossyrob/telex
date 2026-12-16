use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{collections::BTreeSet, path::PathBuf};
use telex::application_client::{AddressSpec, ApplicationCapability};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub install_root: PathBuf,
    pub responsibility: String,
    pub addresses: Vec<String>,
    pub backend: Option<String>,
    pub database: Option<PathBuf>,
    #[serde(default = "default_limit")]
    pub history_limit: i64,
    #[serde(default = "enabled")]
    pub notifications: bool,
}

fn default_limit() -> i64 {
    200
}
fn enabled() -> bool {
    true
}

impl Config {
    pub fn location() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os("TELEX_STATION_CONFIG") {
            let path = PathBuf::from(path);
            ensure!(path.is_absolute(), "TELEX_STATION_CONFIG must be absolute");
            Ok(path)
        } else {
            Ok(dirs::data_local_dir()
                .context("local application data unavailable")?
                .join("TelexStation")
                .join("station.toml"))
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.install_root.is_absolute(),
            "install_root must be absolute"
        );
        ensure!(
            self.backend.is_some() ^ self.database.is_some(),
            "select exactly one backend profile or absolute database"
        );
        if let Some(path) = &self.database {
            ensure!(path.is_absolute(), "database must be absolute");
        }
        if let Some(name) = &self.backend {
            ensure!(!name.trim().is_empty(), "empty backend profile");
        }
        ensure!(
            !self.responsibility.trim().is_empty(),
            "empty responsibility"
        );
        ensure!(
            !self.addresses.is_empty()
                && self
                    .addresses
                    .iter()
                    .all(|a| !a.is_empty() && a.trim() == a && !a.chars().any(char::is_control)),
            "configure exact, nonempty addresses"
        );
        ensure!(
            self.addresses.iter().collect::<BTreeSet<_>>().len() == self.addresses.len(),
            "duplicate address"
        );
        ensure!(
            (1..=500).contains(&self.history_limit),
            "history_limit must be between 1 and 500"
        );
        Ok(())
    }
}

pub fn spec(address: &str) -> AddressSpec {
    AddressSpec {
        address: address.into(),
        capability: ApplicationCapability::Bidirectional,
        description: Some("Telex Operator Station".into()),
        scope: None,
        tags: None,
    }
}
