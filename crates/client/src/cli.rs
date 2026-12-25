use crate::config::{ClientConfig, default_client_config_path};
use crate::connection::{
    ViewerEvent, attach_and_start_session, check_host_update, close_remote_app,
    close_remote_window, connect_and_auth, fetch_app_icons, fetch_apps, fetch_windows,
    trigger_host_update,
};
use crate::shortcuts::{
    app_user_model_id, default_shortcuts_dir, generate_app_shortcuts,
    set_process_app_user_model_id, window_user_model_id,
};
use crate::tray::{ClientTrayOptions, build_tray_restart_args, run_tray};
use crate::viewer::run_viewer;
use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use window_control_protocol::{
    AudioCodec, AudioConfig, AutostartSpec, CLIENT_TASK_NAME, CLIENT_UPDATE_TARGET, ControlRequest,
    DEFAULT_GIT_BRANCH, apply_git_update, check_git_update, cleanup_old_binaries, ensure_repo_dir,
    install_crypto_provider, install_logon_task, query_logon_task, resolve_gui_sibling_exe,
    spawn_restarted_exe, uninstall_logon_task, version_display,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use winit::event_loop::EventLoop;

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Parser)]
#[command(
    name = "window-control",
    about = "Remote single-window client for Windows",
    version
)]
struct Cli {
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    token: Option<String>,
    #[arg(long)]
    fingerprint: Option<String>,
    #[arg(
        long,
        global = true,
        help = "Disable TLS certificate fingerprint verification for this run"
    )]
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
    /// Run the system tray app launcher in the Windows notification area.
    Tray {
        #[arg(long, help = "Write logs to a file instead of console stderr")]
        log_file: Option<PathBuf>,
        #[arg(long, hide = true)]
        wait_for_restart: bool,
    },
    /// Fetch app icons from the host and create .lnk shortcuts with per-app AppUserModelIDs.
    CreateShortcuts {
        #[arg(long, help = "Override output directory (default Start Menu -> Window Control)")]
        dir: Option<PathBuf>,
        #[arg(long, help = "Also create shortcuts on the Desktop")]
        desktop: bool,
        #[arg(long, help = "Only create shortcut for a single configured app id")]
        app: Option<String>,
    },
    /// Install a Windows logon Scheduled Task to start the tray launcher automatically.
    InstallAutostart {
        #[arg(long, help = "Run the logon task with highest available privileges")]
        elevated: bool,
    },
    /// Remove the Windows logon Scheduled Task for the tray launcher.
    UninstallAutostart,
    /// Show the current status of the Windows logon Scheduled Task.
    AutostartStatus,
    /// Check for or install client and/or host updates from Git.
    Update {
        #[arg(long, help = "Only check if updates are available without building")]
        check: bool,
        #[arg(long = "host", help = "Check/update the remote host PC instead of local client")]
        remote_host: bool,
        #[arg(long, help = "Check/update both host (first) and local client")]
        all: bool,
        #[arg(long, help = "Rebuild and swap binaries even if already at remote HEAD")]
        force: bool,
        #[arg(long, help = "Clone repository from GitHub if no local repo is found")]
        clone: bool,
        #[arg(long, help = "Override local Git repository directory")]
        repo: Option<PathBuf>,
        #[arg(long, help = "Override Git branch (default master)")]
        branch: Option<String>,
        #[arg(long, help = "Launch/restart the tray icon after updating the local client")]
        restart_tray: bool,
    },
    /// List configured apps on the host.
    List,
    /// List currently open windows on the host.
    Windows,
    /// Close a running configured app (or specific window with --hwnd) on the host.
    Close {
        target: String,
        #[arg(long, help = "Treat target as a hex/decimal HWND instead of an app id")]
        hwnd: bool,
        #[arg(
            long,
            help = "Force-terminate the process tree if graceful WM_CLOSE is not enough"
        )]
        force: bool,
    },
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

fn default_log_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("window-control")
}

fn init_logging(headless: bool, custom_log: Option<&Path>) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let log_target = if let Some(path) = custom_log {
        Some(path.to_path_buf())
    } else if headless {
        Some(default_log_dir().join("client.log"))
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
    let err_path = default_log_dir().join("client-error.log");
    if let Some(parent) = err_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&err_path) {
        let _ = writeln!(f, "{msg}");
    }
}

