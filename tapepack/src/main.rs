mod bundle;
mod config;
mod deps;
mod session;
mod tui;
mod util;

use config::BuildConfig;
use session::{Outcome, Remote};
use std::env;
use std::fs;
use std::io::IsTerminal;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::process::exit;
use util::{run_args, run_cmd, shell_quote};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXEC_SCRIPT: &str = ".tape_exec_script.sh";
const BUNDLE_SCRIPT: &str = ".tape_bundle_script.sh";
const PACK_SCRIPT: &str = ".tape_pack_script.sh";

const USAGE: &str = "Usage: tapepack [options]

Builds the package described by ./build.me into <dirname>.tar.zst

Options:
  -d, --deploy HOST   Build on a remote SSH host (user@host) in a detachable session
  -p, --port PORT     SSH port for --deploy
  -f, --file FILE     Build file to use (default: build.me)
      --skip-deps     Do not verify dependencies from build.me
  -y, --yes           Install missing apt/pacman packages without asking
      --no-install    Never offer to install missing packages
  -V, --version       Show version
  -h, --help          Show this help

Detachable deploys (--deploy):
  The build runs on the host, not inside your ssh connection, and a TUI shows its output.
  Press d to detach (the build keeps running, no bandwidth is used) and re-attach later.
  Output and artifacts are stored on the host in ~/temp/tapepkg/sessions/<id>/.

  -a, --attach [ID]   Re-attach to a session (ID, or 'latest' for this package; the default)
      --list          List the sessions on the host
      --fetch [ID]    Download a session's artifacts (default: latest) without opening the TUI
      --cancel ID     Stop a running session
  -o, --out DIR       Where downloaded artifacts go (default: current directory)
      --no-fetch      Don't download the artifact automatically when a build finishes
      --no-tui        Follow the build with plain output instead of the TUI
      --full-log      When attaching, replay the whole log (default: the last 512 KiB)
      --foreground    Old behaviour: build inside the ssh connection (no session, no detach)

Remote cache (tapepack-daemon):
  --deploy ships a small Python script (tapepack-daemon) to the host and runs it there, so the host's
  architecture doesn't matter. It keeps the work directory, the cache ($TAPEPACK_CACHE; $TAPEPACK_CACHED
  is 1 when it already has content) and finished sessions while you keep using them, and clears them
  after an hour without use. Running builds are never cleared. build.me is always re-transferred.

      --clear-remote-daemon HOST  Clear the host's cache and sessions now (use -p for the ssh port)
      --daemon-ttl MIN            Minutes of inactivity before the host clears (default 60, 0 = never)
      --no-daemon                 Don't use the daemon (needs no python3 on the host)
  -t, --tty           Like --foreground, with a terminal so sudo on the builder can prompt

sudo on the builder (detached --deploy builds have no terminal):
  A plain `sudo` in your build script asks through the viewer: a password box opens in the TUI
  (Enter sends, Esc refuses). Tick remember (Tab) or press P at any time to turn on auto-pass:
  the daemon on the host then answers later prompts from memory (never written to disk, forgotten
  after 30 idle minutes, on --clear-remote-daemon, or when you press P again). Scripts can test
  for $TAPEPACK_ASKPASS=1. Auto-pass needs the daemon (not --no-daemon).

build.me directives:
  name=<pkg>                 package name (default: current directory name)
  exec=<cmd|inline>          build command (inline = use the inscript block)
  final=<dir>                directory that becomes the package root (default: dist)
  dep-on-pkg-apt=<pkgs>      required apt/dpkg packages (checked on Debian-family hosts)
  dep-on-pkg-pacman=<pkgs>   required pacman packages (checked on Arch-family hosts)
  dep-on-command=<cmds>      commands that must exist on PATH
  additional-files-to-transfer=<path> [=> <remote-path>]
                              copy an extra local file before a --deploy build (repeatable)
  inscript { ... }           inline build script
";

type AdditionalFile = (PathBuf, String);

