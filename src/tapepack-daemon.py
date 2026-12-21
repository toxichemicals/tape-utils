#!/usr/bin/env python3
"""tapepack-daemon -- housekeeping for the remote (ssh) build host of `tapepack --deploy`.

tapepack ships this script over ssh and runs it with python3 on the host, so the host's CPU
architecture does not matter. It keeps the per-package work directories, the per-package cache
and the finished build sessions around while you keep using them, so repeated deploys during
development can jump straight back in (no re-cloning of git repos, no re-downloading):

    ~/temp/tapepkg/deploy/<pkg>     synced sources + build tree
    ~/temp/tapepkg/cache/<pkg>      free-form cache for build.me ($TAPEPACK_CACHE)
    ~/temp/tapepkg/sessions/<id>    build logs and artifacts

After TTL seconds without use (a deploy, --attach or --fetch counts as use) everything is cleared.
A build that is still running is never touched and keeps the cache alive.

    tapepack-daemon.py touch --ttl SECONDS [--pkg NAME]   mark as used, start the sweeper
    tapepack-daemon.py clear                              clear now (tapepack --clear-remote-daemon)
    tapepack-daemon.py serve                              the background sweeper (internal)
"""
import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import time
import warnings

warnings.simplefilter("ignore")

HOME = os.path.expanduser("~")
BASE = os.path.join(HOME, "temp", "tapepkg")
DDIR = os.path.join(BASE, "daemon")
LEASE = os.path.join(DDIR, "lease.json")
PIDF = os.path.join(DDIR, "daemon.pid")
LOG = os.path.join(DDIR, "daemon.log")
SWEEP = float(os.environ.get("TAPEPACK_DAEMON_SWEEP") or 15)
DEFAULT_TTL = 3600


def now():
    return time.time()


def me():
    """Short hash of this script: a daemon started from an older copy gets replaced."""
    try:
        with open(os.path.abspath(__file__), "rb") as f:
            return hashlib.sha1(f.read()).hexdigest()[:12]
    except OSError:
        return "?"


def log(msg):
    try:
        with open(LOG, "a") as f:
            f.write("%s %s\n" % (time.strftime("%Y-%m-%dT%H:%M:%S"), msg))
    except OSError:
        pass


def read(path):
    try:
        with open(path) as f:
            return f.read().strip()
    except (OSError, ValueError):
        return None


def read_json(path):
    try:
        data = json.loads(read(path) or "{}")
        return data if isinstance(data, dict) else {}
    except ValueError:
        return {}


def write_json(path, data):
    tmp = path + ".tmp"
    with open(tmp, "w") as f:
        json.dump(data, f)
    os.replace(tmp, path)


def listdir(path):
    try:
        return sorted(os.listdir(path))
    except OSError:
        return []


def nonempty(path):
    return os.path.isdir(path) and bool(listdir(path))


def alive(pid):
    if not isinstance(pid, int) or pid <= 0:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False
    try:  # a zombie is not alive
        with open("/proc/%d/stat" % pid) as f:
            if f.read().rsplit(")", 1)[1].split()[0] == "Z":
                return False
    except (OSError, IndexError):
        pass
    return True


def is_daemon(pid):
    """Guards against a recycled pid: only treat the process as ours if it looks like us."""
    try:
        with open("/proc/%d/cmdline" % pid, "rb") as f:
            return b"tapepack-daemon" in f.read()
    except OSError:
        return True  # no /proc: trust the pid file


def meta(d):
    out = {}
    for line in (read(os.path.join(d, "meta")) or "").splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            out[k] = v
    return out


def running():
    """[(session id, package)] of builds that are still running."""
    root = os.path.join(BASE, "sessions")
    res = []
    for name in listdir(root):
        d = os.path.join(root, name)
        if read(os.path.join(d, "status")) != "running":
            continue
        pid = read(os.path.join(d, "pid"))
        if pid and pid.isdigit() and not alive(int(pid)):
            continue  # runner died without reporting: not running any more
        res.append((name, meta(d).get("pkg", "")))
    return res


def rm(path):
    try:
        if os.path.isdir(path) and not os.path.islink(path):
            def fix(func, p, exc):
                try:
                    os.chmod(os.path.dirname(p), 0o700)
                    os.chmod(p, 0o700)
                    func(p)
                except OSError:
                    pass
            shutil.rmtree(path, onerror=fix)
        else:
            os.remove(path)
    except OSError:
        pass


