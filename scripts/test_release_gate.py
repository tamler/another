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

    def test_subset_is_not_a_release_gate(self):
        r = record()
        r["cells"] = {c: v for c, v in r["cells"].items() if not c.endswith("/cmux")}
        for wake in gate.WAKE_CELLS:
            r["cells"][wake] = {"status": "pass", "reason": "recipient acknowledged"}
        with self.assertRaises(ValueError):
            gate.validate(r, "1.2.3", SHA)
        with self.assertRaises(ValueError):
            gate.validate(record(preset="non-cmux"), "1.2.3", SHA)
        with self.assertRaises(ValueError):
            json.loads('{"cells":{"agy/plain":{}, "agy/plain":{}}}', object_pairs_hook=gate.unique_fields)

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
from pathlib import Path
argv = sys.argv[1:]
cred = None
if "--credential" in argv:
    i = argv.index("--credential"); cred = argv[i + 1]; del argv[i:i + 2]
envcred = os.environ.get("ANOTHER_CREDENTIAL")
a = [x for x in argv if x != "--json"]
if sys.argv[1:] == ["--version"]:
    print(os.environ.get("FAKE_VERSION", "another 0.0.0")); sys.exit(0)
home = os.environ["ANOTHER_HOME"]
st = os.path.join(home, "state.json")
db = json.load(open(st)) if os.path.exists(st) else {"actors": {}, "mail": []}
default = Path(home, "setup-complete").exists()
SESSION = (Path(home).parent.name.split("-")[1] if default else "fake-session") + "@ROOT"
if os.environ.get("FAKE_UNEXPECTED_JOIN"):
    SESSION = "unrelated@ROOT"


def save():
    json.dump(db, open(st, "w"))


def opt(name):
    return a[a.index(name) + 1] if name in a else None


def fail(code, msg):
    print(json.dumps({"error": {"code": code, "message": msg}})); sys.exit(1)


cmd = a[0] if a else ""
if cmd == "--version":
    print("another 0.0.0")
elif cmd == "hook":
    from pathlib import Path
    open(os.environ["MATRIX_LOG"], "a").write("HOOKINSTALL " + " ".join(a) + "\n")
    paths = {"agy": ".gemini/config/hooks.json", "claude": ".claude/settings.json",
             "codex": ".codex/hooks.json", "grok": ".grok/hooks/another.json"}
    hooks = Path.home() / paths[opt("--client")]
    assert Path.home() == Path(home).parent / "home"
    hooks.parent.mkdir(parents=True, exist_ok=True)
    hooks.write_text('{"hooks":{"SessionStart":[]}}')
elif cmd == "setup":
    Path(home, "setup-complete").touch()
    open(os.environ["MATRIX_LOG"], "a").write("SETUP " + str(Path.home()) + "\n")
elif cmd == "join":
    if len(a) > 1 and a[1] == "grant":
        import pathlib, sys
        name = a[2]
        if a[-1] != "--owner": fail("NO_OWNER", "owner flag required")
        print("Type " + name + " to confirm", file=sys.stderr, flush=True)
        if input().strip() != name: fail("OWNER_CONFIRMATION", "confirmation did not match")
        path = os.path.join(home, "join-grant-" + name + ".json")
        pathlib.Path(path).write_text(json.dumps({"approved_name": name}))
        os.chmod(path, 0o600)
        print(path)
    else:
        name = opt("--name")
        grant = os.environ.get("ANOTHER_JOIN_GRANT_FILE")
        if not grant or not os.path.isfile(grant): fail("JOIN_GRANT_REQUIRED", "join requires an owner grant")
        if json.load(open(grant)).get("approved_name") != name: fail("JOIN_GRANT_NAME", "grant is for another name")
        addr = name + "@ROOT"
        path = os.path.join(home, "joined-" + name + ".json")
        open(path, "w").write(json.dumps({"actor": addr}))
        db["actors"][path] = addr; save()
        print(json.dumps({"actor": {"id": "ID", "name": addr}, "credential_path": path}))
elif cmd == "agent" and a[1] == "list":
    sessions = [SESSION] if not default or Path(home, "native-session").exists() else []
    if os.environ.get("FAKE_HERDR_LAZY_JOIN"):
        sessions = [SESSION] if Path(home, "first-turn").exists() else []
    rows = [{"name": "ULID" + str(i), "address": x} for i, x in enumerate([*sessions, *db["actors"].values()])]
    import time; time.sleep(float(os.environ.get("FAKE_LIST_DELAY", "0")))
    print(json.dumps(rows))
elif cmd == "send":
    # agent CLI: authority is ANOTHER_CREDENTIAL only; v0.1.1 has no such command
    if os.environ.get("FAKE_V011"):
        print("error: unrecognized subcommand 'send'", file=sys.stderr); sys.exit(2)
    if not envcred or envcred not in db["actors"]:
        fail("NO_ACTOR", "names and --agent are not authority")
    to, subject, body = a[1:4]
    if os.environ.get("FAKE_HERDR_LAZY_JOIN"):
        assert to == SESSION
    mid = "M%d" % (len(db["mail"]) + 1)
    db["mail"].append({"message_id": mid, "from": db["actors"][envcred], "to": [to],
                       "subject": subject, "body": body, "acked_at": None})
    save()
    open(os.environ["MATRIX_LOG"], "a").write("ANOTHER SEND\n")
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
    open(os.environ["MATRIX_LOG"], "a").write("ANOTHER SEND\n")
    print(json.dumps({"result": {"projection": {"message_id": mid}}}))
