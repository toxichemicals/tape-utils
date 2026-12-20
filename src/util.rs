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

/// Run a program with explicit arguments (no shell), inheriting stdio.
pub fn run_args(prog: &str, args: &[String]) -> Result<(), String> {
    let shown: Vec<String> = args
        .iter()
        .map(|a| if a.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@,+~".contains(c)) { a.clone() } else { shell_quote(a) })
        .collect();
    println!("  -> Running: {} {}", prog, shown.join(" "));
    let status = Command::new(prog)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| format!("failed to spawn {}: {}", prog, e))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{} failed with exit status {}", prog, status.code().unwrap_or(-1)))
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
