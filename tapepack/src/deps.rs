use crate::config::BuildConfig;
use crate::util::shell_quote;
use std::io::{BufRead, IsTerminal, Write};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InstallMode {
    /// Ask on a terminal before installing missing packages (default).
    Ask,
    /// Install without asking (`--yes`).
    Yes,
    /// Never install, just report (`--no-install`).
    No,
}

#[derive(Default, Debug)]
pub struct Missing {
    pub apt: Vec<String>,
    pub pacman: Vec<String>,
    pub cmds: Vec<String>,
}

impl Missing {
    fn is_empty(&self) -> bool {
        self.apt.is_empty() && self.pacman.is_empty() && self.cmds.is_empty()
    }
    fn has_pkgs(&self) -> bool {
        !self.apt.is_empty() || !self.pacman.is_empty()
    }
}

/// Builds a POSIX shell script that verifies the dependencies from build.me.
///
/// - pacman deps are checked only if `pacman` exists on the host
/// - apt deps are checked only if `dpkg-query` exists on the host
/// - commands are always checked
///
/// It prints one `missing:<kind>:<name>` line per missing dependency and exits 1 if any are missing.
/// The same script runs locally (`sh -c`) or remotely (`ssh host bash -s`).
pub fn check_script(cfg: &BuildConfig) -> String {
    let mut s = String::from("missing=0\n");

    if !cfg.dep_pacman.is_empty() {
        let list: Vec<String> = cfg.dep_pacman.iter().map(|p| shell_quote(p)).collect();
        s.push_str("if command -v pacman >/dev/null 2>&1; then\n");
        s.push_str(&format!("  for p in {}; do\n", list.join(" ")));
        s.push_str("    pacman -Qi \"$p\" >/dev/null 2>&1 || { echo \"missing:pacman:$p\"; missing=1; }\n");
        s.push_str("  done\nfi\n");
    }

    if !cfg.dep_apt.is_empty() {
        let list: Vec<String> = cfg.dep_apt.iter().map(|p| shell_quote(p)).collect();
        s.push_str("if command -v dpkg-query >/dev/null 2>&1; then\n");
        s.push_str(&format!("  for p in {}; do\n", list.join(" ")));
        s.push_str("    dpkg-query -W -f='${Status}' \"$p\" 2>/dev/null | grep -q 'install ok installed' || { echo \"missing:apt:$p\"; missing=1; }\n");
        s.push_str("  done\nfi\n");
    }

    if !cfg.dep_commands.is_empty() {
        let list: Vec<String> = cfg.dep_commands.iter().map(|p| shell_quote(p)).collect();
        s.push_str(&format!("for c in {}; do\n", list.join(" ")));
        s.push_str("  command -v \"$c\" >/dev/null 2>&1 || { echo \"missing:cmd:$c\"; missing=1; }\ndone\n");
    }

    s.push_str("exit $missing\n");
    s
}

pub fn has_deps(cfg: &BuildConfig) -> bool {
    !(cfg.dep_apt.is_empty() && cfg.dep_pacman.is_empty() && cfg.dep_commands.is_empty())
}

fn parse_missing(stdout: &str) -> Missing {
    let mut m = Missing::default();
    for line in stdout.lines() {
        let mut parts = line.trim().splitn(3, ':');
        if parts.next() != Some("missing") {
            continue;
        }
        let (Some(kind), Some(name)) = (parts.next(), parts.next()) else { continue };
        match kind {
            "apt" => m.apt.push(name.to_string()),
            "pacman" => m.pacman.push(name.to_string()),
            "cmd" => m.cmds.push(name.to_string()),
            _ => {}
        }
    }
    m
}

type Remote<'a> = Option<(&'a str, Option<&'a str>)>;

fn ssh_cmd(host: &str, port: Option<&str>, tty: bool) -> Command {
    let mut cmd = Command::new("ssh");
    if tty {
        cmd.arg("-t");
    }
    // same options as the session code, so one login (e.g. a typed password) is shared
    cmd.args(crate::session::ssh_base_args(port, false));
    cmd.arg("--").arg(host);
    cmd
}

/// Runs the check script and returns what is missing.
fn check(cfg: &BuildConfig, remote: Remote) -> Result<Missing, String> {
    let script = check_script(cfg);
    let out = match remote {
        None => Command::new("sh")
            .arg("-c")
            .arg(&script)
            .stderr(Stdio::inherit())
            .output()
            .map_err(|e| format!("failed to run dependency check: {}", e))?,
        Some((host, port)) => {
            let mut child = ssh_cmd(host, port, false)
                .arg("bash")
                .arg("-s")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| format!("failed to run ssh: {}", e))?;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(script.as_bytes())
                .map_err(|e| format!("failed to send dependency check: {}", e))?;
            child
                .wait_with_output()
                .map_err(|e| format!("dependency check failed: {}", e))?
        }
    };
    // ssh itself failing (connection/auth) exits 255; the script only ever exits 0 or 1
    if out.status.code() == Some(255) {
        return Err("could not reach the build host over ssh".into());
    }
    Ok(parse_missing(&String::from_utf8_lossy(&out.stdout)))
}

