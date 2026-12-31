//! Detachable remote build sessions for `tapepack --deploy`.
//!
//! A deploy build runs on the build host as a detached session (`setsid nohup`), logging into
//! `~/temp/tapepkg/sessions/<id>/` on that host:
//!
//! ```text
//! meta       id=, pkg=, started=, workdir=
//! status     running | success | failed <rc> | cancelled   (written last, atomically)
//! pid        pid (= process group) of the runner
//! log        everything the build printed
//! runner.sh  the script that ran the build
//! artifacts/ the produced <pkg>.tar.zst
//! ```
//!
//! The local side (TUI or plain output) is only a viewer: it streams `log` over one ssh
//! connection and can disappear at any time without affecting the build. Re-attaching replays
//! the log from the host and can download the artifacts.

use crate::util::shell_quote;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread;

use crate::bundle::{REMOTE_BUNDLE_SCRIPT, REMOTE_PACK_SCRIPT};

/// Replay at most this many trailing bytes of the log when attaching (unless `--full-log`).
pub const REPLAY_BYTES: u64 = 512 * 1024;

const RUNNER_DELIM: &str = "TAPEPACK_RUNNER_EOF";

// ---------------------------------------------------------------------------------------------
// Remote host handle
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Remote {
    pub host: String,
    pub port: Option<String>,
    /// Never prompt (used while a TUI owns the terminal).
    batch: bool,
}

pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn mux_dir() -> Option<PathBuf> {
    if env::var_os("TAPEPACK_NO_MUX").is_some() {
        return None;
    }
    let base = match env::var_os("XDG_RUNTIME_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d).join("tapepack"),
        _ => PathBuf::from(env::var_os("HOME")?).join(".cache").join("tapepack"),
    };
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&base).ok()?;
    Some(base)
}

/// ssh options shared by every ssh/rsync call: keepalives, compression and connection sharing
/// (so a password typed once is reused by the TUI's background streams).
pub fn ssh_base_args(port: Option<&str>, batch: bool) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    if let Some(p) = port {
        v.push("-p".into());
        v.push(p.into());
    }
    for o in ["ServerAliveInterval=15", "ServerAliveCountMax=3", "Compression=yes"] {
        v.push("-o".into());
        v.push(o.into());
    }
    if let Some(dir) = mux_dir() {
        for o in [
            "ControlMaster=auto".to_string(),
            format!("ControlPath={}/cm-%C", dir.display()),
            "ControlPersist=60".to_string(),
        ] {
            v.push("-o".into());
            v.push(o);
        }
    }
    if batch {
        v.push("-o".into());
        v.push("BatchMode=yes".into());
    }
    v
}

impl Remote {
    pub fn new(host: &str, port: Option<&str>) -> Result<Remote, String> {
        if host.is_empty() || host.starts_with('-') || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!("invalid host '{}'", host));
        }
        if let Some(p) = port {
            if p.parse::<u16>().is_err() {
                return Err(format!("invalid port '{}'", p));
            }
        }
        Ok(Remote { host: host.to_string(), port: port.map(|p| p.to_string()), batch: false })
    }

    /// Same host, but ssh will never ask anything (TUI / background use).
    pub fn batch(&self) -> Remote {
        Remote { batch: true, ..self.clone() }
    }

    fn args(&self) -> Vec<String> {
        ssh_base_args(self.port.as_deref(), self.batch)
    }

    /// `-e` value for rsync.
    pub fn rsh(&self) -> String {
        let mut parts = vec!["ssh".to_string()];
        for a in self.args() {
            if a.chars().any(|c| c.is_whitespace() || c == '\'' || c == '"') {
                parts.push(format!("\"{}\"", a.replace('\\', "\\\\").replace('"', "\\\"")));
            } else {
                parts.push(a);
            }
        }
        parts.join(" ")
    }

    pub fn ssh_cmd(&self) -> Command {
        let mut c = Command::new("ssh");
        c.args(self.args()).arg("--").arg(&self.host);
        c
    }

    /// `tapepack -d host -p port` as the user would type it.
    pub fn flags(&self) -> String {
        match &self.port {
            Some(p) => format!("-d {} -p {}", self.host, p),
            None => format!("-d {}", self.host),
        }
    }

    pub fn reattach_cmd(&self, id: &str) -> String {
        format!("tapepack {} --attach {}", self.flags(), id)
    }

    /// Pipes `script` into `sh -s` on the host and captures its output.
    pub fn run_sh(&self, script: &str) -> Result<Out, String> {
        let mut child = self
            .ssh_cmd()
            .arg("sh")
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run ssh: {}", e))?;
        let mut stdin = child.stdin.take().ok_or("ssh stdin unavailable")?;
        let data = script.to_string();
        let writer = thread::spawn(move || {
            let _ = stdin.write_all(data.as_bytes());
        });
        let out = child.wait_with_output().map_err(|e| format!("ssh failed: {}", e))?;
        let _ = writer.join();
        let o = Out {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        if o.code == 255 {
            return Err(format!("could not reach {} over ssh: {}", self.host, o.stderr.trim()));
        }
        Ok(o)
    }
}

// ---------------------------------------------------------------------------------------------
// Remote script templates
// ---------------------------------------------------------------------------------------------

/// Single-pass `@KEY@` substitution: inserted values are never re-scanned.
pub fn render(tpl: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(tpl.len() + 256);
    let mut rest = tpl;
    'outer: while let Some(pos) = rest.find('@') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        for (k, v) in vars {
            let token = format!("@{}@", k);
            if after.starts_with(&token) {
                out.push_str(v);
                rest = &after[token.len()..];
                continue 'outer;
            }
        }
        out.push('@');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

const PRELUDE: &str = r#"BASE="$HOME/temp/tapepkg"
SESS="$BASE/sessions"
tp_sleep() { sleep 0.5 2>/dev/null || sleep 1; }
# tp_state <session dir>: running | success | failed N | cancelled | lost | unknown
tp_state() {
  d="$1"
  if [ ! -f "$d/status" ]; then echo unknown; return; fi
  st=$(cat "$d/status" 2>/dev/null)
  if [ "$st" = running ]; then
    pid=$(cat "$d/pid" 2>/dev/null)
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then echo running; else echo lost; fi
  else
    echo "$st"
  fi
}
"#;

const BUSY_CHECK: &str = r#"for d in "$SESS"/*/; do
  [ -f "${d}meta" ] || continue
  grep -qxF -- "pkg=$PKG" "${d}meta" || continue
  if [ "$(tp_state "$d")" = running ]; then echo "BUSY $(basename "$d")"; exit 3; fi
done
"#;

/// `SUDO_ASKPASS` helper of a session. The build has no terminal, so `sudo -A` runs this instead:
/// it publishes the prompt in `ask` (the viewer streams that to the TUI) and waits for the answer in
/// `pw` (or `deny`). With auto-pass on (`auto`), it first tries the password the daemon keeps in memory.
const ASKPASS_SH: &str = r#"#!/bin/sh
SD=$(cd "$(dirname "$0")" && pwd)
prompt=${1:-Password:}
DAEMON="$HOME/temp/tapepkg/daemon/tapepack-daemon.py"
if [ -f "$SD/auto" ] && [ -f "$DAEMON" ] && command -v python3 >/dev/null 2>&1; then
  # sudo retries a refused password from the same process: $PPID being the one we last answered
  # means that password was wrong, so forget it and ask the user instead of looping
  if [ "$(cat "$SD/auto.last" 2>/dev/null)" = "$PPID" ]; then
    python3 "$DAEMON" pw-drop >/dev/null 2>&1
    rm -f "$SD/auto.last"
  elif pw=$(python3 "$DAEMON" pw-get 2>/dev/null) && [ -n "$pw" ]; then
    echo "$PPID" > "$SD/auto.last"
    printf '%s\n' "$pw"
    exit 0
  fi
