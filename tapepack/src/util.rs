use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Run a command string through `sh -c`, inheriting stdio.
pub fn run_cmd(cmd: &str) -> Result<(), String> {
    println!("  -> Running: {}", cmd);
    let status = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("failed to spawn command: {}", e))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "Command failed with exit status {}",
            status.code().unwrap_or(-1)
        ))
    }
}

/// Recursively collect regular files (symlinks are skipped).
pub fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(md) = fs::symlink_metadata(&path) else { continue };
        if md.file_type().is_symlink() {
            continue;
        }
        if md.is_dir() {
            walk_files(&path, out);
        } else if md.is_file() {
            out.push(path);
        }
    }
}