fn report(m: &Missing) {
    for p in &m.apt {
        println!("  missing apt package: {}", p);
    }
    for p in &m.pacman {
        println!("  missing pacman package: {}", p);
    }
    for c in &m.cmds {
        println!("  missing command: {}", c);
    }
}

fn install_script(m: &Missing) -> String {
    let mut steps: Vec<String> = vec![];
    if !m.apt.is_empty() {
        let pk: Vec<String> = m.apt.iter().map(|p| shell_quote(p)).collect();
        let pk = pk.join(" ");
        steps.push(format!(
            "{{ $S apt-get install -y {pk} || {{ $S apt-get update && $S apt-get install -y {pk}; }}; }}",
            pk = pk
        ));
    }
    if !m.pacman.is_empty() {
        let pk: Vec<String> = m.pacman.iter().map(|p| shell_quote(p)).collect();
        steps.push(format!("$S pacman -S --needed --noconfirm {}", pk.join(" ")));
    }
    format!(
        "if [ \"$(id -u)\" = 0 ]; then S=''; else S=sudo; fi; {}",
        steps.join(" && ")
    )
}

fn run_install(m: &Missing, remote: Remote) -> Result<(), String> {
    let script = install_script(m);
    let status = match remote {
        None => Command::new("sh").arg("-c").arg(&script).status(),
        // -t so sudo can ask for a password on the builder
        Some((host, port)) => ssh_cmd(host, port, true)
            .arg("sh")
            .arg("-c")
            .arg(shell_quote(&script))
            .status(),
    }
    .map_err(|e| format!("failed to run installer: {}", e))?;
    if status.success() {
        Ok(())
    } else {
        Err("installing the missing packages failed".into())
    }
}

fn ask(prompt: &str) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("{} [Y/n] ", prompt);
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_lowercase().as_str(), "" | "y" | "yes")
}

/// Checks the dependencies locally or on the remote build host. If apt/pacman packages are missing,
/// offers to install them (or installs them with `InstallMode::Yes`), then re-checks.
pub fn verify(cfg: &BuildConfig, remote: Remote, mode: InstallMode) -> Result<(), String> {
    if !has_deps(cfg) {
        return Ok(());
    }
    let mut m = check(cfg, remote)?;
    if m.is_empty() {
        return Ok(());
    }
    report(&m);

    if m.has_pkgs() && mode != InstallMode::No {
        let target = remote.map(|(h, _)| h).unwrap_or("this machine");
        let go = mode == InstallMode::Yes
            || ask(&format!("==> Install the missing packages on {} now (uses sudo)?", target));
        if go {
            println!("==> Installing missing packages on {}...", target);
            run_install(&m, remote)?;
            m = check(cfg, remote)?;
            if m.is_empty() {
                println!("==> All build dependencies are now installed.");
                return Ok(());
            }
            println!("==> Still missing after install:");
            report(&m);
        }
    }

    if !m.cmds.is_empty() {
        Err("Missing build dependencies. Commands can't be installed directly: add the package that provides them to dep-on-pkg-apt / dep-on-pkg-pacman so tapepack can install it, or install it yourself. (--skip-deps bypasses this check.)".into())
    } else {
        Err("Missing build dependencies. Install them, re-run with --yes to auto-install, or pass --skip-deps.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_check(cfg: &BuildConfig) -> (bool, Missing) {
        let out = Command::new("sh").arg("-c").arg(check_script(cfg)).output().unwrap();
        (out.status.success(), parse_missing(&String::from_utf8_lossy(&out.stdout)))
    }

    #[test]
    fn script_detects_missing_command() {
        let cfg = BuildConfig::parse_str("dep-on-command=definitely-not-a-real-cmd-xyz sh\n");
        let (ok, m) = run_check(&cfg);
        assert!(!ok);
        assert_eq!(m.cmds, vec!["definitely-not-a-real-cmd-xyz"]);
    }

    #[test]
    fn script_passes_when_present() {
        let cfg = BuildConfig::parse_str("dep-on-command=sh\n");
        assert!(run_check(&cfg).0);
    }

    #[test]
    fn parses_all_kinds() {
        let m = parse_missing("missing:apt:foo\nmissing:pacman:bar\nmissing:cmd:baz\nnoise\n");
        assert_eq!((m.apt.len(), m.pacman.len(), m.cmds.len()), (1, 1, 1));
    }

    #[test]
    fn install_script_shape() {
        let m = Missing { apt: vec!["a".into(), "b".into()], pacman: vec!["c".into()], cmds: vec![] };
        let s = install_script(&m);
        assert!(s.contains("apt-get install -y 'a' 'b'"));
        assert!(s.contains("pacman -S --needed --noconfirm 'c'"));
    }
}
