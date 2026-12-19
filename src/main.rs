mod bundle;
mod config;
mod deps;
mod util;

use config::BuildConfig;
use std::env;
use std::fs;
use std::path::Path;
use std::process::exit;
use util::{run_cmd, shell_quote};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const EXEC_SCRIPT: &str = ".tape_exec_script.sh";
const BUNDLE_SCRIPT: &str = ".tape_bundle_script.sh";
const PACK_SCRIPT: &str = ".tape_pack_script.sh";

const USAGE: &str = "Usage: tapepack [options]

Builds the package described by ./build.me into <dirname>.tar.zst

Options:
  -d, --deploy HOST   Build on a remote SSH host (user@host)
  -p, --port PORT     SSH port for --deploy
  -f, --file FILE     Build file to use (default: build.me)
      --skip-deps     Do not verify dependencies from build.me
  -y, --yes           Install missing apt/pacman packages without asking
      --no-install    Never offer to install missing packages
  -t, --tty           Allocate a terminal for the remote build (lets sudo ask for a password)
  -V, --version       Show version
  -h, --help          Show this help

build.me directives:
  name=<pkg>                 package name (default: current directory name)
  exec=<cmd|inline>          build command (inline = use the inscript block)
  final=<dir>                directory that becomes the package root (default: dist)
  dep-on-pkg-apt=<pkgs>      required apt/dpkg packages (checked on Debian-family hosts)
  dep-on-pkg-pacman=<pkgs>   required pacman packages (checked on Arch-family hosts)
  dep-on-command=<cmds>      commands that must exist on PATH
  inscript { ... }           inline build script
";

struct Args {
    deploy: Option<String>,
    port: Option<String>,
    file: String,
    skip_deps: bool,
    install: deps::InstallMode,
    tty: bool,
}

fn parse_args() -> Args {
    let mut a = Args { deploy: None, port: None, file: "build.me".into(), skip_deps: false, install: deps::InstallMode::Ask, tty: false };
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        let (key, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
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
            "--skip-deps" => a.skip_deps = true,
            "-y" | "--yes" => a.install = deps::InstallMode::Yes,
            "--no-install" => a.install = deps::InstallMode::No,
            "-t" | "--tty" => a.tty = true,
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
    a
}

fn run(args: &Args) -> Result<(), String> {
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

    if !args.skip_deps && deps::has_deps(&cfg) {
        let target = match &args.deploy {
            Some(h) => format!("remote host {}", h),
            None => "local host".to_string(),
        };
        println!("==> Checking build dependencies on {}...", target);
        let remote = args.deploy.as_deref().map(|h| (h, args.port.as_deref()));
        deps::verify(&cfg, remote, args.install)?;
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

    match &args.deploy {
        Some(host) => deploy_build(args, host, &pkg_name, &cfg, &exec_command),
        None => local_build(&current, &pkg_name, &cfg, &exec_command),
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

fn deploy_build(
    args: &Args,
    host: &str,
    pkg_name: &str,
    cfg: &BuildConfig,
    exec_command: &str,
) -> Result<(), String> {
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

    println!("==> [3/5] Executing remote build...");
    let remote_build = format!("cd {} && {}", remote_path, exec_command);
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