elif cmd in ("inbox", "threads"):
    who = opt("--agent")
    if not who and cmd == "inbox" and envcred in db["actors"] and not os.environ.get("FAKE_V011"):
        # agent CLI inbox of the credential's own actor: id/from/subject/preview rows
        me = db["actors"][envcred]
        rows = [{"id": "R1", "from": os.environ.get("FAKE_REPLY_WRONG_SENDER", m["to"][0]), "subject": "Re",
                 "preview": os.environ.get("FAKE_REPLY_WRONG_CHALLENGE", m["body"].split()[2].rstrip(":")),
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
[ "$3" = new-session ] && [ -n "$FAKE_TMUX_FAIL_START" ] && exit 1
if [ "$3" = capture-pane ]; then
    [ "$5" = -t ] && [ "$6" = =m: ] || exit 1
    echo "TMUX capture" >> "$MATRIX_LOG"
    printf '%s\n' "$FAKE_SCREEN"
fi
if [ "$3" = kill-session ]; then
    [ "$1" = -S ] && [ "$4" = -t ] && [ "$5" = =m ] || exit 1
    echo "TMUX cleanup" >> "$MATRIX_LOG"
    if [ -n "$FAKE_TMUX_CLEANUP_ERROR" ]; then
        echo "$FAKE_TMUX_CLEANUP_ERROR" >&2
        exit 1
    fi
fi
exit 0
"""

FAKE_HERDR = r'''#!/usr/bin/env python3
import json, os, pathlib, sys, time
a = sys.argv[1:]
if a == ["--version"]:
    print("herdr 1.0"); sys.exit(0)
if a[:2] in (["session", "stop"], ["session", "delete"]):
    assert os.environ["HOME"] == os.environ["XDG_CONFIG_HOME"]
    pathlib.Path(os.environ["MATRIX_LOG"]).open("a").write("HERDR " + json.dumps(a) + "\n")
    if a[1] == "stop": pathlib.Path(os.environ["FAKE_HERDR_STOP"] + "-" + a[2]).touch()
    sys.exit(0)
name = a[a.index("--session") + 1]
a = a[a.index("--session") + 2:]
def record():
    with open(os.environ["MATRIX_LOG"], "a") as out:
        out.write("HERDR " + json.dumps([name, *a]) + "\n")
    assert os.environ["HOME"] == os.environ["XDG_CONFIG_HOME"]
    assert os.environ["HERDR_CONFIG_PATH"].startswith(os.environ["XDG_CONFIG_HOME"] + "/")
    assert "HERDR_SOCKET_PATH" not in os.environ
    assert "HERDR_SESSION" not in os.environ
if a == ["server"]:
    record()
    pathlib.Path(os.environ["FAKE_HERDR_READY"] + "-" + name).touch()
    stop = pathlib.Path(os.environ["FAKE_HERDR_STOP"] + "-" + name)
    while not stop.exists(): time.sleep(.02)
    sys.exit(0)
record()
if a[:2] == ["workspace", "list"]:
    if os.environ.get("FAKE_HERDR_SLOW_READY"): time.sleep(30)
    print('{"workspaces":[{"workspace_id":"w-foreign","label":"other"}]}')
elif a[:2] == ["workspace", "create"]:
    if os.environ.get("FAKE_HERDR_FAIL_CREATE"):
        print("workspace creation failed", file=sys.stderr); sys.exit(1)
    env_values = [a[i + 1] for i, value in enumerate(a[:-1]) if value == "--env"]
    path = next(value.split("=", 1)[1] for value in env_values if value.startswith("PATH="))
    pathlib.Path(os.environ["FAKE_HERDR_PATH"]).write_text(path)
    print('{"workspace_id":"w-owned","pane_id":"w-owned:p1"}')
elif a[:2] == ["agent", "start"]:
    kind = a[a.index("--kind") + 1]
    native = a[a.index("--") + 1:]
    assert not any("Matrix check." in value for value in native)
    assert "-i" not in native
    if os.environ.get("FAKE_HERDR_BYPASS_SHIM"):
        sys.exit(0)
    env = dict(os.environ, PATH=pathlib.Path(os.environ["FAKE_HERDR_PATH"]).read_text())
    import subprocess
    subprocess.run([kind, "--version", *native], env=env, check=True)
    if os.environ.get("FAKE_HERDR_BLOCKED"):
        print('{"error":{"code":"agent_not_ready","message":"blocked during startup"}}', file=sys.stderr)
        sys.exit(1)
elif a[:2] == ["pane", "read"]:
    assert a[2:] == ["w-owned:p1", "--source", "recent-unwrapped", "--lines", "40"]
    print(os.environ.get("FAKE_SCREEN", ""))
elif a[:2] == ["agent", "wait"]:
    assert a[3:] == ["--until", "idle", "--until", "done", "--timeout", "10000"]
    sys.exit(0 if os.environ.get("FAKE_HERDR_SETTLES") else 1)
elif a[:2] == ["agent", "prompt"] and os.environ.get("FAKE_HERDR_LAZY_JOIN"):
    assert "Matrix check." in a[-1]
    marker = pathlib.Path(os.environ["ANOTHER_HOME"], "first-turn")
    assert not marker.exists()
    db = json.loads(marker.with_name("state.json").read_text())
    assert not db["mail"]
    marker.touch()
'''


class Runner(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        b = Path(self.tmp.name).resolve()
        self.env = dict(os.environ, ANOTHER_MATRIX_LIVE="1", HOME=str(b))
        for name, body in (("another", FAKE_ANOTHER), ("claude", "#!/bin/sh\n[ \"$1\" = --version ] && { echo claude 1.0; exit 0; }\nexec sleep 30\n"),
                           ("tmux", FAKE_TMUX)):
            p = b / name; p.write_text(body); p.chmod(p.stat().st_mode | stat.S_IEXEC)
            self.env[f"ANOTHER_MATRIX_BIN_{name.upper()}"] = str(p)
        self.env["ANOTHER_MATRIX_BIN_CODEX"] = str(b / "no-such-codex")
        self.log = b / "term.log"
        term = b / "faketerm"
        term.write_text("#!/bin/sh\n[ \"$1\" = --version ] && echo cmux 1.0 && exit 0\n"
                        "echo \"HOME=$HOME $*\" >> \"$MATRIX_LOG\"\n"
                        "if [ \"$1\" = read-screen ]; then\n"
                        "    [ \"$2\" = --workspace ] && [ \"$3\" = workspace:42 ] && [ \"$6\" = 40 ] || exit 1\n"
                        "    printf '%s\\n' \"$FAKE_SCREEN\"; exit 0\n"
                        "fi\n"
                        "[ \"$1\" = new-workspace ] && { echo 'OK workspace:42'; exit 0; }\n"
                        "echo '{\"workspace_id\":\"w1\",\"pane_id\":\"p1\"}'\n")
        term.chmod(term.stat().st_mode | stat.S_IEXEC)
        self.env["MATRIX_LOG"] = str(self.log)
        hv = b / "fakeharness"
        hv.write_text("#!/bin/sh\n[ \"$1\" = --version ] && { echo harness 1.0; exit 0; }\nexec sleep 30\n")
        hv.chmod(0o755)
        self.hv = str(hv)
        for n in ("GROK", "AGY"):
            self.env[f"ANOTHER_MATRIX_BIN_{n}"] = self.hv
        self.env["ANOTHER_MATRIX_BIN_CMUX"] = str(term)
        fake_herdr = b / "fakeherdr"
        fake_herdr.write_text(FAKE_HERDR)
        fake_herdr.chmod(0o755)
        self.env["ANOTHER_MATRIX_BIN_HERDR"] = str(fake_herdr)
        self.env["FAKE_HERDR_READY"] = str(b / "herdr-ready")
        self.env["FAKE_HERDR_STOP"] = str(b / "herdr-stop")
        self.env["FAKE_HERDR_PATH"] = str(b / "herdr-path")
        self.out = str(b / "out")

    def tearDown(self):
        self.tmp.cleanup()

    def go(self, *args, **env):
        old = dict(os.environ)
        os.environ.clear(); os.environ.update(self.env); os.environ.update(env)
        try:
            self.output = io.StringIO()
            with contextlib.redirect_stdout(self.output), contextlib.redirect_stderr(self.output):
                code = matrix.main(["--out-dir", self.out, "--timeout", "8", "--version", "0.0.0", *args])
        finally:
            os.environ.clear(); os.environ.update(old)
        paths = [line[8:] for line in self.output.getvalue().splitlines() if line.startswith("record: ")]
        return code, json.loads(Path(paths[-1]).read_text()) if paths else None

    def test_diagnostic_presets(self):
        staged = [f"{h}/{t}" for h in ("claude", "codex", "grok", "agy")
                  for t in ("plain", "tmux", "herdr")]
        for preset, cells in (("non-cmux", staged), ("default-setup", ["codex/plain", "agy/plain", "claude/plain"])):
            self.assertEqual(self.go("--preset", preset, "--dry-run")[0], 0)
            self.assertEqual(self.output.getvalue().splitlines(), cells)
        for args in (("--preset", "non-cmux", "--cell", "claude/plain"),
                     ("--preset", "non-cmux", "--allow-skip", "claude/plain"),
                     ("--cell", "claude/plain", "--cell", "claude/plain")):
            with self.subTest(args=args), self.assertRaises(SystemExit):
                self.go(*args, "--dry-run")
        code, rec = self.go("--preset", "non-cmux", FAKE_REPLY="1")
        self.assertEqual(code, 1)
        self.assertEqual(set(rec["cells"]), set(staged))
        self.assertEqual(rec["cells"]["codex/plain"]["status"], "skip")
        self.assertEqual(rec["kind"], "fixture")
        self.assertEqual(rec["preset"], "non-cmux")
        self.assertEqual(rec["binary"]["path"], self.env["ANOTHER_MATRIX_BIN_ANOTHER"])
        self.assertRegex(rec["binary"]["sha256"], r"^[0-9a-f]{64}$")

    def default_probe(self, **env):
        fake = Path(self.tmp.name) / "default-harness"
        fake.write_text(
            '#!/bin/sh\n'
            '[ "$1" = --version ] && { echo "harness 1.0"; exit 0; }\n'
            '[ -z "$ANOTHER_CREDENTIAL$ANOTHER_AGENT$OPENAI_API_KEY" ] || exit 1\n'
            '[ -f "$ANOTHER_HOME/setup-complete" ] || exit 2\n'
            '[ ! -d .codex ] && [ ! -d .agents ] && [ ! -d .claude ] || exit 3\n'
            'printf "HARNESS %s %s\\n" "$HOME" "$*" >> "$MATRIX_LOG"\n'
            '[ -z "$FAKE_MANUAL_JOIN" ] || touch "$ANOTHER_HOME/joined-manual.json"\n'
            '[ -z "$FAKE_PROJECT_HOOKS" ] || { mkdir .codex && touch .codex/hooks.json; }\n'
            '[ -z "$FAKE_TRUST" ] || echo "Trust this folder? private text"\n'
            '[ -z "$FAKE_MISSING_JOIN" ] || { echo "Trust this folder? private text"; exit 0; }\n'
            'touch "$ANOTHER_HOME/native-session"\n'
            'exec sleep 30\n')
        fake.chmod(0o755)
        for name in ("CODEX", "AGY", "CLAUDE"):
            self.env[f"ANOTHER_MATRIX_BIN_{name}"] = str(fake)
        return self.go("--preset", "default-setup", "--timeout", "2", FAKE_REPLY="1",
                       ANOTHER_CREDENTIAL="fixture", OPENAI_API_KEY="fixture", **env)

    def test_default_setup_runs_once_per_scratch_home_without_credentials(self):
        code, rec = self.default_probe()
        self.assertEqual(code, 0, rec)
        lines = self.log.read_text().splitlines()
        homes = [line.split()[1] for line in lines if line.startswith("SETUP ")]
        launches = [line for line in lines if line.startswith("HARNESS ")]
        self.assertEqual(len(set(homes)), 3)
        self.assertEqual([line.split()[1] for line in launches], homes)
        self.assertFalse(any(Path(home).exists() for home in homes))
        self.assertFalse(any(line.startswith("HOOKINSTALL") for line in lines))
        self.assertEqual([line.split()[2] for line in launches], ["Matrix", "-i", "Matrix"])
        for row in rec["cells"].values():
            self.assertTrue(row["joined"] and row["received"])
            self.assertEqual(row["first_turn_ms"], 0)
            self.assertIsInstance(row["join_ms"], int)
            self.assertEqual(row["trust"], "no override")

    def test_default_setup_rejects_unverified_registration_and_delivery(self):
        for flag, reason in (("FAKE_MISSING_JOIN", "registration timed out"),
                             ("FAKE_MANUAL_JOIN", "manual credential detected"),
                             ("FAKE_PROJECT_HOOKS", "manual project hooks detected"),
                             ("FAKE_TRUST", "interactive setup required"),
                             ("FAKE_UNEXPECTED_JOIN", "unexpected registration"),
                             ("FAKE_REPLY_WRONG_SENDER", "delivery timed out"),
                             ("FAKE_REPLY_WRONG_CHALLENGE", "delivery timed out")):
            with self.subTest(flag=flag):
                code, rec = self.default_probe(**{flag: "1"})
                self.assertEqual(code, 1)
                for row in rec["cells"].values():
                    self.assertEqual(row["reason"], reason)
                    self.assertIn("gap", row)
                    self.assertFalse(row["received"])
                    if flag in ("FAKE_MISSING_JOIN", "FAKE_TRUST"):
                        self.assertEqual(row["trust"], "trust prompt observed")
                    if flag.startswith("FAKE_REPLY_"):
                        self.assertTrue(row["joined"])
                self.assertNotIn("private text", json.dumps(rec))

    def test_wake_is_a_skip_and_never_join_evidence(self):
        code, rec = self.go("--cell", "claude/wake")
        self.assertEqual(code, 0)
        row = rec["cells"]["claude/wake"]
        self.assertEqual(row["status"], "skip")
        self.assertNotIn("joined", row)
        self.assertNotIn("received", row)

    def test_interrupt_during_stubborn_helper_stops_matrix(self):
        previous = {sig: signal.getsignal(sig) for sig in matrix.INTERRUPTS}

        def interrupted_setup(cell):
            with patch.object(matrix.subprocess, "Popen") as start:
                proc = start.return_value
                proc.poll.return_value = None
                proc.communicate.side_effect = lambda *a, **kw: signal.getsignal(signal.SIGINT)(signal.SIGINT, None)
                proc.wait.side_effect = subprocess.TimeoutExpired("helper", 5)
                try:
                    matrix.run(["helper"])
                finally:
                    proc.terminate.assert_called_once_with()
                    proc.kill.assert_not_called()

        with patch.object(matrix.Cell, "setup", autospec=True, side_effect=interrupted_setup) as setup:
            with self.assertRaisesRegex(KeyboardInterrupt, "SIGINT"):
                self.go("--cell", "claude/plain", "--cell", "agy/plain")
            setup.assert_called_once()
        self.assertEqual({sig: signal.getsignal(sig) for sig in matrix.INTERRUPTS}, previous)
        self.assertIn("command cleanup failed", self.output.getvalue())

    def test_stubborn_helper_timeout_reports_cleanup_failure(self):
        with patch.object(matrix.subprocess, "Popen") as start:
            proc = start.return_value
            proc.poll.return_value = None
            proc.communicate.side_effect = subprocess.TimeoutExpired("helper", 1)
            proc.wait.side_effect = subprocess.TimeoutExpired("helper", 5)
            with self.assertRaisesRegex(RuntimeError, "command cleanup failed"):
                matrix.run(["helper"], timeout=1)
            proc.terminate.assert_called_once_with()
            proc.kill.assert_not_called()

    def test_stubborn_plain_process_reports_cleanup_failure_without_force_kill(self):
        sent = []
        ticks = iter((0, 11))
        with patch.object(matrix.os, "waitpid", return_value=(0, 0)), \
             patch.object(matrix.os, "kill", side_effect=lambda pid, sig: sent.append((pid, sig))), \
             patch.object(matrix.os, "killpg") as group_signal, \
             patch.object(matrix.time, "monotonic", side_effect=lambda: next(ticks)), \
             patch.object(matrix.time, "sleep"):
            with self.assertRaisesRegex(RuntimeError, "cleanup failed"):
                matrix._kill(123)
        self.assertEqual(sent, [(123, matrix.signal.SIGTERM)])
        group_signal.assert_not_called()

    def test_stubborn_herdr_server_is_not_force_stopped_or_deleted(self):
        with patch.dict(os.environ, self.env), patch.object(matrix.subprocess, "Popen") as start, \
             patch.object(matrix, "run") as command:
            server = start.return_value
            server.poll.return_value = None
            server.wait.side_effect = subprocess.TimeoutExpired("server", 5)
            command.return_value = subprocess.CompletedProcess([], 0, "{}", "")
            cell = matrix.Cell("claude", "herdr", None, self.tmp.name)
            cell.env = cell.scratch_env()
            # The shim needs the owner grant that setup would issue in the scratch home.
            cell.join_grants["claude"] = cell.ahome / "join-grant-claude.json"
            with self.assertRaisesRegex(RuntimeError, "pane id"):
                cell.launch_herdr(["claude"])
            with self.assertRaisesRegex(RuntimeError, "cleanup failed"):
                cell.close()
            server.terminate.assert_called_once_with()
            server.kill.assert_not_called()
            self.assertFalse(any("delete" in call.args[0] for call in command.call_args_list))

    def test_refuses_without_live(self):
        self.env.pop("ANOTHER_MATRIX_LIVE")
        os.environ.pop("ANOTHER_MATRIX_LIVE", None)
        code, rec = self.go()
        self.assertEqual((code, rec), (2, None))

    def test_pass_and_fallback(self):
        code, rec = self.go("--cell", "claude/plain", FAKE_REPLY="1")
        self.assertEqual(code, 0)
        self.assertEqual(rec["cells"]["claude/plain"]["reason"], "recipient replied with token")

    def test_plain_sets_term_for_its_pty(self):
        fake = Path(self.env["ANOTHER_MATRIX_BIN_CLAUDE"])
        seen = Path(self.env["HOME"]) / "child-term"
        fake.write_text('#!/bin/sh\n[ "$1" = --version ] && exit 0\n'
                        f'printf "%s\\n" "$TERM" > "{seen}"\n')
        for term in ("dumb", "vt100"):
            with self.subTest(term=term):
                seen.unlink(missing_ok=True)
                code, rec = self.go("--cell", "claude/plain", FAKE_REPLY="1", FAKE_LIST_DELAY="1", TERM=term)
                self.assertEqual(code, 0, rec)
                self.assertEqual(seen.read_text(), "xterm-256color\n")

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
        self.assertEqual(code, 1)

    def test_cmux_skip_reason_outside_cmux(self):
        for k in ("CMUX_SURFACE_ID", "CMUX_WORKSPACE_ID"):
            self.env.pop(k, None)

        _, rec = self.go("--cell", "claude/cmux", FAKE_REPLY="1")
        self.assertIn("not inside cmux", rec["cells"]["claude/cmux"]["reason"])

    def test_tmux_with_fake(self):
        code, rec = self.go("--cell", "claude/tmux", FAKE_REPLY="1")
        self.assertEqual((code, rec["cells"]["claude/tmux"]["status"]), (0, "pass"))
        self.assertNotIn("notes", rec["cells"]["claude/tmux"])
        self.assertFalse(self.log.exists() and "TMUX capture" in self.log.read_text())

    def test_tmux_start_failure_does_not_capture_screen(self):
        code, rec = self.go("--cell", "claude/tmux", FAKE_TMUX_FAIL_START="1")
        self.assertEqual(code, 1, rec)
        self.assertIn("tmux start failed", rec["cells"]["claude/tmux"]["reason"])
        self.assertFalse(self.log.exists() and "TMUX capture" in self.log.read_text())

    def test_failed_cells_receipts_omit_terminal_contents(self):
        for terminal in ("herdr", "tmux", "cmux"):
            with self.subTest(terminal=terminal):
                self.log.unlink(missing_ok=True)
                name = f"claude/{terminal}"
                code, rec = self.go("--cell", name, "--timeout", "1", CMUX_SURFACE_ID="s1",
                                    FAKE_HERDR_BLOCKED="1", FAKE_REPLY="0",
                                    FAKE_SCREEN='\x1b[31mStartup prompt\x1b[0m\nAPI_KEY="synthetic value"')
                self.assertEqual(code, 1, rec)
                row = rec["cells"][name]
                self.assertEqual(row["status"], "fail")
                self.assertNotIn("notes", row)
                self.assertNotIn("screen_tail", row)
                self.assertNotIn("synthetic value", json.dumps(rec))

    def test_screen_tail_caps_lines_and_utf8_bytes_after_redaction(self):
        text = "\n".join(str(i) for i in range(50))
        self.assertEqual(matrix.screen_tail(text).splitlines(), text.splitlines()[10:])
        tail = matrix.screen_tail("界" * 2000 + "\nAuthorization: Token hidden-value")
        self.assertLessEqual(len(tail.encode()), 4096)
        self.assertTrue(tail.endswith("Authorization: <redacted>"))
        self.assertEqual(matrix.screen_tail("\x1b]0;window-title\x07ghp_" + "a" * 30), "<token>")
        self.assertEqual(matrix.screen_tail("Basic setup\nBearer aBcD1234"),
                         "Basic setup\nBearer <token>")

    def test_reply_pass(self):
        code, rec = self.go("--cell", "claude/plain", FAKE_REPLY="1")
        row = rec["cells"]["claude/plain"]
        self.assertEqual(code, 0)
        self.assertEqual(row["status"], "pass")
        self.assertEqual(row["reason"], "recipient replied with token")
        self.assertTrue(row["joined"])
        self.assertTrue(row["received"])
        self.assertIsInstance(row["first_turn_ms"], int)
        self.assertIsInstance(row["join_ms"], int)
        self.assertTrue(row["trust"])

    def test_judge_ignores_subject(self):
        back = json.dumps({"messages": [{"from": "r@x", "subject": "Re: tok", "body": "no"}]})
        self.assertIsNone(matrix.judge(back, "tok", "r@x"))
        self.assertIsNone(matrix.judge("", "tok", "r@x"))

    def test_judge_requires_exact_sender_and_challenge(self):
        for sender, body in (("other@x", "tok"), ("r@x", "wrong"), ("r@x", "tok plus text")):
            with self.subTest(sender=sender, body=body):
                back = json.dumps({"messages": [{"from": sender, "body": body}]})
                self.assertIsNone(matrix.judge(back, "tok", "r@x"))
        self.assertEqual(matrix.judge(json.dumps({"messages": [{"from": "r@x", "body": "tok"}]}),
                                      "tok", "r@x"), "recipient replied with token")

    def test_owner_inbox_view_is_refused_like_the_real_cli(self):
        p = subprocess.run([self.env["ANOTHER_MATRIX_BIN_ANOTHER"], "--json", "inbox", "--agent", "x@ROOT"],
                           env=dict(self.env, ANOTHER_HOME=self.tmp.name), capture_output=True, text=True)
        self.assertEqual(p.returncode, 1)
        self.assertIn("NO_ACTOR", p.stdout)

    def test_installs_own_hook_pack(self):
        code, rec = self.go("--cell", "claude/plain", FAKE_REPLY="1")
        self.assertEqual(rec["cells"]["claude/plain"]["status"], "pass", rec)
        self.assertIn("HOOKINSTALL hook install --client claude", self.log.read_text())

    def test_staged_cells_use_scratch_home_and_project_hooks(self):
        outside = Path(self.env["HOME"])
        for harness, (_, hook_path) in matrix.HOOK_PATHS.items():
            with self.subTest(harness=harness):
                seen = outside / f"{harness}-seen"
                fake = outside / f"fake-{harness}"
                fake.write_text(
                    '#!/bin/sh\n'
                    '[ "$1" = --version ] && { echo "fake 1.0"; exit 0; }\n'
                    'case "$HOME" in */matrix-' + harness + '-plain-*/harness-home) ;; *) exit 2;; esac\n'
                    'case "$ANOTHER_HOME" in */matrix-' + harness + '-plain-*/another) ;; *) exit 3;; esac\n'
                    'case "$PWD" in */matrix-' + harness + '-plain-*/project) ;; *) exit 6;; esac\n'
                    '[ -z "${ANOTHER_CREDENTIAL-}${ANOTHER_AGENT-}" ] || exit 4\n'
                    f'test -f {hook_path} || exit 5\n'
                    f'touch "{seen}"\n'
                    'exec sleep 30\n')
                fake.chmod(0o755)
                self.env[f"ANOTHER_MATRIX_BIN_{harness.upper()}"] = str(fake)
                code, rec = self.go("--cell", f"{harness}/plain", FAKE_REPLY="1")
                self.assertEqual(code, 0, rec)
                self.assertTrue(seen.is_file())
                self.assertEqual(list(outside.glob("another-matrix-*")), [])

    def test_clear_project_removes_read_only_subdirectories(self):
        root = Path(self.env["HOME"])
        with patch.object(matrix.Path, "home", return_value=root):
            cell = matrix.Cell("codex", "plain", None, root)
        directory = cell.proj / "parent"
        nested = directory / "nested"
        nested.mkdir(parents=True)
        (nested / "file").touch()
        (directory / "empty").mkdir()
        outside = root / "outside"
        outside.mkdir()
        (outside / "keep").touch()
        (nested / "outside").symlink_to(outside, target_is_directory=True)
        nested.chmod(0o555)
        directory.chmod(0o555)
        cell.clear_project()
        self.assertEqual(list(cell.proj.iterdir()), [])
        self.assertTrue((outside / "keep").is_file())

    def test_scratch_home_config_changes_leave_caller_home_untouched(self):
        home = Path(self.env["HOME"])
        config = home / ".codex/config.toml"
        config.parent.mkdir()
        config.write_text("original")
        fake = home / "mutate"
        fake.write_text('#!/bin/sh\n[ "$1" = --version ] && exit 0\n'
                        'case "$HOME" in */matrix-codex-plain-*/harness-home) ;; *) exit 2;; esac\n'
                        'mkdir -p "$HOME/.codex"\n'
                        'echo changed >> "$HOME/.codex/config.toml"\n'
                        'mkdir -p "$HOME/.grok/hooks"\n'
                        'touch "$HOME/.grok/hooks/new.json"\n'
                        'exec sleep 30\n')
        fake.chmod(0o755)
        self.env["ANOTHER_MATRIX_BIN_CODEX"] = str(fake)
        code, rec = self.go("--cell", "codex/plain", FAKE_REPLY="1", FAKE_LIST_DELAY="1")
        self.assertEqual(code, 0, rec)
        self.assertEqual(config.read_text(), "original")

    def test_agy_staged_hooks_are_in_scratch_project(self):
        home = Path(self.env["HOME"])
        installed, workspace = matrix.HOOK_PATHS["agy"]
        live = home / installed
        live.parent.mkdir(parents=True)
        original = b'{ "hooks": { "Stop": [] } }\r\n'
        live.write_bytes(original)
        seen = home / "agy-hook-bytes"
        fake = home / "fake-keychain-agy"
        fake.write_text(
            '#!/bin/sh\n'
            '[ "$1" = --version ] && exit 0\n'
            'case "$HOME" in */matrix-agy-*/harness-home) ;; *) exit 2;; esac\n'
            'case "$ANOTHER_HOME" in */matrix-agy-*/another) ;; *) exit 3;; esac\n'
            f'cat "$PWD/{workspace}" > "{seen}" || exit 5\n'
            '[ "$1" = --check-env ] && exit 0\n'
            'exec sleep 30\n')
        fake.chmod(0o755)
        self.env.update(ANOTHER_MATRIX_BIN_AGY=str(fake))
        previous = None
        for reply, expected in (("1", 0), ("0", 1)):
            seen.unlink(missing_ok=True)
            code, _ = self.go("--cell", "agy/plain", "--timeout", "2", FAKE_REPLY=reply, FAKE_LIST_DELAY="0.3")
            self.assertEqual(code, expected)
            current = seen.read_bytes()
            self.assertTrue(current)
            if previous is not None:
                self.assertEqual(current, previous)
            previous = current
            self.assertEqual(live.read_bytes(), original)

        with patch.dict(os.environ, self.env):
            cell = matrix.Cell("agy", "herdr", None, self.tmp.name)
            try:
                cell.setup()
                for argv in (cell.wrapped([str(fake), "--check-env"]),
                             [str(cell.shim() / "agy"), "--check-env"]):
                    seen.unlink(missing_ok=True)
                    subprocess.run(argv, cwd=cell.proj, env=cell.env, check=True, timeout=5)
                    self.assertEqual(seen.read_bytes(), previous)
                    self.assertEqual(live.read_bytes(), original)
            finally:
                cell.close()

        seen.unlink()
        with subprocess.Popen([sys.executable, matrix.__file__, "--cell", "agy/plain", "--out-dir", self.out],
                              env=dict(self.env, FAKE_REPLY="0", TMPDIR=str(home)),
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as runner:
            try:
                end = time.monotonic() + 10
                while not seen.exists() and runner.poll() is None and time.monotonic() < end:
                    time.sleep(0.05)
                self.assertTrue(seen.is_file())
            finally:
                if runner.poll() is None:
                    runner.send_signal(signal.SIGINT)
                self.assertEqual(runner.wait(timeout=15), 130)
        self.assertEqual(live.read_bytes(), original)
        self.assertEqual(list(home.glob("matrix-agy-plain-*")), [])

    def test_tmux_cleanup_failure_is_reported(self):
        for reply, error in (("1", "no server running on matrix socket"),
                             ("1", "transport error"), ("0", "transport error")):
            with self.subTest(reply=reply, error=error):
                code, rec = self.go("--cell", "claude/tmux", "--timeout", "2", FAKE_REPLY=reply,
                                    FAKE_TMUX_CLEANUP_ERROR=error)
                cell = rec["cells"]["claude/tmux"]
                cleanup_failed = error == "transport error"
                self.assertEqual(code, 1 if reply == "0" or cleanup_failed else 0, cell)
                self.assertEqual(cell["status"], "fail" if reply == "0" or cleanup_failed else "pass")
                if error == "transport error":
                    self.assertIn("cleanup", cell["reason"])

    def test_claude_trust_preserves_state_on_pass_failure_and_signal(self):
        home = Path(self.env["HOME"])
        state = home / ".claude.json"
        original = {"projects": {"old": {}, "/unrelated": {"history": 3}}, "unrelated": [True, "é"]}
        state.write_text(json.dumps(original))
        state.chmod(0o640)
        seen = home / "trusted"
        fake = home / "check-trust"
        fake.write_text(
            '#!/usr/bin/env python3\n'
            'import json, os, pathlib, sys, time\n'
            'if sys.argv[1] == "--version": sys.exit(0)\n'
            'p = pathlib.Path.home()\n'
            'assert json.loads((p / ".claude.json").read_text())["projects"][os.getcwd()]["hasTrustDialogAccepted"]\n'
            'settings = pathlib.Path(sys.argv[sys.argv.index("--settings") + 1])\n'
            'assert json.loads(settings.read_text()) == {"skipDangerousModePermissionPrompt": True}\n'
            f'pathlib.Path({str(seen)!r}).touch()\n'
            'time.sleep(30)\n')
        fake.chmod(0o755)
        self.env["ANOTHER_MATRIX_BIN_CLAUDE"] = str(fake)
        for reply, expected in (("1", 0), ("0", 1)):
            seen.unlink(missing_ok=True)
            code, rec = self.go("--cell", "claude/plain", "--timeout", "2", FAKE_REPLY=reply, FAKE_LIST_DELAY="0.3")
            self.assertEqual(code, expected, rec)
            self.assertTrue(seen.is_file())
            self.assertEqual(json.loads(state.read_bytes()), original)
            self.assertEqual(stat.S_IMODE(state.stat().st_mode), 0o640)

        seen.unlink()
        env = dict(self.env, FAKE_REPLY="0", TMPDIR=str(home))
        with subprocess.Popen([sys.executable, matrix.__file__, "--cell", "claude/plain",
                               "--out-dir", self.out], env=env,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as runner:
            try:
                end = time.monotonic() + 10
                while not seen.exists() and runner.poll() is None and time.monotonic() < end:
                    time.sleep(0.05)
                self.assertTrue(seen.is_file())
                # A concurrent caller-home change must remain untouched by the scratch cell.
                original["other_session"] = "saved"
                state.write_text(json.dumps(original))
            finally:
                if runner.poll() is None:
                    runner.send_signal(signal.SIGTERM)
                self.assertEqual(runner.wait(timeout=10), 130)
        self.assertEqual(json.loads(state.read_bytes()), original)
        self.assertEqual(list(home.glob("matrix-claude-plain-*")), [])

    def test_claude_trust_reloads_concurrent_update_and_skips_already_trusted(self):
        home = Path(self.env["HOME"])
        path = home / ".claude.json"
        project = home / "another-matrix/projects/claude"
        path.write_bytes(b'{"unrelated": "before"}')
        read = matrix.read_claude_state
        count = 0

        def concurrent_read(p):
            nonlocal count
            count += 1
            if count == 2:
                path.write_bytes(b'{"unrelated": "after", "other": {"n": 1}}')
            return read(p)

        with patch.object(matrix, "read_claude_state", side_effect=concurrent_read):
            matrix.update_claude_trust(path, project)
        self.assertEqual(json.loads(path.read_bytes()), {
            "unrelated": "after", "other": {"n": 1},
            "projects": {str(project): {"hasTrustDialogAccepted": True}}})
        original = path.read_bytes()
        with patch.object(matrix.os, "replace") as replace:
            matrix.update_claude_trust(path, project)
            replace.assert_not_called()
        self.assertEqual(path.read_bytes(), original)

    def test_claude_trust_changes_only_target_bytes(self):
        path = Path(self.env["HOME"]) / ".claude.json"
        project = Path("/a.project/é")
        for indent, newline, trailing, old in (
            (b"\t", b"\r\n", b"\r\n", b""),
            (b"    ", b"\n", b"", b"false"),
        ):
            with self.subTest(indent=indent, newline=newline):
                prefix = (
                    b"{" + newline + indent + br'"escaped\/path" : "\u00e9",' + newline
                    + indent + b'"projects": {' + newline + indent * 2
                    + json.dumps(str(project), ensure_ascii=False).encode() + b" : {" + newline
                    + indent * 3 + '"history": "漢字"'.encode()
                )
                suffix = (newline + indent * 2 + b"}" + newline + indent + b"}," + newline
                          + indent + b'"number" : 1.000e+00' + newline + b"}" + trailing)
                member = b"," + newline + indent * 3 + b'"hasTrustDialogAccepted": '
                if old:
                    prefix += member
                    member = b""
                path.write_bytes(prefix + old + suffix)
                matrix.update_claude_trust(path, project)
                self.assertEqual(path.read_bytes(), prefix + member + b"true" + suffix)
                mtime = path.stat().st_mtime_ns
                matrix.update_claude_trust(path, project)
                self.assertEqual(path.read_bytes(), prefix + member + b"true" + suffix)
                self.assertEqual(path.stat().st_mtime_ns, mtime)

    def test_claude_trust_leaves_malformed_state_untouched(self):
        home = Path(self.env["HOME"])
        path = home / ".claude.json"
        project = home / "another-matrix/projects/claude"
        for malformed in (b"", b"null", b'{"projects": null}', json.dumps({
                "projects": {str(project): []}}).encode()):
            with self.subTest(malformed=malformed):
                path.write_bytes(malformed)
                with self.assertRaisesRegex(RuntimeError, "requires valid project state"):
                    matrix.update_claude_trust(path, project)
                self.assertEqual(path.read_bytes(), malformed)

    def test_paths_are_resolved(self):
        real = Path(self.tmp.name) / "real"
        real.mkdir()
        link = Path(self.tmp.name) / "link"
        link.symlink_to(real)
        c = matrix.Cell("claude", "plain", None, str(link))
        self.assertEqual(c.root, c.root.resolve())
        c.close()

    def test_fake_refuses_bare_send(self):
        p = subprocess.run([self.env["ANOTHER_MATRIX_BIN_ANOTHER"], "--json", "send", "--from", "x"],
                           env=dict(self.env, ANOTHER_HOME=self.tmp.name), capture_output=True, text=True)
        self.assertEqual(p.returncode, 1)
        self.assertIn("NO_ACTOR", p.stdout)

    def test_herdr_control_client_uses_private_home_and_environment(self):
        code, rec = self.go("--cell", "claude/herdr", FAKE_REPLY="1",
                            HERDR_SOCKET_PATH="/tmp/stale.sock", HERDR_SESSION="stale")
        self.assertEqual(rec["cells"]["claude/herdr"]["status"], "pass", rec)
        lines = [json.loads(line[6:]) for line in self.log.read_text().splitlines()
                 if line.startswith("HERDR ")]
        self.assertTrue(lines)
        scoped = [row for row in lines if row[0] not in ("session",)]
        session = scoped[0][0]
        self.assertRegex(session, r"^another-matrix-[a-f0-9]{8}$")
        self.assertTrue(all(row[0] == session for row in scoped), lines)
        operations = [row[1:] for row in scoped]
        self.assertIn(["server"], operations)
        self.assertIn(["workspace", "list"], operations)
        create = next(op for op in operations if op[:2] == ["workspace", "create"])
        self.assertIn("--label", create)
        self.assertIn(session, create)
        start = next(op for op in operations if op[:2] == ["agent", "start"])
        self.assertIn("--kind", start)
        self.assertNotIn("-i", start)
        prompt_op = next(op for op in operations if op[:2] == ["agent", "prompt"])
        self.assertNotIn(session.rsplit("-", 1)[1], " ".join(prompt_op[3:]))
        all_lines = self.log.read_text().splitlines()
        self.assertLess(all_lines.index("ANOTHER SEND"), next(
            i for i, line in enumerate(all_lines)
            if line.startswith("HERDR ") and json.loads(line[6:])[1:3] == ["agent", "prompt"]))
        self.assertIn(["workspace", "close", "w-owned"], operations)
        self.assertFalse(any(op[:2] == ["workspace", "close"] and "w-foreign" in op
                             for op in operations))
        self.assertIn(["session", "stop", session], lines)
        self.assertIn(["session", "delete", session], lines)
        for marker in ("READY", "STOP"):
            self.assertTrue(Path(f"{self.env[f'FAKE_HERDR_{marker}']}-{session}").exists())

    def test_agy_herdr_preserves_settings_and_starts_first_turn_before_send(self):
        code, rec = self.go("--cell", "agy/herdr", FAKE_REPLY="1", FAKE_HERDR_LAZY_JOIN="1")
        self.assertEqual(rec["cells"]["agy/herdr"]["status"], "pass", rec)
        lines = [json.loads(line[6:]) for line in self.log.read_text().splitlines()
                 if line.startswith("HERDR ")]
        operations = [row[1:] for row in lines if row[0] != "session"]
        start = next(op for op in operations if op[:2] == ["agent", "start"])
        self.assertIn("--kind", start)
        self.assertIn("agy", start)
        self.assertIn("--dangerously-skip-permissions", start)
        settings_index = start.index("--settings")
        settings = json.loads(start[settings_index + 1])
        create = next(op for op in operations if op[:2] == ["workspace", "create"])
        self.assertEqual(settings["trustedWorkspaces"], [create[create.index("--cwd") + 1]])
        self.assertNotIn("-i", start)
        self.assertFalse(any("Matrix check." in value for value in start))
        prompt = next(op for op in operations if op[:2] == ["agent", "prompt"])
        self.assertIn("Matrix check.", prompt[-1])
        self.assertIn("keep retrying the inbox call for 203 seconds", prompt[-1])
        self.assertIn("check once more at the end", prompt[-1])
        self.assertNotIn("sleep", prompt[-1])
        self.assertNotIn(lines[0][0].rsplit("-", 1)[1], prompt[-1])
        self.assertEqual(sum(op[:2] == ["agent", "prompt"] for op in operations), 1)

    def test_codex_herdr_waits_out_transient_block_and_starts_first_turn_before_send(self):
        code, rec = self.go("--cell", "codex/herdr", FAKE_REPLY="1", FAKE_HERDR_BLOCKED="1",
                            FAKE_HERDR_SETTLES="1", FAKE_HERDR_LAZY_JOIN="1",
                            ANOTHER_MATRIX_BIN_CODEX=self.hv)
        self.assertEqual((code, rec["cells"]["codex/herdr"]["status"]), (0, "pass"), rec)
        log = self.log.read_text().splitlines()
        start = next(i for i, line in enumerate(log) if '"agent", "start"' in line)
        self.assertIn("check_for_update_on_startup=false", log[start])
        wait = next(i for i, line in enumerate(log) if '"agent", "wait"' in line)
        task = next(i for i, line in enumerate(log) if "Matrix check." in line)
        self.assertEqual(sorted([start, wait, task, log.index("ANOTHER SEND")]),
                         [start, wait, task, log.index("ANOTHER SEND")])

    def test_codex_herdr_preserves_persistent_block(self):
        code, rec = self.go("--cell", "codex/herdr", FAKE_REPLY="1", FAKE_HERDR_BLOCKED="1",
                            FAKE_SCREEN="Startup approval required", ANOTHER_MATRIX_BIN_CODEX=self.hv)
        cell = rec["cells"]["codex/herdr"]
        self.assertEqual((code, cell["status"]), (1, "fail"))
        self.assertIn("agent_not_ready", cell["reason"])
        self.assertNotIn("Startup approval required", json.dumps(rec))
        self.assertNotIn('"agent", "prompt"', self.log.read_text())

    def test_codex_herdr_requires_shim_before_first_prompt(self):
        code, rec = self.go("--cell", "codex/herdr", FAKE_HERDR_BYPASS_SHIM="1",
                            ANOTHER_MATRIX_BIN_CODEX=self.hv)
        self.assertEqual(code, 1)
        self.assertIn("did not run the scrubbing shim", rec["cells"]["codex/herdr"]["reason"])
        self.assertNotIn('"agent", "prompt"', self.log.read_text())

    def test_agy_herdr_reports_onboarding_without_prompting(self):
        code, rec = self.go("--cell", "agy/herdr", FAKE_REPLY="1",
                            FAKE_SCREEN="Welcome to Antigravity CLI!\nChoose your color scheme:")
        cell = rec["cells"]["agy/herdr"]
        self.assertEqual((code, cell["status"]), (1, "fail"))
        self.assertIn("agy is waiting for first-run setup", cell["reason"])
        self.assertNotIn("Choose your color scheme", json.dumps(rec))
        log = self.log.read_text()
        self.assertNotIn('"agent", "prompt"', log)
        self.assertNotIn("ANOTHER SEND", log)

    def test_herdr_cleans_failed_start_and_does_not_close_unowned_workspaces(self):
        code, rec = self.go("--cell", "claude/herdr", FAKE_HERDR_FAIL_CREATE="1")
        self.assertEqual(code, 1)
        self.assertEqual(rec["cells"]["claude/herdr"]["status"], "fail")
        lines = [json.loads(line[6:]) for line in self.log.read_text().splitlines()
                 if line.startswith("HERDR ")]
        self.assertIn(["session", "stop", lines[0][0]], lines)
        self.assertIn(["session", "delete", lines[0][0]], lines)
        self.assertFalse(any(row[1:3] == ["workspace", "close"] for row in lines if row[0] != "session"))

    def test_herdr_cleans_named_session_on_signal(self):
        ready = Path(self.env["FAKE_HERDR_READY"])
        pattern = f"{ready.name}-another-matrix-*"

        def checking_readiness():
            return (any(ready.parent.glob(pattern)) and self.log.exists()
                    and '"workspace", "list"' in self.log.read_text())

        with subprocess.Popen([sys.executable, matrix.__file__, "--cell", "claude/herdr",
                               "--out-dir", self.out],
                              env=dict(self.env, FAKE_REPLY="0", FAKE_HERDR_SLOW_READY="1",
                                       TMPDIR=self.env["HOME"]),
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as runner:
            try:
                end = time.monotonic() + 10
                while not checking_readiness() and runner.poll() is None and time.monotonic() < end:
                    time.sleep(.05)
                self.assertTrue(checking_readiness())
                self.assertEqual(len(list(ready.parent.glob(pattern))), 1)
            finally:
                if runner.poll() is None:
                    runner.send_signal(signal.SIGTERM)
                self.assertEqual(runner.wait(timeout=20), 130)
        lines = [json.loads(line[6:]) for line in self.log.read_text().splitlines()
                 if line.startswith("HERDR ")]
        session = next(row[0] for row in lines if row[0] != "session")
        self.assertTrue(ready.with_name(f"{ready.name}-{session}").exists())
        self.assertIn(["session", "stop", session], lines)
        self.assertIn(["session", "delete", session], lines)
        self.assertFalse(any(row[1:3] == ["workspace", "close"] and row[3] != "w-owned"
                             for row in lines if row[0] != "session"))

    def test_cmux_inside_cmux_scrubs_and_closes(self):
        code, rec = self.go("--cell", "claude/cmux", FAKE_REPLY="1", CMUX_SURFACE_ID="s1", CODEX_HOME="/live")
        self.assertEqual(rec["cells"]["claude/cmux"]["status"], "pass", rec)
        text = self.log.read_text()
        self.assertIn("new-workspace", text)
        self.assertIn("/shim/claude ", text)
        self.assertIn("close-workspace --workspace", text)

    def test_prompt_has_no_token(self):
        self.assertNotIn("{token}", matrix.PROMPT)
        c = matrix.Cell("claude", "plain", None, self.tmp.name)
        try:
            with patch.dict(os.environ, self.env):
                argv = " ".join(c.harness_argv())
                self.assertNotIn(c.tag, argv)
                self.assertNotIn(c.challenge, argv)
        finally:
            c.close()

    def test_v011_fallback_pass(self):
        code, rec = self.go("--cell", "claude/plain", FAKE_REPLY="1", FAKE_V011="1")
        self.assertEqual(rec["cells"]["claude/plain"]["status"], "pass", rec)

    def test_agent_cli_send_needs_credential(self):
        p = subprocess.run([self.env["ANOTHER_MATRIX_BIN_ANOTHER"], "--json", "send", "x@ROOT", "s", "b"],
                           env=dict(self.env, ANOTHER_HOME=self.tmp.name), capture_output=True, text=True)
        self.assertIn("NO_ACTOR", p.stdout)

    def test_daemon_wrapper_scrubs_variables_unknown_to_runner(self):
        with patch.dict(os.environ, self.env):
            c = matrix.Cell("grok", "tmux", None, self.tmp.name)
            try:
                c.setup()
                dump = ["sh", "-c", 'env']
                scrubbed = ("CMUX_UNEXPECTED", "HERDR_UNEXPECTED", "ANOTHER_UNEXPECTED",
                            "CLAUDE_CODE_ENTRYPOINT", "CODEX_HOME", "CLAUDE_CONFIG_DIR",
                            "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME",
                            "XDG_CACHE_HOME", "XDG_RUNTIME_DIR", "TMUX", "ANTHROPIC_API_KEY",
                            "ANTHROPIC_BASE_URL", "ANTIGRAVITY_CONVERSATION_ID")
                env = dict(self.env, **dict.fromkeys(scrubbed, "x"))
                for argv in (c.wrapped(dump), [str(c.shim("sh") / "grok"), *dump[1:]]):
                    p = subprocess.run(argv, env=env, capture_output=True, text=True, check=True)
                    self.assertIn(f'HOME={c.harness_home}\n', p.stdout)
                    self.assertIn(f"ANOTHER_HOME={c.ahome}\n", p.stdout)
                    self.assertIn(f"ANOTHER_JOIN_GRANT_FILE={c.join_grants['grok']}\n", p.stdout)
                    self.assertIn("GROK_FOLDER_TRUST=0\n", p.stdout)
                    for name in scrubbed:
                        self.assertNotIn(f"{name}=", p.stdout)
            finally:
                c.close()

    def test_prerelease_and_build_versions_reach_gate_intact(self):
        for version in ("0.1.2-rc.1", "0.1.2+build.42", "0.1.2-rc.1+build.42"):
            with self.subTest(version=version):
                prefix = "2026 " if version.endswith("build.42") else ""
                code, rec = self.go("--cell", "claude/plain", "--version", version,
                                    FAKE_REPLY="1", FAKE_VERSION=f"{prefix}another {version}")
                self.assertEqual(code, 0)
                self.assertEqual(rec["tools"]["another"], f"another {version}")
                self.assertEqual(rec["binary"]["version"], rec["tools"]["another"])
                full = record(version=version)
                full["tools"]["another"] = rec["tools"]["another"]
                gate.validate(full, version, SHA)
                full["version"] = "0.1.2"
                with self.assertRaisesRegex(ValueError, "different another version"):
                    gate.validate(full, "0.1.2", SHA)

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
        logs = [json.loads(line[6:]) for line in self.log.read_text().splitlines()
                if line.startswith("HERDR ")]
        sessions = {row[0] for row in logs if row[1:] == ["server"]}
        self.assertEqual(len(sessions), len(matrix.HARNESSES))
        for marker in ("READY", "STOP"):
            path = Path(self.env[f"FAKE_HERDR_{marker}"])
            self.assertEqual({p.name for p in path.parent.glob(f"{path.name}-*")},
                             {f"{path.name}-{session}" for session in sessions})
        self.assertEqual(rec["tools"]["tmux"], "tmux 3.4")
        self.assertEqual(rec["kind"], "fixture")
        rec["kind"] = "live"  # simulate a complete production record in memory
        rec["dirty_tree"] = False
        rec["host"]["system"] = "Darwin"  # the runner here is Linux; the checker wants macOS
        gate.validate(rec, "0.0.0", rec["commit"])

    def test_wake_skip_does_not_fail_run(self):
        code, rec = self.go("--cell", "claude/wake")
        self.assertEqual((code, rec["cells"]["claude/wake"]["status"]), (0, "skip"))

    def test_wake_skip_needs_no_credentials(self):
        code, rec = self.go("--cell", "claude/wake")
        self.assertEqual((code, rec["cells"]["claude/wake"]["status"]), (0, "skip"))

    def test_unattended_flags_and_idle_safe_prompt(self):
        want = {"claude": "bypassPermissions", "codex": "--dangerously-bypass-approvals-and-sandbox",
                "grok": "--always-approve", "agy": "--dangerously-skip-permissions"}
        for h, flag in want.items():
            self.assertIn(flag, matrix.APPROVAL[h])
        self.assertIn("Run each command by itself", matrix.PROMPT)
        self.assertNotIn("sleep", matrix.PROMPT)
        self.assertIn("start with the token", matrix.PROMPT)
        self.assertNotIn(" -a ", matrix.PROMPT)

    def test_harness_argv_carries_approval_flags(self):
        for h in matrix.HARNESSES:
            c = matrix.Cell(h, "plain", None, self.tmp.name)
            c.proj = Path(self.env["HOME"]) / "project.with.dot"
            c.root = Path(self.tmp.name) / "cell"
            with patch.dict(os.environ, self.env):
                argv = c.harness_argv()
            if h == "agy":
                self.assertEqual(json.loads(argv[argv.index("--settings") + 1]),
                                 {"trustedWorkspaces": [str(c.proj)]})
            if h == "claude":
                self.assertEqual(argv[argv.index("--settings") + 1], str(c.root / "claude-settings.json"))
            if h == "codex":
                self.assertIn("features.hooks=true", argv)
                self.assertIn(["-c", f'projects={{"{c.proj}"={{trust_level="trusted"}}}}'],
                              [argv[i:i+2] for i in range(len(argv) - 1)])
            self.assertTrue(set(matrix.APPROVAL[h]) <= set(argv), argv)
            self.assertIn("exact absolute executable path", argv[-1])
            self.assertNotIn("{another}", argv[-1])

    def test_dirty_ignores_old_record(self):
        with tempfile.TemporaryDirectory() as d:
            def g(*a):
                return subprocess.run(["git", "-C", d, "-c", "user.name=t", "-c", "user.email=t@x", *a],
                                      capture_output=True, text=True, check=True).stdout
            g("init", "-q"); Path(d, "f").write_text("x"); g("add", "f"); g("commit", "-qm", "x")
            Path(d, "release-gate").mkdir(); Path(d, "release-gate", "1-2.json").write_text("{}")
            self.assertEqual(g("status", "--porcelain", "--", ".", ":(exclude)release-gate"), "")
        self.assertIn(":(exclude)release-gate", Path(matrix.__file__).read_text())

    def test_no_api_key_option(self):
        with self.assertRaises(SystemExit):
            with contextlib.redirect_stderr(io.StringIO()):
                matrix.main(["--anthropic-key-file", "/unused"])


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
