#!/usr/bin/env python3
"""Live harness matrix: every harness joins and gets a real message in every terminal.

Delivery is through hooks and the CLI, never the terminal. The terminal only hosts the
interactive harness. Refuses to run unless ANOTHER_MATRIX_LIVE=1. See docs/RELEASING.md.

Binaries can be replaced for the CI self-test with ANOTHER_MATRIX_BIN_<NAME> (NAME is
ANOTHER, CLAUDE, CODEX, GROK, AGY, HERDR, TMUX, CMUX, GIT), see bin().
"""
import argparse, hashlib, json, os, platform, pty, re, shlex, shutil, signal, subprocess
import fcntl, select, struct, sys, termios, tempfile, threading, time, uuid
import stat
from contextlib import contextmanager
from pathlib import Path

HARNESSES = ("claude", "codex", "grok", "agy")
TERMINALS = ("herdr", "cmux", "tmux", "plain")
CELLS = tuple(f"{h}/{t}" for h in HARNESSES for t in TERMINALS)
WAKE_CELLS = tuple(f"{h}/wake" for h in HARNESSES)
HOOK_PATHS = {
    "claude": (".claude/settings.json", ".claude/settings.json"),
    "codex": (".codex/hooks.json", ".codex/hooks.json"),
    "grok": (".grok/hooks/another.json", ".grok/hooks/another.json"),
    "agy": (".gemini/config/hooks.json", ".agents/hooks.json"),
}
PROTECTED_CONFIG = (".claude/settings.json", ".codex/config.toml", ".codex/hooks.json",
                    ".grok/config.toml", ".grok/trusted_folders.toml", ".gemini/config/hooks.json",
                    ".gemini/antigravity-cli/settings.json")
# Removed from each harness environment: config overrides, actor and session identity,
# terminal session ids. The cmux control client keeps the caller's environment.
SCRUB = {"ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_ENTRYPOINT",
         "ANTIGRAVITY_CONVERSATION_ID", "CODEX_HOME", "CLAUDE_CONFIG_DIR",
         "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR",
         "ANOTHER_CREDENTIAL", "ANOTHER_AGENT", "ANOTHER_HOME", "HERDR_PANE_ID", "HERDR_WORKSPACE_ID",
         "TMUX", "TMUX_PANE", "CMUX_SOCKET_PASSWORD"}
SCRUB_PREFIXES = ("CMUX_", "HERDR_", "CLAUDE_CODE_", "CLAUDECODE", "CODEX_", "GROK_", "GEMINI_", "ANOTHER_",
                  "ANTHROPIC_", "ANTIGRAVITY_")
# The prompt never carries the token: the harness can only learn it from the delivered message.
# Each call is a single CLI command so it can pass the native shell guard.
PROMPT = ("Matrix check. Poll for a message from matrix-sender with separate shell tool "
          "calls to `{another} inbox`. {polling} Run each command by itself using the exact absolute executable "
          "path shown. When the message appears, acknowledge it with `{another} ack MESSAGE_ID` "
          "and reply to it with `{another} reply MESSAGE_ID --body TEXT`. "
          "TEXT must start with the token from the message and contain nothing else. Then stay idle.")
# Per-harness flags that make the scratch run non-interactive: no tool approval prompts and a
# sandbox that lets the harness write ANOTHER_HOME. Verified against each tool's --help.
APPROVAL = {
    "claude": ["--permission-mode", "bypassPermissions"],
    "codex": ["--dangerously-bypass-approvals-and-sandbox", "--dangerously-bypass-hook-trust"],
    "grok": ["--always-approve"],
    "agy": ["--dangerously-skip-permissions"],
}
CODEX_NOTE = "Project hooks are enabled with --dangerously-bypass-hook-trust for this session, including personal hooks."
HERDR_FIRST_TURN_JOIN = {"claude": False, "codex": True, "grok": False, "agy": True}
CLI_TIMEOUT = 60
HERDR_TIMEOUT = 15
VERSION_FLAG = {"tmux": "-V"}  # tmux rejects --version
INTERRUPTS = (signal.SIGHUP, signal.SIGINT, signal.SIGTERM)
SCREEN_LINES = "40"
SCREEN_BYTES = 4096
TERMINAL_ESCAPE = re.compile(
    r"(?:\x1b\[|\x9b)[0-?]*[ -/]*[@-~]"
    r"|(?:\x1b[\]PX^_]|[\x90\x98\x9d-\x9f]).*?(?:\x07|\x1b\\|\x9c|\Z)"
    r"|\x1b[ -/]*[@-~]", re.S)


