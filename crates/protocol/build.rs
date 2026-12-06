use std::path::Path;
use std::process::Command;

fn main() {
    let git_dir = Path::new("../../.git");
    if git_dir.is_dir() {
        let head_path = git_dir.join("HEAD");
        if head_path.is_file() {
            println!("cargo:rerun-if-changed={}", head_path.display());
            if let Ok(head_contents) = std::fs::read_to_string(&head_path) {
                let trimmed = head_contents.trim();
                if let Some(rel_ref) = trimmed.strip_prefix("ref:") {
                    let ref_path = git_dir.join(rel_ref.trim());
                    println!("cargo:rerun-if-changed={}", ref_path.display());
                }
            }
        }
    }

    let short = run_git(&["rev-parse", "--short=8", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let full = run_git(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=WC_GIT_COMMIT={short}");
    println!("cargo:rustc-env=WC_GIT_FULL_COMMIT={full}");
}

fn run_git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}