def clear_all():
    busy = running()
    busy_pkgs = set(p for _, p in busy)
    busy_ids = set(i for i, _ in busy)
    n = {"deploy": 0, "cache": 0, "sessions": 0}
    for sub in ("deploy", "cache"):
        root = os.path.join(BASE, sub)
        for name in listdir(root):
            if name in busy_pkgs:
                continue
            rm(os.path.join(root, name))
            n[sub] += 1
    root = os.path.join(BASE, "sessions")
    for name in listdir(root):
        if name in busy_ids:
            continue
        rm(os.path.join(root, name))
        n["sessions"] += 1
    return n, busy


def stop_daemon():
    info = read_json(PIDF)
    pid = info.get("pid")
    if alive(pid) and is_daemon(pid) and pid != os.getpid():
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    rm(PIDF)


def ensure_daemon():
    ver = me()
    info = read_json(PIDF)
    pid = info.get("pid")
    if alive(pid) and is_daemon(pid):
        if info.get("ver") == ver:
            return pid
        try:
            os.kill(pid, signal.SIGTERM)  # started from an older copy of this script
        except OSError:
            pass
    out = open(LOG, "ab")
    p = subprocess.Popen(
        [sys.executable, os.path.abspath(__file__), "serve"],
        stdin=subprocess.DEVNULL, stdout=out, stderr=out,
        start_new_session=True, close_fds=True,
    )
    write_json(PIDF, {"pid": p.pid, "ver": ver})
    return p.pid


def cmd_touch(argv):
    ttl, pkg, i = DEFAULT_TTL, None, 0
    try:
        while i < len(argv):
            if argv[i] == "--ttl":
                ttl = int(argv[i + 1])
            elif argv[i] == "--pkg":
                pkg = argv[i + 1]
            else:
                raise ValueError(argv[i])
            i += 2
    except (ValueError, IndexError):
        sys.stderr.write("usage: tapepack-daemon.py touch --ttl SECONDS [--pkg NAME]\n")
        return 2
    if pkg is not None and (not pkg or pkg in (".", "..") or "/" in pkg or "\0" in pkg):
        sys.stderr.write("invalid package name\n")
        return 2
    os.makedirs(DDIR, exist_ok=True)
    warm = 0
    if pkg:
        warm = int(nonempty(os.path.join(BASE, "cache", pkg)) or nonempty(os.path.join(BASE, "deploy", pkg)))
        os.makedirs(os.path.join(BASE, "cache", pkg), exist_ok=True)
    write_json(LEASE, {"last_used": now(), "ttl": ttl})
    if ttl > 0:
        ensure_daemon()
    else:
        stop_daemon()  # keep forever: nothing to sweep
    print("DAEMON %d %d" % (int(now() + ttl) if ttl > 0 else 0, warm))
    sys.stdout.flush()
    return 0


def cmd_clear(_argv):
    n, busy = clear_all()
    for sid, _ in busy:
        print("RUNNING %s" % sid)
    print("CLEARED %d %d %d" % (n["deploy"], n["cache"], n["sessions"]))
    if not busy:
        stop_daemon()
        rm(LEASE)
    sys.stdout.flush()
    return 0


def cmd_serve(_argv):
    while True:
        time.sleep(SWEEP)
        if read_json(PIDF).get("pid") != os.getpid():
            return 0  # replaced, or cleared and stopped
        lease = read_json(LEASE)
        ttl = lease.get("ttl", DEFAULT_TTL)
        if not isinstance(ttl, (int, float)) or ttl <= 0:
            rm(PIDF)
            return 0
        if running():
            lease["last_used"] = now()  # a build in progress is use
            try:
                write_json(LEASE, lease)
            except OSError:
                pass
            continue
        if now() - lease.get("last_used", 0) >= ttl:
            n, _ = clear_all()
            log("idle for %ds: cleared %d workdirs, %d caches, %d sessions" % (ttl, n["deploy"], n["cache"], n["sessions"]))
            rm(LEASE)
            rm(PIDF)
            return 0


def main(argv):
    cmd = argv[1] if len(argv) > 1 else ""
    if cmd == "touch":
        return cmd_touch(argv[2:])
    if cmd == "clear":
        return cmd_clear(argv[2:])
    if cmd == "serve":
        return cmd_serve(argv[2:])
    sys.stderr.write(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