pub fn run(headless: bool) -> Result<()> {
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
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
        Commands::Tray { log_file, .. } => log_file.as_deref(),
        _ => None,
    };
    init_logging(headless, custom_log);

    match run_command(cli, headless) {
        Ok(()) => Ok(()),
        Err(err) => {
            if headless {
                error!(?err, "window-controlw exited with error");
                write_headless_error(&format!("{err:#}"));
            }
            Err(err)
        }
    }
}

fn run_command(cli: Cli, headless: bool) -> Result<()> {
    let cfg_path = cli.config.clone().unwrap_or_else(default_client_config_path);

    match &cli.command {
        Commands::Tray {
            wait_for_restart,
            ..
        } => {
            return run_tray(ClientTrayOptions {
                config_path: cfg_path,
                cli_host: cli.host,
                cli_token: cli.token,
                cli_fingerprint: cli.fingerprint,
                cli_insecure: cli.insecure,
                wait_for_restart: *wait_for_restart,
                headless,
            });
        }
        Commands::InstallAutostart { elevated } => {
            let current_exe = std::env::current_exe().context("resolve current_exe")?;
            let target_exe = resolve_gui_sibling_exe(&current_exe, "window-controlw.exe");
            let working_dir = target_exe
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            let arguments = if let Some(cfg_arg) = &cli.config {
                format!("--config \"{}\" tray", cfg_arg.display())
            } else {
                "tray".to_string()
            };
            install_logon_task(&AutostartSpec {
                task_name: CLIENT_TASK_NAME.into(),
                description: "Window Control Tray Launcher".into(),
                exe_path: target_exe.clone(),
                arguments: arguments.clone(),
                working_dir,
                run_elevated: *elevated,
            })?;
            println!("Installed Windows logon Scheduled Task {CLIENT_TASK_NAME}");
            println!("  Executable: {}", target_exe.display());
            println!("  Arguments:  {arguments}");
            println!("  Log file:   {}", default_log_dir().join("client.log").display());
            return Ok(());
        }
        Commands::UninstallAutostart => {
            if uninstall_logon_task(CLIENT_TASK_NAME)? {
                println!("Removed Windows logon Scheduled Task {CLIENT_TASK_NAME}");
            } else {
                println!("Scheduled Task {CLIENT_TASK_NAME} is not installed.");
            }
            return Ok(());
        }
        Commands::AutostartStatus => {
            match query_logon_task(CLIENT_TASK_NAME)? {
                Some(details) => println!("{details}"),
                None => println!("Scheduled Task {CLIENT_TASK_NAME} is not installed."),
            }
            return Ok(());
        }
        _ => {}
    }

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
                let status = if app.running {
                    if app.elevated {
                        "running*"
                    } else {
                        "running"
                    }
                } else {
                    "stopped"
                };
                println!("{:<16} {:<10} {:<24} {}", app.id, status, app.name, app.exe);
            }
            Ok(())
        }
        Commands::Windows => {
            let (host, token, fp) = resolve_connection_settings(&cli, &cfg_path)?;
            let mut conn = rt.block_on(connect_and_auth(&host, &token, fp))?;
            maybe_save_tofu(&cfg_path, &conn.observed_fingerprint, &cli);
            let windows = rt.block_on(fetch_windows(&mut conn))?;
            println!("{:<12} {:<8} {:<11} {:<56} EXE", "HWND", "PID", "SIZE", "WINDOW");
            for w in windows {
                let suffix = if w.elevated { " [admin]" } else { "" };
                let max_title = 54usize.saturating_sub(suffix.len());
                let raw_title: String = w.label().chars().take(max_title).collect();
                let title = format!("{raw_title}{suffix}");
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
            Ok(())
        }
        Commands::Close {
            target,
            hwnd,
            force,
        } => {
            let (host, token, fp) = resolve_connection_settings(&cli, &cfg_path)?;
            let mut conn = rt.block_on(connect_and_auth(&host, &token, fp))?;
            maybe_save_tofu(&cfg_path, &conn.observed_fingerprint, &cli);
            let res = if *hwnd {
                let parsed = parse_hwnd(target)?;
                rt.block_on(close_remote_window(&mut conn, parsed, *force))?
            } else {
                rt.block_on(close_remote_app(&mut conn, target, *force))?
            };
            println!("{}", res.message);
            if res.still_open {
                anyhow::bail!("target remained open");
            }
            Ok(())
        }
        Commands::CreateShortcuts { dir, desktop, app } => {
            let (host, token, fp) = resolve_connection_settings(&cli, &cfg_path)?;
            let mut conn = rt.block_on(connect_and_auth(&host, &token, fp))?;
            maybe_save_tofu(&cfg_path, &conn.observed_fingerprint, &cli);
            let icons = rt.block_on(fetch_app_icons(&mut conn))?;
            let current_exe = std::env::current_exe().context("resolve current_exe")?;
            let out_dir = dir.clone().unwrap_or_else(default_shortcuts_dir);
            let summary = generate_app_shortcuts(
                &icons,
                &out_dir,
                *desktop,
                app.as_deref(),
                cli.config.as_deref(),
                &current_exe,
            )?;
            println!(
                "Created {} shortcut(s) (icons cached in %APPDATA%\\window-control\\icons):",
                summary.created.len()
            );
            for item in summary.created {
                println!(
                    "  - {:<24} {} [AUMID: {}]",
                    item.label,
                    item.lnk_path.display(),
                    item.aumid
                );
            }
            Ok(())
        }
        Commands::Update {
            check,
            remote_host,
            all,
            force,
            clone,
            repo,
            branch,
            restart_tray,
        } => {
            let do_host = *remote_host || *all;
            let do_client = *all || !*remote_host;
            let loaded = ClientConfig::load_if_exists(&cfg_path)?.unwrap_or_default();

            if *check {
                if do_host {
                    let (host, token, fp) = resolve_connection_settings(&cli, &cfg_path)?;
                    let mut conn = rt.block_on(connect_and_auth(&host, &token, fp))?;
                    let st = rt.block_on(check_host_update(&mut conn))?;
                    println!(
                        "Host ({}):  {} ({})",
                        conn.host_name, st.current_version, st.current_commit
                    );
                    println!("  Repository:     {}", st.repo_dir);
                    println!("  Branch:         {}", st.branch);
                    println!("  Local HEAD:     {}", st.local_head);
                    println!("  Remote HEAD:    {}", st.remote_head);
                    println!("  Dirty Worktree: {}", st.dirty_worktree);
                    println!("  Commits Behind: {}", st.commits_behind);
                    for line in &st.recent_commits {
                        println!("    {line}");
                    }
                }
                if do_client {
                    let repo_opt = repo.clone().or(loaded.repo_dir.clone());
                    let branch_name = branch
                        .clone()
                        .unwrap_or_else(|| loaded.git_branch.clone());
                    let branch_use = if branch_name.trim().is_empty() {
                        DEFAULT_GIT_BRANCH.to_string()
                    } else {
                        branch_name
                    };
                    let repo_dir = ensure_repo_dir(
                        repo_opt.as_deref(),
                        &loaded.git_repo_url,
                        &branch_use,
                        *clone,
                    )?;
                    let st = check_git_update(&repo_dir, &branch_use)?;
                    println!(
                        "Client (local): {} ({})",
                        st.current_version, st.current_commit
                    );
                    println!("  Repository:     {}", st.repo_dir);
                    println!("  Branch:         {}", st.branch);
                    println!("  Local HEAD:     {}", st.local_head);
                    println!("  Remote HEAD:    {}", st.remote_head);
                    println!("  Dirty Worktree: {}", st.dirty_worktree);
                    println!("  Commits Behind: {}", st.commits_behind);
                    for line in &st.recent_commits {
                        println!("    {line}");
                    }
                }
                return Ok(());
            }

            // Always update Host first before updating Client when both are requested.
            if do_host {
                let (host, token, fp) = resolve_connection_settings(&cli, &cfg_path)?;
                let mut conn = rt.block_on(connect_and_auth(&host, &token, fp))?;
                println!("Triggering Git update on host {}...", conn.host_name);
                let res = rt.block_on(trigger_host_update(&mut conn, *force))?;
                println!("Host update: {}", res.message);
                if res.restarting {
                    println!("Host is restarting with the new build.");
                }
            }

            if do_client {
                let repo_opt = repo.clone().or(loaded.repo_dir);
                let branch_name = branch.clone().unwrap_or(loaded.git_branch);
                let branch_use = if branch_name.trim().is_empty() {
                    DEFAULT_GIT_BRANCH.to_string()
                } else {
                    branch_name
                };
                let current_exe = std::env::current_exe().context("resolve current_exe")?;
                let repo_dir = ensure_repo_dir(
                    repo_opt.as_deref(),
                    &loaded.git_repo_url,
                    &branch_use,
                    *clone,
                )?;
                let res = apply_git_update(
                    &repo_dir,
                    &branch_use,
                    &CLIENT_UPDATE_TARGET,
                    &current_exe,
                    *force,
                )?;
                println!("Client update ({}): {}", version_display(), res.message);
                if *restart_tray && res.updated {
                    let tray_exe = resolve_gui_sibling_exe(&current_exe, "window-controlw.exe");
                    let tray_args = build_tray_restart_args(&ClientTrayOptions {
                        config_path: cfg_path.clone(),
                        cli_host: cli.host.clone(),
                        cli_token: cli.token.clone(),
                        cli_fingerprint: cli.fingerprint.clone(),
                        cli_insecure: cli.insecure,
                        wait_for_restart: true,
                        headless: true,
                    });
                    spawn_restarted_exe(&tray_exe, &tray_args, true)?;
                    println!("Launched updated tray from {}", tray_exe.display());
                }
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
            let aumid = if *hwnd {
                window_user_model_id(parse_hwnd(target)?)
            } else {
                app_user_model_id(target)
            };
            // Must be set BEFORE EventLoop::build() / window creation for separate taskbar pinning.
            set_process_app_user_model_id(&aumid);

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
            rt.shutdown_timeout(Duration::from_millis(250));
            viewer_res
        }
        Commands::Tray { .. }
        | Commands::InstallAutostart { .. }
        | Commands::UninstallAutostart
        | Commands::AutostartStatus => unreachable!("handled prior to runtime creation"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_restart_args_and_legacy_order_both_parse() {
        let opts = ClientTrayOptions {
            config_path: PathBuf::from(r"C:\Users\jtill\AppData\Roaming\window-control\client.toml"),
            cli_host: Some("jorncomputer:7842".into()),
            cli_token: Some("tok".into()),
            cli_fingerprint: Some("aa:bb".into()),
            cli_insecure: true,
            wait_for_restart: true,
            headless: true,
        };
        let mut argv = vec!["window-controlw.exe".to_string()];
        argv.extend(build_tray_restart_args(&opts));

        let parsed = Cli::try_parse_from(&argv).expect("parse new tray restart args");
        assert_eq!(parsed.config, Some(opts.config_path.clone()));
        assert_eq!(parsed.host.as_deref(), Some("jorncomputer:7842"));
        assert_eq!(parsed.token.as_deref(), Some("tok"));
        assert_eq!(parsed.fingerprint.as_deref(), Some("aa:bb"));
        assert!(parsed.insecure);
        assert!(matches!(
            parsed.command,
            Commands::Tray {
                wait_for_restart: true,
                ..
            }
        ));

        // Legacy v0.4.0/v0.4.1 restart arg order must also succeed when upgrading into v0.4.2.
        let legacy = Cli::try_parse_from([
            "window-controlw.exe",
            "tray",
            "--wait-for-restart",
            "--config",
            r"C:\Users\jtill\AppData\Roaming\window-control\client.toml",
        ])
        .expect("parse legacy v0.4.0/v0.4.1 tray restart args");
        assert_eq!(legacy.config, Some(opts.config_path));
        assert!(matches!(
            legacy.command,
            Commands::Tray {
                wait_for_restart: true,
                ..
            }
        ));
    }

    #[test]
    fn subcommands_with_host_token_fingerprint_flags_do_not_collide() {
        let pair = Cli::try_parse_from([
            "window-control",
            "pair",
            "--host",
            "jorncomputer:7842",
            "--token",
            "abc",
            "--fingerprint",
            "11:22",
        ])
        .expect("parse pair");
        assert!(matches!(pair.command, Commands::Pair { .. }));

        let upd = Cli::try_parse_from(["window-control", "update", "--host", "--check"])
            .expect("parse update --host --check");
        assert!(matches!(
            upd.command,
            Commands::Update {
                check: true,
                remote_host: true,
                ..
            }
        ));

        let close_app = Cli::try_parse_from(["window-control", "close", "aurora"])
            .expect("parse close app");
        assert!(matches!(
            close_app.command,
            Commands::Close {
                ref target,
                hwnd: false,
                force: false,
            } if target == "aurora"
        ));

        let close_win =
            Cli::try_parse_from(["window-control", "close", "0x1a2b", "--hwnd", "--force"])
                .expect("parse close window force");
        assert!(matches!(
            close_win.command,
            Commands::Close {
                ref target,
                hwnd: true,
                force: true,
            } if target == "0x1a2b"
        ));
    }
}
