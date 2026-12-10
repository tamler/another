#!/usr/bin/env python3
"""Self-test: record checker with fixtures, runner with fake harness and terminal binaries."""
import contextlib, importlib.util, io, json, os, stat, subprocess, sys, tempfile, unittest
from pathlib import Path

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
         "tools": {t: "1" for t in ("another", "git", *gate.HARNESSES, "herdr", "cmux", "tmux")},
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
import json, os, sys
a = [x for x in sys.argv[1:] if x != "--json"]
st = os.path.join(os.environ["ANOTHER_HOME"], "tok")
if a[0] == "agent" and a[1] == "list":
    print(json.dumps({"agents": [{"name": "matrix-sender"}, {"name": "fake-session"}]}))
elif a[0] == "send":
    open(st, "w").write(a[a.index("--subject") + 1].split()[-1]); print("{}")
elif a[0] == "threads":
    tok = open(st).read() if os.path.exists(st) else "none"
    print(json.dumps([{"subject": "matrix " + tok, "acked": os.environ.get("FAKE_ACK") == "1"}]))
elif a[0] == "setup" and os.environ.get("FAKE_NO_SETUP"):
    sys.exit(2)
elif a[0] == "--version":
    print("another 0.0.0")
'''


class Runner(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        b = Path(self.tmp.name)
        self.env = dict(os.environ, ANOTHER_MATRIX_LIVE="1", HOME=str(b))
        for name, body in (("another", FAKE_ANOTHER), ("claude", "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\nsleep 30\n"),
                           ("tmux", "#!/bin/sh\nexit 0\n")):
            p = b / name; p.write_text(body); p.chmod(p.stat().st_mode | stat.S_IEXEC)
            self.env[f"ANOTHER_MATRIX_BIN_{name.upper()}"] = str(p)
        self.env["ANOTHER_MATRIX_BIN_CODEX"] = str(b / "no-such-codex")
        for n in ("GROK", "AGY", "HERDR", "CMUX"):
            self.env[f"ANOTHER_MATRIX_BIN_{n}"] = self.env["ANOTHER_MATRIX_BIN_TMUX"]
        self.out = str(b / "out")

    def tearDown(self):
        self.tmp.cleanup()

    def go(self, *args, **env):
        old = dict(os.environ)
        os.environ.clear(); os.environ.update(self.env); os.environ.update(env)
        try:
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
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
        code, rec = self.go("--cell", "claude/plain", FAKE_ACK="1", FAKE_NO_SETUP="1")
        self.assertEqual(code, 0)
        self.assertEqual(rec["cells"]["claude/plain"], {"status": "pass", "reason": "recipient acknowledged"})

    def test_fail_on_no_ack(self):
        code, rec = self.go("--cell", "claude/plain", "--timeout", "4")
        self.assertEqual(code, 1)
        self.assertEqual(rec["cells"]["claude/plain"]["status"], "fail")

    def test_skip_fails_unless_allowed(self):
        code, rec = self.go("--cell", "codex/plain", "--cell", "claude/cmux", FAKE_ACK="1")
        self.assertEqual(rec["cells"]["codex/plain"]["status"], "skip")
        self.assertEqual(code, 1)
        code, _ = self.go("--cell", "codex/plain", "--cell", "claude/cmux", "--allow-skip", "codex/plain",
                          "--allow-skip", "claude/cmux", FAKE_ACK="1")
        self.assertEqual(code, 0)

    def test_cmux_skip_reason_outside_cmux(self):
        for k in ("CMUX_SURFACE_ID", "CMUX_WORKSPACE_ID"):
            self.env.pop(k, None)
        
        _, rec = self.go("--cell", "claude/cmux", FAKE_ACK="1")
        self.assertIn("not inside cmux", rec["cells"]["claude/cmux"]["reason"])

    def test_tmux_with_fake(self):
        code, rec = self.go("--cell", "claude/tmux", FAKE_ACK="1")
        self.assertEqual((code, rec["cells"]["claude/tmux"]["status"]), (0, "pass"))


if __name__ == "__main__":
    unittest.main()