def screen_tail(text):
    text = TERMINAL_ESCAPE.sub("", text)
    text = re.sub(r"[\x00-\x08\x0b-\x0c\x0e-\x1f\x7f-\x9f]", "", text)
    # Keep the token families and credential fields covered by tester-feedback.mjs.
    text = re.sub(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|\Z)",
                  "<private-key>", text, flags=re.S)
    text = re.sub(
        r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|"
        r"glpat-[A-Za-z0-9_-]{20,}|sk-[A-Za-z0-9_-]{16,}|xox[abprs]-[A-Za-z0-9-]{10,}|"
        r"(?:AKIA|ASIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35}|npm_[A-Za-z0-9]{36}|"
        r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})", "<token>", text)
    text = re.sub(r"\b(Bearer|Basic)[ \t]+[A-Za-z0-9._~+/=-]{8,}", r"\1 <token>", text, flags=re.I)
    text = re.sub(r"""\b(authorization["']?[ \t]*[=:][ \t]*)(?:"[^"\r\n]*"?|'[^'\r\n]*'?|[^\r\n]+)""",
                  r"\1<redacted>", text, flags=re.I)
    text = re.sub(
        r"""\b([\w.-]*(?:token|secret|passw(?:or)?d|api[_-]?key|access[_-]?key|private[_-]?key|"""
        r"""credential)[\w.-]*["']?[ \t]*[=:][ \t]*)(?:"(?:\\.|[^"\\\r\n])*"?|"""
        r"""'(?:\\.|[^'\\\r\n])*'?|[^\s,;&"'{}\[\]]+)""",
        r"\1<redacted>", text, flags=re.I)
    text = re.sub(r"\b([a-z][a-z0-9+.-]*://)[^\s/@]+@", r"\1<redacted>@", text, flags=re.I)
    text = re.sub(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}",
                  "<email>", text)
    tail = "\n".join(text.rstrip().splitlines()[-int(SCREEN_LINES):])
    return tail.encode("utf-8")[-SCREEN_BYTES:].decode("utf-8", errors="ignore")


def bin(name):
    return os.environ.get(f"ANOTHER_MATRIX_BIN_{name.upper()}") or name


def run(argv, **kw):
    kw.setdefault("text", True)
    kw.setdefault("capture_output", True)
    kw.setdefault("timeout", CLI_TIMEOUT)
    return subprocess.run(argv, **kw)


def version_of(name):
    try:
        env = scrubbed_env() if name in HARNESSES else None
        p = run([bin(name), VERSION_FLAG.get(name, "--version")], timeout=15, env=env)
        out = (p.stdout or p.stderr).strip().splitlines()
        return out[0] if p.returncode == 0 and out else None
    except (OSError, subprocess.SubprocessError):
        return None


class Skip(Exception):
    pass


def scrubbed_env():
    return {k: v for k, v in os.environ.items() if k not in SCRUB and not k.startswith(SCRUB_PREFIXES)}


def config_checksums(home):
    paths = set(PROTECTED_CONFIG)
    paths.update(str(p.relative_to(home)) for p in (home / ".grok/hooks").glob("**/*.json"))
    checksums = {}
    for path in sorted(paths):
        try:
            checksums[path] = hashlib.sha256((home / path).read_bytes()).digest()
        except FileNotFoundError:
            checksums[path] = None
    return checksums


def config_failure(home, before):
    try:
        after = config_checksums(home)
    except OSError as e:
        return f"user config verification failed: {e}"[:400]
    changed = sorted(path for path in before.keys() | after.keys()
                     if path not in before or path not in after or before[path] != after[path])
    return "user config changed: " + ", ".join(changed) if changed else ""


