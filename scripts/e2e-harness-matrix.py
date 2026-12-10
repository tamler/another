#!/usr/bin/env python3
"""Live harness matrix: every harness joins and gets a real message in every terminal.

Delivery is through hooks and the CLI, never the terminal. The terminal only hosts the
interactive harness. Refuses to run unless ANOTHER_MATRIX_LIVE=1. See docs/RELEASING.md.

Binaries can be replaced for the CI self-test with ANOTHER_MATRIX_BIN_<NAME> (NAME is
ANOTHER, CLAUDE, CODEX, GROK, AGY, HERDR, TMUX, CMUX, GIT), see bin().
"""
import argparse, json, os, platform, pty, re, shlex, shutil, signal, subprocess
import sys, tempfile, time, uuid
from pathlib import Path

HARNESSES = ("claude", "codex", "grok", "agy")
TERMINALS = ("herdr", "cmux", "tmux", "plain")
CELLS = tuple(f"{h}/{t}" for h in HARNESSES for t in TERMINALS)
WAKE_CELLS = tuple(f"{h}/wake" for h in HARNESSES)
PASS_REASONS = ("recipient acknowledged", "recipient replied with token")
# Files a harness login needs, copied (never linked) into the scratch HOME. Anything not
# listed here is not copied. A harness that cannot log in from a scratch HOME needs
# --real-home <harness>, which runs it in the real home and says so in the record.
LOGIN_FILES = {
    "claude": [".claude.json", ".claude/.credentials.json"],
    "codex": [".codex/auth.json"],
    "grok": [".grok/auth.json"],
    "agy": [".gemini/oauth_creds.json", ".gemini/google_accounts.json"],
}
PROMPT = ("Matrix check. When Another shows you a message that contains the token {token}, "
          "run `another ack` on it and reply with the token. Then stay idle.")


def bin(name):
    return os.environ.get(f"ANOTHER_MATRIX_BIN_{name.upper()}") or name


def run(argv, **kw):
    kw.setdefault("text", True)
    kw.setdefault("capture_output", True)
    kw.setdefault("timeout", 60)
    return subprocess.run(argv, **kw)


def version_of(name):
    try:
        p = run([bin(name), "--version"], timeout=15)
        out = (p.stdout or p.stderr).strip().splitlines()
        return out[0] if p.returncode == 0 and out else None
    except (OSError, subprocess.SubprocessError):
        return None


class Skip(Exception):
    pass


