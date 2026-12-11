#!/usr/bin/env python3
"""Self-test: record checker with fixtures, runner with fake harness and terminal binaries."""
import contextlib, importlib.util, io, json, os, signal, stat, subprocess, sys, tempfile, time, unittest
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent


def load(name, file):
    spec = importlib.util.spec_from_file_location(name, HERE / file)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


gate = load("release_gate", "release_gate.py")
matrix = load("matrix", "e2e-harness-matrix.py")
SHA = "a" * 40
DUMMY_KEY = "sk-ant-dummy-0123456789abcdefghijklmnop"


def record(**over):
    r = {"schema": 1, "kind": "live", "commit": SHA, "version": "1.2.3", "dirty_tree": False,
         "host": {"system": "Darwin", "machine": "arm64"},
         "tools": {t: "1" for t in ("git", *gate.HARNESSES, "herdr", "cmux", "tmux")} | {"another": "another 1.2.3"},
         "cells": {c: {"status": "pass", "reason": "recipient acknowledged"} for c in gate.CELLS}}
    r.update(over)
    return r


class Checker(unittest.TestCase):
    def test_good(self):
        gate.validate(record(), "1.2.3", SHA)

    def test_bad(self):
        cases = []
        r = record(); r["cells"]["agy/cmux"] = {"status": "skip", "reason": "x"}; cases.append(r)
        r = record(); del r["cells"]["grok/tmux"]; cases.append(r)
        cases += [record(dirty_tree=True), record(commit="b" * 40),
                  record(host={"system": "Linux", "machine": "x"}), record(kind="fake")]
        r = record(); r["cells"]["claude/wake"] = {"status": "fail", "reason": "x"}; cases.append(r)
        r = record(); r["cells"]["claude/zzz"] = {"status": "pass", "reason": "x"}; cases.append(r)
        for c in cases:
            with self.assertRaises((ValueError, KeyError)):
                gate.validate(c, "1.2.3", SHA)

    def test_wake_skip_ok(self):
        r = record(); r["cells"]["codex/wake"] = {"status": "skip", "reason": "no resume"}
        gate.validate(r, "1.2.3", SHA)

    def test_override(self):
        self.assertEqual(gate.check_override("v1.2.3", "v1.2.3 by jacob: hotfix for data loss")[0], "jacob")
        for bad in ("", "v1.2.4 by jacob: hotfix for data loss", "v1.2.3 by jacob: no", "ok"):
            with self.assertRaises(ValueError):
                gate.check_override("v1.2.3", bad)

    def test_tag_in_repo(self):
        with tempfile.TemporaryDirectory() as d:
            def g(*a):
                return subprocess.check_output(["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@x", *a],
                                               text=True).strip()
            g("init", "-q"); g("commit", "-q", "--allow-empty", "-m", "tested")
            tested = g("rev-parse", "HEAD")
            path = Path(d) / gate.record_path("1.2.3", tested)
            path.parent.mkdir(); path.write_text(json.dumps(record(commit=tested)))
            g("add", "."); g("commit", "-q", "-m", "receipt"); g("tag", "v1.2.3")
            cwd = os.getcwd(); os.chdir(d)
            try:
                gate.check_tag("v1.2.3")
                g("commit", "-q", "--allow-empty", "-m", "later"); g("tag", "v1.2.4")
                with self.assertRaises(ValueError):
                    gate.check_tag("v1.2.4")
            finally:
                os.chdir(cwd)


