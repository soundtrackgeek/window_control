use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info;
use tracing_subscriber::EnvFilter;
use window_control_host::audio_mute::AudioMuteManager;
use window_control_host::config::{HostConfig, default_host_config_path};
use window_control_host::session::run_server_with_mute;
use window_control_host::window_mgr::{enable_per_monitor_dpi_awareness, list_windows};
use window_control_protocol::{
    DEFAULT_PORT, build_server_config, install_crypto_provider, load_or_generate_host_cert,
};

#[derive(Parser)]
#[command(name = "window-control-host", about = "Single-window streaming host for Windows")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the QUIC window-streaming server.
    Serve {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        bind: Option<String>,
    },
    /// Create or reload host.toml + TLS cert and print pairing info for clients.
    InitConfig {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        force: bool,
    },
    /// List currently open capturable windows on this computer.
    ListWindows,
    /// Print host cert SHA-256 fingerprint and auth token.
    PrintPairing {
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    enable_per_monitor_dpi_awareness();
    install_crypto_provider();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Serve { config, bind } => {
            let cfg_path = config.unwrap_or_else(default_host_config_path);
            let (mut cfg, created) = HostConfig::load_or_create(&cfg_path)?;
            if let Some(b) = bind {
                cfg.bind_addr = b;
            }
            let host_names = local_host_names();
            let (cert, key, fp) =
                load_or_generate_host_cert(&cfg.cert_path, &cfg.key_path, &host_names)?;
            let server_cfg = build_server_config(cert, key)?;
            let bind_addr: SocketAddr = cfg
                .bind_addr
                .parse()
                .with_context(|| format!("invalid bind address '{}'", cfg.bind_addr))?;
            let endpoint = quinn::Endpoint::server(server_cfg, bind_addr)
                .with_context(|| format!("bind QUIC endpoint on {bind_addr}"))?;

            if created {
                info!(path = %cfg_path.display(), "created default host config");
            }
            info!(
                listen = %endpoint.local_addr()?,
                config = %cfg_path.display(),
                cert_sha256 = %fp,
                auth_token = %cfg.auth_token,
                "window-control-host listening"
            );
            let audio_mute = AudioMuteManager::new();
            let server_res = tokio::select! {
                res = run_server_with_mute(endpoint, Arc::clone(&audio_mute), Arc::new(cfg)) => res,
                _ = tokio::signal::ctrl_c() => {
                    info!("Ctrl+C received, shutting down and restoring host audio");
                    Ok(())
                }
            };
            audio_mute.restore_all();
            server_res?;
        }
        Commands::InitConfig { config, force } => {
            let cfg_path = config.unwrap_or_else(default_host_config_path);
            if force && cfg_path.is_file() {
                std::fs::remove_file(&cfg_path)?;
            }
            let (cfg, created) = HostConfig::load_or_create(&cfg_path)?;
            let host_names = local_host_names();
            let (_, _, fp) =
                load_or_generate_host_cert(&cfg.cert_path, &cfg.key_path, &host_names)?;
            let primary_host = host_names
                .first()
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "localhost".into());

            println!(
                "{} host config at {}",
                if created { "Created" } else { "Loaded" },
                cfg_path.display()
            );
            println!("Cert SHA-256: {fp}");
            println!("Auth Token:   {}", cfg.auth_token);
            println!("\nRun on Keiya to pair:");
            println!(
                "  window-control pair --host {primary_host}:{DEFAULT_PORT} --token {} --fingerprint {fp}",
                cfg.auth_token
            );
            println!("\nOr paste into %APPDATA%\\window-control\\client.toml:");
            println!(
                "host = \"{primary_host}:{DEFAULT_PORT}\"\nauth_token = \"{}\"\ncert_fingerprint = \"{fp}\"\ntrust_on_first_use = true",
                cfg.auth_token
            );
        }
        Commands::ListWindows => {
            let windows = list_windows();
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
        }
        Commands::PrintPairing { config } => {
            let cfg_path = config.unwrap_or_else(default_host_config_path);
            let (cfg, _) = HostConfig::load_or_create(&cfg_path)?;
            let (_, _, fp) =
                load_or_generate_host_cert(&cfg.cert_path, &cfg.key_path, &local_host_names())?;
            println!("Config:       {}", cfg_path.display());
            println!("Bind:         {}", cfg.bind_addr);
            println!("Cert SHA-256: {fp}");
            println!("Auth Token:   {}", cfg.auth_token);
        }
    }
    Ok(())
}

fn local_host_names() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(name) = std::env::var("COMPUTERNAME")
        && !name.is_empty()
    {
        out.push(name.clone());
        out.push(name.to_ascii_lowercase());
    }
    out
}
