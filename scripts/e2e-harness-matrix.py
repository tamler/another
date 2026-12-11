#!/usr/bin/env python3
"""Live harness matrix: every harness joins and gets a real message in every terminal.

Delivery is through hooks and the CLI, never the terminal. The terminal only hosts the
interactive harness. Refuses to run unless ANOTHER_MATRIX_LIVE=1. See docs/RELEASING.md.

Binaries can be replaced for the CI self-test with ANOTHER_MATRIX_BIN_<NAME> (NAME is
ANOTHER, CLAUDE, CODEX, GROK, AGY, HERDR, TMUX, CMUX, GIT), see bin().
"""
import argparse, json, os, platform, pty, re, shlex, shutil, signal, subprocess
import fcntl, select, struct, sys, termios, tempfile, threading, time, uuid
from pathlib import Path

HARNESSES = ("claude", "codex", "grok", "agy")
TERMINALS = ("herdr", "cmux", "tmux", "plain")
CELLS = tuple(f"{h}/{t}" for h in HARNESSES for t in TERMINALS)
WAKE_CELLS = tuple(f"{h}/wake" for h in HARNESSES)
# Files a harness login needs, copied (never linked) into the scratch HOME. Anything not
# listed here is not copied. There is no real-home mode: a harness that cannot log in from a
# scratch HOME (for example a keychain login) fails its cell instead of touching live config.
LOGIN_FILES = {
    "claude": [],  # API key only, see prepare_claude: no .claude.json, no .credentials.json
    "codex": [".codex/auth.json"],
    "grok": [".grok/auth.json"],
    "agy": [".gemini/antigravity-cli/antigravity-oauth-token"],  # required: missing fails the cell
}
# Removed from every scratch environment: config overrides, actor and session identity,
# terminal session ids. The cmux and herdr control clients keep the caller's environment.
SCRUB = {"ANTHROPIC_API_KEY", "ANTIGRAVITY_CONVERSATION_ID", "CODEX_HOME", "CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
         "ANOTHER_CREDENTIAL", "ANOTHER_AGENT", "ANOTHER_HOME", "HERDR_PANE_ID", "HERDR_WORKSPACE_ID",
         "TMUX", "TMUX_PANE", "CMUX_SOCKET_PASSWORD"}
SCRUB_PREFIXES = ("CMUX_", "HERDR_", "CLAUDE_CODE_", "CLAUDECODE", "CODEX_", "GROK_", "GEMINI_", "ANOTHER_",
                  "ANTHROPIC_", "ANTIGRAVITY_")
# The prompt never carries the token: the harness can only learn it from the delivered message.
# It keeps turn 1 busy with a bounded shell poll loop, so the harness is mid-turn (not idle at its
# prompt) when the runner sends. Hooks fire during that turn (PostToolUse injects mail, Stop
# continues while mail waits), and the loop itself reads the inbox, so the message arrives
# whichever of the two sees it first. Nothing is ever typed into the terminal.
PROMPT = ("Matrix check. Use your shell tool to run `another inbox` every 5 seconds (for example "
          "`for i in $(seq 1 40); do another inbox; sleep 5; done`) until a message from "
          "matrix-sender appears, stopping the loop as soon as it does. Then acknowledge that message "
          "with `another ack MESSAGE_ID` and reply to it with `another reply MESSAGE_ID --body TEXT`. "
          "TEXT must start with the token from the message and contain nothing else. Then stay idle.")
# Per-harness flags that make the scratch run non-interactive: no tool approval prompts and a
# sandbox that lets the harness write ANOTHER_HOME. Used only with a scratch HOME and a scratch
# ANOTHER_HOME, never against a live config. Verified against each tool's --help.
APPROVAL = {
    "claude": ["--permission-mode", "bypassPermissions"],
    "codex": ["--dangerously-bypass-approvals-and-sandbox", "--dangerously-bypass-hook-trust"],
    "grok": ["--always-approve"],
    "agy": ["--dangerously-skip-permissions"],
}
CODEX_NOTE = ("scratch HOME/.codex only: config.toml enables hooks and trusts the scratch project; hooks "
              "generated for this run trusted with --dangerously-bypass-hook-trust")
VERSION_FLAG = {"tmux": "-V"}  # tmux rejects --version


def bin(name):
    return os.environ.get(f"ANOTHER_MATRIX_BIN_{name.upper()}") or name