struct Args {
    deploy: Option<String>,
    port: Option<String>,
    file: String,
    skip_deps: bool,
    install: deps::InstallMode,
    tty: bool,
    foreground: bool,
    no_tui: bool,
    no_fetch: bool,
    full_log: bool,
    attach: Option<String>,
    fetch: Option<String>,
    cancel: Option<String>,
    list: bool,
    out: String,
    no_daemon: bool,
    daemon_ttl: u64,
    clear_daemon: Option<String>,
}

/// Value for an option whose argument is optional: `--opt=v`, `--opt v`, or nothing.
fn opt_value<I: Iterator<Item = String>>(inline: Option<String>, it: &mut Peekable<I>) -> Option<String> {
    if inline.is_some() {
        return inline;
    }
    match it.peek() {
        Some(n) if !n.starts_with('-') => it.next(),
        _ => None,
    }
}

fn parse_args() -> Args {
    let mut a = Args {
        deploy: None,
        port: None,
        file: "build.me".into(),
        skip_deps: false,
        install: deps::InstallMode::Ask,
        tty: false,
        foreground: false,
        no_tui: false,
        no_fetch: false,
        full_log: false,
        attach: None,
        fetch: None,
        cancel: None,
        list: false,
        out: ".".into(),
        no_daemon: false,
        daemon_ttl: session::DEFAULT_TTL_MIN,
        clear_daemon: None,
    };
    let mut it = env::args().skip(1).peekable();
    while let Some(arg) = it.next() {
        let (key, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        match key.as_str() {
            "-a" | "--attach" => a.attach = Some(opt_value(inline, &mut it).unwrap_or_else(|| "latest".into())),
            "--fetch" => a.fetch = Some(opt_value(inline, &mut it).unwrap_or_else(|| "latest".into())),
            _ => {
                let mut value = |name: &str| -> String {
                    inline.clone().or_else(|| it.next()).unwrap_or_else(|| {
                        eprintln!("Error: {} requires a value", name);
                        exit(2)
                    })
                };
                match key.as_str() {
                    "-d" | "--deploy" => a.deploy = Some(value("--deploy")),
                    "-p" | "--port" => a.port = Some(value("--port")),
                    "-f" | "--file" => a.file = value("--file"),
                    "-o" | "--out" => a.out = value("--out"),
                    "--cancel" => a.cancel = Some(value("--cancel")),
                    "--clear-remote-daemon" => a.clear_daemon = Some(value("--clear-remote-daemon")),
                    "--daemon-ttl" => {
                        a.daemon_ttl = value("--daemon-ttl").parse::<u64>().unwrap_or_else(|_| {
                            eprintln!("Error: --daemon-ttl needs a number of minutes");
                            exit(2)
                        })
                    }
                    "--no-daemon" => a.no_daemon = true,
                    "--skip-deps" => a.skip_deps = true,
                    "-y" | "--yes" => a.install = deps::InstallMode::Yes,
                    "--no-install" => a.install = deps::InstallMode::No,
                    "-t" | "--tty" => a.tty = true,
                    "--foreground" => a.foreground = true,
                    "--no-tui" => a.no_tui = true,
                    "--no-fetch" => a.no_fetch = true,
                    "--full-log" => a.full_log = true,
                    "--list" => a.list = true,
                    "-V" | "--version" => {
                        println!("tapepack {}", VERSION);
                        exit(0)
                    }
                    "-h" | "--help" => {
                        print!("{}", USAGE);
                        exit(0)
                    }
                    other => {
                        eprintln!("Error: unknown option '{}'\n\n{}", other, USAGE);
                        exit(2)
                    }
                }
            }
        }
    }
    a
}

fn remote_for(args: &Args) -> Result<Remote, String> {
    let host = args.deploy.as_deref().ok_or("this option needs --deploy HOST (user@host)")?;
    Remote::new(host, args.port.as_deref())
}

/// Package name for `latest` lookups: from ./build.me if there is one.
fn local_pkg_hint(args: &Args) -> Option<String> {
    let cfg = BuildConfig::parse_file(&args.file).ok()?;
    cfg.name.or_else(|| {
        env::current_dir().ok()?.file_name()?.to_str().map(|s| s.to_string())
    })
}

/// Marks the host cache as used (best effort: attach/fetch must work without python3 too).
fn touch_daemon(args: &Args, remote: &Remote, pkg: Option<&str>) {
    if !args.no_daemon {
        let _ = remote.daemon_touch(pkg, args.daemon_ttl * 60);
    }
}

fn clear_remote_daemon(args: &Args, host: &str) -> Result<(), String> {
    let remote = Remote::new(host, args.port.as_deref())?;
    let c = remote.daemon_clear()?;
    println!(
        "==> Cleared {} work dir(s), {} cache dir(s) and {} session(s) on {}.",
        c.workdirs, c.caches, c.sessions, remote.host
    );
    for id in &c.running {
        println!("    Left running build alone: {} (cancel with: tapepack {} --cancel {})", id, remote.flags(), id);
    }
    Ok(())
}

fn unquote(value: &str) -> &str {
    let value = value.trim();
    if value.len() >= 2 {
        let first = value.as_bytes()[0];
        let last = value.as_bytes()[value.len() - 1];
        if (first == b'\'' && last == b'\'') || (first == b'"' && last == b'"') {
            return &value[1..value.len() - 1];
        }
    }
    value
}

fn remote_relative_path(value: &str) -> Result<String, String> {
    let path = Path::new(value);
    if value.is_empty() || path.is_absolute() {
        return Err(format!("additional file destination must be a relative path: {}", value));
    }
    let mut parts = Vec::new();
    for part in path.components() {
        match part {
            std::path::Component::Normal(name) => {
                let name = name.to_str().ok_or("remote file paths must be UTF-8")?;
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
                {
                    return Err(format!(
                        "remote file path components may contain only letters, numbers, '.', '_' and '-': {}",
                        value
                    ));
                }
                parts.push(name);
            }
            std::path::Component::CurDir => {}
            _ => return Err(format!("unsafe remote file destination: {}", value)),
        }
    }
    if parts.is_empty() {
        return Err("additional file destination cannot be empty".into());
    }
    Ok(parts.join("/"))
}

fn resolve_additional_files(cfg: &BuildConfig, package_dir: &Path) -> Result<Vec<AdditionalFile>, String> {
    let mut files = Vec::new();
    for spec in &cfg.additional_files {
        let (source_text, destination_text) = match spec.split_once("=>") {
            Some((source, destination)) => (unquote(source), Some(unquote(destination))),
            None => (unquote(spec), None),
        };
        let source = PathBuf::from(source_text);
        let source = if source.is_absolute() { source } else { package_dir.join(source) };
        let source = source
            .canonicalize()
            .map_err(|e| format!("additional transfer source '{}' cannot be read: {}", source.display(), e))?;
        if !source.is_file() {
            return Err(format!("additional transfer source is not a regular file: {}", source.display()));
        }

        let destination = if let Some(destination) = destination_text {
            remote_relative_path(destination)?
        } else {
            let raw = Path::new(source_text);
            let safe_relative = !raw.is_absolute()
                && raw.components().all(|part| matches!(part, std::path::Component::Normal(_) | std::path::Component::CurDir));
            if safe_relative {
                remote_relative_path(raw.to_string_lossy().as_ref())?
            } else {
                let filename = source
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| format!("cannot determine filename for {}", source.display()))?;
                remote_relative_path(&format!("additional/{}", filename))?
            }
        };
        files.push((source, destination));
    }
    Ok(files)
}