fi
umask 077
rm -f "$SD/pw" "$SD/deny"
printf '%s %s\n' "$$" "$prompt" > "$SD/ask.tmp" && mv -f "$SD/ask.tmp" "$SD/ask"
i=0
while [ "$i" -lt 1200 ]; do
  if [ -f "$SD/pw" ]; then
    pw=$(cat "$SD/pw"); rm -f "$SD/pw" "$SD/ask"
    [ -f "$SD/auto" ] && echo "$PPID" > "$SD/auto.last"
    printf '%s\n' "$pw"
    exit 0
  fi
  if [ -f "$SD/deny" ]; then rm -f "$SD/deny" "$SD/ask"; exit 1; fi
  sleep 0.5 2>/dev/null || sleep 1
  i=$((i+1))
done
rm -f "$SD/ask"
exit 1
"#;

/// Put first in the build's PATH: a plain `sudo` in a build script then asks through the viewer.
const SUDO_SHIM: &str = r#"#!/bin/sh
for real in /usr/bin/sudo /bin/sudo /usr/local/bin/sudo; do
  [ -x "$real" ] && exec "$real" -A "$@"
done
echo "sudo: not found" >&2
exit 127
"#;

/// Runs on the build host, detached from any ssh connection.
const RUNNER_TEMPLATE: &str = r#"#!/bin/sh
# Generated by tapepack: detached remote build runner.
SD=$(cd "$(dirname "$0")" && pwd)
echo $$ > "$SD/pid"
# sudo has no terminal here: it asks through SUDO_ASKPASS and the viewer (TUI) answers. A plain
# `sudo` in the build script gets -A from the shim in $SD/bin; TAPEPACK_ASKPASS=1 tells scripts so.
mkdir -p "$SD/bin"
cat > "$SD/askpass.sh" <<'TAPEPACK_ASKPASS_EOF'
@ASKPASS@
TAPEPACK_ASKPASS_EOF
cat > "$SD/bin/sudo" <<'TAPEPACK_SHIM_EOF'
@SHIM@
TAPEPACK_SHIM_EOF
chmod 700 "$SD/askpass.sh" "$SD/bin/sudo"
export SUDO_ASKPASS="$SD/askpass.sh" TAPEPACK_ASKPASS=1 PATH="$SD/bin:$PATH"
[ -n "$TAPEPACK_NO_SETSID" ] && echo "note: setsid not found on this host; cancelling may leave build processes running."
write_status() { printf '%s\n' "$1" > "$SD/status.tmp" && mv -f "$SD/status.tmp" "$SD/status"; }
trap 'echo; echo "==> Build cancelled."; write_status cancelled; exit 143' TERM INT
fail() { echo "ERROR: $1"; write_status "failed $2"; exit "$2"; }
WD=@WD@
cd "$WD" || fail "cannot enter $WD" 1
CACHE=@CACHE@
if [ -n "$(ls -A "$CACHE" 2>/dev/null)" ]; then TAPEPACK_CACHED=1; else TAPEPACK_CACHED=0; fi
mkdir -p "$CACHE" 2>/dev/null
# files a build script drops in $TAPEPACK_ARTIFACTS come back with the package (even when the build fails)
export TAPEPACK_CACHE="$CACHE" TAPEPACK_CACHED TAPEPACK_ARTIFACTS="$SD/artifacts" TAPEPACK_DEPLOY=1
mkdir -p "$TAPEPACK_ARTIFACTS"
echo "==> [1/3] Executing remote build..."
sh -c @EXEC@ || fail "build command failed" $?
echo "==> [2/3] Auto-bundling shared library dependencies remotely..."
( @BUNDLE@
) || fail "bundling dependencies failed" $?
echo "==> [3/3] Archiving package..."
( @PACK@
) || fail "archiving failed" $?
mkdir -p "$SD/artifacts"
cp -f @PKGFILE@ "$SD/artifacts/" || fail "could not store the artifact" 1
if command -v sha256sum >/dev/null 2>&1; then ( cd "$SD/artifacts" && sha256sum -- * > "$SD/SHA256SUMS" ); fi
echo "==> Build finished: @PKGFILE_PLAIN@"
write_status success
"#;

const START_TEMPLATE: &str = r#"@PRELUDE@
PKG=@PKG@
@BUSY@
mkdir -p "$SESS" || exit 2
ID="@PKGID@-$(date -u +%Y%m%d-%H%M%S)-$$"
SD="$SESS/$ID"
mkdir -p "$SD/artifacts" || exit 2
chmod 700 "$SD"
cat > "$SD/runner.sh" <<'@DELIM@'
@RUNNER@
@DELIM@
{ echo "id=$ID"; echo "pkg=$PKG"; echo "started=$(date -u +%Y-%m-%dT%H:%M:%SZ)"; echo "workdir=@WD@"; } > "$SD/meta"
: > "$SD/log"
echo running > "$SD/status"
if command -v setsid >/dev/null 2>&1; then
  setsid nohup sh "$SD/runner.sh" > "$SD/log" 2>&1 < /dev/null &
else
  TAPEPACK_NO_SETSID=1 nohup sh "$SD/runner.sh" > "$SD/log" 2>&1 < /dev/null &
fi
i=0
while [ ! -s "$SD/pid" ] && [ "$i" -lt 20 ]; do tp_sleep; i=$((i+1)); done
echo "SESSION $ID"
"#;

/// Streams the log on stdout; control messages go to stderr (`META`, `TRUNC`, `STATE`,
/// `ARTIFACT`, `DONE`), so one ssh connection carries both without framing.
const FOLLOW_TEMPLATE: &str = r#"@PRELUDE@
SD="$SESS/@ID@"
[ -d "$SD" ] || { echo "ERROR no such session on this host" >&2; exit 4; }
while IFS= read -r l; do echo "META $l" >&2; done < "$SD/meta"
OFF=@OFF@
size=$(wc -c < "$SD/log" | tr -d ' ')
if [ "$OFF" -lt 0 ]; then
  if [ "$size" -gt @REPLAY@ ]; then OFF=$((size-@REPLAY@)); echo "TRUNC $OFF" >&2; else OFF=0; fi
fi
last=
lastask=
lastauto=x
hb=0
while :; do
  st=$(tp_state "$SD")
  size=$(wc -c < "$SD/log" | tr -d ' ')
  if [ "$size" -gt "$OFF" ]; then
    # a failed write means the viewer is gone: stop, so no follower is left behind on the host
    tail -c +$((OFF+1)) "$SD/log" | head -c $((size-OFF)) || exit 0
    OFF=$size
  fi
  if [ "$st" != "$last" ]; then echo "STATE $st" >&2 || exit 0; last="$st"; fi
  # a sudo prompt the build is waiting on ("<askpass pid> <prompt>"), and the auto-pass switch
  ask=$(cat "$SD/ask" 2>/dev/null)
  if [ "$ask" != "$lastask" ]; then
    if [ -n "$ask" ]; then echo "ASK $ask" >&2 || exit 0; else echo "ASKEND" >&2 || exit 0; fi
    lastask="$ask"
  fi
  if [ -f "$SD/auto" ]; then au=1; else au=0; fi
  if [ "$au" != "$lastauto" ]; then echo "AUTO $au" >&2 || exit 0; lastauto="$au"; fi
  case "$st" in running) ;; *) break ;; esac
  tp_sleep
  hb=$((hb+1))
  if [ "$hb" -ge 20 ]; then hb=0; echo HB >&2 || exit 0; fi