class Cell:
    """One live session. Owns its scratch dirs and every process it starts."""

    def __init__(self, harness, terminal, args, base):
        self.h, self.t, self.args = harness, terminal, args
        self.tag = uuid.uuid4().hex[:8]
        self.root = Path(tempfile.mkdtemp(prefix=f"matrix-{harness}-{terminal}-", dir=base))
        self.home = self.root / "home"
        self.ahome = self.root / "another"
        self.proj = self.root / "proj"
        self.cleanups = []
        self.env = None

    def setup(self):
        for d in (self.home, self.ahome, self.proj):
            d.mkdir(parents=True)
        real = self.h in self.args.real_home
        if real:
            home = Path(os.path.expanduser("~"))
        else:
            home = self.home
            src = Path(os.path.expanduser("~"))
            for rel in LOGIN_FILES[self.h]:
                if (src / rel).is_file():
                    (home / rel).parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(src / rel, home / rel)
        self.env = dict(os.environ, HOME=str(home), ANOTHER_HOME=str(self.ahome))
        if self.t != "cmux":
            self.env.pop("CMUX_SOCKET_PASSWORD", None)
        run([bin("git"), "init", "-q"], cwd=self.proj)
        run([bin("git"), "-c", "user.name=m", "-c", "user.email=m@x", "commit", "-q",
             "--allow-empty", "-m", "init"], cwd=self.proj)
        self.another("init")
        self.install_hooks(real)

    def another(self, *a, check=True, timeout=60):
        p = run([bin("another"), *a], env=self.env, cwd=self.proj, timeout=timeout)
        if check and p.returncode != 0:
            raise RuntimeError(f"another {' '.join(a)} failed: {(p.stderr or p.stdout).strip()[:300]}")
        return p

    def install_hooks(self, real):
        if real and not self.args.real_home_install:
            raise Skip(f"{self.h} runs in the real home; hooks must already be installed "
                       "(pass --real-home-install to let the runner install them)")
        p = self.another("setup", check=False)
        if p.returncode != 0:
            p = self.another("hook", "install", "--client", self.h, check=False)
        if p.returncode != 0:
            raise RuntimeError(f"hook install failed for {self.h}: {(p.stderr or p.stdout).strip()[:300]}")

    # terminals: each returns after the harness was started; registers its own cleanup
    def launch(self):
        argv = self.harness_argv()
        getattr(self, f"launch_{self.t}")(argv)

    def harness_argv(self):
        return [bin(self.h), PROMPT.format(token=self.tag)]

    def launch_plain(self, argv):
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(self.proj)
            os.execvpe(argv[0], argv, self.env)
        self.cleanups.append(lambda: (_kill(pid), _close(fd)))
        self.drain_fd = fd

    def launch_tmux(self, argv):
        sock = f"matrix-{self.tag}"
        cmd = shlex.join(argv)
        p = run([bin("tmux"), "-L", sock, "new-session", "-d", "-s", "m", "-c", str(self.proj),
                 "-x", "200", "-y", "50", *[f"-e{k}={self.env[k]}" for k in ("HOME", "ANOTHER_HOME")], cmd],
                env=self.env)
        if p.returncode != 0:
            raise RuntimeError(f"tmux start failed: {p.stderr.strip()[:200]}")
        self.cleanups.append(lambda: run([bin("tmux"), "-L", sock, "kill-server"], timeout=15))

    def launch_cmux(self, argv):
        if not os.environ.get("CMUX_SURFACE_ID") and not os.environ.get("CMUX_WORKSPACE_ID"):
            raise Skip("runner is not inside cmux; the cmux socket is cmuxOnly and is not changed")
        p = run([bin("cmux"), "new-workspace", "--cwd", str(self.proj), "--command", shlex.join(argv)],
                env=self.env)
        if p.returncode != 0:
            raise RuntimeError(f"cmux new-workspace failed: {p.stderr.strip()[:200]}")
        ref = p.stdout.strip().split()[-1] if p.stdout.strip() else ""
        self.cleanups.append(lambda: run([bin("cmux"), "close-workspace", "--workspace", ref], timeout=15))

    def launch_herdr(self, argv):
        p = run([bin("herdr"), "workspace", "create", "--cwd", str(self.proj), "--no-focus",
                 "--env", f"HOME={self.env['HOME']}", "--env", f"ANOTHER_HOME={self.ahome}"], env=self.env)
        if p.returncode != 0:
            raise RuntimeError(f"herdr workspace create failed: {p.stderr.strip()[:200]}")
        ws, pane = find_ids(p.stdout)
        if ws:
            self.cleanups.append(lambda: run([bin("herdr"), "workspace", "close", ws], timeout=15))
        if not pane:
            raise RuntimeError("herdr did not report a pane id")
        q = run([bin("herdr"), "agent", "start", f"m-{self.tag}", "--kind", self.h, "--pane", pane,
                 "--", argv[1]], env=self.env)
        if q.returncode != 0:
            raise RuntimeError(f"herdr agent start failed: {q.stderr.strip()[:200]}")

    def find_recipient(self, timeout):
        """The harness's hook joins it. Wait until a new agent shows up in this scratch home."""
        end = time.time() + timeout
        while time.time() < end:
            p = self.another("--json", "agent", "list", check=False)
            if p.returncode == 0:
                for name in agent_names(p.stdout):
                    if not name.startswith("matrix-sender"):
                        return name
            time.sleep(2)
        raise TimeoutError("harness did not join within the timeout")

    def send_and_wait(self, recipient, timeout):
        self.another("agent", "register", "matrix-sender", "--program", "other", "--project", str(self.proj))
        body = f"matrix token {self.tag}: acknowledge and reply with the token"
        p = self.another("--json", "send", "--from", "matrix-sender", "--to", recipient,
                         "--subject", f"matrix {self.tag}", "--body", body, "--ack")
        end = time.time() + timeout
        while time.time() < end:
            q = self.another("--json", "threads", check=False)
            verdict = judge(q.stdout, self.tag, p.stdout) if q.returncode == 0 else None
            if verdict:
                return verdict
            time.sleep(3)
        raise TimeoutError(f"no acknowledgement of token {self.tag} within {timeout}s")

    def close(self):
        for fn in reversed(self.cleanups):
            try:
                fn()
            except Exception:
                pass
        shutil.rmtree(self.root, ignore_errors=True)


