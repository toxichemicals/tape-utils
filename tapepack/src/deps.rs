use crate::config::BuildConfig;
use crate::util::shell_quote;
use std::io::Write;
use std::process::{Command, Stdio};

/// Builds a POSIX shell script that verifies the dependencies from build.me.
///
/// - pacman deps are checked only if `pacman` exists on the host
/// - apt deps are checked only if `dpkg-query` exists on the host
/// - commands are always checked
///
/// The script prints one line per missing dependency and exits 1 if any are missing.
/// The same script runs locally (`sh -c`) or remotely (`ssh host bash -s`).
pub fn check_script(cfg: &BuildConfig) -> String {
    let mut s = String::from("missing=0\n");

    if !cfg.dep_pacman.is_empty() {
        let list: Vec<String> = cfg.dep_pacman.iter().map(|p| shell_quote(p)).collect();
        s.push_str("if command -v pacman >/dev/null 2>&1; then\n");
        s.push_str(&format!("  for p in {}; do\n", list.join(" ")));
        s.push_str("    pacman -Qi \"$p\" >/dev/null 2>&1 || { echo \"  missing pacman package: $p\"; missing=1; }\n");
        s.push_str("  done\nfi\n");
    }

    if !cfg.dep_apt.is_empty() {
        let list: Vec<String> = cfg.dep_apt.iter().map(|p| shell_quote(p)).collect();
        s.push_str("if command -v dpkg-query >/dev/null 2>&1; then\n");
        s.push_str(&format!("  for p in {}; do\n", list.join(" ")));
        s.push_str("    dpkg-query -W -f='${Status}' \"$p\" 2>/dev/null | grep -q 'install ok installed' || { echo \"  missing apt package: $p\"; missing=1; }\n");
        s.push_str("  done\nfi\n");
    }

    if !cfg.dep_commands.is_empty() {
        let list: Vec<String> = cfg.dep_commands.iter().map(|p| shell_quote(p)).collect();
        s.push_str(&format!("for c in {}; do\n", list.join(" ")));
        s.push_str("  command -v \"$c\" >/dev/null 2>&1 || { echo \"  missing command: $c\"; missing=1; }\ndone\n");
    }

    s.push_str("exit $missing\n");
    s
}

pub fn has_deps(cfg: &BuildConfig) -> bool {
    !(cfg.dep_apt.is_empty() && cfg.dep_pacman.is_empty() && cfg.dep_commands.is_empty())
}

/// Runs the dependency check locally or on a remote host. Returns Err with a message if deps are missing.
pub fn verify(cfg: &BuildConfig, remote: Option<(&str, Option<&str>)>) -> Result<(), String> {
    if !has_deps(cfg) {
        return Ok(());
    }
    let script = check_script(cfg);

    let status = match remote {
        None => Command::new("sh").arg("-c").arg(&script).status(),
        Some((host, port)) => {
            let mut cmd = Command::new("ssh");
            if let Some(p) = port {
                cmd.arg("-p").arg(p);
            }
            cmd.arg(host).arg("bash").arg("-s").stdin(Stdio::piped());
            let mut child = cmd.spawn().map_err(|e| format!("failed to run ssh: {}", e))?;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .map_err(|e| format!("failed to send dependency check: {}", e))?;
            child.wait()
        }
    }
    .map_err(|e| format!("failed to run dependency check: {}", e))?;

    if status.success() {
        Ok(())
    } else {
        Err("Missing build dependencies (see above). Install them or pass --skip-deps.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_detects_missing_command() {
        let cfg = BuildConfig::parse_str("dep-on-command=definitely-not-a-real-cmd-xyz sh\n");
        let out = Command::new("sh").arg("-c").arg(check_script(&cfg)).output().unwrap();
        assert!(!out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("definitely-not-a-real-cmd-xyz"));
        assert!(!text.contains("missing command: sh"));
    }

    #[test]
    fn script_passes_when_present() {
        let cfg = BuildConfig::parse_str("dep-on-command=sh\n");
        let st = Command::new("sh").arg("-c").arg(check_script(&cfg)).status().unwrap();
        assert!(st.success());
    }
}