def run(argv, **kw):
    kw.setdefault("text", True)
    kw.setdefault("capture_output", True)
    kw.setdefault("timeout", 60)
    return subprocess.run(argv, **kw)


def version_of(name):
    try:
        p = run([bin(name), VERSION_FLAG.get(name, "--version")], timeout=15)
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
        # resolved: macOS /var is a symlink to /private/var and harnesses canonicalize cwd
        self.root = Path(tempfile.mkdtemp(prefix=f"matrix-{harness}-{terminal}-", dir=base)).resolve()
        self.home = self.root / "home"
        self.ahome = self.root / "another"
        self.proj = self.root / "proj"
        self.cleanups = []
        self.env = None
        self.key = None  # Anthropic API key (claude cells only); never logged or put in argv
        self.recipient = None
        self.sender = None  # (address, credential path), set by send_and_wait

    def setup(self):
        for d in (self.home, self.ahome, self.proj):
            d.mkdir(parents=True)
        src = Path(os.path.expanduser("~"))
        for rel in LOGIN_FILES[self.h]:
            if (src / rel).is_file():
                (self.home / rel).parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src / rel, self.home / rel)  # a copy, never a link
                (self.home / rel).chmod(0o600)
            elif self.h == "agy":
                raise RuntimeError(f"agy login file ~/{rel} is missing; log in with agy first")
        if self.h == "claude":
            self.prepare_claude()
        elif self.h == "codex":
            self.prepare_codex()
        # Scratch HOME and ANOTHER_HOME, with every inherited config, session and terminal
        # variable removed so nothing can point a scratch install at a live config.
        self.env = self.scratch_env()
        for argv in (["init", "-q"], ["-c", "user.name=m", "-c", "user.email=m@x", "commit", "-q",
                                      "--allow-empty", "-m", "init"]):
            p = run([bin("git"), *argv], cwd=self.proj, env=self.env)
            if p.returncode != 0:
                raise RuntimeError(f"git {argv[-1]} failed: {p.stderr.strip()}")
        self.another("init")
        self.install_hooks()

    def scratch_env(self):
        env = {k: v for k, v in os.environ.items() if k not in SCRUB and not k.startswith(SCRUB_PREFIXES)}
        env.update(HOME=str(self.home), ANOTHER_HOME=str(self.ahome))
        return env

    def prepare_claude(self):
        """API key login only. The key is read here, from --anthropic-key-file, and lives only in a
        0600 file in this cell's scratch dir plus the scratch environment of the claude process.
        The scratch ~/.claude.json pre-approves that key (last 20 characters, the form Claude Code
        stores in customApiKeyResponses.approved), skips onboarding and trusts the scratch project,
        so no interactive prompt appears."""
        kf = Path(os.path.expanduser(self.args.anthropic_key_file))
        try:
            key = kf.read_text().strip()
        except OSError:
            raise RuntimeError(f"Anthropic API key file {self.args.anthropic_key_file} is missing or unreadable")
        if not key:
            raise RuntimeError(f"Anthropic API key file {self.args.anthropic_key_file} is empty")
        self.key = key
        secret = self.root / "anthropic-key"
        fd = os.open(secret, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        with os.fdopen(fd, "w") as f:
            f.write(key)
        (self.home / ".claude").mkdir(parents=True, exist_ok=True)
        (self.home / ".claude.json").write_text(json.dumps({
            "hasCompletedOnboarding": True,
            "customApiKeyResponses": {"approved": [key[-20:]], "rejected": []},
            "projects": {str(self.proj): {"hasTrustDialogAccepted": True}},
        }))

    def prepare_codex(self):
        """Scratch CODEX home (HOME/.codex) only; the real ~/.codex is never read or written.
        config.toml enables hooks and trusts the scratch project. The hooks generated for this run
        are trusted by launching with --dangerously-bypass-hook-trust, which codex scopes to that one
        invocation and, here, to hooks that exist only in this scratch home."""
        d = self.home / ".codex"
        d.mkdir(parents=True, exist_ok=True)
        (d / "config.toml").write_text(
            "[features]\nhooks = true\n\n"
            f"[projects.{json.dumps(str(self.proj))}]\ntrust_level = \"trusted\"\n")

    def redact(self, text):
        return text.replace(self.key, "[redacted]") if self.key and text else text

    def key_launcher(self, argv):
        """argv prefixed with a 0700 scratch script that exports the key, so the key is in no
        argv, tmux server or terminal daemon environment."""
        if not self.key:
            return argv
        f = self.root / "run-claude.sh"
        f.write_text(f"#!/bin/sh\nANTHROPIC_API_KEY=$(cat {shlex.quote(str(self.root / 'anthropic-key'))})\n"
                     'export ANTHROPIC_API_KEY\nexec "$@"\n')
        f.chmod(0o700)
        return [str(f), *argv]

    def another(self, *a, check=True, timeout=60, stdin=None, credential=None):
        cred = ["--credential", str(credential)] if credential else []
        p = run([bin("another"), *cred, *a], env=self.env, cwd=self.proj, timeout=timeout, input=stdin)
        if check and p.returncode != 0:
            raise RuntimeError(f"another {' '.join(a)} failed: {(p.stderr or p.stdout).strip()}")
        return p

    def install_hooks(self):
        # Always the scratch HOME and scratch ANOTHER_HOME: the runner never writes hooks
        # into a real home. A harness that cannot log in from a scratch HOME fails its cell.
        self.another("setup", check=False)
        # setup only covers harnesses found on PATH, so a replaced or off-PATH binary would get no
        # hooks: always install this cell's own pack too (idempotent).
        p = self.another("hook", "install", "--client", self.h, check=False)
        if p.returncode != 0:
            raise RuntimeError(f"hook install failed for {self.h}: {(p.stderr or p.stdout).strip()}")
        if self.h == "claude":
            # bypassPermissions shows a one-time accept dialog that would stall an unattended cell.
            # Scratch HOME only: the real ~/.claude/settings.json is never touched.
            sf = self.home / ".claude" / "settings.json"
            try:
                cfg = json.loads(sf.read_text())
            except (OSError, ValueError):
                cfg = {}
            cfg["skipDangerousModePermissionPrompt"] = True
            sf.parent.mkdir(parents=True, exist_ok=True)
            sf.write_text(json.dumps(cfg, indent=2) + "\n")

    # terminals: each returns after the harness was started; registers its own cleanup
    def launch(self):
        getattr(self, f"launch_{self.t}")(self.harness_argv())

    def harness_argv(self):
        flags = APPROVAL[self.h]
        if self.h == "agy":
            return [bin("agy"), *flags, "-i", PROMPT]
        return [bin(self.h), *flags, PROMPT]

    def wrapped(self, argv):
        """Run argv in the scratch environment even when a terminal daemon spawns it."""
        # Always the static names too: a terminal daemon may inject them although the runner has none.
        names = SCRUB | {k for k in os.environ if k.startswith(SCRUB_PREFIXES)} | {
            "CMUX_SURFACE_ID", "CMUX_WORKSPACE_ID", "CMUX_TAB_ID", "CMUX_SOCKET_PATH"}
        unset = [x for k in sorted(names) for x in ("-u", k)]
        return ["env", *unset, f"HOME={self.home}", f"ANOTHER_HOME={self.ahome}", *self.key_launcher(argv)]

    def launch_plain(self, argv):
        pid, fd = pty.fork()
        if pid == 0:
            try:
                os.chdir(self.proj)
                fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 200, 0, 0))
                os.execvpe(argv[0], argv, {"TERM": "xterm-256color", **self.env, **({"ANTHROPIC_API_KEY": self.key} if self.key else {})})
            finally:
                os._exit(127)
        stop = threading.Event()

        def drain():
            while not stop.is_set():
                try:
                    if not select.select([fd], [], [], 0.5)[0]:
                        continue
                    if not os.read(fd, 65536):
                        return
                except OSError:
                    return
        t = threading.Thread(target=drain, daemon=True)
        t.start()
        self.cleanups.append(lambda: (stop.set(), _kill(pid), t.join(2), _close(fd)))

    def launch_tmux(self, argv):
        sock = f"matrix-{self.tag}"
        p = run([bin("tmux"), "-L", sock, "new-session", "-d", "-s", "m", "-c", str(self.proj),
                 "-x", "200", "-y", "50", "--", *self.wrapped(argv)], env=self.env)
        if p.returncode != 0:
            raise RuntimeError(f"tmux start failed: {p.stderr.strip()}")
        self.cleanups.append(lambda: run([bin("tmux"), "-L", sock, "kill-server"], env=self.env, timeout=15))

    def launch_cmux(self, argv):
        # The cmux client keeps the caller's environment (socket and config discovery);
        # only the workspace command gets the scratch HOME and ANOTHER_HOME.
        if not in_cmux():
            raise Skip("runner is not inside cmux; the cmux socket is cmuxOnly and is not changed")
        p = run([bin("cmux"), "new-workspace", "--cwd", str(self.proj), "--command",
                 shlex.join(self.wrapped(argv))])
        ref = p.stdout.strip().split()[-1] if p.stdout.strip() else ""
        if p.returncode != 0 or not ref:
            raise RuntimeError(f"cmux new-workspace failed: {(p.stderr or p.stdout).strip()}")
        self.cleanups.append(lambda: run([bin("cmux"), "close-workspace", "--workspace", ref], timeout=15))

    def shim_key(self):
        if not self.key:
            return ""
        return (f"ANTHROPIC_API_KEY=$(cat {shlex.quote(str(self.root / 'anthropic-key'))})\n"
                "export ANTHROPIC_API_KEY\n")

    def shim(self):
        """A PATH shim named like the harness. `herdr agent start --kind X -- ARGS` forwards ARGS
        to the X executable as native arguments, so scrubbing has to happen in the executable
        itself: the shim unsets inherited config, session and terminal variables, sets the
        scratch HOME and ANOTHER_HOME, then runs the real harness."""
        d = self.root / "shim"
        d.mkdir(exist_ok=True)
        real = shutil.which(bin(self.h)) or bin(self.h)
        static = " ".join(sorted(SCRUB | {"CMUX_SURFACE_ID", "CMUX_WORKSPACE_ID", "CMUX_TAB_ID", "CMUX_SOCKET_PATH"}))
        pats = "|".join(p + "*" for p in SCRUB_PREFIXES)
        script = (f"#!/bin/sh\nunset {static}\n"
                  f"for v in $(env | sed -n 's/^\\([A-Za-z_][A-Za-z0-9_]*\\)=.*/\\1/p'); do\n"
                  f"  case $v in {pats}) unset \"$v\";; esac\ndone\n"
                  f"HOME={shlex.quote(str(self.home))}; ANOTHER_HOME={shlex.quote(str(self.ahome))}\n"
                  f"export HOME ANOTHER_HOME\n: > {shlex.quote(str(self.root / 'shim-ran'))}\n{self.shim_key()}exec {shlex.quote(real)} \"$@\"\n")
        f = d / self.h
        f.write_text(script)
        f.chmod(0o755)
        return d

    def launch_herdr(self, argv):
        # The herdr client keeps the caller's HOME so it finds its own config. The workspace
        # shell gets the scratch HOME and a PATH whose first entry is the scrubbing shim.
        shim = self.shim()
        path = f"{shim}{os.pathsep}{os.environ.get('PATH', '')}"
        p = run([bin("herdr"), "workspace", "create", "--cwd", str(self.proj), "--no-focus",
                 "--env", f"HOME={self.home}", "--env", f"ANOTHER_HOME={self.ahome}",
                 "--env", f"PATH={path}"])
        if p.returncode != 0:
            raise RuntimeError(f"herdr workspace create failed: {p.stderr.strip()}")
        ws, pane = find_ids(p.stdout)
        if ws:
            self.cleanups.append(lambda: run([bin("herdr"), "workspace", "close", ws], timeout=15))
        if not pane:
            raise RuntimeError("herdr did not report a pane id")
        # Everything after -- is native arguments for the harness: the prompt, after any flags
        # harness_argv adds: the approval flag in APPROVAL (claude --permission-mode bypassPermissions,
        # codex --dangerously-bypass-approvals-and-sandbox, grok --always-approve, agy
        # --dangerously-skip-permissions), plus codex --dangerously-bypass-hook-trust and agy -i.
        q = run([bin("herdr"), "agent", "start", f"m-{self.tag}", "--kind", self.h, "--pane", pane,
                 "--", *argv[1:]])
        if q.returncode != 0:
            raise RuntimeError(f"herdr agent start failed: {q.stderr.strip()}")

    def find_recipient(self, timeout):
        """The harness's hook joins it. Wait until a new address shows up in this scratch home."""
        end = time.time() + timeout
        while time.time() < end:
            p = self.another("--json", "agent", "list", check=False)
            if p.returncode == 0:
                for addr in agent_addresses(p.stdout):
                    if not addr.startswith("matrix-sender@"):
                        return addr
            time.sleep(2)
        raise TimeoutError("harness did not join within the timeout")

    def join_sender(self):
        """The sender is a joined actor; only its credential may send."""
        out = json.loads(self.another("--json", "join", "--name", "matrix-sender").stdout)
        self.sender = (out["actor"]["name"], out["credential_path"])

    def sender_call(self, *a, check=True):
        """Run the Another CLI as the joined sender: ANOTHER_CREDENTIAL=<path> another ..."""
        cred = self.sender[1]
        env = dict(self.env, ANOTHER_CREDENTIAL=cred)
        p = run([bin("another"), *a], env=env, cwd=self.proj)
        if check and p.returncode != 0:
            raise RuntimeError(f"another {a[0]} failed: {(p.stderr or p.stdout).strip()}")
        return p

    def send(self, recipient):
        # The token comes first so it survives the 120 character inbox preview.
        body = f"matrix token {self.tag}: acknowledge this message and reply with the token"
        subject = f"matrix {self.tag}"
        p = self.sender_call("--json", "send", recipient, subject, body, check=False)
        mid = message_id(p.stdout) if p.returncode == 0 else None
        if mid:
            return mid
        # FALLBACK for v0.1.1 (no agent CLI surface yet): the adapter call with --credential.
        # Remove once the agent CLI (`another send`) is in the minimum supported release.
        req = {"major": 1, "minor": 0, "request_id": f"matrix-{self.tag}",
               "operation": {"op": "send", "to": recipient, "subject": subject, "body": body}}
        q = self.another("adapter", "call", stdin=json.dumps(req), credential=self.sender[1])
        mid = sent_message_id(q.stdout)
        if not mid:
            raise RuntimeError("send reply carried no message id")
        return mid

    def send_and_wait(self, recipient, timeout):
        self.join_sender()
        self.recipient = recipient
        self.send(recipient)
        end = time.time() + timeout
        while time.time() < end:
            verdict = self.judge()
            if verdict:
                return verdict
            time.sleep(3)
        raise TimeoutError(f"no acknowledgement of token {self.tag} within {timeout}s")

    def judge(self):
        # The agent CLI offers no view of another actor's acknowledgement without that actor's
        # credential, so a pass is a reply carrying the token, read from the sender's own inbox
        # (v0.1.1 fallback: the owner view of the sender's mailbox).
        back = self.sender_call("--json", "inbox", check=False)
        if back.returncode != 0:
            back = self.another("--json", "inbox", "--agent", self.sender[0], check=False)
        return judge(back.stdout if back.returncode == 0 else "", self.tag, self.recipient)

    def close(self):
        for fn in reversed(self.cleanups):
            try:
                fn()
            except Exception:
                pass
        shutil.rmtree(self.root, ignore_errors=True)