FAKE_ANOTHER = r'''#!/usr/bin/env python3
# Enforces actor authority like the real binary: bare send is NO_ACTOR, threads and inbox need
# --agent, only a joined actor's credential can send, and the reply shapes match v0.1.1.
import json, os, sys
argv = sys.argv[1:]
cred = None
if "--credential" in argv:
    i = argv.index("--credential"); cred = argv[i + 1]; del argv[i:i + 2]
envcred = os.environ.get("ANOTHER_CREDENTIAL")
a = [x for x in argv if x != "--json"]
if sys.argv[1:] == ["--version"]:
    print("another 0.0.0"); sys.exit(0)
home = os.environ["ANOTHER_HOME"]
st = os.path.join(home, "state.json")
db = json.load(open(st)) if os.path.exists(st) else {"actors": {}, "mail": []}
SESSION = "fake-session@ROOT"


def save():
    json.dump(db, open(st, "w"))


def opt(name):
    return a[a.index(name) + 1] if name in a else None


def fail(code, msg):
    print(json.dumps({"error": {"code": code, "message": msg}})); sys.exit(1)


cmd = a[0] if a else ""
if cmd == "--version":
    print("another 0.0.0")
elif cmd == "setup":
    if os.environ.get("FAKE_NO_SETUP"):
        sys.exit(2)
    if os.environ.get("FAKE_SETUP_NONE"):
        print("No supported harnesses found on PATH.")
elif cmd == "hook":
    open(os.environ["MATRIX_LOG"], "a").write("HOOKINSTALL " + " ".join(a) + "\n")
    if opt("--client") == "agy":
        from pathlib import Path
        hooks = Path.home() / ".gemini/config/hooks.json"
        hooks.parent.mkdir(parents=True, exist_ok=True)
        hooks.write_text('{"hooks":{"SessionStart":[]}}')
elif cmd == "join":
    addr = opt("--name") + "@ROOT"
    path = os.path.join(home, "joined-" + opt("--name") + ".json")
    open(path, "w").write(json.dumps({"actor": addr}))
    db["actors"][path] = addr; save()
    print(json.dumps({"actor": {"id": "ID", "name": addr}, "credential_path": path}))
elif cmd == "agent" and a[1] == "list":
    rows = [{"name": "ULID" + str(i), "address": x} for i, x in enumerate([SESSION, *db["actors"].values()])]
    import time; time.sleep(float(os.environ.get("FAKE_LIST_DELAY", "0")))
    print(json.dumps(rows))
elif cmd == "send":
    # agent CLI: authority is ANOTHER_CREDENTIAL only; v0.1.1 has no such command
    if os.environ.get("FAKE_V011"):
        print("error: unrecognized subcommand 'send'", file=sys.stderr); sys.exit(2)
    if not envcred or envcred not in db["actors"]:
        fail("NO_ACTOR", "names and --agent are not authority")
    to, subject, body = a[1:4]
    mid = "M%d" % (len(db["mail"]) + 1)
    db["mail"].append({"message_id": mid, "from": db["actors"][envcred], "to": [to],
                       "subject": subject, "body": body, "acked_at": None})
    save()
    print(json.dumps({"message_id": mid}))
elif cmd == "adapter" and a[1] == "call":
    if not cred or cred not in db["actors"]:
        fail("error", "credential missing or unknown")
    op = json.loads(sys.stdin.read())["operation"]
    if op.get("op") != "send":
        print("another: invalid adapter request"); sys.exit(1)
    mid = "M%d" % (len(db["mail"]) + 1)
    db["mail"].append({"message_id": mid, "from": db["actors"][cred], "to": [op["to"]],
                       "subject": op["subject"], "body": op["body"], "acked_at": None})
    save()
    print(json.dumps({"result": {"projection": {"message_id": mid}}}))
elif cmd in ("inbox", "threads"):
    who = opt("--agent")
    if not who and cmd == "inbox" and envcred in db["actors"] and not os.environ.get("FAKE_V011"):
        # agent CLI inbox of the credential's own actor: id/from/subject/preview rows
        me = db["actors"][envcred]
        rows = [{"id": "R1", "from": SESSION, "subject": "Re", "preview": m["body"].split()[2].rstrip(":"),
                 "age_seconds": 1} for m in db["mail"] if m["from"] == me and os.environ.get("FAKE_REPLY") == "1"]
        print(json.dumps({"messages": rows})); sys.exit(0)
    if not who:
        print("error: --agent required", file=sys.stderr); sys.exit(2)
    if not os.environ.get("FAKE_V011"):
        fail("forbidden", "NO_ACTOR: start a session with Another hooks or set ANOTHER_CREDENTIAL")
    msgs = [dict(m) for m in db["mail"] if who in m["to"]]
    if who == SESSION:
        for m in msgs:
            m["acked_at"] = None
    elif os.environ.get("FAKE_REPLY") == "1" and db["mail"]:
        m = db["mail"][0]
        msgs.append({"message_id": "R1", "from": SESSION, "to": [m["from"]], "subject": "matrix " + "x",
                     "body": m["body"].split()[2].rstrip(":")})
    print(json.dumps({"agent": who, "messages": msgs}))
'''


# Strict like the real tmux: -V is the version flag, --version is a usage error.
FAKE_TMUX = """#!/bin/sh
[ "$1" = --version ] && { echo "usage: tmux [-2CDlNuVv]" >&2; exit 1; }
[ "$1" = -V ] && { echo "tmux 3.4"; exit 0; }
exit 0
"""