done
for f in "$SD"/artifacts/*; do
  [ -f "$f" ] && echo "ARTIFACT $(wc -c < "$f" | tr -d ' ') $(basename "$f")" >&2
done
echo DONE >&2
"#;

/// stdin = the password. It reaches the askpass helper through a 0600 file that is removed as soon as sudo has read it.
const SEND_PW_TEMPLATE: &str = r#"@PRELUDE@
SD="$SESS/@ID@"
[ -d "$SD" ] || exit 4
umask 077
cat > "$SD/pw.tmp" || exit 2
if [ "@REMEMBER@" = 1 ]; then
  DAEMON="$HOME/temp/tapepkg/daemon/tapepack-daemon.py"
  if [ -f "$DAEMON" ] && command -v python3 >/dev/null 2>&1; then
    if python3 "$DAEMON" pw-set < "$SD/pw.tmp" >/dev/null 2>&1; then : > "$SD/auto"; else echo NODAEMON; fi
  else
    echo NODAEMON
  fi
fi
mv -f "$SD/pw.tmp" "$SD/pw"
exit 0
"#;

const DENY_PW_TEMPLATE: &str = r#"@PRELUDE@
SD="$SESS/@ID@"
[ -d "$SD" ] || exit 4
: > "$SD/deny"
exit 0
"#;

const AUTO_TEMPLATE: &str = r#"@PRELUDE@
SD="$SESS/@ID@"
[ -d "$SD" ] || exit 4
DAEMON="$HOME/temp/tapepkg/daemon/tapepack-daemon.py"
if [ "@ON@" = 1 ]; then
  if [ ! -f "$DAEMON" ] || ! command -v python3 >/dev/null 2>&1; then echo NODAEMON; exit 0; fi
  : > "$SD/auto"
else
  rm -f "$SD/auto" "$SD/auto.last"
  if [ -f "$DAEMON" ] && command -v python3 >/dev/null 2>&1; then python3 "$DAEMON" pw-drop >/dev/null 2>&1; fi
fi
exit 0
"#;

const LIST_TEMPLATE: &str = r#"@PRELUDE@
for d in "$SESS"/*/; do
  [ -f "${d}meta" ] || continue
  id=$(basename "$d"); pkg=; started=
  while IFS='=' read -r k v; do
    case "$k" in pkg) pkg=$v ;; started) started=$v ;; esac
  done < "${d}meta"
  echo "SESSION|$id|$pkg|$started|$(tp_state "$d")"
done
exit 0
"#;

const CANCEL_TEMPLATE: &str = r#"@PRELUDE@
d="$SESS/@ID@"
[ -d "$d" ] || { echo NOSESSION; exit 0; }
if [ "$(tp_state "$d")" != running ]; then echo NOTRUNNING; exit 0; fi
pid=$(cat "$d/pid")
# The runner is a process-group leader (setsid), so "-pid" reaches the whole build tree.
# Spelling matters: dash rejects "kill -TERM -- -pid" and "kill -s TERM -pid"; this works everywhere.
kill -TERM "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null
i=0
while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 10 ]; do sleep 1; i=$((i+1)); done
if kill -0 "$pid" 2>/dev/null; then
  kill -KILL "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null
  printf 'cancelled\n' > "$d/status"
fi
echo OK
"#;

// ---------------------------------------------------------------------------------------------
// Session operations
// ---------------------------------------------------------------------------------------------

pub fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 160
        && !s.starts_with('.')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Package name made safe for use inside a session id.
pub fn id_prefix(pkg: &str) -> String {
    let s: String = pkg
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' })
        .collect();
    let s = s.trim_start_matches('.');
    let s: String = s.chars().take(40).collect();
    if s.is_empty() { "pkg".into() } else { s }
}