def in_cmux():
    return bool(os.environ.get("CMUX_SURFACE_ID") or os.environ.get("CMUX_WORKSPACE_ID"))


def _kill(pid):
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(pid, sig)
        except OSError:
            pass
        end = time.time() + 2
        while time.time() < end:
            try:
                done, _ = os.waitpid(pid, os.WNOHANG)
            except OSError:
                return
            if done:
                return
            time.sleep(0.1)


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


def agent_addresses(text):
    """Contract actors have a ULID in `name` and `<label>@<root>` in `address`."""
    try:
        rows = json.loads(text)
    except ValueError:
        return []
    if isinstance(rows, dict):
        rows = rows.get("agents", [])
    out = []
    for r in rows if isinstance(rows, list) else []:
        if isinstance(r, dict):
            a = r.get("address") or r.get("name")
            if isinstance(a, str):
                out.append(a)
    return out


def message_id(text):
    try:
        return json.loads(text)["message_id"]
    except (ValueError, KeyError, TypeError):
        return None


def sent_message_id(text):
    try:
        return json.loads(text)["result"]["projection"]["message_id"]
    except (ValueError, KeyError, TypeError):
        return None


def judge(sender_inbox, token, recipient):
    """Pass reason from real fields only: the sender's inbox holds a message from the recipient
    whose body or preview (not subject) carries the token. The agent CLI names rows `id`,
    `from`, `preview`; v0.1.1 names them `message_id`, `from`, `body`.
    """
    try:
        data = json.loads(sender_inbox)
    except ValueError:
        return None
    rows = data.get("messages") if isinstance(data, dict) else None
    for m in rows or []:
        if isinstance(m, dict) and m.get("from") == recipient and token in str(m.get("body") or m.get("preview") or ""):
            return "recipient replied with token"
    return None