def agy_startup_issue(text):
    if "Choose your color scheme" in text or "Terms of Service & Data Use" in text:
        return "agy is waiting for first-run setup"
    if "Login with Google" in text or ("OAuth" in text and "Welcome to Antigravity CLI!" in text):
        return "agy is waiting for sign-in"
    return ""


def read_claude_state(path):
    if path.is_symlink() or (path.exists() and not path.is_file()):
        raise RuntimeError("Claude trust requires a regular ~/.claude.json")
    try:
        with path.open("rb") as state:
            return state.read(), os.fstat(state.fileno()).st_mode & 0o777
    except FileNotFoundError:
        return None, 0o600


def claude_trust_edit(original, project):
    """Find the trust value or insertion point without serializing existing keys."""
    text = original.decode("utf-8") if original is not None else "{}\n"
    decode = json.JSONDecoder().raw_decode
    whitespace = re.compile(r"[ \t\r\n]*")

    def skip(pos):
        return whitespace.match(text, pos).end()

    def edit(start, keys):
        if text[start:start + 1] != "{":
            raise ValueError
        first = pos = skip(start + 1)
        member = None
        end = start + 1
        colon = ": "
        while text[pos] != "}":
            key, key_end = decode(text, pos)
            value_start = skip(skip(key_end) + 1)
            value, end = decode(text, value_start)
            colon = text[key_end:value_start]
            if key == keys[0]:
                member = value, value_start, end
            pos = skip(end)
            if text[pos] != ",":
                break
            pos = skip(pos + 1)

        if member is not None:
            value, value_start, value_end = member
            if len(keys) > 1:
                return edit(value_start, keys[1:])
            if value is True:
                return None
            return text[:value_start] + "true" + text[value_end:]

        value = True
        for key in reversed(keys[1:]):
            value = {key: value}
        entry = json.dumps(keys[0], ensure_ascii=False) + colon + json.dumps(value, ensure_ascii=False)
        prefix = ("," if end > start + 1 else "") + text[start + 1:first]
        return text[:end] + prefix + entry + text[end:]

    json.loads(text)
    updated = edit(skip(0), ("projects", str(project), "hasTrustDialogAccepted"))
    return updated.encode("utf-8") if updated is not None else None


def update_claude_trust(path, project):
    """Merge the one trust key into the latest Claude state before replacing it."""
    for _ in range(10):
        original, mode = read_claude_state(path)
        try:
            edited = claude_trust_edit(original, project)
        except ValueError:
            raise RuntimeError("Claude trust requires valid project state in ~/.claude.json") from None
        if edited is None:
            return
        if replace_claude_state(path, original, mode, edited):
            return
    raise RuntimeError("Claude state changed repeatedly while granting matrix project trust")


def replace_claude_state(path, original, mode, edited):
    fd, temp = tempfile.mkstemp(prefix=".another-matrix-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as out:
            os.fchmod(out.fileno(), mode)
            out.write(edited)
        if read_claude_state(path) != (original, mode):
            return False
        os.replace(temp, path)
        return True
    finally:
        Path(temp).unlink(missing_ok=True)


@contextmanager
def defer_interrupts():
    """Complete process registration or cleanup before honoring a signal."""
    pending = None

    def defer(signum, _frame):
        nonlocal pending
        pending = signum

    previous = {sig: signal.signal(sig, defer) for sig in INTERRUPTS}
    try:
        yield
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)
        if pending is not None:
            signal.raise_signal(pending)


