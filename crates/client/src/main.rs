mod clipboard;
mod config;
mod connection;
mod viewer;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use config::{ClientConfig, default_client_config_path};
use connection::{
    ViewerEvent, attach_and_start_session, connect_and_auth, fetch_apps, fetch_windows,
};
use std::path::{Path, PathBuf};
use tracing::info;
use tracing_subscriber::EnvFilter;
use viewer::run_viewer;
use window_control_protocol::{AudioCodec, AudioConfig, ControlRequest, install_crypto_provider};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use winit::event_loop::EventLoop;

#[derive(Parser)]
#[command(name = "window-control", about = "Remote single-window client for Windows")]
struct Cli {
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    token: Option<String>,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(long, help = "Disable TLS certificate fingerprint verification for this run")]
    insecure: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum AudioCodecArg {
    Opus,
    Pcm,
}

impl From<AudioCodecArg> for AudioCodec {
    fn from(val: AudioCodecArg) -> Self {
        match val {
            AudioCodecArg::Opus => AudioCodec::Opus,
            AudioCodecArg::Pcm => AudioCodec::Pcm16,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Open a configured app (or HWND with --hwnd) in a native local window.
    Open {
        target: String,
        #[arg(long, help = "Treat target as a hex/decimal HWND instead of an app id")]
        hwnd: bool,
        #[arg(long)]
        width: Option<u32>,
        #[arg(long)]
        height: Option<u32>,
        #[arg(long, help = "Also close the app window on the host when exiting")]
        close_remote_on_exit: bool,
        #[arg(long, help = "Disable per-app audio streaming for this session")]
        no_audio: bool,
        #[arg(long, value_enum, help = "Audio codec to use (opus or pcm)")]
        audio_codec: Option<AudioCodecArg>,
        #[arg(long, help = "Opus audio bitrate in kbps (default 256)")]
        audio_bitrate: Option<u32>,
        #[arg(long, help = "Do not mute host speakers while streaming audio")]
        keep_host_audio: bool,
        #[arg(long, help = "Disable bidirectional clipboard sync for this session")]
        no_clipboard: bool,
        #[arg(long, help = "Disable popup/dialog/menu window mirroring for this session")]
        no_popups: bool,
    },
    /// List configured apps on the host.
    List,
    /// List currently open windows on the host.
    Windows,
    /// Save connection details to client.toml and verify/pin the host TLS certificate.
    Pair {
        #[arg(long)]
        host: String,
        #[arg(long)]
        token: String,
        #[arg(long)]
        fingerprint: Option<String>,
    },
}

fn main() -> Result<()> {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    install_crypto_provider();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let cfg_path = cli.config.clone().unwrap_or_else(default_client_config_path);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("create Tokio runtime")?;

    match &cli.command {
        Commands::Pair {
            host,
            token,
            fingerprint,
        } => {
            let expected_fp = fingerprint.clone().or_else(|| cli.fingerprint.clone());
            let expected_for_connect = if cli.insecure { None } else { expected_fp };
            let mut connected = rt.block_on(connect_and_auth(host, token, expected_for_connect))?;
            let pinned = connected.observed_fingerprint.clone();
            let apps = rt.block_on(fetch_apps(&mut connected))?;

            let cfg = ClientConfig {
                host: host.clone(),
                auth_token: token.clone(),
                cert_fingerprint: pinned.clone(),
                trust_on_first_use: true,
                ..ClientConfig::default()
            };
            cfg.save(&cfg_path)?;
            println!(
                "Paired with {} ({host}), saved config to {}",
                connected.host_name,
                cfg_path.display()
            );
            if let Some(fp) = pinned {
                println!("Pinned cert SHA-256: {fp}");
            }
            println!("Available apps: {}", apps.len());
            for app in apps {
                println!(
                    "  - {:<16} {} [{}]",
                    app.id,
                    app.name,
                    if app.running { "running" } else { "stopped" }
                );
            }
            Ok(())
        }
        Commands::List => {
            let (host, token, fp) = resolve_connection_settings(&cli, &cfg_path)?;
            let mut conn = rt.block_on(connect_and_auth(&host, &token, fp))?;
            maybe_save_tofu(&cfg_path, &conn.observed_fingerprint, &cli);
            let apps = rt.block_on(fetch_apps(&mut conn))?;
            println!("{:<16} {:<10} {:<24} EXE", "ID", "STATUS", "NAME");
            for app in apps {
                let status = if app.running { "running" } else { "stopped" };
                println!("{:<16} {:<10} {:<24} {}", app.id, status, app.name, app.exe);
            }
            Ok(())
        }
        Commands::Windows => {
            let (host, token, fp) = resolve_connection_settings(&cli, &cfg_path)?;
            let mut conn = rt.block_on(connect_and_auth(&host, &token, fp))?;
            maybe_save_tofu(&cfg_path, &conn.observed_fingerprint, &cli);
            let windows = rt.block_on(fetch_windows(&mut conn))?;
            println!("{:<12} {:<8} {:<11} {:<36} EXE", "HWND", "PID", "SIZE", "TITLE");
            for w in windows {
                let title: String = w.title.chars().take(34).collect();
                let size = if w.minimized {
                    "minimized".to_string()
                } else {
                    format!("{}x{}", w.width, w.height)
                };
                println!(
                    "0x{:<10x} {:<8} {:<11} {:<36} {}",
                    w.hwnd, w.pid, size, title, w.exe
                );
            }
            Ok(())
        }
        Commands::Open {
            target,
            hwnd,
            width,
            height,
            close_remote_on_exit,
            no_audio,
            audio_codec,
            audio_bitrate,
            keep_host_audio,
            no_clipboard,
            no_popups,
        } => {
            let (host, token, fp) = resolve_connection_settings(&cli, &cfg_path)?;
            let loaded = ClientConfig::load_if_exists(&cfg_path)?.unwrap_or_default();
            let audio = AudioConfig {
                enabled: loaded.audio_enabled && !*no_audio,
                codec: audio_codec.map(Into::into).unwrap_or(loaded.audio_codec),
                bitrate_kbps: audio_bitrate.unwrap_or(loaded.audio_bitrate_kbps),
                mute_host: loaded.mute_host_during_stream && !*keep_host_audio,
            };
            let clipboard_enabled = loaded.clipboard_sync && !*no_clipboard;
            let popups_enabled = loaded.popup_mirroring && !*no_popups;
            let request = if *hwnd {
                let parsed = parse_hwnd(target)?;
                ControlRequest::AttachWindow {
                    hwnd: parsed,
                    initial_width: *width,
                    initial_height: *height,
                    audio: Some(audio),
                    clipboard: Some(clipboard_enabled),
                    popups: Some(popups_enabled),
                }
            } else {
                ControlRequest::AttachApp {
                    app_id: target.clone(),
                    initial_width: *width,
                    initial_height: *height,
                    audio: Some(audio),
                    clipboard: Some(clipboard_enabled),
                    popups: Some(popups_enabled),
                }
            };

            let event_loop = EventLoop::<ViewerEvent>::with_user_event().build()?;
            let proxy = event_loop.create_proxy();

            let session = rt.block_on(async {
                let conn = connect_and_auth(&host, &token, fp).await?;
                maybe_save_tofu(&cfg_path, &conn.observed_fingerprint, &cli);
                attach_and_start_session(conn, request, proxy, clipboard_enabled).await
            })?;

            // Keep the Tokio runtime guard active while winit pumps the main thread UI loop.
            let viewer_res = {
                let _guard = rt.enter();
                run_viewer(event_loop, session, *close_remote_on_exit)
            };
            rt.shutdown_timeout(std::time::Duration::from_millis(250));
            viewer_res
        }
    }
}

fn resolve_connection_settings(
    cli: &Cli,
    cfg_path: &Path,
) -> Result<(String, String, Option<String>)> {
    let loaded = ClientConfig::load_if_exists(cfg_path)?.unwrap_or_default();
    let host = cli.host.clone().unwrap_or(loaded.host);
    let token = cli.token.clone().unwrap_or(loaded.auth_token);
    let fp = if cli.insecure {
        None
    } else {
        cli.fingerprint.clone().or(loaded.cert_fingerprint)
    };
    Ok((host, token, fp))
}

fn maybe_save_tofu(cfg_path: &Path, observed: &Option<String>, cli: &Cli) {
    if cli.insecure || cli.fingerprint.is_some() {
        return;
    }
    let Some(fp) = observed else {
        return;
    };
    if let Ok(Some(mut cfg)) = ClientConfig::load_if_exists(cfg_path)
        && cfg.cert_fingerprint.is_none()
        && cfg.trust_on_first_use
    {
        cfg.cert_fingerprint = Some(fp.clone());
        if cfg.save(cfg_path).is_ok() {
            info!(cert_sha256 = %fp, path = %cfg_path.display(), "pinned host TLS certificate (TOFU)");
        }
    }
}

fn parse_hwnd(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).with_context(|| format!("invalid hex HWND '{raw}'"))
    } else {
        trimmed
            .parse::<u64>()
            .with_context(|| format!("invalid HWND '{raw}'"))
    }
}