fn sync_additional_files(remote: &Remote, pkg_name: &str, files: &[AdditionalFile]) -> Result<(), String> {
    if files.is_empty() {
        return Ok(());
    }
    println!("==> Syncing {} additional file(s) via rsync...", files.len());
    for (source, destination) in files {
        let wd = format!("\"$HOME/temp/tapepkg/deploy\"/{}", shell_quote(pkg_name));
        let parent = Path::new(destination).parent().unwrap_or_else(|| Path::new(""));
        let parent_suffix = parent
            .components()
            .filter_map(|part| part.as_os_str().to_str())
            .map(shell_quote)
            .collect::<Vec<_>>()
            .join("/");
        let remote_parent = if parent_suffix.is_empty() {
            wd
        } else {
            format!("{}/{}", wd, parent_suffix)
        };
        let out = remote.run_sh(&format!("mkdir -p -- {}\n", remote_parent))?;
        if out.code != 0 {
            return Err(format!("could not prepare remote path for {}: {}", destination, out.stderr.trim()));
        }
        run_args(
            "rsync",
            &[
                "-avz".into(),
                "-e".into(),
                remote.rsh(),
                source.to_string_lossy().into_owned(),
                format!("{}:~/temp/tapepkg/deploy/{}/{}", remote.host, pkg_name, destination),
            ],
        )?;
    }
    Ok(())
}

