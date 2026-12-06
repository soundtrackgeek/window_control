use crate::messages::{
    APP_VERSION, GIT_COMMIT, GIT_FULL_COMMIT, UpdateResult, UpdateStatus,
};
use anyhow::{Context, Result, anyhow, bail};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

pub const DEFAULT_GIT_REPO_URL: &str = "https://github.com/soundtrackgeek/window_control.git";
pub const DEFAULT_GIT_BRANCH: &str = "master";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

#[derive(Clone, Copy, Debug)]
pub struct UpdateTarget {
    pub package: &'static str,
    pub binaries: &'static [&'static str],
}

pub const HOST_UPDATE_TARGET: UpdateTarget = UpdateTarget {
    package: "window-control-host",
    binaries: &["window-control-host.exe", "window-control-hostw.exe"],
};

pub const CLIENT_UPDATE_TARGET: UpdateTarget = UpdateTarget {
    package: "window-control-client",
    binaries: &["window-control.exe", "window-controlw.exe"],
};

/// Construct a `Command` that never pops up a console window on Windows.
pub fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn is_valid_sha(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.len() >= 7 && trimmed.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn find_git_exe() -> PathBuf {
    if let Some(found) = find_in_path("git.exe") {
        return found;
    }
    for candidate in [
        r"C:\Program Files\Git\cmd\git.exe",
        r"C:\Program Files\Git\bin\git.exe",
        r"C:\Program Files (x86)\Git\cmd\git.exe",
    ] {
        let p = Path::new(candidate);
        if p.is_file() {
            return p.to_path_buf();
        }
    }
    PathBuf::from("git")
}

pub fn find_cargo_exe() -> PathBuf {
    if let Some(found) = find_in_path("cargo.exe") {
        return found;
    }
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME") {
        let p = PathBuf::from(cargo_home).join("bin").join("cargo.exe");
        if p.is_file() {
            return p;
        }
    }
    if let Some(home) = dirs::home_dir() {
        let p = home.join(".cargo").join("bin").join("cargo.exe");
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("cargo")
}

fn find_in_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn cargo_command(cargo_exe: &Path) -> Command {
    let mut cmd = hidden_command(cargo_exe);
    if let Some(bin_dir) = cargo_exe.parent()
        && !bin_dir.as_os_str().is_empty()
    {
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin_dir.to_path_buf()];
        paths.extend(std::env::split_paths(&existing));
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
    }
    cmd
}

pub fn default_fallback_repo_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("window-control")
        .join("repo")
}

pub fn is_git_cargo_repo(dir: &Path) -> bool {
    dir.join(".git").exists() && dir.join("Cargo.toml").is_file()
}

pub fn detect_repo_dir(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(cfg_dir) = configured
        && is_git_cargo_repo(cfg_dir)
    {
        return Some(cfg_dir.to_path_buf());
    }

    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors() {
            if is_git_cargo_repo(ancestor) {
                return Some(ancestor.to_path_buf());
            }
        }
    }

    let fallback = default_fallback_repo_dir();
    if is_git_cargo_repo(&fallback) {
        return Some(fallback);
    }

    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors() {
            if is_git_cargo_repo(ancestor) {
                return Some(ancestor.to_path_buf());
            }
        }
    }

    None
}