class Runner(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        b = Path(self.tmp.name)
        self.env = dict(os.environ, ANOTHER_MATRIX_LIVE="1", HOME=str(b))
        for name, body in (("another", FAKE_ANOTHER), ("claude", "#!/bin/sh\n[ \"$1\" = --version ] && { echo claude 1; exit 0; }\nsleep 30\n"),
                           ("tmux", FAKE_TMUX)):
            p = b / name; p.write_text(body); p.chmod(p.stat().st_mode | stat.S_IEXEC)
            self.env[f"ANOTHER_MATRIX_BIN_{name.upper()}"] = str(p)
        self.env["ANOTHER_MATRIX_BIN_CODEX"] = str(b / "no-such-codex")
        self.log = b / "term.log"
        term = b / "faketerm"
        term.write_text("#!/bin/sh\n[ \"$1\" = --version ] && echo fake && exit 0\n"
                        "echo \"HOME=$HOME $*\" >> \"$MATRIX_LOG\"\n"
                        # herdr: args after -- are native harness args, never a wrapper command
                        "case \"$*\" in *\" -- env \"*) echo 'native args must not be a wrapper' >&2; exit 1;; esac\n"
                        "case \"$*\" in *\"agent start\"*) k=$(echo \"$*\" | sed -n 's/.*--kind \\([a-z]*\\).*/\\1/p'); "
                        "p=$(grep -o ' PATH=[^ ]*' \"$MATRIX_LOG\" | tail -1 | sed 's/^ //'); env \"$p\" \"$k\" --version >/dev/null 2>&1;; esac\n"
                        "echo '{\"workspace_id\":\"w1\",\"pane_id\":\"p1\"}'\n")
        term.chmod(term.stat().st_mode | stat.S_IEXEC)
        self.env["MATRIX_LOG"] = str(self.log)
        login = b / ".gemini" / "antigravity-cli" / "antigravity-oauth-token"
        login.parent.mkdir(parents=True)
        login.write_text("AGYTOKEN"); login.chmod(0o600)
        hv = b / "fakeharness"
        hv.write_text("#!/bin/sh\n[ \"$1\" = --version ] && { echo harness 1; exit 0; }\nsleep 30\n")
        hv.chmod(0o755)
        self.hv = str(hv)
        for n in ("GROK", "AGY"):
            self.env[f"ANOTHER_MATRIX_BIN_{n}"] = self.hv
        for n in ("HERDR", "CMUX"):
            self.env[f"ANOTHER_MATRIX_BIN_{n}"] = str(term)
        self.out = str(b / "out")
        self.keyfile = b / "key"
        self.keyfile.write_text(DUMMY_KEY + "\n")

    def tearDown(self):
        self.tmp.cleanup()

    def go(self, *args, **env):
        if "--anthropic-key-file" not in args:
            args = ("--anthropic-key-file", str(self.keyfile), *args)
        old = dict(os.environ)
        os.environ.clear(); os.environ.update(self.env); os.environ.update(env)
        try:
            self.output = io.StringIO()
            with contextlib.redirect_stdout(self.output), contextlib.redirect_stderr(self.output):
                code = matrix.main(["--out-dir", self.out, "--timeout", "8", "--version", "0.0.0", *args])
        finally:
            os.environ.clear(); os.environ.update(old)
        files = list(Path(self.out).glob("*.json"))
        return code, json.loads(files[0].read_text()) if files else None

    def test_refuses_without_live(self):
        self.env.pop("ANOTHER_MATRIX_LIVE")
        os.environ.pop("ANOTHER_MATRIX_LIVE", None)
        code, rec = self.go()
        self.assertEqual((code, rec), (2, None))

    def test_pass_and_fallback(self):
        code, rec = self.go("--cell", "claude/plain", FAKE_REPLY="1", FAKE_NO_SETUP="1")
        self.assertEqual(code, 0)
        self.assertEqual(rec["cells"]["claude/plain"], {"status": "pass", "reason": "recipient replied with token", "auth": "api-key"})

    def test_fail_on_no_ack(self):
        code, rec = self.go("--cell", "claude/plain", "--timeout", "4")
        self.assertEqual(code, 1)
        self.assertEqual(rec["cells"]["claude/plain"]["status"], "fail")

    def test_skip_fails_unless_allowed(self):
        code, rec = self.go("--cell", "codex/plain", "--cell", "claude/cmux", FAKE_REPLY="1")
        self.assertEqual(rec["cells"]["codex/plain"]["status"], "skip")
        self.assertEqual(code, 1)
        code, _ = self.go("--cell", "codex/plain", "--cell", "claude/cmux", "--allow-skip", "codex/plain",
                          "--allow-skip", "claude/cmux", FAKE_REPLY="1")
        self.assertEqual(code, 0)

    def test_cmux_skip_reason_outside_cmux(self):
        for k in ("CMUX_SURFACE_ID", "CMUX_WORKSPACE_ID"):
            self.env.pop(k, None)

        _, rec = self.go("--cell", "claude/cmux", FAKE_REPLY="1")
        self.assertIn("not inside cmux", rec["cells"]["claude/cmux"]["reason"])

    def test_tmux_with_fake(self):
        code, rec = self.go("--cell", "claude/tmux", FAKE_REPLY="1")
        self.assertEqual((code, rec["cells"]["claude/tmux"]["status"]), (0, "pass"))

    def test_reply_pass(self):
        code, rec = self.go("--cell", "claude/plain", FAKE_REPLY="1")
        self.assertEqual(rec["cells"]["claude/plain"], {"status": "pass", "reason": "recipient replied with token", "auth": "api-key"})

    def test_judge_ignores_subject(self):
        back = json.dumps({"messages": [{"from": "r@x", "subject": "Re: tok", "body": "no"}]})
        self.assertIsNone(matrix.judge(back, "tok", "r@x"))
        self.assertIsNone(matrix.judge("", "tok", "r@x"))

    def test_owner_inbox_view_is_refused_like_the_real_cli(self):
        p = subprocess.run([self.env["ANOTHER_MATRIX_BIN_ANOTHER"], "--json", "inbox", "--agent", "x@ROOT"],
                           env=dict(self.env, ANOTHER_HOME=self.tmp.name), capture_output=True, text=True)
        self.assertEqual(p.returncode, 1)
        self.assertIn("NO_ACTOR", p.stdout)

    def test_setup_none_found_falls_back_to_hook_install(self):
        code, rec = self.go("--cell", "claude/plain", FAKE_REPLY="1", FAKE_SETUP_NONE="1")
        self.assertEqual(rec["cells"]["claude/plain"]["status"], "pass", rec)
        self.assertIn("HOOKINSTALL hook install --client claude", self.log.read_text())

    @patch.object(matrix.platform, "system", return_value="Linux")
    def test_agy_login_copied_not_linked_and_missing_fails(self, _system):
        rel = ".gemini/antigravity-cli/antigravity-oauth-token"
        code, rec = self.go("--cell", "agy/plain", FAKE_REPLY="1")
        self.assertEqual(rec["cells"]["agy/plain"]["status"], "pass", rec)
        self.assertNotIn("AGYTOKEN", self.output.getvalue())
        c = matrix.Cell("agy", "plain", None, self.tmp.name)
        old = dict(os.environ)
        os.environ.update(self.env)
        try:
            c.setup()
            workspace_hooks = c.proj / ".agents/hooks.json"
            installed = workspace_hooks.read_bytes()
            c.install_hooks()
            self.assertEqual(workspace_hooks.read_bytes(), installed)
        finally:
            os.environ.clear(); os.environ.update(old)
        f = c.home / rel
        self.assertTrue(f.is_file() and not f.is_symlink())
        self.assertEqual(f.stat().st_mode & 0o777, 0o600)
        self.assertEqual(f.read_text(), "AGYTOKEN")
        c.close()
        (Path(self.tmp.name) / rel).unlink()
        code, rec = self.go("--cell", "agy/plain", FAKE_REPLY="1")
        self.assertEqual(rec["cells"]["agy/plain"]["status"], "fail")
        self.assertIn("antigravity-oauth-token is missing", rec["cells"]["agy/plain"]["reason"])

    def test_agy_keychain_workspace_hooks(self):
        home = Path(self.env["HOME"])
        live = home / matrix.AGY_HOOKS
        live.parent.mkdir(parents=True)
        original = b'{ "hooks": { "Stop": [] } }\r\n'
        live.write_bytes(original)
        (home / matrix.LOGIN_FILES["agy"][0]).unlink()
        seen = home / "agy-seen"
        fake = home / "fake-keychain-agy"
        fake.write_text("#!/bin/sh\n"
                        '[ "$1" = --version ] && { echo agy 1; exit 0; }\n'
                        '[ "$HOME" = "$MATRIX_TEST_HOME" ] || exit 1\n'
                        '[ "$ANOTHER_HOME" = "$(dirname "$PWD")/another" ] || exit 1\n'
                        'test -f .agents/hooks.json || exit 1\n'
                        'touch "$HOME/agy-seen"\n'
                        '[ "$1" = --check-env ] && exit 0\n'
                        'exec sleep 60\n')
        fake.chmod(0o755)
        self.env.update(ANOTHER_MATRIX_BIN_AGY=str(fake), MATRIX_TEST_HOME=str(home))
        with patch.object(matrix.platform, "system", return_value="Darwin"):
            for reply, expected in (("1", 0), ("0", 1)):
                seen.unlink(missing_ok=True)
                code, _ = self.go("--cell", "agy/plain", FAKE_REPLY=reply, FAKE_LIST_DELAY="1")
                self.assertEqual(code, expected)
                self.assertTrue(seen.is_file())
                self.assertEqual(live.read_bytes(), original)

            with patch.dict(os.environ, self.env):
                c = matrix.Cell("agy", "herdr", None, self.tmp.name)
                try:
                    c.setup()
                    launchers = {
                        "wrapped": c.wrapped([str(fake), "--check-env"]),
                        "shim": [str(c.shim() / "agy"), "--check-env"],
                    }
                    for launcher, argv in launchers.items():
                        with self.subTest(launcher=launcher):
                            seen.unlink(missing_ok=True)
                            subprocess.run(argv, cwd=c.proj, env=c.env, check=True, timeout=5)
                            self.assertTrue(seen.is_file())
                            self.assertEqual(live.read_bytes(), original)
                finally:
                    c.close()

        seen.unlink()
        script = ("import runpy, platform; platform.system = lambda: 'Darwin'; "
                  f"runpy.run_path({matrix.__file__!r}, run_name='__main__')")
        env = dict(self.env, FAKE_REPLY="0", TMPDIR=str(home))
        with subprocess.Popen([sys.executable, "-c", script, "--cell", "agy/plain",
                               "--out-dir", self.out], env=env,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as runner:
            try:
                end = time.monotonic() + 10
                while not seen.exists() and runner.poll() is None and time.monotonic() < end:
                    time.sleep(0.05)
                self.assertTrue(seen.is_file())
            finally:
                if runner.poll() is None:
                    runner.send_signal(signal.SIGINT)
                self.assertNotEqual(runner.wait(timeout=10), 0)
        self.assertEqual(live.read_bytes(), original)
        self.assertEqual(list(home.glob("another-matrix-*")), [])

    def test_scratch_env_scrubs_caller_keys_and_launchers_run(self):
        leak = dict(ANTHROPIC_API_KEY="CALLERKEY", ANTIGRAVITY_CONVERSATION_ID="conv", ANTHROPIC_BASE_URL="u")
        dump = Path(self.tmp.name) / "dump"
        h = Path(self.tmp.name) / "dumper"
        h.write_text(f'#!/bin/sh\n[ "$1" = --version ] && exit 0\n{{ echo "K=$ANTHROPIC_API_KEY"; echo "C=$ANTIGRAVITY_CONVERSATION_ID"; '
                     f'echo "B=$ANTHROPIC_BASE_URL"; echo "H=$HOME"; }} > {dump}\n')
        h.chmod(0o755)
        old = dict(os.environ)
        os.environ.update(self.env); os.environ.update(leak)
        os.environ["ANOTHER_MATRIX_BIN_CLAUDE"] = str(h)
        try:
            for key in (None, DUMMY_KEY):
                c = matrix.Cell("claude", "plain", None, self.tmp.name)
                c.key = key
                try:
                    for d in (c.home, c.ahome, c.proj):
                        d.mkdir(parents=True)
                    self.assertFalse(any(k in c.scratch_env() for k in leak))
                    for argv in (c.wrapped([str(h)]), [str(c.shim() / "claude")]):
                        dump.unlink(missing_ok=True)
                        subprocess.run(argv, env=dict(os.environ), check=True)
                        out = dump.read_text()
                        self.assertIn("K=\n", out)
                        self.assertIn("C=\n", out)
                        self.assertIn("B=\n", out)
                        self.assertIn(f"H={c.home}", out)
                finally:
                    c.close()
        finally:
            os.environ.clear(); os.environ.update(old)

    def test_paths_are_resolved(self):
        real = Path(self.tmp.name) / "real"
        real.mkdir()
        link = Path(self.tmp.name) / "link"
        link.symlink_to(real)
        c = matrix.Cell("claude", "plain", None, str(link))
        self.assertEqual(c.proj, c.proj.resolve())
        c.close()

    def test_scratch_claude_trust_and_private_key_file(self):
        args = matrix.argparse.Namespace(anthropic_key_file=str(self.keyfile))
        c = matrix.Cell("claude", "tmux", args, self.tmp.name)
        try:
            c.prepare_claude()
            self.assertEqual(c.key, DUMMY_KEY)  # trailing newline stripped
            cfg = json.loads((c.home / ".claude.json").read_text())
            self.assertIs(cfg["hasCompletedOnboarding"], True)
            self.assertNotIn(DUMMY_KEY[-20:], json.dumps(cfg))
            self.assertFalse((c.home / ".claude" / ".credentials.json").exists())
            self.assertNotIn("oauthAccount", cfg)
            self.assertEqual((c.root / "anthropic-key").read_text(), DUMMY_KEY)
            argv = c.wrapped(["claude"])
            self.assertNotIn(DUMMY_KEY, " ".join(argv))
            self.assertEqual((c.root / "anthropic-key").stat().st_mode & 0o777, 0o600)
        finally:
            c.close()

    def test_failure_text_is_redacted_before_cut(self):
        c = matrix.Cell("claude", "plain", None, self.tmp.name)
        c.key = DUMMY_KEY
        long = "x" * 290 + DUMMY_KEY
        self.assertNotIn(DUMMY_KEY[:10], c.redact(long)[:400])
        c.close()

    def test_fake_refuses_bare_send(self):
        p = subprocess.run([self.env["ANOTHER_MATRIX_BIN_ANOTHER"], "--json", "send", "--from", "x"],
                           env=dict(self.env, ANOTHER_HOME=self.tmp.name), capture_output=True, text=True)
        self.assertEqual(p.returncode, 1)
        self.assertIn("NO_ACTOR", p.stdout)

    def test_herdr_keeps_client_home_and_scratch_env(self):
        code, rec = self.go("--cell", "claude/herdr", FAKE_REPLY="1")
        self.assertEqual(rec["cells"]["claude/herdr"]["status"], "pass", rec)
        lines = [l for l in self.log.read_text().splitlines() if not l.startswith("HOOKINSTALL")]
        self.assertTrue(all(l.startswith(f"HOME={self.tmp.name} ") for l in lines), lines)
        self.assertTrue(any("workspace create" in l and "--env HOME=" in l and "/home" in l for l in lines))
        self.assertTrue(any("agent start" in l and "--kind claude" in l and " -- --permission-mode bypassPermissions Matrix check" in l for l in lines), lines)
        self.assertFalse(any("agent start" in l and " env " in l for l in lines))
        self.assertTrue(any("workspace create" in l and "--env PATH=" in l and "/shim:" in l for l in lines))
        self.assertTrue(any("workspace close w1" in l for l in lines))

    def recorder(self, name):
        """A fake harness that records what it sees in its scratch environment."""
        rec = Path(self.tmp.name) / f"{name}.seen"
        p = Path(self.tmp.name) / f"rec-{name}"
        p.write_text("#!/bin/sh\n[ \"$1\" = --version ] && { echo h 1; exit 0; }\n"
                     f"{{ echo \"ARGS=$*\"; echo \"KEY=$ANTHROPIC_API_KEY\"; echo \"HOME=$HOME\"; "
                     'if [ -f "$HOME/.claude/settings.json" ]; then\n'
                     "python3 -c 'import json, pathlib, shlex, stat, subprocess; "
                     'cmd = json.loads((pathlib.Path.home() / ".claude/settings.json").read_text())["apiKeyHelper"]; '
                     'assert stat.S_IMODE(pathlib.Path(shlex.split(cmd)[0]).stat().st_mode) == 0o700; '
                     'print("HELPER=" + subprocess.check_output(cmd, shell=True, text=True))\'\n'
                     "fi\n"
                     f"cat \"$HOME/.claude.json\" \"$HOME/.codex/config.toml\" 2>/dev/null; "
                     f"ls -a \"$HOME/.claude\" 2>/dev/null; }} > {rec}\nsleep 30\n")
        p.chmod(0o755)
        self.env[f"ANOTHER_MATRIX_BIN_{name.upper()}"] = str(p)
        return rec

    def test_claude_api_key_cell(self):
        (Path(self.tmp.name) / ".claude").mkdir()
        (Path(self.tmp.name) / ".claude.json").write_text("REAL")
        (Path(self.tmp.name) / ".claude" / ".credentials.json").write_text("REAL")
        seen = self.recorder("claude")
        for term in ("plain",):
            seen.unlink(missing_ok=True)
            code, rec = self.go("--cell", f"claude/{term}", FAKE_REPLY="1", FAKE_LIST_DELAY="1")
            cell = rec["cells"][f"claude/{term}"]
            self.assertEqual(cell["status"], "pass", rec)
            self.assertEqual(cell["auth"], "api-key")
            text = seen.read_text() if seen.exists() else ""
            self.assertIn("KEY=\n", text)
            self.assertIn(f"HELPER={DUMMY_KEY}", text)
            self.assertIn("hasCompletedOnboarding", text)
            self.assertNotIn("REAL", text)
            self.assertNotIn(".credentials.json", text)
            self.assertNotIn(DUMMY_KEY, self.output.getvalue())
            self.assertNotIn(DUMMY_KEY, json.dumps(rec))
            self.assertNotIn(DUMMY_KEY, self.log.read_text() if self.log.exists() else "")
            self.assertNotIn(DUMMY_KEY, (Path(self.out) / next(Path(self.out).glob("*.json")).name).read_text())

    def test_claude_missing_key_fails(self):
        code, rec = self.go("--cell", "claude/plain", "--anthropic-key-file", str(Path(self.tmp.name) / "none"))
        cell = rec["cells"]["claude/plain"]
        self.assertEqual(cell["status"], "fail")
        self.assertIn("missing", cell["reason"])
        self.assertEqual(code, 1)

    def test_claude_key_redacted_from_failure(self):
        c = matrix.Cell("claude", "plain", None, self.tmp.name)
        c.key = DUMMY_KEY
        self.assertNotIn(DUMMY_KEY, c.redact(f"boom {DUMMY_KEY} boom"))
        c.close()

    def test_herdr_claude_key_not_in_argv(self):
        code, rec = self.go("--cell", "claude/herdr", FAKE_REPLY="1")
        self.assertEqual(rec["cells"]["claude/herdr"]["status"], "pass", rec)
        self.assertNotIn(DUMMY_KEY, self.log.read_text())

    def test_codex_scratch_trust(self):
        seen = self.recorder("codex")
        code, rec = self.go("--cell", "codex/plain", FAKE_REPLY="1", FAKE_LIST_DELAY="1")
        cell = rec["cells"]["codex/plain"]
        self.assertEqual(cell["status"], "pass", rec)
        self.assertIn("--dangerously-bypass-hook-trust", cell["notes"])
        text = seen.read_text()
        self.assertIn("--dangerously-bypass-hook-trust", text)
        self.assertIn("hooks = true", text)
        self.assertIn("trust_level", text)
        self.assertNotIn(f"HOME={self.tmp.name}\n", text)  # scratch HOME, not the real one
        self.assertNotIn(DUMMY_KEY, text)  # codex cells never see the Anthropic key
        self.assertFalse((Path(self.tmp.name) / ".codex").exists())

    def test_cmux_inside_cmux_scrubs_and_closes(self):
        code, rec = self.go("--cell", "claude/cmux", FAKE_REPLY="1", CMUX_SURFACE_ID="s1", CODEX_HOME="/live")
        self.assertEqual(rec["cells"]["claude/cmux"]["status"], "pass", rec)
        text = self.log.read_text()
        self.assertIn("new-workspace", text)
        self.assertIn("-u CODEX_HOME", text)
        self.assertIn("-u CMUX_SURFACE_ID", text)
        self.assertIn("close-workspace --workspace", text)

    def test_prompt_has_no_token(self):
        self.assertNotIn("{token}", matrix.PROMPT)
        c = matrix.Cell("claude", "plain", None, self.tmp.name)
        self.assertNotIn(c.tag, " ".join(c.harness_argv()))
        c.close()

    def test_v011_fallback_pass(self):
        code, rec = self.go("--cell", "claude/plain", FAKE_REPLY="1", FAKE_V011="1")
        self.assertEqual(rec["cells"]["claude/plain"]["status"], "pass", rec)

    def test_agent_cli_send_needs_credential(self):
        p = subprocess.run([self.env["ANOTHER_MATRIX_BIN_ANOTHER"], "--json", "send", "x@ROOT", "s", "b"],
                           env=dict(self.env, ANOTHER_HOME=self.tmp.name), capture_output=True, text=True)
        self.assertIn("NO_ACTOR", p.stdout)

    def test_wrapped_unsets_static_names(self):
        c = matrix.Cell("claude", "plain", None, self.tmp.name)
        w = c.wrapped(["x"])
        for k in ("CODEX_HOME", "CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME", "TMUX", "CMUX_SURFACE_ID", "CMUX_SOCKET_PATH",
                  "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_AUTH_TOKEN"):
            self.assertEqual(w[w.index(k) - 1], "-u")
        c.close()

    def test_tool_versions_and_roundtrip(self):
        old = dict(os.environ)
        os.environ.update(self.env)
        try:
            self.assertEqual(matrix.version_of("tmux"), "tmux 3.4")
        finally:
            os.environ.clear(); os.environ.update(old)
        for n in ("CODEX",):
            self.env[f"ANOTHER_MATRIX_BIN_{n}"] = self.hv
        code, rec = self.go(FAKE_REPLY="1", CMUX_SURFACE_ID="s1")
        self.assertEqual(code, 0, rec)
        self.assertEqual(rec["tools"]["tmux"], "tmux 3.4")
        rec["dirty_tree"] = False
        rec["host"]["system"] = "Darwin"  # the runner here is Linux; the checker wants macOS
        gate.validate(rec, "0.0.0", rec["commit"])

    def test_wake_skip_does_not_fail_run(self):
        code, rec = self.go("--cell", "claude/wake")
        self.assertEqual((code, rec["cells"]["claude/wake"]["status"]), (0, "skip"))

    def test_wake_skip_needs_no_credentials(self):
        code, rec = self.go("--cell", "claude/wake", "--anthropic-key-file", "/nonexistent/key")
        self.assertEqual((code, rec["cells"]["claude/wake"]["status"]), (0, "skip"))

    def test_unattended_flags_and_idle_safe_prompt(self):
        want = {"claude": "bypassPermissions", "codex": "--dangerously-bypass-approvals-and-sandbox",
                "grok": "--always-approve", "agy": "--dangerously-skip-permissions"}
        for h, flag in want.items():
            self.assertIn(flag, matrix.APPROVAL[h])
        self.assertIn("sleep 5", matrix.PROMPT)
        self.assertIn("start with the token", matrix.PROMPT)
        self.assertNotIn(" -a ", matrix.PROMPT)

    def test_harness_argv_carries_approval_flags(self):
        for h in matrix.HARNESSES:
            c = matrix.Cell.__new__(matrix.Cell); c.h = h
            c.proj = Path(self.tmp.name) / "project"
            argv = c.harness_argv()
            if h == "agy":
                self.assertEqual(json.loads(argv[argv.index("--settings") + 1]),
                                 {"trustedWorkspaces": [str(c.proj)]})
            self.assertTrue(set(matrix.APPROVAL[h]) <= set(argv), argv)
            self.assertEqual(argv[-1], matrix.PROMPT)

    def test_hook_install_always_for_own_harness(self):
        calls = []
        c = matrix.Cell.__new__(matrix.Cell); c.h = "grok"
        def fake(*a, **k):
            calls.append(a)
            return subprocess.CompletedProcess(a, 0, "", "")
        c.another = fake
        c.install_hooks()
        self.assertEqual(calls, [("setup",), ("hook", "install", "--client", "grok")])

    def test_dirty_ignores_old_record(self):
        with tempfile.TemporaryDirectory() as d:
            def g(*a):
                return subprocess.run(["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@x", *a],
                                      capture_output=True, text=True, check=True).stdout
            g("init", "-q"); Path(d, "f").write_text("x"); g("add", "f"); g("commit", "-qm", "x")
            Path(d, "release-gate").mkdir(); Path(d, "release-gate", "1-2.json").write_text("{}")
            self.assertEqual(g("status", "--porcelain", "--", ".", ":(exclude)release-gate"), "")
        self.assertIn(":(exclude)release-gate", Path(matrix.__file__).read_text())

    def test_no_real_home_mode(self):
        with self.assertRaises(SystemExit):
            with contextlib.redirect_stderr(io.StringIO()):
                matrix.main(["--real-home", "claude"])


class GateCli(unittest.TestCase):
    def test_validate_hardening(self):
        cases = []
        r = record(schema=True); cases.append(r)
        r = record(); r["tools"]["another"] = "another 0.0.1"; cases.append(r)
        r = record(); r["cells"]["claude/wake"] = {"status": "timeout", "reason": "x"}; cases.append(r)
        for c in cases:
            with self.assertRaises(ValueError):
                gate.validate(c, "1.2.3", SHA)

    def test_override_rejects_control_chars(self):
        with self.assertRaises(ValueError):
            gate.check_override("v1.2.3", "v1.2.3 by jacob: hotfix\rfor data loss")

    def test_cli_override_and_rejection(self):
        script = str(HERE / "release_gate.py")
        ok = subprocess.run([sys.executable, script, "v1.2.3", "--override=v1.2.3 by jacob: hotfix for loss"],
                            capture_output=True, text=True)
        self.assertEqual(ok.returncode, 0)
        self.assertIn("::warning::", ok.stdout)
        bad = subprocess.run([sys.executable, script, "v1.2.3", "--override=-bad"], capture_output=True, text=True)
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("Release gate rejected", bad.stderr)
        bad = subprocess.run([sys.executable, script, "v../x"], capture_output=True, text=True)
        self.assertNotEqual(bad.returncode, 0)

    def test_tag_rejections(self):
        with tempfile.TemporaryDirectory() as d:
            def g(*a):
                return subprocess.check_output(["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@x", *a],
                                               text=True).strip()
            g("init", "-q"); g("commit", "-q", "--allow-empty", "-m", "tested")
            tested = g("rev-parse", "HEAD")
            path = Path(d) / gate.record_path("1.2.3", tested)
            path.parent.mkdir()
            (Path(d) / "rec.json").write_text(json.dumps(record(commit=tested)))
            os.symlink("../rec.json", path)
            g("add", "."); g("commit", "-q", "-m", "receipt"); g("tag", "v1.2.3")
            (Path(d) / "extra").write_text("x")
            g("checkout", "-q", "-b", "other", tested)
            path.unlink() if path.exists() else None
            path.parent.mkdir(exist_ok=True)
            path.write_text(json.dumps(record(commit=tested)))
            (Path(d) / "extra").write_text("x")
            g("add", "."); g("commit", "-q", "-m", "receipt+extra"); g("tag", "v1.2.3-x")
            cwd = os.getcwd(); os.chdir(d)
            try:
                for tag in ("v1.2.3", "v1.2.3-x"):
                    with self.assertRaises(ValueError):
                        gate.check_tag(tag)
            finally:
                os.chdir(cwd)


if __name__ == "__main__":
    unittest.main()