fn is_session_command(args: &Args) -> bool {
    args.list || args.attach.is_some() || args.fetch.is_some() || args.cancel.is_some()
}

fn session_command(args: &Args) -> Result<(), String> {
    let remote = remote_for(args)?;
    let hint = local_pkg_hint(args);

    if args.list {
        let list = remote.list()?;
        if list.is_empty() {
            println!("No sessions on {}.", remote.host);
            return Ok(());
        }
        println!("{:<44} {:<20} {:<22} {}", "SESSION", "PACKAGE", "STARTED (UTC)", "STATE");
        for s in list.iter().rev() {
            println!("{:<44} {:<20} {:<22} {}", s.id, s.pkg, s.started, s.state);
        }
        return Ok(());
    }
    if let Some(id) = &args.cancel {
        let id = remote.resolve(id, None)?;
        println!("{}: {}", id, remote.cancel(&id)?);
        return Ok(());
    }
    if let Some(which) = &args.fetch {
        touch_daemon(args, &remote, None);
        let id = remote.resolve(which, hint.as_deref())?;
        println!("==> Downloading artifacts of {} to {}...", id, args.out);
        println!("{}", remote.fetch(&id, Path::new(&args.out))?);
        return Ok(());
    }
    if let Some(which) = &args.attach {
        touch_daemon(args, &remote, None);
        let id = remote.resolve(which, hint.as_deref())?;
        return attach(args, &remote, &id, false);
    }
    Ok(())
}

/// Shows a session (TUI, or plain output when there is no terminal / `--no-tui`) and reports
/// how it ended.
fn attach(args: &Args, remote: &Remote, id: &str, auto_fetch: bool) -> Result<(), String> {
    let out_dir = PathBuf::from(&args.out);
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let outcome = if args.no_tui || !interactive {
        session::run_plain(remote, id, &out_dir, auto_fetch, args.full_log)?
    } else {
        tui::run(tui::Opts {
            remote: remote.clone(),
            id: id.to_string(),
            out_dir: out_dir.clone(),
            auto_fetch,
            full_log: args.full_log,
        })?
    };
    match outcome {
        Outcome::Detached => {
            println!("==> Detached from session {}. The build keeps running on {}.", id, remote.host);
            println!("    Re-attach: {}", remote.reattach_cmd(id));
            Ok(())
        }
        Outcome::Finished { state, downloaded, tail } => {
            if state == "success" {
                if downloaded {
                    println!("==> Success! Artifact downloaded to {}", out_dir.display());
                } else {
                    println!("==> Build succeeded on {} (session {}).", remote.host, id);
                    println!("    Download the artifact: tapepack {} --fetch {}", remote.flags(), id);
                }
                Ok(())
            } else {
                if downloaded {
                    println!("==> The build's logs (issues, warnings) were downloaded to {}", out_dir.display());
                }
                if !tail.is_empty() {
                    println!("---- last output ----");
                    for l in &tail {
                        println!("{}", l);
                    }
                    println!("---------------------");
                }
                Err(format!(
                    "remote build ended with state '{}'. The full log stays on the host: {}",
                    state,
                    remote.reattach_cmd(id)
                ))
            }
        }
    }
}