pub fn ensure_repo_dir(
    configured: Option<&Path>,
    repo_url: &str,
    branch: &str,
    allow_clone: bool,
) -> Result<PathBuf> {
    if let Some(found) = detect_repo_dir(configured) {
        return Ok(found);
    }
    if !allow_clone {
        bail!(
            "window_control Git repository not found; set `repo_dir` in config or pass `--repo` / `--clone`"
        );
    }

    let target = configured
        .map(Path::to_path_buf)
        .unwrap_or_else(default_fallback_repo_dir);
    if target.exists() && !is_git_cargo_repo(&target) {
        bail!(
            "clone destination {} already exists and is not a window_control repo",
            target.display()
        );
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create repo parent directory {}", parent.display()))?;
    }

    let git = find_git_exe();
    info!(url = %repo_url, branch = %branch, dest = %target.display(), "cloning window_control repository");
    let output = hidden_command(&git)
        .args(["clone", "--branch", branch, repo_url])
        .arg(&target)
        .output()
        .with_context(|| format!("run {} clone", git.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git clone failed: {}", stderr.trim());
    }

    if !is_git_cargo_repo(&target) {
        bail!("cloned repository at {} missing Cargo.toml", target.display());
    }
    Ok(target)
}

fn run_git_capture(repo_dir: &Path, args: &[&str]) -> Result<String> {
    let git = find_git_exe();
    let output = hidden_command(&git)
        .args(args)
        .current_dir(repo_dir)
        .output()
        .with_context(|| format!("run git {:?} in {}", args, repo_dir.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let msg = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!("git {:?} failed: {msg}", args);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn run_git_ok(repo_dir: &Path, args: &[&str]) -> bool {
    let git = find_git_exe();
    hidden_command(&git)
        .args(args)
        .current_dir(repo_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn check_git_update(repo_dir: &Path, branch: &str) -> Result<UpdateStatus> {
    if !is_git_cargo_repo(repo_dir) {
        bail!("not a Git + Cargo repository: {}", repo_dir.display());
    }

    run_git_capture(repo_dir, &["fetch", "origin", branch, "--quiet"])?;
    let local_head = run_git_capture(repo_dir, &["rev-parse", "HEAD"])?;
    let remote_ref = format!("origin/{branch}");
    let remote_head = run_git_capture(repo_dir, &["rev-parse", &remote_ref])?;
    let porcelain = run_git_capture(repo_dir, &["status", "--porcelain", "--untracked-files=no"])?;
    let dirty_worktree = !porcelain.trim().is_empty();

    let built_obj = format!("{GIT_FULL_COMMIT}^{{commit}}");
    let base_commit = if is_valid_sha(GIT_FULL_COMMIT)
        && run_git_ok(repo_dir, &["cat-file", "-e", &built_obj])
    {
        GIT_FULL_COMMIT.to_string()
    } else {
        local_head.clone()
    };

    let range = format!("{base_commit}..{remote_ref}");
    let behind_str = run_git_capture(repo_dir, &["rev-list", "--count", &range])
        .unwrap_or_else(|_| "0".into());
    let commits_behind = behind_str.trim().parse::<u32>().unwrap_or(0);

    let recent_commits = if commits_behind > 0 {
        run_git_capture(repo_dir, &["log", "--oneline", "-n", "5", &range])
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    } else {
        Vec::new()
    };

    let update_available =
        commits_behind > 0 || (is_valid_sha(GIT_FULL_COMMIT) && GIT_FULL_COMMIT != remote_head);

    Ok(UpdateStatus {
        current_version: APP_VERSION.to_string(),
        current_commit: GIT_COMMIT.to_string(),
        local_head,
        remote_head,
        branch: branch.to_string(),
        commits_behind,
        update_available,
        dirty_worktree,
        repo_dir: repo_dir.display().to_string(),
        recent_commits,
    })
}

pub fn build_old_backup_path(exe_path: &Path, pid: u32, ts_millis: u128) -> PathBuf {
    let name = exe_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "binary.exe".into());
    exe_path.with_file_name(format!("{name}.old.{pid}.{ts_millis}"))
}

pub fn cleanup_old_binaries() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    cleanup_old_binaries_in_dir(dir);
}

pub fn cleanup_old_binaries_in_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("window-control") && lower.contains(".exe.old") {
            let _ = fs::remove_file(&path);
        }
    }
}

fn normalized_dir_key(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = resolved.to_string_lossy();
    let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
    trimmed.replace('/', "\\").to_ascii_lowercase()
}

pub fn apply_git_update(
    repo_dir: &Path,
    branch: &str,
    target: &UpdateTarget,
    current_exe: &Path,
    force: bool,
) -> Result<UpdateResult> {
    let status = check_git_update(repo_dir, branch)?;
    if status.dirty_worktree {
        bail!(
            "repository {} has uncommitted tracked changes; commit or stash them before updating",
            repo_dir.display()
        );
    }

    let remote_short: String = status.remote_head.chars().take(8).collect();
    if !status.update_available && !force {
        return Ok(UpdateResult {
            updated: false,
            restarting: false,
            previous_commit: GIT_COMMIT.to_string(),
            new_commit: remote_short,
            message: format!("Already up to date at {GIT_COMMIT}."),
        });
    }

    if status.local_head != status.remote_head {
        info!(branch = %branch, to = %remote_short, "fast-forwarding repository from origin");
        run_git_capture(repo_dir, &["pull", "--ff-only", "origin", branch])?;
    }

    let install_dir = current_exe
        .parent()
        .ok_or_else(|| anyhow!("current_exe has no parent directory"))?;
    let release_dir = repo_dir.join("target").join("release");
    let in_place = normalized_dir_key(install_dir) == normalized_dir_key(&release_dir);
    let pid = std::process::id();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    let cargo = find_cargo_exe();
    if in_place {
        let mut renamed: Vec<(PathBuf, PathBuf)> = Vec::new();
        for bin in target.binaries {
            let orig = install_dir.join(bin);
            if orig.is_file() {
                let backup = build_old_backup_path(&orig, pid, ts);
                fs::rename(&orig, &backup).with_context(|| {
                    rollback_renames(&renamed);
                    format!("stage old binary {} -> {}", orig.display(), backup.display())
                })?;
                debug!(orig = %orig.display(), backup = %backup.display(), "moved running/existing binary aside");
                renamed.push((orig, backup));
            }
        }

        if let Err(err) = run_cargo_build(&cargo, repo_dir, target.package) {
            rollback_renames(&renamed);
            return Err(err);
        }

        for bin in target.binaries {
            let built = release_dir.join(bin);
            if !built.is_file() {
                rollback_renames(&renamed);
                bail!("expected built binary missing at {}", built.display());
            }
        }
    } else {
        run_cargo_build(&cargo, repo_dir, target.package)?;
        for bin in target.binaries {
            let built = release_dir.join(bin);
            if !built.is_file() {
                bail!("expected built binary missing at {}", built.display());
            }
        }

        let mut renamed: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut copied: Vec<PathBuf> = Vec::new();
        for bin in target.binaries {
            let src = release_dir.join(bin);
            let dest = install_dir.join(bin);
            if dest.is_file() {
                let backup = build_old_backup_path(&dest, pid, ts);
                if let Err(err) = fs::rename(&dest, &backup) {
                    cleanup_copied(&copied);
                    rollback_renames(&renamed);
                    return Err(err).with_context(|| {
                        format!("backup existing {} -> {}", dest.display(), backup.display())
                    });
                }
                renamed.push((dest.clone(), backup));
            }
            if let Err(err) = fs::copy(&src, &dest) {
                cleanup_copied(&copied);
                rollback_renames(&renamed);
                return Err(err).with_context(|| {
                    format!("copy built {} -> {}", src.display(), dest.display())
                });
            }
            copied.push(dest);
        }
    }

    let summary = if force && !status.update_available {
        format!("Rebuilt {} at {remote_short}.", target.package)
    } else {
        format!(
            "Updated {} from {GIT_COMMIT} to {remote_short} ({} commit(s)).",
            target.package, status.commits_behind
        )
    };

    Ok(UpdateResult {
        updated: true,
        restarting: false,
        previous_commit: GIT_COMMIT.to_string(),
        new_commit: remote_short,
        message: summary,
    })
}

fn run_cargo_build(cargo: &Path, repo_dir: &Path, package: &str) -> Result<()> {
    info!(package, repo = %repo_dir.display(), "building release binaries with cargo");
    let output = cargo_command(cargo)
        .args(["build", "--release", "-p", package])
        .current_dir(repo_dir)
        .output()
        .with_context(|| format!("run {} build --release -p {package}", cargo.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(25).collect();
        let tail_joined = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        bail!("cargo build --release -p {package} failed:\n{tail_joined}");
    }
    Ok(())
}

fn rollback_renames(renamed: &[(PathBuf, PathBuf)]) {
    for (orig, backup) in renamed.iter().rev() {
        if backup.is_file() {
            if orig.is_file() {
                let _ = fs::remove_file(orig);
            }
            if let Err(err) = fs::rename(backup, orig) {
                warn!(
                    ?err,
                    backup = %backup.display(),
                    orig = %orig.display(),
                    "failed to restore binary during rollback"
                );
            }
        }
    }
}

fn cleanup_copied(copied: &[PathBuf]) {
    for p in copied {
        let _ = fs::remove_file(p);
    }
}

pub fn spawn_restarted_exe(exe_path: &Path, args: &[String], hidden: bool) -> Result<()> {
    let mut cmd = Command::new(exe_path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(parent) = exe_path.parent() {
        cmd.current_dir(parent);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let flags = if hidden {
            CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        } else {
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        };
        cmd.creation_flags(flags);
    }
    cmd.spawn()
        .with_context(|| format!("relaunch {}", exe_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_sha_checks() {
        assert!(is_valid_sha("abc1234"));
        assert!(is_valid_sha("0123456789abcdefABCDEF"));
        assert!(!is_valid_sha("unknown"));
        assert!(!is_valid_sha("abc12"));
        assert!(!is_valid_sha(""));
    }

    #[test]
    fn detect_repo_dir_finds_workspace_or_configured() {
        let tmp = std::env::temp_dir().join(format!("wc_repo_detect_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".git")).expect("create .git");
        fs::write(tmp.join("Cargo.toml"), "[workspace]\n").expect("write Cargo.toml");

        let detected = detect_repo_dir(Some(&tmp)).expect("detect configured repo");
        assert_eq!(detected, tmp);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn backup_path_and_cleanup_removes_only_old_binaries() {
        let dir = std::env::temp_dir().join(format!("wc_old_cleanup_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let exe = dir.join("window-control-host.exe");
        let old1 = build_old_backup_path(&exe, 42, 123456);
        let old2 = dir.join("window-controlw.exe.old.99.55");
        let keep_exe = dir.join("window-control-host.exe");
        let keep_other = dir.join("notes.exe.old.1.2");

        fs::write(&old1, b"old1").expect("write old1");
        fs::write(&old2, b"old2").expect("write old2");
        fs::write(&keep_exe, b"live").expect("write live");
        fs::write(&keep_other, b"other").expect("write other");

        assert!(old1.file_name().unwrap().to_string_lossy().contains(".exe.old.42.123456"));
        cleanup_old_binaries_in_dir(&dir);

        assert!(!old1.exists());
        assert!(!old2.exists());
        assert!(keep_exe.exists());
        assert!(keep_other.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