pub fn remote_workdir_rel(pkg: &str) -> String {
    format!("~/temp/tapepkg/deploy/{}", pkg)
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionInfo {
    pub id: String,
    pub pkg: String,
    pub started: String,
    pub state: String,
}

impl Remote {
    fn busy_script(pkg: &str) -> String {
        format!("{}PKG={}\n{}exit 0\n", PRELUDE, shell_quote(pkg), BUSY_CHECK)
    }

    fn busy_error(&self, out: &Out) -> Option<String> {
        if out.code == 3 {
            let id = out.stdout.lines().find_map(|l| l.strip_prefix("BUSY ")).unwrap_or("?").trim().to_string();
            return Some(format!(
                "a build of this package is already running on {} (session {}).\n  Watch it:  {}\n  Cancel it: tapepack {} --cancel {}",
                self.host, id, self.reattach_cmd(&id), self.flags(), id
            ));
        }
        None
    }

    /// Fails if a session for `pkg` is still running (its work directory is in use).
    pub fn ensure_idle(&self, pkg: &str) -> Result<(), String> {
        let out = self.run_sh(&Self::busy_script(pkg))?;
        if let Some(e) = self.busy_error(&out) {
            return Err(e);
        }
        if out.code != 0 {
            return Err(format!("remote check failed (exit {}): {}", out.code, out.stderr.trim()));
        }
        Ok(())
    }

    pub fn mkdir_workdir(&self, pkg: &str) -> Result<(), String> {
        let script = format!("mkdir -p \"$HOME/temp/tapepkg/deploy\"/{}\n", shell_quote(pkg));
        let out = self.run_sh(&script)?;
        if out.code != 0 {
            return Err(format!("could not create the remote work directory: {}", out.stderr.trim()));
        }
        Ok(())
    }

    /// Builds the runner script for a package.
    pub fn runner_script(pkg: &str, final_dir: &str, exec_command: &str) -> Result<String, String> {
        let bundle = REMOTE_BUNDLE_SCRIPT.replace("@FINAL@", final_dir);
        let pack = REMOTE_PACK_SCRIPT.replace("@FINAL@", final_dir).replace("@PKG@", pkg);
        let file = format!("{}.tar.zst", pkg);
        let wd = format!("\"$HOME/temp/tapepkg/deploy\"/{}", shell_quote(pkg));
        let cache = format!("\"$HOME/temp/tapepkg/cache\"/{}", shell_quote(pkg));
        let runner = render(
            RUNNER_TEMPLATE,
            &[
                ("WD", &wd),
                ("CACHE", &cache),
                ("EXEC", &shell_quote(exec_command)),
                ("ASKPASS", ASKPASS_SH.trim_end()),
                ("SHIM", SUDO_SHIM.trim_end()),
                ("BUNDLE", bundle.trim_end()),
                ("PACK", pack.trim_end()),
                ("PKGFILE_PLAIN", &file),
                ("PKGFILE", &shell_quote(&file)),
            ],
        );
        if runner.lines().any(|l| l == RUNNER_DELIM) {
            return Err("build script collides with the internal session delimiter".into());
        }
        Ok(runner)
    }

    pub fn start_script(pkg: &str, final_dir: &str, exec_command: &str) -> Result<String, String> {
        let runner = Self::runner_script(pkg, final_dir, exec_command)?;
        let wd = format!("$HOME/temp/tapepkg/deploy/{}", pkg.replace('"', "").replace('$', "").replace('`', "").replace('\\', ""));
        Ok(render(
            START_TEMPLATE,
            &[
                ("PRELUDE", PRELUDE),
                ("PKGID", &id_prefix(pkg)),
                ("PKG", &shell_quote(pkg)),
                ("BUSY", BUSY_CHECK),
                ("DELIM", RUNNER_DELIM),
                ("RUNNER", runner.trim_end()),
                ("WD", &wd),
            ],
        ))
    }

    /// Starts the detached build and returns its session id.
    pub fn start(&self, pkg: &str, final_dir: &str, exec_command: &str) -> Result<String, String> {
        let out = self.run_sh(&Self::start_script(pkg, final_dir, exec_command)?)?;
        if let Some(e) = self.busy_error(&out) {
            return Err(e);
        }
        out.stdout
            .lines()
            .find_map(|l| l.strip_prefix("SESSION "))
            .map(|s| s.trim().to_string())
            .filter(|s| valid_id(s))
            .ok_or_else(|| format!("could not start the remote session (exit {}): {}", out.code, out.stderr.trim()))
    }

    pub fn list(&self) -> Result<Vec<SessionInfo>, String> {
        let out = self.run_sh(&render(LIST_TEMPLATE, &[("PRELUDE", PRELUDE)]))?;
        let mut v = parse_list(&out.stdout);
        v.sort_by(|a, b| a.started.cmp(&b.started).then(a.id.cmp(&b.id)));
        Ok(v)
    }

    /// `latest` (optionally restricted to one package) or an exact id.
    pub fn resolve(&self, which: &str, pkg_hint: Option<&str>) -> Result<String, String> {
        if which != "latest" {
            if !valid_id(which) {
                return Err(format!("invalid session id '{}'", which));
            }
            return Ok(which.to_string());
        }
        let list = self.list()?;
        let pick = list.iter().rev().find(|s| pkg_hint.map_or(true, |p| s.pkg == p));
        match pick {
            Some(s) => Ok(s.id.clone()),
            None => Err(match pkg_hint {
                Some(p) => format!("no sessions of '{}' on {}; see: tapepack {} --list", p, self.host, self.flags()),
                None => format!("no sessions on {}", self.host),
            }),
        }
    }

    pub fn cancel(&self, id: &str) -> Result<String, String> {
        if !valid_id(id) {
            return Err(format!("invalid session id '{}'", id));
        }
        let out = self.run_sh(&render(CANCEL_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", id)]))?;
        match out.stdout.trim() {
            "OK" => Ok("cancel signal delivered".into()),
            "NOTRUNNING" => Ok("session is not running".into()),
            "NOSESSION" => Err(format!("no session '{}' on {}", id, self.host)),
            other => Err(format!("unexpected cancel result '{}': {}", other, out.stderr.trim())),
        }
    }

    fn pipe_script(&self, script: &str, input: &str) -> Result<Out, String> {
        let mut child = self
            .ssh_cmd()
            .arg(format!("sh -c {}", shell_quote(script)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run ssh: {}", e))?;
        let mut stdin = child.stdin.take().ok_or("ssh stdin unavailable")?;
        // the secret travels on stdin only: never in an argument list or a log
        let _ = stdin.write_all(input.as_bytes());
        drop(stdin);
        let out = child.wait_with_output().map_err(|e| format!("ssh failed: {}", e))?;
        let o = Out {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        if o.code == 255 {
            return Err(format!("could not reach {} over ssh: {}", self.host, o.stderr.trim()));
        }
        Ok(o)
    }

    /// Answers the build's pending sudo prompt. With `remember` the daemon also keeps the password
    /// in memory (never on disk) so auto-pass can answer later prompts.
    pub fn send_password(&self, id: &str, pw: &str, remember: bool) -> Result<String, String> {
        if !valid_id(id) {
            return Err(format!("invalid session id '{}'", id));
        }
        let script = render(SEND_PW_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", id), ("REMEMBER", if remember { "1" } else { "0" })]);
        let out = self.pipe_script(&script, &format!("{}\n", pw))?;
        match out.code {
            0 if out.stdout.contains("NODAEMON") => Ok("sent (the daemon is not available, so it was not remembered)".into()),
            0 => Ok(if remember { "sent; the daemon will answer later prompts (auto-pass on)".into() } else { "sent".into() }),
            4 => Err("no such session on the host".into()),
            c => Err(format!("could not send the password (exit {}): {}", c, out.stderr.trim())),
        }
    }

    /// Refuses the pending sudo prompt (sudo then fails instead of waiting).
    pub fn deny_password(&self, id: &str) -> Result<String, String> {
        if !valid_id(id) {
            return Err(format!("invalid session id '{}'", id));
        }
        let out = self.run_sh(&render(DENY_PW_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", id)]))?;
        if out.code == 0 { Ok("denied".into()) } else { Err(format!("exit {}: {}", out.code, out.stderr.trim())) }
    }

    /// Turns auto-pass on or off for a session. Off also makes the daemon forget the password.
    pub fn set_auto(&self, id: &str, on: bool) -> Result<bool, String> {
        if !valid_id(id) {
            return Err(format!("invalid session id '{}'", id));
        }
        let out = self.run_sh(&render(AUTO_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", id), ("ON", if on { "1" } else { "0" })]))?;
        match out.code {
            0 if out.stdout.contains("NODAEMON") => Err("auto-pass needs the tapepack daemon on the host (do not use --no-daemon)".into()),
            0 => Ok(on),
            4 => Err("no such session on the host".into()),
            c => Err(format!("exit {}: {}", c, out.stderr.trim())),
        }
    }

    /// Downloads the session's artifacts into `out_dir`; returns rsync's report.
    pub fn fetch(&self, id: &str, out_dir: &Path) -> Result<String, String> {
        if !valid_id(id) {
            return Err(format!("invalid session id '{}'", id));
        }
        fs::create_dir_all(out_dir).map_err(|e| format!("cannot create {}: {}", out_dir.display(), e))?;
        let src = format!("{}:~/temp/tapepkg/sessions/{}/artifacts/", self.host, id);
        let out = Command::new("rsync")
            .arg("-av")
            .arg("--partial")
            .arg("-e")
            .arg(self.rsh())
            .arg(&src)
            .arg(format!("{}/", out_dir.display()))
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("failed to run rsync: {}", e))?;
        if !out.status.success() {
            return Err(format!("rsync failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

// ---------------------------------------------------------------------------------------------
// tapepack-daemon (Python, shipped over ssh)
// ---------------------------------------------------------------------------------------------

/// Sent to the host and run with python3, so the host's architecture does not matter.
const DAEMON_PY: &str = include_str!("tapepack-daemon.py");
const DAEMON_DELIM: &str = "TAPEPACK_DAEMON_PY_EOF";

/// How long an unused host cache survives, in minutes.
pub const DEFAULT_TTL_MIN: u64 = 60;

#[derive(Debug, PartialEq)]
pub struct DaemonInfo {
    /// Unix time the cache expires if unused (0 = never).
    pub expires: u64,
    /// A previous build's work directory or cache was still there.
    pub warm: bool,
}

#[derive(Debug, PartialEq)]
pub struct Cleared {
    pub workdirs: u32,
    pub caches: u32,
    pub sessions: u32,
    pub running: Vec<String>,
}

pub fn parse_daemon(stdout: &str) -> Option<DaemonInfo> {
    stdout.lines().find_map(|l| {
        let mut p = l.strip_prefix("DAEMON ")?.split_whitespace();
        Some(DaemonInfo { expires: p.next()?.parse().ok()?, warm: p.next()? == "1" })
    })
}

pub fn parse_cleared(stdout: &str) -> Option<Cleared> {
    let running: Vec<String> = stdout.lines().filter_map(|l| l.strip_prefix("RUNNING ").map(|s| s.trim().to_string())).collect();
    stdout.lines().find_map(|l| {
        let mut p = l.strip_prefix("CLEARED ")?.split_whitespace();
        Some(Cleared {
            workdirs: p.next()?.parse().ok()?,
            caches: p.next()?.parse().ok()?,
            sessions: p.next()?.parse().ok()?,
            running: running.clone(),
        })
    })
}

impl Remote {
    /// `sh` script that installs the daemon script (only if it changed) and runs it.
    pub fn daemon_script(args: &[&str]) -> String {
        let quoted: Vec<String> = args.iter().map(|a| shell_quote(a)).collect();
        format!(
            "D=\"$HOME/temp/tapepkg/daemon\"\nmkdir -p \"$D\" || exit 2\n\
             command -v python3 >/dev/null 2>&1 || {{ echo NOPYTHON; exit 5; }}\n\
             cat > \"$D/tapepack-daemon.py.new\" <<'{delim}'\n{py}\n{delim}\n\
             if cmp -s \"$D/tapepack-daemon.py.new\" \"$D/tapepack-daemon.py\" 2>/dev/null; then rm -f \"$D/tapepack-daemon.py.new\"; \
             else mv -f \"$D/tapepack-daemon.py.new\" \"$D/tapepack-daemon.py\"; fi\n\
             exec python3 \"$D/tapepack-daemon.py\" {args} </dev/null\n",
            delim = DAEMON_DELIM,
            py = DAEMON_PY.trim_end(),
            args = quoted.join(" ")
        )
    }

    fn daemon(&self, args: &[&str]) -> Result<Out, String> {
        let out = self.run_sh(&Self::daemon_script(args))?;
        if out.code == 5 || out.stdout.contains("NOPYTHON") {
            return Err("python3 is not installed on the host".into());
        }
        if out.code != 0 {
            return Err(format!("tapepack-daemon failed (exit {}): {}", out.code, out.stderr.trim()));
        }
        Ok(out)
    }

    /// Marks the host cache as used (starting the daemon if needed) and reports its state.
    pub fn daemon_touch(&self, pkg: Option<&str>, ttl_secs: u64) -> Result<DaemonInfo, String> {
        let ttl = ttl_secs.to_string();
        let mut a = vec!["touch", "--ttl", ttl.as_str()];
        if let Some(p) = pkg {
            a.push("--pkg");
            a.push(p);
        }
        let out = self.daemon(&a)?;
        parse_daemon(&out.stdout).ok_or_else(|| format!("unexpected daemon reply: {}", out.stdout.trim()))
    }

    /// Clears everything the daemon keeps (running builds are left alone).
    pub fn daemon_clear(&self) -> Result<Cleared, String> {
        let out = self.daemon(&["clear"])?;
        parse_cleared(&out.stdout).ok_or_else(|| format!("unexpected daemon reply: {}", out.stdout.trim()))
    }
}

pub fn parse_list(stdout: &str) -> Vec<SessionInfo> {
    stdout
        .lines()
        .filter_map(|l| {
            let mut p = l.strip_prefix("SESSION|")?.splitn(4, '|');
            Some(SessionInfo {
                id: p.next()?.to_string(),
                pkg: p.next()?.to_string(),
                started: p.next()?.to_string(),
                state: p.next()?.trim().to_string(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Follower stream
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Msg {
    Log(Vec<u8>),
    Meta(String, String),
    Trunc(u64),
    State(String),
    Artifact(u64, String),
    Done,
    /// The build is waiting for a sudo password; carries sudo's prompt text.
    Ask(String),
    /// The pending prompt is gone (answered, denied or timed out).
    AskEnd,
    /// Auto-pass switch of the session (the daemon answers sudo from memory).
    Auto(bool),
    Diag(String),
    /// The ssh stream ended (build finished, detached, or connection lost).
    Closed,
    // Results of background actions (not tied to a stream generation).
    DownloadDone(Result<String, String>),
    CancelDone(Result<String, String>),
    PwDone(Result<String, String>),
    AutoDone(Result<bool, String>),
}

pub fn parse_ctl(line: &str) -> Msg {
    let line = line.trim_end_matches(['\r', '\n']);
    if let Some(r) = line.strip_prefix("META ") {
        if let Some((k, v)) = r.split_once('=') {
            return Msg::Meta(k.to_string(), v.to_string());
        }
    } else if let Some(r) = line.strip_prefix("TRUNC ") {
        if let Ok(n) = r.trim().parse() {
            return Msg::Trunc(n);
        }
    } else if let Some(r) = line.strip_prefix("STATE ") {
        return Msg::State(r.trim().to_string());
    } else if let Some(r) = line.strip_prefix("ARTIFACT ") {
        if let Some((size, name)) = r.split_once(' ') {
            if let Ok(n) = size.parse() {
                return Msg::Artifact(n, name.to_string());
            }
        }
    } else if line == "DONE" {
        return Msg::Done;
    } else if line == "ASKEND" {
        return Msg::AskEnd;
    } else if let Some(r) = line.strip_prefix("ASK ") {
        // "<askpass pid> <prompt>": the pid only makes repeated prompts distinguishable
        let prompt = r.split_once(' ').map(|(_, p)| p).unwrap_or(r);
        let clean: String = prompt.chars().filter(|c| !c.is_control()).collect();
        return Msg::Ask(if clean.trim().is_empty() { "Password:".into() } else { clean });
    } else if let Some(r) = line.strip_prefix("AUTO ") {
        return Msg::Auto(r.trim() == "1");
    }
    Msg::Diag(line.to_string())
}

/// Starts streaming a session. `offset` is an absolute byte offset into the host's log, or -1 for
/// "the last REPLAY_BYTES". Messages are tagged with `gen` so stale streams can be ignored.
pub fn spawn_follow(remote: &Remote, id: &str, offset: i64, replay: u64, tx: Sender<(u32, Msg)>, gen: u32) -> Result<Child, String> {
    if !valid_id(id) {
        return Err(format!("invalid session id '{}'", id));
    }
    let script = render(
        FOLLOW_TEMPLATE,
        &[("PRELUDE", PRELUDE), ("ID", id), ("OFF", &offset.to_string()), ("REPLAY", &replay.to_string())],
    );
    let mut child = remote
        .batch()
        .ssh_cmd()
        .arg(format!("sh -c {}", shell_quote(&script)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run ssh: {}", e))?;
    let mut stdout = child.stdout.take().ok_or("ssh stdout unavailable")?;
    let stderr = child.stderr.take().ok_or("ssh stderr unavailable")?;

    thread::spawn(move || {
        let tx_out = tx.clone();
        let t_out = thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx_out.send((gen, Msg::Log(buf[..n].to_vec()))).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let tx_err = tx.clone();
        let t_err = thread::spawn(move || {
            let mut r = BufReader::new(stderr);
            let mut line = Vec::new();
            loop {
                line.clear();
                match r.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let s = String::from_utf8_lossy(&line).into_owned();
                        if s.trim() == "HB" {
                            continue;
                        }
                        if !s.trim().is_empty() && tx_err.send((gen, parse_ctl(&s))).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let _ = t_out.join();
        let _ = t_err.join();
        let _ = tx.send((gen, Msg::Closed));
    });
    Ok(child)
}

// ---------------------------------------------------------------------------------------------
// Outcomes and the plain (non-TUI) viewer
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum Outcome {
    /// The viewer went away; the build keeps running on the host.
    Detached,
    Finished {
        state: String,
        downloaded: bool,
        /// Last log lines, shown after a failure.
        tail: Vec<String>,
    },
}

/// Reads a password from the controlling terminal without echo; `None` when there is no terminal.
fn read_secret(prompt: &str) -> Option<String> {
    let tty = fs::File::open("/dev/tty").ok()?;
    let mut out = fs::OpenOptions::new().write(true).open("/dev/tty").ok()?;
    let _ = write!(out, "\n[tapepack] {} ", prompt);
    let _ = out.flush();
    let stty = |arg: &str| {
        let _ = Command::new("stty").arg(arg).stdin(tty.try_clone().ok().map(Stdio::from).unwrap_or_else(Stdio::null)).status();
    };
    stty("-echo");
    let mut line = String::new();
    let r = BufReader::new(&tty).read_line(&mut line);
    stty("echo");
    let _ = writeln!(out);
    r.ok()?;
    Some(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Follows a session with plain stdout output (no TUI): for pipes, CI, or `--no-tui`.
pub fn run_plain(remote: &Remote, id: &str, out_dir: &Path, auto_fetch: bool, full_log: bool) -> Result<Outcome, String> {
    eprintln!("==> Following session {} (Ctrl-C detaches; the build keeps running on {})", id, remote.host);
    eprintln!("    Re-attach with: {}", remote.reattach_cmd(id));
    let (tx, rx) = mpsc::channel();
    let mut child = spawn_follow(remote, id, if full_log { 0 } else { -1 }, REPLAY_BYTES, tx, 0)?;
    let mut state = String::new();
    let mut done = false;
    let mut last_diag = String::new();
    let mut has_artifacts = false;
    let mut tail = crate::tui::LogBuf::new();
    let stdout = io::stdout();
    for (_, m) in rx {
        match m {
            Msg::Log(b) => {
                tail.feed(&b);
                let mut o = stdout.lock();
                let _ = o.write_all(&b);
                let _ = o.flush();
            }
            Msg::State(s) => state = s,
            Msg::Artifact(..) => has_artifacts = true,
            Msg::Done => done = true,
            Msg::Trunc(n) => eprintln!("(skipping the first {} bytes of the log)", n),
            Msg::Diag(d) => last_diag = d,
            Msg::Ask(prompt) => match read_secret(&prompt) {
                Some(pw) if !pw.is_empty() => match remote.batch().send_password(id, &pw, false) {
                    Ok(_) => eprintln!("(password sent)"),
                    Err(e) => eprintln!("(could not send the password: {})", e),
                },
                Some(_) => {
                    let _ = remote.batch().deny_password(id);
                }
                None => eprintln!("(the build is waiting for a sudo password; attach with a terminal to answer: {})", remote.reattach_cmd(id)),
            },
            Msg::Closed => break,
            _ => {}
        }
    }
    let _ = child.wait();
    if !done {
        return Err(format!(
            "lost the connection to {} ({}); the build keeps running there.\n  Re-attach with: {}",
            remote.host,
            if last_diag.is_empty() { "stream ended" } else { last_diag.as_str() },
            remote.reattach_cmd(id)
        ));
    }
    let mut downloaded = false;
    // a failed build still returns whatever its script left in $TAPEPACK_ARTIFACTS (issue logs)
    if auto_fetch && has_artifacts {
        println!("==> Downloading artifacts to {}...", out_dir.display());
        println!("{}", remote.fetch(id, out_dir)?);
        downloaded = true;
    }
    Ok(Outcome::Finished { state, downloaded, tail: tail.last_lines(25) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn render_is_single_pass() {
        let s = render("a @X@ b @Y@ @Z@", &[("X", "@Y@"), ("Y", "y")]);
        assert_eq!(s, "a @Y@ b y @Z@");
    }

    #[test]
    fn ids() {
        assert!(valid_id("tapepack-20261220-065500-123"));
        assert!(!valid_id("../etc"));
        assert!(!valid_id(".hidden"));
        assert!(!valid_id("a b"));
        assert!(!valid_id("a;rm"));
        assert_eq!(id_prefix("my pkg/../x"), "my_pkg_.._x");
        assert_eq!(id_prefix("..."), "pkg");
    }

    #[test]
    fn host_validation() {
        assert!(Remote::new("user@host", Some("2222")).is_ok());
        assert!(Remote::new("-oProxyCommand=evil", None).is_err());
        assert!(Remote::new("a b", None).is_err());
        assert!(Remote::new("h", Some("99999")).is_err());
    }

    #[test]
    fn ctl_lines() {
        assert!(matches!(parse_ctl("STATE failed 2\n"), Msg::State(s) if s == "failed 2"));
        assert!(matches!(parse_ctl("ARTIFACT 123 a b.tar.zst"), Msg::Artifact(123, n) if n == "a b.tar.zst"));
        assert!(matches!(parse_ctl("META pkg=x=y"), Msg::Meta(k, v) if k == "pkg" && v == "x=y"));
        assert!(matches!(parse_ctl("TRUNC 9"), Msg::Trunc(9)));
        assert!(matches!(parse_ctl("DONE"), Msg::Done));
        assert!(matches!(parse_ctl("Warning: something"), Msg::Diag(_)));
        assert!(matches!(parse_ctl("ASK 4242 [sudo] password for me: "), Msg::Ask(p) if p == "[sudo] password for me: "));
        assert!(matches!(parse_ctl("ASKEND"), Msg::AskEnd));
        assert!(matches!(parse_ctl("AUTO 1"), Msg::Auto(true)));
        assert!(matches!(parse_ctl("AUTO 0"), Msg::Auto(false)));
    }

    #[test]
    fn list_parsing() {
        let v = parse_list("SESSION|a-1|a|2026-01-01T00:00:00Z|running\nnoise\nSESSION|b-2|b|2026-01-02T00:00:00Z|failed 2\n");
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].state, "failed 2");
    }

    #[test]
    fn start_script_is_valid_sh_and_complete() {
        let s = Remote::start_script("my pkg", "dist", "if true; then echo 'hi'; fi").unwrap();
        assert!(!s.contains("@PRELUDE@") && !s.contains("@RUNNER@") && !s.contains("@FINAL@") && !s.contains("@PKG@"));
        assert_eq!(s.matches(RUNNER_DELIM).count(), 2);
        let mut c = Command::new("sh").arg("-n").stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        c.stdin.take().unwrap().write_all(s.as_bytes()).unwrap();
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    // ---- the remote scripts, executed for real against a throwaway $HOME (no ssh involved) ----

    fn have(cmd: &str) -> bool {
        Command::new("sh").arg("-c").arg(format!("command -v {} >/dev/null 2>&1", cmd)).status().map(|s| s.success()).unwrap_or(false)
    }

    struct Sandbox {
        home: PathBuf,
    }

    impl Sandbox {
        fn new(tag: &str) -> Sandbox {
            let home = env::temp_dir().join(format!("tapepack-test-{}-{}", tag, std::process::id()));
            let _ = fs::remove_dir_all(&home);
            fs::create_dir_all(&home).unwrap();
            Sandbox { home }
        }

        fn sh(&self, script: &str) -> Out {
            let mut c = Command::new("sh")
                .arg("-s")
                .env("HOME", &self.home)
                .env("TAPEPACK_DAEMON_SWEEP", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            c.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
            let o = c.wait_with_output().unwrap();
            Out {
                code: o.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            }
        }

        fn workdir(&self, pkg: &str) -> PathBuf {
            let d = self.home.join("temp/tapepkg/deploy").join(pkg);
            fs::create_dir_all(&d).unwrap();
            d
        }

        fn start(&self, pkg: &str, exec: &str) -> Out {
            self.sh(&Remote::start_script(pkg, "dist", exec).unwrap())
        }

        fn state_of(&self, id: &str) -> String {
            let list = render(LIST_TEMPLATE, &[("PRELUDE", PRELUDE)]);
            parse_list(&self.sh(&list).stdout).into_iter().find(|s| s.id == id).map(|s| s.state).unwrap_or_default()
        }

        fn wait_state(&self, id: &str, want: &dyn Fn(&str) -> bool, secs: u64) -> String {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            loop {
                let st = self.state_of(id);
                if want(&st) || std::time::Instant::now() > end {
                    return st;
                }
                thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.home);
        }
    }

    fn session_id(o: &Out) -> String {
        o.stdout.lines().find_map(|l| l.strip_prefix("SESSION ")).unwrap_or_else(|| panic!("no session: {} / {}", o.stdout, o.stderr)).trim().to_string()
    }

    #[test]
    fn script_lifecycle_runs_to_success_and_stores_artifact() {
        if !have("zstd") || !have("setsid") {
            eprintln!("skipping: zstd/setsid missing");
            return;
        }
        let sb = Sandbox::new("life");
        let wd = sb.workdir("demo");
        fs::write(wd.join("go.sh"), "echo building; mkdir -p dist/usr/bin; echo hi > dist/usr/bin/x\n").unwrap();
        let o = sb.start("demo", "sh go.sh");
        assert_eq!(o.code, 0, "{}", o.stderr);
        let id = session_id(&o);
        assert_eq!(sb.wait_state(&id, &|s| s != "running", 20), "success");

        let sd = sb.home.join("temp/tapepkg/sessions").join(&id);
        assert!(sd.join("artifacts/demo.tar.zst").is_file());
        assert!(fs::read_to_string(sd.join("log")).unwrap().contains("building"));
        assert!(sd.join("SHA256SUMS").is_file() || !have("sha256sum"));

        // following a finished session replays everything, then reports state, artifacts and DONE
        let f = sb.sh(&render(FOLLOW_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id), ("OFF", "-1"), ("REPLAY", "524288")]));
        assert!(f.stdout.contains("building") && f.stdout.contains("Build finished"), "{}", f.stdout);
        assert!(f.stderr.contains("STATE success") && f.stderr.contains("ARTIFACT ") && f.stderr.contains("DONE"), "{}", f.stderr);
    }

    #[test]
    fn script_failed_build_reports_exit_code() {
        let sb = Sandbox::new("fail");
        sb.workdir("bad");
        let o = sb.start("bad", "echo about to fail; exit 7");
        let id = session_id(&o);
        assert_eq!(sb.wait_state(&id, &|s| s != "running", 20), "failed 7");
    }

    #[test]
    fn script_follow_resumes_from_an_offset_and_truncates_replay() {
        let sb = Sandbox::new("off");
        sb.workdir("p");
        let id = session_id(&sb.start("p", "echo 0123456789; exit 1"));
        sb.wait_state(&id, &|s| s != "running", 20);
        let log = fs::read_to_string(sb.home.join("temp/tapepkg/sessions").join(&id).join("log")).unwrap();
        let at = log.find("0123456789").unwrap();
        let f = sb.sh(&render(FOLLOW_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id), ("OFF", &at.to_string()), ("REPLAY", "100")]));
        assert!(f.stdout.starts_with("0123456789"), "{:?}", f.stdout);
        // replay window smaller than the log: only the tail is sent and the skip is reported
        let f = sb.sh(&render(FOLLOW_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id), ("OFF", "-1"), ("REPLAY", "10")]));
        assert_eq!(f.stdout.len(), 10, "{:?}", f.stdout);
        assert!(f.stderr.contains("TRUNC "), "{}", f.stderr);
    }

    #[test]
    fn script_busy_guard_and_cancel_kill_the_whole_build_tree() {
        if !have("setsid") {
            eprintln!("skipping: setsid missing");
            return;
        }
        let sb = Sandbox::new("cancel");
        sb.workdir("slow");
        let marker = format!("tapepack-marker-{}", std::process::id());
        // a build that spawns grandchildren, like make/cargo do
        let exec = format!("sh -c 'sleep 60; : {m}' & sh -c 'sleep 61; : {m}' & wait", m = marker);
        let id = session_id(&sb.start("slow", &exec));
        assert_eq!(sb.state_of(&id), "running");

        // a second build of the same package is refused while the first runs
        let busy = sb.start("slow", "echo nope");
        assert_eq!(busy.code, 3);
        assert!(busy.stdout.contains(&format!("BUSY {}", id)), "{}", busy.stdout);
        assert_eq!(sb.sh(&Remote::busy_script("slow")).code, 3);
        assert_eq!(sb.sh(&Remote::busy_script("other")).code, 0);

        let started = std::time::Instant::now();
        let c = sb.sh(&render(CANCEL_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id)]));
        assert_eq!(c.stdout.trim(), "OK", "{}", c.stderr);
        assert!(started.elapsed().as_secs() < 8, "cancel should not need the KILL escalation");
        assert_eq!(sb.wait_state(&id, &|s| s != "running", 10), "cancelled");

        // nothing of the build tree may survive
        thread::sleep(std::time::Duration::from_millis(500));
        let left = Command::new("pgrep").arg("-f").arg(&marker).output().unwrap();
        let left = String::from_utf8_lossy(&left.stdout);
        // pgrep -f also matches this test's own shell invocations; only count sleeping builders
        let alive: Vec<&str> = left.lines().filter(|pid| {
            fs::read_to_string(format!("/proc/{}/cmdline", pid)).map(|c| c.contains("sleep 6")).unwrap_or(false)
        }).collect();
        assert!(alive.is_empty(), "orphaned build processes: {:?}", alive);

        // cancelling again is harmless
        let again = sb.sh(&render(CANCEL_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id)]));
        assert_eq!(again.stdout.trim(), "NOTRUNNING");
        // and a new build is allowed again
        assert_eq!(sb.sh(&Remote::busy_script("slow")).code, 0);
    }

    #[test]
    fn script_follower_exits_when_its_viewer_is_gone() {
        let sb = Sandbox::new("viewer");
        sb.workdir("quiet");
        let id = session_id(&sb.start("quiet", "echo start; sleep 25; echo late"));
        // viewer = a pipe we close right away; the follower must notice and stop on its own
        let script = render(FOLLOW_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id), ("OFF", "0"), ("REPLAY", "1000")]);
        let mut c = Command::new("sh")
            .arg("-c")
            .arg(&script)
            .env("HOME", &sb.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        thread::sleep(std::time::Duration::from_millis(1500));
        drop(c.stdout.take());
        drop(c.stderr.take());
        let begin = std::time::Instant::now();
        let status = loop {
            if let Some(s) = c.try_wait().unwrap() {
                break Some(s);
            }
            if begin.elapsed().as_secs() > 15 {
                let _ = c.kill();
                break None;
            }
            thread::sleep(std::time::Duration::from_millis(200));
        };
        assert!(status.is_some(), "follower kept running after its viewer disconnected");
        // clean up the slow build
        let _ = sb.sh(&render(CANCEL_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id)]));
    }

    #[test]
    fn daemon_script_is_embedded_safely() {
        assert!(!DAEMON_PY.lines().any(|l| l == DAEMON_DELIM));
        assert_eq!(parse_daemon("x\nDAEMON 1700 1\n"), Some(DaemonInfo { expires: 1700, warm: true }));
        assert_eq!(parse_daemon("DAEMON 0 0"), Some(DaemonInfo { expires: 0, warm: false }));
        let c = parse_cleared("RUNNING a-1\nCLEARED 2 1 3\n").unwrap();
        assert_eq!((c.workdirs, c.caches, c.sessions, c.running), (2, 1, 3, vec!["a-1".to_string()]));
        if have("python3") {
            let mut p = Command::new("python3").args(["-c", "import sys; compile(sys.stdin.read(), 'd', 'exec')"]).stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            p.stdin.take().unwrap().write_all(DAEMON_PY.as_bytes()).unwrap();
            let o = p.wait_with_output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
    }

    #[test]
    fn daemon_clears_the_idle_cache_after_the_ttl() {
        if !have("python3") {
            eprintln!("skipping: python3 missing");
            return;
        }
        let sb = Sandbox::new("dexp");
        let wd = sb.workdir("p");
        fs::write(wd.join("f"), "cached").unwrap();
        let o = sb.sh(&Remote::daemon_script(&["touch", "--ttl", "2", "--pkg", "p"]));
        assert_eq!(o.code, 0, "{}", o.stderr);
        assert_eq!(parse_daemon(&o.stdout).map(|d| d.warm), Some(true), "{}", o.stdout);
        let pidf = sb.home.join("temp/tapepkg/daemon/daemon.pid");
        assert!(pidf.is_file());
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while (wd.exists() || pidf.exists()) && std::time::Instant::now() < end {
            thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(!wd.exists(), "work directory should be cleared after the ttl");
        assert!(!sb.home.join("temp/tapepkg/cache/p").exists());
        assert!(!pidf.exists(), "daemon should exit after clearing");
    }

    #[test]
    fn sudo_prompt_round_trip_and_auto_pass() {
        if !have("zstd") || !have("setsid") || !have("python3") {
            eprintln!("skipping: zstd/setsid/python3 missing");
            return;
        }
        let sb = Sandbox::new("askpass");
        let wd = sb.workdir("sd");
        // stands in for `sudo -A`: runs the same helper sudo would run, and checks the shim is first in PATH
        fs::write(
            wd.join("go.sh"),
            "case \"$(command -v sudo)\" in */bin/sudo) ;; *) echo SHIM-MISSING ;; esac\n\
             [ -n \"$TAPEPACK_ASKPASS\" ] || echo NO-FLAG\n\
             pw=$(\"$SUDO_ASKPASS\" '[sudo] password for t:')\n\
             echo \"got:$pw\"\n\
             mkdir -p dist/x; echo ok > dist/x/f\n",
        )
        .unwrap();
        // the daemon script must be installed (and running) for remembering
        let t = sb.sh(&Remote::daemon_script(&["touch", "--ttl", "600", "--pkg", "sd"]));
        assert_eq!(t.code, 0, "{}", t.stderr);
        let o = sb.start("sd", "sh go.sh");
        assert_eq!(o.code, 0, "{}", o.stderr);
        let id = session_id(&o);
        let sd = sb.home.join("temp/tapepkg/sessions").join(&id);

        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !sd.join("ask").is_file() && std::time::Instant::now() < end {
            thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(fs::read_to_string(sd.join("ask")).unwrap().contains("[sudo] password for t:"));
        assert_eq!(sb.state_of(&id), "running", "the build waits for the answer");

        // the follower reports the prompt (stop it after a moment: the build is still waiting)
        let follow = format!(
            "( sleep 2; kill $$ ) >/dev/null 2>&1 &\n{}",
            render(FOLLOW_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id), ("OFF", "-1"), ("REPLAY", "524288")])
        );
        let f = sb.sh(&follow);
        assert!(f.stderr.lines().any(|l| l.starts_with("ASK ") && l.contains("[sudo] password for t:")), "{}", f.stderr);
        assert!(f.stderr.contains("AUTO 0"), "{}", f.stderr);

        // answer it, asking the daemon to remember the password
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(render(SEND_PW_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id), ("REMEMBER", "1")]))
            .env("HOME", &sb.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"s3cr3t pass\n").unwrap();
        let so = child.wait_with_output().unwrap();
        assert!(so.status.success(), "{}", String::from_utf8_lossy(&so.stderr));
        assert!(!String::from_utf8_lossy(&so.stdout).contains("NODAEMON"));
        assert_eq!(sb.wait_state(&id, &|s| s != "running", 20), "success");
        let log = fs::read_to_string(sd.join("log")).unwrap();
        assert!(log.contains("got:s3cr3t pass"), "{}", log);
        assert!(!log.contains("SHIM-MISSING") && !log.contains("NO-FLAG"), "{}", log);
        assert!(!sd.join("pw").exists() && !sd.join("pw.tmp").exists() && !sd.join("ask").exists());
        assert!(sd.join("auto").exists(), "remembering switches auto-pass on");

        // auto-pass: the next prompt is answered from the daemon's memory, with no ask file
        let dm = "$HOME/temp/tapepkg/daemon/tapepack-daemon.py";
        let auto = sb.sh(&format!(
            "SD={}\nexport SUDO_ASKPASS=\"$SD/askpass.sh\"\n\
             a=$(sh \"$SD/askpass.sh\" 'pw:'); echo \"first:$a\"\n\
             [ -f \"$SD/ask\" ] && echo ASKED\n\
             exit 0\n",
            shell_quote(&sd.to_string_lossy())
        ));
        assert!(auto.stdout.contains("first:s3cr3t pass") && !auto.stdout.contains("ASKED"), "{} {}", auto.stdout, auto.stderr);

        // sudo retrying from the same process means the password was refused: the daemon forgets it
        // and the user is asked again instead of looping on the same wrong password
        let retry = sb.sh(&format!(
            "SD={sd}\n\
             sh -c 'echo $$ > \"$0/auto.last\"; sh \"$0/askpass.sh\" again: >/dev/null 2>&1; true' \"$SD\" &\n\
             i=0; while [ ! -f \"$SD/ask\" ] && [ $i -lt 40 ]; do sleep 0.25; i=$((i+1)); done\n\
             [ -f \"$SD/ask\" ] && echo ASKED || echo NOASK\n\
             : > \"$SD/deny\"; wait\n\
             python3 \"{dm}\" pw-get >/dev/null; echo \"pwget=$?\"\n",
            sd = shell_quote(&sd.to_string_lossy()),
            dm = dm
        ));
        assert!(retry.stdout.contains("ASKED") && retry.stdout.contains("pwget=1"), "{} {}", retry.stdout, retry.stderr);

        // the password lives in the daemon's memory only
        let grep = Command::new("grep").arg("-rl").arg("s3cr3t").arg(&sb.home).output().unwrap();
        let hits = String::from_utf8_lossy(&grep.stdout);
        assert!(!hits.contains("pw") && !hits.contains("daemon"), "password found on disk: {}", hits);
        sb.sh(&Remote::daemon_script(&["clear"]));
    }

    #[test]
    fn daemon_clear_spares_running_builds() {
        if !have("python3") || !have("setsid") {
            eprintln!("skipping: python3/setsid missing");
            return;
        }
        let sb = Sandbox::new("dclear");
        let wd = sb.workdir("p");
        let id = session_id(&sb.start("p", "sleep 30"));
        let o = sb.sh(&Remote::daemon_script(&["clear"]));
        assert!(o.stdout.contains(&format!("RUNNING {}", id)), "{} {}", o.stdout, o.stderr);
        assert!(wd.exists(), "a running build keeps its work directory");
        sb.sh(&render(CANCEL_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", &id)]));
        sb.wait_state(&id, &|s| s != "running", 10);
        let o = sb.sh(&Remote::daemon_script(&["clear"]));
        assert!(o.stdout.contains("CLEARED"), "{}", o.stdout);
        assert!(!wd.exists());
        assert!(fs::read_dir(sb.home.join("temp/tapepkg/sessions")).unwrap().next().is_none());
    }

    #[test]
    fn other_scripts_are_valid_sh() {
        for s in [
            render(FOLLOW_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", "x"), ("OFF", "-1"), ("REPLAY", "10")]),
            render(LIST_TEMPLATE, &[("PRELUDE", PRELUDE)]),
            render(CANCEL_TEMPLATE, &[("PRELUDE", PRELUDE), ("ID", "x")]),
            Remote::busy_script("p"),
        ] {
            let mut c = Command::new("sh").arg("-n").stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            c.stdin.take().unwrap().write_all(s.as_bytes()).unwrap();
            let out = c.wait_with_output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        }
    }
}
