use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use window_control_protocol::DEFAULT_PORT;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientConfig {
    pub host: String,
    pub auth_token: String,
    #[serde(default)]
    pub cert_fingerprint: Option<String>,
    #[serde(default = "default_true")]
    pub trust_on_first_use: bool,
}

fn default_true() -> bool {
    true
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            host: format!("jorncomputer:{DEFAULT_PORT}"),
            auth_token: String::new(),
            cert_fingerprint: None,
            trust_on_first_use: true,
        }
    }
}

pub fn default_client_config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("window-control")
        .join("client.toml")
}

impl ClientConfig {
    pub fn load_if_exists(path: &Path) -> Result<Option<Self>> {
        if !path.is_file() {
            return Ok(None);
        }
        let body = fs::read_to_string(path)
            .with_context(|| format!("read client config from {}", path.display()))?;
        let cfg: Self = toml::from_str(&body)
            .with_context(|| format!("parse client config {}", path.display()))?;
        Ok(Some(cfg))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create config directory {}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).context("serialize client config")?;
        fs::write(path, body)
            .with_context(|| format!("write client config {}", path.display()))?;
        Ok(())
    }
}