class Cell:
    """One live session. Owns its scratch dirs and every process it starts."""

    def __init__(self, harness, terminal, args, base):
        self.h, self.t = harness, terminal
        self.args = args
        self.tag = uuid.uuid4().hex[:8]
        # resolved: macOS /var is a symlink to /private/var and harnesses canonicalize cwd
        self.root = Path(tempfile.mkdtemp(prefix=f"matrix-{harness}-{terminal}-", dir=base)).resolve()
        self.home = self.root / "home"
        self.harness_home = Path.home()
        self.ahome = self.root / "another"
        self.proj = self.harness_home / "another-matrix" / "projects" / harness
        self.cleanups = []
        self.env = None
        self.recipient = None
        self.sender = None  # (address, credential path), set by join_sender
        self.join_grants = {}
        self.herdr_task = None
        self.read_screen = None

    def setup(self):
        for d in (self.home, self.ahome):
            d.mkdir(parents=True)
        for d in (self.proj.parent.parent, self.proj.parent, self.proj):
            if d.is_symlink():
                raise RuntimeError(f"matrix project path is a symlink: {d}")
            d.mkdir(mode=0o700, exist_ok=True)
        self.proj = self.proj.resolve()
        lock = os.open(self.proj, os.O_RDONLY)
        self.cleanups.append(lambda: os.close(lock))
        fcntl.flock(lock, fcntl.LOCK_EX)
        self.cleanups.append(self.clear_project)
        self.clear_project()
        # Only the installer and runner-side Another commands use the scratch HOME.
        self.env = self.scratch_env()
        p = run([bin("git"), "init", "-q"], cwd=self.proj, env=self.env)
        if p.returncode != 0:
            raise RuntimeError(f"git init failed: {p.stderr.strip()}")
        self.another("init")
        self.join_grants[self.h] = self.issue_join_grant(self.h)
        self.env["ANOTHER_JOIN_GRANT_FILE"] = str(self.join_grants[self.h])
        self.install_hooks()
        if self.h == "claude":
            update_claude_trust(self.harness_home / ".claude.json", self.proj)

    def clear_project(self):
        def retry_removal(remove, name, error):
            if not isinstance(error[1], PermissionError) or remove not in (os.unlink, os.rmdir):
                raise error[1]
            # Removing a child requires write permission on its containing directory.
            parent = Path(name).parent
            parent.chmod(parent.stat().st_mode | stat.S_IWUSR)
            remove(name)

        for path in self.proj.iterdir():
            if not path.is_symlink() and path.is_dir():
                shutil.rmtree(path, onerror=retry_removal)
            else:
                path.unlink()

    def scratch_env(self):
        return dict(scrubbed_env(), HOME=str(self.home), ANOTHER_HOME=str(self.ahome))

    def another(self, *a, check=True, timeout=CLI_TIMEOUT, stdin=None, credential=None):
        cred = ["--credential", str(credential)] if credential else []
        p = run([bin("another"), *cred, *a], env=self.env, cwd=self.proj, timeout=timeout, input=stdin)
        if check and p.returncode != 0:
            raise RuntimeError(f"another {' '.join(a)} failed: {(p.stderr or p.stdout).strip()}")
        return p

    def issue_join_grant(self, name):
        """Act as the owner only in this cell's fresh scratch home."""
        with defer_interrupts():
            keyboard, terminal = pty.openpty()
            try:
                os.write(keyboard, (name + "\n").encode())
                with subprocess.Popen(
                    [bin("another"), "join", "grant", name, "--owner"],
                    cwd=self.proj, env=self.env, stdin=terminal, stderr=terminal,
                    stdout=subprocess.PIPE, text=True,
                ) as child:
                    try:
                        output, _ = child.communicate(timeout=CLI_TIMEOUT)
                    except subprocess.TimeoutExpired:
                        child.terminate()
                        raise RuntimeError("join grant command timed out") from None
            finally:
                _close(terminal)
                _close(keyboard)
        path = Path(output.strip())
        if child.returncode or not path.is_file() or self.ahome not in path.resolve().parents:
            raise RuntimeError("owner did not issue a private grant in the scratch home")
        return path

    def install_hooks(self):
        self.another("hook", "install", "--client", self.h)
        installed, project = HOOK_PATHS[self.h]
        workspace_hooks = self.proj / project
        for d in reversed(workspace_hooks.relative_to(self.proj).parents[:-1]):
            target = self.proj / d
            if target.is_symlink():
                raise RuntimeError(f"matrix hooks directory is a symlink: {target}")
            target.mkdir(exist_ok=True)
        fd, temp = tempfile.mkstemp(prefix=".another-hooks-", dir=workspace_hooks.parent)
        try:
            with os.fdopen(fd, "wb") as out:
                out.write((self.home / installed).read_bytes())
            os.replace(temp, workspace_hooks)
        finally:
            Path(temp).unlink(missing_ok=True)
        if self.h == "claude":
            (self.root / "claude-settings.json").write_text(
                json.dumps({"skipDangerousModePermissionPrompt": True}) + "\n")

    # terminals: each returns after the harness was started; registers its own cleanup
    def launch(self):
        getattr(self, f"launch_{self.t}")(self.harness_argv())

    def harness_argv(self):
        flags = list(APPROVAL[self.h])
        another_exe = shutil.which(bin("another"))
        if another_exe is None:
            raise RuntimeError("another is not installed")
        polling = "Make up to 20 inbox calls."
        if self.t == "herdr" and HERDR_FIRST_TURN_JOIN[self.h]:
            # Allow prompt return, the join wait and its last list call, and
            # both the direct send and adapter fallback. Use only inbox calls
            # while waiting because the native shell guard can refuse sleep.
            window = self.args.timeout + HERDR_TIMEOUT + 3 * CLI_TIMEOUT
            polling = (f"If the message is missing, keep retrying the inbox call for {window} seconds "
                       "and check once more at the end. Stop polling as soon as the message arrives.")
        prompt = PROMPT.format(another=shlex.quote(str(Path(another_exe).resolve())), polling=polling)
        if self.h == "agy":
            settings = json.dumps({"trustedWorkspaces": [str(self.proj)]})
            return [bin("agy"), *flags, "--settings", settings, "-i", prompt]
        if self.h == "claude":
            flags += ["--settings", str(self.root / "claude-settings.json")]
        elif self.h == "codex":
            project = json.dumps(str(self.proj), ensure_ascii=False)
            flags += ["-c", "features.hooks=true", "-c", f'projects={{{project}={{trust_level="trusted"}}}}']
        return [bin(self.h), *flags, prompt]

    def wrapped(self, argv):
        """Scrub the environment at the point the terminal daemon starts the harness."""
        return [str(self.shim(argv[0]) / self.h), *argv[1:]]

    def launch_plain(self, argv):
        argv = self.wrapped(argv)
        with defer_interrupts():
            pid, fd = pty.fork()
            if pid == 0:
                try:
                    os.chdir(self.proj)
                    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 200, 0, 0))
                    os.execvpe(argv[0], argv, {**self.env, "TERM": "xterm-256color"})
                finally:
                    os._exit(127)
            self.cleanups.extend((lambda: _kill(pid), lambda: _close(fd)))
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
        with defer_interrupts():
            t.start()
            self.cleanups.extend((lambda: t.join(2), stop.set))

    def launch_tmux(self, argv):
        sock = f"matrix-{self.tag}"
        def close_tmux():
            result = run([bin("tmux"), "-L", sock, "kill-server"], env=self.env, timeout=15)
            if "no server running" not in result.stderr and "No such file or directory" not in result.stderr:
                return result

        wrapped = self.wrapped(argv)
        with defer_interrupts():
            p = run([bin("tmux"), "-L", sock, "new-session", "-d", "-s", "m", "-c", str(self.proj),
                     "-x", "200", "-y", "50", "--", *wrapped], env=self.env)
            if p.returncode != 0:
                raise RuntimeError(f"tmux start failed: {p.stderr.strip()}")
            self.cleanups.append(close_tmux)
        self.read_screen = lambda: run([bin("tmux"), "-L", sock, "capture-pane", "-pJ",
                                        "-t", "=m:", "-S", f"-{SCREEN_LINES}"],
                                       env=self.env, timeout=5, errors="replace")

    def launch_cmux(self, argv):
        # The cmux client keeps the caller's environment (socket and config discovery);
        # Only the workspace command gets the harness HOME and scratch ANOTHER_HOME.
        if not in_cmux():
            raise Skip("runner is not inside cmux; the cmux socket is cmuxOnly and is not changed")
        command = shlex.join(self.wrapped(argv))
        with defer_interrupts():
            p = run([bin("cmux"), "new-workspace", "--cwd", str(self.proj), "--command", command])
            ref = p.stdout.strip().split()[-1] if p.stdout.strip() else ""
            if p.returncode != 0 or not ref:
                raise RuntimeError(f"cmux new-workspace failed: {(p.stderr or p.stdout).strip()}")
            self.cleanups.append(lambda: run([bin("cmux"), "close-workspace", "--workspace", ref], timeout=15))
        self.read_screen = lambda: run([bin("cmux"), "read-screen", "--workspace", ref,
                                        "--scrollback", "--lines", SCREEN_LINES], timeout=5, errors="replace")

    def shim(self, executable=None):
        """A PATH shim named like the harness. `herdr agent start --kind X -- ARGS` forwards ARGS
        to the X executable as native arguments, so scrubbing has to happen in the executable
        itself: the shim unsets inherited config, session and terminal variables, sets the
        harness HOME and scratch ANOTHER_HOME, then runs the real harness."""
        d = self.root / "shim"
        d.mkdir(exist_ok=True)
        executable = executable or bin(self.h)
        real = shutil.which(executable) or executable
        static = " ".join(sorted(SCRUB | {"CMUX_SURFACE_ID", "CMUX_WORKSPACE_ID", "CMUX_TAB_ID", "CMUX_SOCKET_PATH"}))
        pats = "|".join(p + "*" for p in SCRUB_PREFIXES)
        # Grok's --trust persists a grant. GROK_FOLDER_TRUST=0 is scoped to this
        # process and exposes project hooks to the scratch checkout without a grant.
        trust = "export GROK_FOLDER_TRUST=0\n" if self.h == "grok" else ""
        grant = f"ANOTHER_JOIN_GRANT_FILE={shlex.quote(str(self.join_grants[self.h]))}\n"
        script = (f"#!/bin/sh\nunset {static}\n"
                  f"for v in $(env | sed -n 's/^\\([A-Za-z_][A-Za-z0-9_]*\\)=.*/\\1/p'); do\n"
                  f"  case $v in {pats}) unset \"$v\";; esac\ndone\n"
                  f"HOME={shlex.quote(str(self.harness_home))}; ANOTHER_HOME={shlex.quote(str(self.ahome))}\n"
                  f"{grant}export HOME ANOTHER_HOME ANOTHER_JOIN_GRANT_FILE\n{trust}"
                  'case "${TERM:-}" in ""|dumb) export TERM=xterm-256color;; esac\n'
                  f": > {shlex.quote(str(self.root / 'shim-ran'))}\n"
                  f"exec {shlex.quote(real)} \"$@\"\n")
        f = d / self.h
        f.write_text(script)
        f.chmod(0o755)
        return d

    def launch_herdr(self, argv):
        session = f"another-matrix-{self.tag}"
        # Keep the named session's Unix socket paths short even with a long TMPDIR.
        with defer_interrupts():
            scratch = tempfile.TemporaryDirectory(prefix="am-", dir="/tmp")
            self.cleanups.append(scratch.cleanup)
        config = Path(scratch.name) / "config.toml"
        config.write_text('[terminal]\ndefault_shell = "/bin/sh"\nshell_mode = "non_login"\n'
                          '[update]\nversion_check = false\nmanifest_check = false\n')
        env = dict(self.env, HOME=scratch.name, HERDR_CONFIG_PATH=str(config), HERDR_DISABLE_SOUND="1",
                   XDG_CONFIG_HOME=scratch.name, XDG_DATA_HOME=scratch.name,
                   XDG_STATE_HOME=scratch.name, XDG_CACHE_HOME=scratch.name,
                   XDG_RUNTIME_DIR=scratch.name)
        for key in ("ENV", "BASH_ENV"):
            env.pop(key, None)
        exe = bin("herdr")
        scoped = [exe, "--session", session]

        def herdr(*args, timeout=HERDR_TIMEOUT, check=True):
            result = run([*scoped, *args], env=env, timeout=timeout)
            if check and result.returncode:
                raise RuntimeError(f"herdr {' '.join(args[:2])} failed: {result.stderr.strip()}")
            return result

        def stop_server():
            if server.poll() is not None:
                return
            try:
                return run([exe, "session", "stop", session], env=env, timeout=15)
            finally:
                try:
                    server.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    server.terminate()
                    try:
                        server.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        server.kill()
                        server.wait()

        with defer_interrupts():
            server = subprocess.Popen([*scoped, "server"], env=env, start_new_session=True,
                                      stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                      stderr=subprocess.DEVNULL)
            self.cleanups.append(lambda: run([exe, "session", "delete", session], env=env, timeout=15))
            self.cleanups.append(stop_server)
        end = time.monotonic() + 10
        while True:
            if server.poll() is not None:
                raise RuntimeError(f"isolated herdr server exited with status {server.returncode}")
            ready = herdr("workspace", "list", timeout=5, check=False)
            if ready.returncode == 0:
                break
            if time.monotonic() >= end:
                raise RuntimeError(f"isolated herdr server did not become ready: {ready.stderr.strip()}")
            time.sleep(0.1)

        shim = self.shim()
        path = f"{shim}{os.pathsep}{os.environ.get('PATH', '')}"
        with defer_interrupts():
            p = herdr("workspace", "create", "--cwd", str(self.proj), "--label", session, "--no-focus",
                      "--env", f"HOME={self.home}", "--env", f"ANOTHER_HOME={self.ahome}",
                      "--env", f"PATH={path}")
            ws, pane = find_ids(p.stdout)
            if ws:
                self.cleanups.append(lambda: herdr("workspace", "close", ws))
        if not pane:
            raise RuntimeError("herdr did not report a pane id")
        self.read_screen = lambda: run([*scoped, "pane", "read", pane,
                                        "--source", "recent-unwrapped", "--lines", SCREEN_LINES],
                                       env=env, timeout=5, errors="replace")
        # The startup API waits for interactive readiness before we can submit a prompt.
        name = f"m-{self.tag}"
        flags = argv[1:-2] if self.h == "agy" else argv[1:-1]
        if self.h == "codex":
            flags += ["-c", "check_for_update_on_startup=false"]
        start = herdr("agent", "start", name, "--kind", self.h, "--pane", pane, "--",
                      *flags, timeout=45, check=False)
        if start.returncode:
            detail = (start.stderr or start.stdout).strip()
            try:
                payload = json.loads(detail)
                code = payload.get("error", payload).get("code")
            except (ValueError, AttributeError):
                code = None
            if self.h != "codex" or code != "agent_not_ready":
                raise RuntimeError(f"herdr agent start failed: {detail}")
            # Herdr retains the named agent after this error. Let it settle without
            # sending input to a potentially genuine approval or onboarding dialog.
            ready = herdr("agent", "wait", name, "--until", "idle", "--until", "done",
                          "--timeout", "10000", check=False)
            if ready.returncode:
                raise RuntimeError(f"herdr agent start failed: {detail}")
        if not (self.root / "shim-ran").exists():
            # macOS path_helper can reorder PATH and bypass the scrubbing shim.
            raise RuntimeError("herdr did not run the scrubbing shim (PATH was reordered); cell is not trustworthy")
        if self.h == "agy":
            issue = agy_startup_issue(self.failure_screen())
            if issue:
                raise RuntimeError(issue)
        if HERDR_FIRST_TURN_JOIN[self.h]:
            herdr("agent", "prompt", name, argv[-1])
        else:
            self.herdr_task = lambda: herdr("agent", "prompt", name, argv[-1])

    def find_recipient(self, timeout):
        """The harness's hook joins it. Wait until a new address shows up in this scratch home."""
        end = time.time() + timeout
        while time.time() < end:
            p = self.another("--json", "agent", "list", check=False)
            if p.returncode == 0:
                for addr in agent_addresses(p.stdout):
                    if not addr.startswith("matrix-sender@"):
                        return addr
            time.sleep(0.2)
        raise TimeoutError("harness did not join within the timeout")

    def join_sender(self):
        """The sender is a joined actor; only its credential may send."""
        grant = self.issue_join_grant("matrix-sender")
        self.env["ANOTHER_JOIN_GRANT_FILE"] = str(grant)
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
        self.recipient = recipient
        self.send(recipient)
        if self.herdr_task is not None:
            self.herdr_task()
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
        failures = []
        for fn in reversed(self.cleanups):
            try:
                result = fn()
                if isinstance(result, subprocess.CompletedProcess) and result.returncode:
                    failures.append("terminal cleanup failed")
            except Exception as e:
                failures.append(str(e))
        shutil.rmtree(self.root, ignore_errors=True)
        if failures:
            raise RuntimeError(", ".join(failures))

    def failure_screen(self):
        if self.read_screen is None:
            return ""
        try:
            result = self.read_screen()
        except (OSError, subprocess.SubprocessError):
            return ""
        return screen_tail(result.stdout) if result.returncode == 0 else ""


