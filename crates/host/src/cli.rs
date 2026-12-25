use crate::audio_mute::AudioMuteManager;
use crate::config::{HostConfig, default_config_dir, default_host_config_path};
use crate::session::{ServerExitReason, ShutdownControl, run_server_with_control};
use crate::tray::{HostTrayConfig, HostTrayHandle};
use crate::window_mgr::{enable_per_monitor_dpi_awareness, list_windows};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use window_control_protocol::{
    AutostartSpec, DEFAULT_GIT_BRANCH, DEFAULT_PORT, HOST_TASK_NAME, HOST_UPDATE_TARGET,
    apply_git_update, build_server_config, check_git_update, cleanup_old_binaries,
    ensure_repo_dir, install_crypto_provider, install_logon_task, load_or_generate_host_cert,
    query_logon_task, resolve_gui_sibling_exe, spawn_restarted_exe, uninstall_logon_task,
    version_display,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::PCWSTR;

const HOST_MUTEX_NAME: &str = "Local\\WindowControlHostMutex";
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Parser)]
#[command(
    name = "window-control-host",
    about = "Single-window streaming host for Windows",
    version
)]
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
        #[arg(long, help = "Show a system tray icon with update/pairing controls")]
        tray: bool,
        #[arg(long, help = "Disable system tray icon even in windowless mode")]
        no_tray: bool,
        #[arg(long, help = "Write logs to a file instead of console stderr")]
        log_file: Option<PathBuf>,
        #[arg(long, hide = true)]
        wait_for_restart: bool,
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
    /// Install a Windows logon Scheduled Task (Session 1) to start window-control-host automatically.
    InstallAutostart {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, help = "Run the logon task with highest available privileges")]
        elevated: bool,
    },
    /// Remove the Windows logon Scheduled Task.
    UninstallAutostart,
    /// Show the current status of the Windows logon Scheduled Task.
    AutostartStatus,
    /// Check for or install updates from the Git repository.
    Update {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long, help = "Override Git repository directory")]
        repo: Option<PathBuf>,
        #[arg(long, help = "Override Git branch (default master)")]
        branch: Option<String>,
        #[arg(long, help = "Only check if updates are available without building")]
        check: bool,
        #[arg(long, help = "Rebuild and swap binaries even if already at remote HEAD")]
        force: bool,
        #[arg(long, help = "Clone repository from GitHub if no local repo is found")]
        clone: bool,
    },
}

struct InstanceMutexGuard {
    handle: HANDLE,
}

impl Drop for InstanceMutexGuard {
    fn drop(&mut self) {
        if !self.handle.0.is_null() {
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

fn acquire_host_mutex(wait_for_restart: bool) -> Result<InstanceMutexGuard> {
    let wide: Vec<u16> = HOST_MUTEX_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let deadline = if wait_for_restart {
        Instant::now() + Duration::from_secs(6)
    } else {
        Instant::now()
    };

    loop {
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
            .context("CreateMutexW(WindowControlHostMutex)")?;
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            let _ = unsafe { CloseHandle(handle) };
            if Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(150));
                continue;
            }
            bail!("another window-control-host instance is already running");
        }
        return Ok(InstanceMutexGuard { handle });
    }
}

fn init_logging(headless: bool, custom_log_file: Option<&Path>) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let log_target = if let Some(path) = custom_log_file {
        Some(path.to_path_buf())
    } else if headless {
        Some(default_config_dir().join("host.log"))
    } else {
        None
    };

    if let Some(log_path) = log_target {
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(meta) = std::fs::metadata(&log_path)
            && meta.len() > MAX_LOG_BYTES
        {
            let _ = std::fs::write(&log_path, b"");
        }
        if let Ok(file) = OpenOptions::new().create(true).append(true).open(&log_path) {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(Mutex::new(file))
                .init();
            return;
        }
    }

    tracing_subscriber::fmt().with_env_filter(filter).init();
}

fn write_headless_error(msg: &str) {
    let err_path = default_config_dir().join("host-error.log");
    if let Some(parent) = err_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&err_path) {
        let _ = writeln!(f, "{msg}");
    }
}

pub fn run(headless: bool) -> Result<()> {
    enable_per_monitor_dpi_awareness();
    install_crypto_provider();
    cleanup_old_binaries();

    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(err) => {
            if headless && err.use_stderr() {
                write_headless_error(&format!("CLI parse error: {err}"));
            }
            err.exit();
        }
    };
    let custom_log = match &cli.command {
        Commands::Serve { log_file, .. } => log_file.as_deref(),
        _ => None,
    };
    init_logging(headless, custom_log);

    match run_command(cli, headless) {
        Ok(()) => Ok(()),
        Err(err) => {
            if headless {
                error!(?err, "window-control-hostw exited with error");
                write_headless_error(&format!("{err:#}"));
            }
            Err(err)
        }
    }
}

