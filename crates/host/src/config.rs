use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use window_control_protocol::{
    AudioCodec, DEFAULT_GIT_BRANCH, DEFAULT_GIT_REPO_URL, DEFAULT_PORT,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    #[default]
    Client,
    Window,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfiguredApp {
    pub name: String,
    pub exe: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub capture_mode: CaptureMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConfig {
    pub bind_addr: String,
    pub auth_token: String,
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub fps: u32,
    pub bitrate_kbps: u32,
    #[serde(default = "default_audio_enabled")]
    pub audio_enabled: bool,
    #[serde(default)]
    pub audio_codec: AudioCodec,
    #[serde(default = "default_audio_bitrate_kbps")]
    pub audio_bitrate_kbps: u32,
    #[serde(default = "default_mute_host_during_stream")]
    pub mute_host_during_stream: bool,
    #[serde(default = "default_true")]
    pub clipboard_sync: bool,
    #[serde(default = "default_true")]
    pub cursor_sync: bool,
    #[serde(default = "default_true")]
    pub popup_mirroring: bool,
    #[serde(default)]
    pub repo_dir: Option<PathBuf>,
    #[serde(default = "default_git_repo_url")]
    pub git_repo_url: String,
    #[serde(default = "default_git_branch")]
    pub git_branch: String,
    #[serde(default)]
    pub apps: BTreeMap<String, ConfiguredApp>,
}

fn default_true() -> bool {
    true
}

fn default_audio_enabled() -> bool {
    true
}

fn default_audio_bitrate_kbps() -> u32 {
    256
}

fn default_mute_host_during_stream() -> bool {
    true
}

fn default_git_repo_url() -> String {
    DEFAULT_GIT_REPO_URL.to_string()
}

fn default_git_branch() -> String {
    DEFAULT_GIT_BRANCH.to_string()
}

pub fn default_config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("window-control")
}

pub fn default_host_config_path() -> PathBuf {
    default_config_dir().join("host.toml")
}

pub fn generate_auth_token() -> String {
    let bytes: [u8; 16] = rand::random();
    hex::encode(bytes)
}

pub fn default_apps() -> BTreeMap<String, ConfiguredApp> {
    let mut apps = BTreeMap::new();
    apps.insert(
        "album-fixer".into(),
        ConfiguredApp {
            name: "Album Fixer".into(),
            exe: r"C:\Users\jtill\AppData\Local\Album Fixer\album-fixer.exe".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps.insert(
        "aurora".into(),
        ConfiguredApp {
            name: "Aurora".into(),
            exe: r"C:\Users\jtill\AppData\Local\Aurora\aurora.exe".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps.insert(
        "aurora-ng".into(),
        ConfiguredApp {
            name: "Aurora NG".into(),
            exe: r"C:\Users\jtill\AppData\Local\Programs\Aurora NG\Aurora NG.exe".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps.insert(
        "fileseek".into(),
        ConfiguredApp {
            name: "FileSeek".into(),
            exe: r"C:\Program Files\FileSeek\FileSeek.exe".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps.insert(
        "flipside".into(),
        ConfiguredApp {
            name: "Flipside".into(),
            exe: r"C:\Users\jtill\AppData\Local\Flipside\flipside.exe".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps.insert(
        "forever".into(),
        ConfiguredApp {
            name: "Forever".into(),
            exe: r"C:\Users\jtill\AppData\Local\Forever\forever.exe".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps.insert(
        "goodsync".into(),
        ConfiguredApp {
            name: "GoodSync".into(),
            exe: r"C:\Program Files\Siber Systems\GoodSync\GoodSync.exe".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps.insert(
        "music-library".into(),
        ConfiguredApp {
            name: "Music Library".into(),
            exe: r"C:\Users\jtill\AppData\Local\Music Library\music-library.exe".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps.insert(
        "totalcmd".into(),
        ConfiguredApp {
            name: "Total Commander".into(),
            exe: r"C:\Program Files\totalcmd\TOTALCMD64.EXE".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps.insert(
        "waves".into(),
        ConfiguredApp {
            name: "Waves".into(),
            exe: r"C:\Users\jtill\AppData\Local\Programs\Waves\Waves.exe".into(),
            args: Vec::new(),
            working_dir: None,
            capture_mode: CaptureMode::Client,
        },
    );
    apps
}

impl Default for HostConfig {
    fn default() -> Self {
        let dir = default_config_dir();
        Self {
            bind_addr: format!("0.0.0.0:{DEFAULT_PORT}"),
            auth_token: generate_auth_token(),
            cert_path: dir.join("host-cert.der"),
            key_path: dir.join("host-key.der"),
            fps: 60,
            bitrate_kbps: 12_000,
            audio_enabled: true,
            audio_codec: AudioCodec::Opus,
            audio_bitrate_kbps: 256,
            mute_host_during_stream: true,
            clipboard_sync: true,
            cursor_sync: true,
            popup_mirroring: true,
            repo_dir: None,
            git_repo_url: default_git_repo_url(),
            git_branch: default_git_branch(),
            apps: default_apps(),
        }
    }
}

impl HostConfig {
    pub fn load_or_create(path: &Path) -> Result<(Self, bool)> {
        if path.is_file() {
            let text = fs::read_to_string(path)
                .with_context(|| format!("read host config from {}", path.display()))?;
            let cfg: HostConfig = toml::from_str(&text)
                .with_context(|| format!("parse host config {}", path.display()))?;
            return Ok((cfg, false));
        }

        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(default_config_dir);
        let cfg = Self {
            cert_path: dir.join("host-cert.der"),
            key_path: dir.join("host-key.der"),
            ..Self::default()
        };
        cfg.save(path)?;
        Ok((cfg, true))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create config directory {}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).context("serialize host config")?;
        fs::write(path, body).with_context(|| format!("write host config {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_config_toml_roundtrip() {
        let dir = std::env::temp_dir().join(format!("wc_host_cfg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("host.toml");

        let (cfg, created) = HostConfig::load_or_create(&path).expect("create config");
        assert!(created);
        assert_eq!(cfg.auth_token.len(), 32);
        assert!(cfg.apps.contains_key("album-fixer"));
        assert!(cfg.apps.contains_key("aurora"));
        assert!(cfg.apps.contains_key("aurora-ng"));
        assert!(cfg.apps.contains_key("fileseek"));
        assert!(cfg.apps.contains_key("flipside"));
        assert!(cfg.apps.contains_key("forever"));
        assert!(cfg.apps.contains_key("goodsync"));
        assert!(cfg.apps.contains_key("music-library"));
        assert!(cfg.apps.contains_key("totalcmd"));
        assert!(cfg.apps.contains_key("waves"));

        let (reloaded, created_again) = HostConfig::load_or_create(&path).expect("reload config");
        assert!(!created_again);
        assert_eq!(cfg, reloaded);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_config_01x_compat_without_audio_fields() {
        let old_toml = r#"
bind_addr = "0.0.0.0:7842"
auth_token = "0123456789abcdef0123456789abcdef"
cert_path = "host-cert.der"
key_path = "host-key.der"
fps = 60
bitrate_kbps = 12000
"#;
        let parsed: HostConfig = toml::from_str(old_toml).expect("parse 0.1.x host.toml");
        assert!(parsed.audio_enabled);
        assert_eq!(parsed.audio_codec, AudioCodec::Opus);
        assert_eq!(parsed.audio_bitrate_kbps, 256);
        assert!(parsed.mute_host_during_stream);
        assert!(parsed.clipboard_sync);
        assert!(parsed.cursor_sync);
        assert!(parsed.popup_mirroring);
        assert_eq!(parsed.repo_dir, None);
        assert_eq!(parsed.git_repo_url, DEFAULT_GIT_REPO_URL);
        assert_eq!(parsed.git_branch, DEFAULT_GIT_BRANCH);
    }
}