fn run(args: &Args) -> Result<(), String> {
    if let Some(host) = &args.clear_daemon {
        return clear_remote_daemon(args, host);
    }
    if is_session_command(args) {
        return session_command(args);
    }

    let current = env::current_dir().map_err(|e| e.to_string())?;
    println!("==> Parsing {} configuration...", args.file);
    let cfg = BuildConfig::parse_file(&args.file)?;

    let pkg_name = match &cfg.name {
        Some(n) => n.clone(),
        None => current
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("cannot determine package name from current directory")?
            .to_string(),
    };

    let remote = match &args.deploy {
        Some(_) => Some(remote_for(args)?),
        None => None,
    };
    let extra_files = if remote.is_some() {
        resolve_additional_files(&cfg, &current)?
    } else {
        Vec::new()
    };

    if !args.skip_deps && deps::has_deps(&cfg) {
        let target = match &args.deploy {
            Some(h) => format!("remote host {}", h),
            None => "local host".to_string(),
        };
        println!("==> Checking build dependencies on {}...", target);
        let r = args.deploy.as_deref().map(|h| (h, args.port.as_deref()));
        deps::verify(&cfg, r, args.install)?;
    }

    let exec_command = if cfg.exec_val == "inline" {
        fs::write(EXEC_SCRIPT, &cfg.script_content).map_err(|e| e.to_string())?;
        format!(
            "if command -v bash >/dev/null 2>&1; then bash {s}; else sh {s}; fi",
            s = EXEC_SCRIPT
        )
    } else {
        cfg.exec_val.clone()
    };

    match (&args.deploy, &remote) {
        (Some(_host), Some(remote)) => {
            if args.tty || args.foreground {
                deploy_build(args, remote, &pkg_name, &cfg, &exec_command, &extra_files)
            } else {
                deploy_detached(args, remote, &pkg_name, &cfg, &exec_command, &extra_files)
            }
        }
        _ => local_build(&current, &pkg_name, &cfg, &exec_command),
    }
}

fn local_build(
    current: &Path,
    pkg_name: &str,
    cfg: &BuildConfig,
    exec_command: &str,
) -> Result<(), String> {
    println!("==> [1/3] Building locally...");
    run_cmd(exec_command)?;

    let final_dir = bundle::find_final_dir(current, &cfg.final_val);

    println!(
        "==> [2/3] Auto-bundling shared library dependencies into {}...",
        final_dir.display()
    );
    bundle::bundle_dependencies(&final_dir)?;

    println!(
        "==> [3/3] Archiving final directory ({}) to {}.tar.zst...",
        final_dir.display(),
        pkg_name
    );
    if !final_dir.is_dir() {
        return Err(format!(
            "Final directory '{}' not found after build.",
            final_dir.display()
        ));
    }
    run_cmd(&format!(
        "tar --zstd -C {} --transform='s|^\\./||' -cf {} .",
        shell_quote(&final_dir.to_string_lossy()),
        shell_quote(&format!("{}.tar.zst", pkg_name))
    ))?;
    println!("==> Success! Local archive created: {}.tar.zst", pkg_name);
    Ok(())
}

/// Default `--deploy`: sync the sources, start the build as a detached session on the host,
/// then watch it. Leaving the viewer never stops the build.
fn deploy_detached(
    args: &Args,
    remote: &Remote,
    pkg_name: &str,
    cfg: &BuildConfig,
    exec_command: &str,
    extra_files: &[AdditionalFile],
) -> Result<(), String> {
    println!("==> [1/4] Preparing remote deployment path on {}...", remote.host);
    remote.ensure_idle(pkg_name)?;
    if !args.no_daemon {
        match remote.daemon_touch(Some(pkg_name), args.daemon_ttl * 60) {
            Ok(d) => println!(
                "    tapepack-daemon: {}; {}",
                if d.warm { "warm cache from an earlier build (set up once, reused)" } else { "cold start" },
                if args.daemon_ttl == 0 {
                    "kept until --clear-remote-daemon".to_string()
                } else {
                    format!("cleared after {} min without use", args.daemon_ttl)
                }
            ),
            Err(e) => eprintln!("    (tapepack-daemon unavailable: {}; continuing without cache expiry)", e),
        }
    }
    remote.mkdir_workdir(pkg_name)?;

    println!("==> [2/4] Syncing package directory via rsync...");
    run_args(
        "rsync",
        &[
            "-avz".into(),
            "-e".into(),
            remote.rsh(),
            "--exclude".into(),
            ".git".into(),
            "--exclude".into(),
            "target".into(),
            "./".into(),
            format!("{}:{}/", remote.host, session::remote_workdir_rel(pkg_name)),
        ],
    )?;
    sync_additional_files(remote, pkg_name, extra_files)?;

    // the build file always goes over, even when rsync's size/mtime check would skip it
    run_args(
        "rsync",
        &[
            "-az".into(),
            "--checksum".into(),
            "-e".into(),
            remote.rsh(),
            args.file.clone(),
            format!("{}:{}/", remote.host, session::remote_workdir_rel(pkg_name)),
        ],
    )?;

    println!("==> [3/4] Starting the build as a detachable session...");
    let id = remote.start(pkg_name, &cfg.final_val, exec_command)?;
    println!("    Session: {}", id);
    println!("    (d detaches without stopping the build; re-attach with: {})", remote.reattach_cmd(&id));

    println!("==> [4/4] Attaching...");
    attach(args, remote, &id, !args.no_fetch)
}