def run_cell(name, args, base):
    h, t = name.split("/")
    c = Cell(h, t, args, base)
    try:
        if not shutil.which(bin(h)):
            raise Skip(f"{h} is not installed")
        if t != "plain" and not shutil.which(bin(t)):
            raise Skip(f"{t} is not installed")
        if t == "cmux" and not in_cmux():
            raise Skip("runner is not inside cmux; the cmux socket is cmuxOnly and is not changed")
        c.setup()
        c.launch()
        recipient = c.find_recipient(args.timeout)
        if t == "herdr" and not (c.root / "shim-ran").exists():
            # macOS path_helper can reorder PATH and run a harness that bypasses the scrubbing shim
            raise RuntimeError("herdr did not run the scrubbing shim (PATH was reordered); cell is not trustworthy")
        reason = c.send_and_wait(recipient, args.timeout)
        r = {"status": "pass", "reason": reason}
    except Skip as e:
        r = {"status": "skip", "reason": str(e)}
    except Exception as e:
        r = {"status": "fail", "reason": c.redact(f"{type(e).__name__}: {e}")[:400]}
    finally:
        c.close()
    if h == "claude" and r["status"] != "skip":
        r["auth"] = "api-key"
    if h == "codex" and r["status"] != "skip":
        r["notes"] = CODEX_NOTE
    return r


