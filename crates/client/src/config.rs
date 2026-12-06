use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use window_control_protocol::{AudioCodec, DEFAULT_PORT};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientConfig {
    pub host: String,
    pub auth_token: String,
    #[serde(default)]
    pub cert_fingerprint: Option<String>,
    #[serde(default = "default_true")]
    pub trust_on_first_use: bool,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    #[serde(default)]
    pub audio_codec: AudioCodec,
    #[serde(default = "default_audio_bitrate_kbps")]
    pub audio_bitrate_kbps: u32,
    #[serde(default = "default_true")]
    pub mute_host_during_stream: bool,
    #[serde(default = "default_true")]
    pub clipboard_sync: bool,
    #[serde(default = "default_true")]
    pub popup_mirroring: bool,
}

fn default_true() -> bool {
    true
}

fn default_audio_bitrate_kbps() -> u32 {
    256
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            host: format!("jorncomputer:{DEFAULT_PORT}"),
            auth_token: String::new(),
            cert_fingerprint: None,
            trust_on_first_use: true,
            audio_enabled: true,
            audio_codec: AudioCodec::Opus,
            audio_bitrate_kbps: 256,
            mute_host_during_stream: true,
            clipboard_sync: true,
            popup_mirroring: true,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_config_01x_compat_without_audio_fields() {
        let old_toml = r#"
host = "jorncomputer:7842"
auth_token = "0123456789abcdef0123456789abcdef"
cert_fingerprint = "aa:bb"
trust_on_first_use = true
"#;
        let parsed: ClientConfig = toml::from_str(old_toml).expect("parse 0.1.x client.toml");
        assert!(parsed.audio_enabled);
        assert_eq!(parsed.audio_codec, AudioCodec::Opus);
        assert_eq!(parsed.audio_bitrate_kbps, 256);
        assert!(parsed.mute_host_during_stream);
        assert!(parsed.clipboard_sync);
        assert!(parsed.popup_mirroring);
    }
}