def _kill(pid):
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.kill(pid, sig)
            time.sleep(0.5)
            os.waitpid(pid, os.WNOHANG)
        except OSError:
            return


def _close(fd):
    try:
        os.close(fd)
    except OSError:
        pass


def find_ids(text):
    try:
        data = json.loads(text)
    except ValueError:
        return None, None
    found = {}

    def walk(o):
        if isinstance(o, dict):
            for k, v in o.items():
                if isinstance(v, str) and k in ("workspace_id", "pane_id"):
                    found.setdefault(k, v)
                else:
                    walk(v)
        elif isinstance(o, list):
            for v in o:
                walk(v)
    walk(data)
    return found.get("workspace_id"), found.get("pane_id")


def agent_names(text):
    try:
        data = json.loads(text)
    except ValueError:
        return []
    rows = data.get("agents", data) if isinstance(data, dict) else data
    return [r["name"] for r in rows if isinstance(r, dict) and isinstance(r.get("name"), str)]


def judge(threads_json, token, sent_json):
    """Pass reason when a recipient message carries the token, or the send is acknowledged."""
    try:
        data = json.loads(threads_json)
    except ValueError:
        return None
    hit = []

    def walk(o):
        if isinstance(o, dict):
            if token in json.dumps(o) and str(o.get("from", "")).split("@")[0] not in ("", "matrix-sender") \
                    and any(token in str(v) for v in o.values()):
                hit.append("recipient replied with token")
            if token in json.dumps(o) and (o.get("acked") is True or o.get("acknowledged") is True
                                           or o.get("ack_state") in ("acked", "acknowledged")):
                hit.append("recipient acknowledged")
            for v in o.values():
                walk(v)
        elif isinstance(o, list):
            for v in o:
                walk(v)
    walk(data)
    return hit[0] if hit else None


def run_cell(name, args, base):
    h, t = name.split("/")
    c = Cell(h, t, args, base)
    try:
        if not shutil.which(bin(h)):
            raise Skip(f"{h} is not installed")
        if t != "plain" and not shutil.which(bin(t)):
            raise Skip(f"{t} is not installed")
        c.setup()
        if t == "cmux" and not (os.environ.get("CMUX_SURFACE_ID") or os.environ.get("CMUX_WORKSPACE_ID")):
            raise Skip("runner is not inside cmux; the cmux socket is cmuxOnly and is not changed")
        c.launch()
        recipient = c.find_recipient(args.timeout)
        reason = c.send_and_wait(recipient, args.timeout)
        return {"status": "pass", "reason": reason}
    except Skip as e:
        return {"status": "skip", "reason": str(e)}
    except Exception as e:
        return {"status": "fail", "reason": f"{type(e).__name__}: {e}"[:400]}
    finally:
        c.close()