fn run_command(cli: Cli, headless: bool) -> Result<()> {
    match cli.command {
        Commands::Serve {
            config,
            bind,
            tray,
            no_tray,
            log_file,
            wait_for_restart,
        } => {
            let startup_exe = std::env::current_exe().context("resolve current_exe")?;
            let instance_mutex = acquire_host_mutex(wait_for_restart)?;

            let cfg_path = config.clone().unwrap_or_else(default_host_config_path);
            let (mut cfg, created) = HostConfig::load_or_create(&cfg_path)?;
            if let Some(b) = &bind {
                cfg.bind_addr = b.clone();
            }
            let host_names = local_host_names();
            let (cert, key, fp) =
                load_or_generate_host_cert(&cfg.cert_path, &cfg.key_path, &host_names)?;
            let server_cfg = build_server_config(cert, key)?;
            let bind_addr: SocketAddr = cfg
                .bind_addr
                .parse()
                .with_context(|| format!("invalid bind address '{}'", cfg.bind_addr))?;

            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("create host Tokio runtime")?;

            let endpoint = rt.block_on(bind_endpoint_with_retry(server_cfg, bind_addr))?;

            if created {
                info!(path = %cfg_path.display(), "created default host config");
            }
            info!(
                version = %version_display(),
                listen = %endpoint.local_addr()?,
                config = %cfg_path.display(),
                cert_sha256 = %fp,
                auth_token = %cfg.auth_token,
                "window-control-host listening"
            );

            let shutdown = Arc::new(ShutdownControl::new(startup_exe.clone()));
            let want_tray = !no_tray && (headless || tray);
            let primary_host = host_names
                .first()
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "localhost".into());
            let pairing_command = format!(
                "window-control pair --host {primary_host}:{DEFAULT_PORT} --token {} --fingerprint {fp}",
                cfg.auth_token
            );
            let tray_handle = if want_tray {
                match HostTrayHandle::start(HostTrayConfig {
                    bind_addr: cfg.bind_addr.clone(),
                    pairing_command,
                    config_dir: default_config_dir(),
                    repo_dir: cfg.repo_dir.clone(),
                    git_repo_url: cfg.git_repo_url.clone(),
                    git_branch: cfg.git_branch.clone(),
                    shutdown: Arc::clone(&shutdown),
                }) {
                    Ok(h) => Some(h),
                    Err(err) => {
                        warn!(?err, "failed to create host tray icon; continuing without tray");
                        None
                    }
                }
            } else {
                None
            };

            let audio_mute = AudioMuteManager::new();
            let shutdown_ctrl = Arc::clone(&shutdown);
            let audio_mute_clone = Arc::clone(&audio_mute);
            let cfg_arc = Arc::new(cfg);

            let server_res = rt.block_on(async move {
                let ctrl_c_shutdown = Arc::clone(&shutdown_ctrl);
                tokio::spawn(async move {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        info!("Ctrl+C received, shutting down and restoring host audio");
                        ctrl_c_shutdown.request_shutdown();
                    }
                });
                run_server_with_control(endpoint.clone(), audio_mute_clone, cfg_arc, shutdown_ctrl)
                    .await
                    .inspect(|_| {
                        endpoint.close(0u32.into(), b"host shutdown");
                    })
            });

            rt.shutdown_timeout(Duration::from_millis(500));
            drop(tray_handle);
            audio_mute.restore_all();
            drop(instance_mutex);

            let exit_reason = server_res?;
            if exit_reason == ServerExitReason::RestartAfterUpdate {
                let mut restart_args = vec!["serve".to_string(), "--wait-for-restart".to_string()];
                if let Some(cfg_arg) = config {
                    restart_args.push("--config".to_string());
                    restart_args.push(cfg_arg.to_string_lossy().into_owned());
                }
                if let Some(b) = bind {
                    restart_args.push("--bind".to_string());
                    restart_args.push(b);
                }
                if tray {
                    restart_args.push("--tray".to_string());
                }
                if no_tray {
                    restart_args.push("--no-tray".to_string());
                }
                if let Some(lf) = log_file {
                    restart_args.push("--log-file".to_string());
                    restart_args.push(lf.to_string_lossy().into_owned());
                }
                info!(exe = %startup_exe.display(), "launching updated host binary");
                spawn_restarted_exe(&startup_exe, &restart_args, headless)?;
            }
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
            println!("{:<12} {:<8} {:<11} {:<56} EXE", "HWND", "PID", "SIZE", "WINDOW");
            for w in windows {
                let title: String = w.label().chars().take(54).collect();
                let size = if w.minimized {
                    "minimized".to_string()
                } else {
                    format!("{}x{}", w.width, w.height)
                };
                println!(
                    "0x{:<10x} {:<8} {:<11} {:<56} {}",
                    w.hwnd, w.pid, size, title, w.exe
                );
            }
        }
        Commands::PrintPairing { config } => {
            let cfg_path = config.unwrap_or_else(default_host_config_path);
            let (cfg, _) = HostConfig::load_or_create(&cfg_path)?;
            let (_, _, fp) =
                load_or_generate_host_cert(&cfg.cert_path, &cfg.key_path, &local_host_names())?;
            println!("Version:      {}", version_display());
            println!("Config:       {}", cfg_path.display());
            println!("Bind:         {}", cfg.bind_addr);
            println!("Cert SHA-256: {fp}");
            println!("Auth Token:   {}", cfg.auth_token);
        }
        Commands::InstallAutostart { config, elevated } => {
            let current_exe = std::env::current_exe().context("resolve current_exe")?;
            let target_exe = resolve_gui_sibling_exe(&current_exe, "window-control-hostw.exe");
            let working_dir = target_exe
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            let arguments = if let Some(cfg_path) = config {
                format!("serve --config \"{}\"", cfg_path.display())
            } else {
                "serve".to_string()
            };
            install_logon_task(&AutostartSpec {
                task_name: HOST_TASK_NAME.into(),
                description: "Window Control Host (Session 1 interactive window streaming server)"
                    .into(),
                exe_path: target_exe.clone(),
                arguments: arguments.clone(),
                working_dir,
                run_elevated: elevated,
            })?;
            println!("Installed Windows logon Scheduled Task {HOST_TASK_NAME}");
            println!("  Executable: {}", target_exe.display());
            println!("  Arguments:  {arguments}");
            println!("  Log file:   {}", default_config_dir().join("host.log").display());
        }
        Commands::UninstallAutostart => {
            if uninstall_logon_task(HOST_TASK_NAME)? {
                println!("Removed Windows logon Scheduled Task {HOST_TASK_NAME}");
            } else {
                println!("Scheduled Task {HOST_TASK_NAME} is not installed.");
            }
        }
        Commands::AutostartStatus => match query_logon_task(HOST_TASK_NAME)? {
            Some(details) => println!("{details}"),
            None => println!("Scheduled Task {HOST_TASK_NAME} is not installed."),
        },
        Commands::Update {
            config,
            repo,
            branch,
            check,
            force,
            clone,
        } => {
            let cfg_path = config.unwrap_or_else(default_host_config_path);
            let cfg = if cfg_path.is_file() {
                HostConfig::load_or_create(&cfg_path)?.0
            } else {
                HostConfig::default()
            };
            let repo_opt = repo.or(cfg.repo_dir);
            let branch_name = branch.unwrap_or(cfg.git_branch);
            let branch_use = if branch_name.trim().is_empty() {
                DEFAULT_GIT_BRANCH.to_string()
            } else {
                branch_name
            };

            if check {
                let repo_dir = ensure_repo_dir(
                    repo_opt.as_deref(),
                    &cfg.git_repo_url,
                    &branch_use,
                    clone,
                )?;
                let status = check_git_update(&repo_dir, &branch_use)?;
                println!("Host Version:   {} ({})", status.current_version, status.current_commit);
                println!("Repository:     {}", status.repo_dir);
                println!("Branch:         {}", status.branch);
                println!("Local HEAD:     {}", status.local_head);
                println!("Remote HEAD:    {}", status.remote_head);
                println!("Dirty Worktree: {}", status.dirty_worktree);
                println!("Commits Behind: {}", status.commits_behind);
                if !status.recent_commits.is_empty() {
                    println!("Pending commits:");
                    for line in &status.recent_commits {
                        println!("  {line}");
                    }
                }
            } else {
                let current_exe = std::env::current_exe().context("resolve current_exe")?;
                let repo_dir = ensure_repo_dir(
                    repo_opt.as_deref(),
                    &cfg.git_repo_url,
                    &branch_use,
                    clone,
                )?;
                let result = apply_git_update(
                    &repo_dir,
                    &branch_use,
                    &HOST_UPDATE_TARGET,
                    &current_exe,
                    force,
                )?;
                println!("{}", result.message);
                if result.updated {
                    println!("If `window-control-host` is currently running, restart it to load the new build.");
                }
            }
        }
    }
    Ok(())
}

async fn bind_endpoint_with_retry(
    server_cfg: quinn::ServerConfig,
    bind_addr: SocketAddr,
) -> Result<quinn::Endpoint> {
    let mut last_err = None;
    for attempt in 0..10 {
        match quinn::Endpoint::server(server_cfg.clone(), bind_addr) {
            Ok(ep) => return Ok(ep),
            Err(err) => {
                if attempt < 9 && err.kind() == std::io::ErrorKind::AddrInUse {
                    last_err = Some(err);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
                return Err(err).with_context(|| format!("bind QUIC endpoint on {bind_addr}"));
            }
        }
    }
    let err = last_err.expect("at least one error");
    Err(err).with_context(|| format!("bind QUIC endpoint on {bind_addr}"))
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