def in_cmux():
    return bool(os.environ.get("CMUX_SURFACE_ID") or os.environ.get("CMUX_WORKSPACE_ID"))


def _kill(pid):
    try:
        os.killpg(pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    end = time.monotonic() + 10
    while time.monotonic() < end:
        try:
            done, _ = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            return
        if done:
            return
        time.sleep(0.1)
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    os.waitpid(pid, 0)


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
    before = None
    r = {}
    try:
        before = config_checksums(c.harness_home)
        if not shutil.which(bin(h)):
            raise Skip(f"{h} is not installed")
        if t != "plain" and not shutil.which(bin(t)):
            raise Skip(f"{t} is not installed")
        if t == "cmux" and not in_cmux():
            raise Skip("runner is not inside cmux; the cmux socket is cmuxOnly and is not changed")
        c.setup()
        c.join_sender()
        c.launch()
        recipient = c.find_recipient(args.timeout)
        reason = c.send_and_wait(recipient, args.timeout)
        r = {"status": "pass", "reason": reason}
    except Skip as e:
        r = {"status": "skip", "reason": str(e)}
    except Exception as e:
        r = {"status": "fail", "reason": f"{type(e).__name__}: {e}"[:400]}
    finally:
        with defer_interrupts():
            config_note = config_failure(c.harness_home, before) if before is not None else ""
            tail = c.failure_screen() if config_note or r.get("status") == "fail" else ""
            try:
                c.close()
            except Exception as e:
                r["note"] = f"cleanup failed: {e}"[:400]
            if before is not None:
                config_note = config_failure(c.harness_home, before) or config_note
            if config_note:
                if r.get("status") == "fail":
                    r["reason"] += ". " + config_note
                else:
                    r.update(status="fail", reason=config_note)
                if sys.exc_info()[0] is KeyboardInterrupt:
                    print(config_note, file=sys.stderr)
            if tail:
                r["notes"] = {"screen_tail": tail}
                if name == "agy/herdr" and "harness did not join" in r["reason"]:
                    issue = agy_startup_issue(tail)
                    if issue:
                        r["reason"] += ". " + issue
    if h == "codex" and r["status"] != "skip":
        r.setdefault("notes", {})["codex"] = CODEX_NOTE
    return r


def run_wake(name, args, base):
    """Idle-wake case. STUB: always a skip until the resume driver is wired (see docs/RELEASING.md)."""
    h = name.split("/")[0]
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
        return {"status": "fail", "reason": text[:400]}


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
    def interrupt(signum, _frame):
        # Let cleanup finish if the caller sends a second signal while unwinding.
        for sig in INTERRUPTS:
            signal.signal(sig, signal.SIG_IGN)
        raise KeyboardInterrupt(signal.Signals(signum).name)

    previous = {sig: signal.signal(sig, interrupt) for sig in INTERRUPTS}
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
        for sig, handler in previous.items():
            signal.signal(sig, handler)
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
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