/// Old behaviour (`--foreground` / `-t`): everything runs inside the ssh connection.
fn deploy_build(
    args: &Args,
    remote: &Remote,
    pkg_name: &str,
    cfg: &BuildConfig,
    exec_command: &str,
    extra_files: &[AdditionalFile],
) -> Result<(), String> {
    let host = &remote.host;
    let port_ssh = args.port.as_ref().map(|p| format!("-p {}", p)).unwrap_or_default();
    let port_rsync = args
        .port
        .as_ref()
        .map(|p| format!(" -e \"ssh -p {}\"", p))
        .unwrap_or_default();
    let remote_path = format!("~/temp/tapepkg/deploy/{}", pkg_name);

    println!("==> [1/5] Preparing remote deployment path on {}...", host);
    run_cmd(&format!("ssh {} {} 'mkdir -p {}'", port_ssh, host, remote_path))?;

    println!("==> [2/5] Syncing package directory via rsync...");
    run_cmd(&format!(
        "rsync -avz{} --exclude '.git' --exclude 'target' ./ {}:{}/",
        port_rsync, host, remote_path
    ))?;
    sync_additional_files(remote, pkg_name, extra_files)?;

    println!("==> [3/5] Executing remote build...");
    let remote_build = format!("cd {} && TAPEPACK_DEPLOY=1 {}", remote_path, exec_command);
    let tty = if args.tty { "-t" } else { "" };
    run_cmd(&format!("ssh {} {} {} {}", tty, port_ssh, host, shell_quote(&remote_build)))?;

    println!("==> [4/5] Auto-bundling shared library dependencies remotely...");
    fs::write(BUNDLE_SCRIPT, bundle::REMOTE_BUNDLE_SCRIPT.replace("@FINAL@", &cfg.final_val))
        .map_err(|e| e.to_string())?;
    run_cmd(&format!("rsync -avz{} {} {}:{}/", port_rsync, BUNDLE_SCRIPT, host, remote_path))?;
    run_cmd(&format!(
        "ssh {} {} 'cd {} && bash {}'",
        port_ssh, host, remote_path, BUNDLE_SCRIPT
    ))?;

    println!("==> [5/5] Archiving package...");
    fs::write(
        PACK_SCRIPT,
        bundle::REMOTE_PACK_SCRIPT
            .replace("@FINAL@", &cfg.final_val)
            .replace("@PKG@", pkg_name),
    )
    .map_err(|e| e.to_string())?;
    run_cmd(&format!("rsync -avz{} {} {}:{}/", port_rsync, PACK_SCRIPT, host, remote_path))?;
    run_cmd(&format!(
        "ssh {} {} 'cd {} && bash {}'",
        port_ssh, host, remote_path, PACK_SCRIPT
    ))?;

    run_cmd(&format!(
        "rsync -avz{} {}:{}/{}.tar.zst ./",
        port_rsync, host, remote_path, pkg_name
    ))?;
    println!("==> Success! Artifact downloaded: {}.tar.zst", pkg_name);
    Ok(())
}

fn main() {
    let args = parse_args();
    let result = run(&args);
    for f in [EXEC_SCRIPT, BUNDLE_SCRIPT, PACK_SCRIPT] {
        let _ = fs::remove_file(f);
    }
    if let Err(e) = result {
        eprintln!("Error: {}", e);
        exit(1);
    }
}