def run_wake(name, args, base):
    """Idle-wake case. STUB: always a skip until the resume driver is wired (see docs/RELEASING.md)."""
    h = name.split("/")[0]
    c = None  # the stub makes no scratch cell, so it needs no credentials
    try:
        if not shutil.which(bin(h)):
            raise Skip(f"{h} is not installed")
        p = run([bin("another"), "wake", "--help"], timeout=15)
        if p.returncode != 0 or "resume" not in (p.stdout + p.stderr).lower():
            raise Skip("this build has no headless resume wake (aac-wake)")
        raise Skip("resume wake driver not wired for this harness yet")
    except Skip as e:
        return {"status": "skip", "reason": str(e)}
    except Exception as e:
        text = f"{type(e).__name__}: {e}"
        return {"status": "fail", "reason": (c.redact(text) if c else text)[:400]}
    finally:
        if c:
            c.close()


def git_out(*a):
    p = run([bin("git"), *a], timeout=30)
    if p.returncode != 0:
        raise RuntimeError(f"git {' '.join(a)} failed: {p.stderr.strip()}")
    return p.stdout.strip()


def cargo_version(root):
    m = re.search(r'^version\s*=\s*"([^"]+)"', (root / "Cargo.toml").read_text(), re.M)
    return m.group(1) if m else "0.0.0"


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--cell", action="append", help="run only this cell (repeatable), e.g. claude/tmux")
    ap.add_argument("--allow-skip", action="append", default=[], metavar="CELL",
                    help="a skip in this cell does not fail the run (repeatable; 'harness/terminal')")
    ap.add_argument("--anthropic-key-file", default="~/.config/anthropic/key", metavar="PATH",
                    help="Anthropic API key for claude cells (never the subscription login)")
    ap.add_argument("--timeout", type=int, default=240, help="seconds to join and to be acknowledged")
    ap.add_argument("--out-dir", help="default: <repo>/release-gate")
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
    dirty = bool(git_out("-C", str(root), "status", "--porcelain", "--", ".", ":(exclude)release-gate"))
    version = args.version or cargo_version(root)
    base = str(Path(tempfile.mkdtemp(prefix="another-matrix-")).resolve())
    results = {}
    try:
        for name in cells:
            runner = run_wake if name.endswith("/wake") else run_cell
            results[name] = runner(name, args, base)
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
        "tools": tools,
        "allowed_skips": sorted(args.allow_skip),
        "finished": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "cells": results,
    }
    out = Path(args.out_dir) if args.out_dir else root / "release-gate"
    out.mkdir(parents=True, exist_ok=True)
    path = out / f"{version}-{sha[:12]}.json"
    path.write_text(json.dumps(record, indent=2, sort_keys=True) + "\n")
    print(f"record: {path}")
    bad = [n for n, r in results.items()
           if r["status"] == "fail"
           or (r["status"] == "skip" and n not in args.allow_skip and not n.endswith("/wake"))]
    if bad:
        print("not passing: " + ", ".join(bad), file=sys.stderr)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