def run_wake(name, args, base):
    """Idle-wake case: needs aac-wake's headless resume path. Skips until that exists."""
    h = name.split("/")[0]
    try:
        if not shutil.which(bin(h)):
            raise Skip(f"{h} is not installed")
        p = run([bin("another"), "wake", "--help"], timeout=15)
        if p.returncode != 0 or "resume" not in (p.stdout + p.stderr).lower():
            raise Skip("this build has no headless resume wake (aac-wake)")
        c = Cell(h, "plain", args, base)
        try:
            c.setup()
            raise Skip("resume wake driver not wired for this harness yet")
        finally:
            c.close()
    except Skip as e:
        return {"status": "skip", "reason": str(e)}
    except Exception as e:
        return {"status": "fail", "reason": f"{type(e).__name__}: {e}"[:400]}


def git_out(*a):
    return run([bin("git"), *a], timeout=30).stdout.strip()


def cargo_version(root):
    m = re.search(r'^version\s*=\s*"([^"]+)"', (root / "Cargo.toml").read_text(), re.M)
    return m.group(1) if m else "0.0.0"


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--cell", action="append", help="run only this cell (repeatable), e.g. claude/tmux")
    ap.add_argument("--allow-skip", action="append", default=[], metavar="CELL",
                    help="a skip in this cell does not fail the run (repeatable; 'harness/terminal')")
    ap.add_argument("--real-home", action="append", default=[], choices=HARNESSES,
                    help="run this harness in the real HOME because it cannot log in from a scratch one")
    ap.add_argument("--real-home-install", action="store_true",
                    help="with --real-home, let the runner install hooks in the real home")
    ap.add_argument("--timeout", type=int, default=240, help="seconds to join and to be acknowledged")
    ap.add_argument("--out-dir", default="release-gate")
    ap.add_argument("--version")
    ap.add_argument("--no-wake", action="store_true", help="leave out the idle-wake cases")
    ap.add_argument("--dry-run", action="store_true", help="list cells and exit")
    args = ap.parse_args(argv)
    cells = list(args.cell or CELLS)
    wakes = [] if args.no_wake or args.cell else list(WAKE_CELLS)
    for c in cells + wakes + args.allow_skip:
        if c not in CELLS + WAKE_CELLS:
            ap.error(f"unknown cell {c}")
    if args.dry_run:
        print("\n".join(cells + wakes))
        return 0
    if os.environ.get("ANOTHER_MATRIX_LIVE") != "1":
        print("Refusing to run: this starts live harness sessions. Set ANOTHER_MATRIX_LIVE=1.", file=sys.stderr)
        return 2
    root = Path(__file__).resolve().parent.parent
    sha = git_out("-C", str(root), "rev-parse", "HEAD")
    dirty = bool(git_out("-C", str(root), "status", "--porcelain"))
    version = args.version or cargo_version(root)
    base = tempfile.mkdtemp(prefix="another-matrix-")
    results = {}
    try:
        for name in cells:
            results[name] = run_cell(name, args, base)
            print(f"{name}: {results[name]['status']} ({results[name]['reason']})", flush=True)
        for name in wakes:
            results[name] = run_wake(name, args, base)
            print(f"{name}: {results[name]['status']} ({results[name]['reason']})", flush=True)
    finally:
        shutil.rmtree(base, ignore_errors=True)
    tools = {t: version_of(t) or "" for t in ("another", "git", *HARNESSES, "herdr", "cmux", "tmux")}
    record = {
        "schema": 1, "kind": "live", "commit": sha, "version": version, "dirty_tree": dirty,
        "host": {"system": platform.system(), "machine": platform.machine(), "release": platform.release()},
        "tools": tools, "real_home": sorted(args.real_home),
        "allowed_skips": sorted(args.allow_skip),
        "finished": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "cells": results,
    }
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)
    path = out / f"{version}-{sha[:12]}.json"
    path.write_text(json.dumps(record, indent=2, sort_keys=True) + "\n")
    print(f"record: {path}")
    bad = [n for n, r in results.items()
           if r["status"] == "fail" or (r["status"] == "skip" and n not in args.allow_skip)]
    if bad:
        print("not passing: " + ", ".join(bad), file=sys.stderr)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
