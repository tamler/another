#!/usr/bin/env python3
"""Opt-in coordination scenarios with fixture or metered judge commentary."""

import argparse
import contextlib
import datetime
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import stat
import subprocess
import sys
import tempfile


MODELS = {"openai": "gpt-6-luna", "anthropic": "claude-haiku-5-5"}
SCENARIOS = (
    "two_agents_racing_next_get_exactly_one_claim",
    "overlapping_exclusive_holds_have_exactly_one_winner",
    "claim_release_requires_owning_session_end_or_silent_grace",
    "admission_racing_next_never_claims_before_admission",
)
ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from evals import spend_ledger as spend

FIXTURES = Path(__file__).parent / "fixtures" / "coordination_judges.json"
PRODUCT = "another-coordination-evals"
LIVE_PRODUCT = "another-q43-scenario-evals"
LIVE_MODELS = {
    "openai": "gpt-5.4-mini",
    "anthropic": spend.DEFAULT_ANTHROPIC_JUDGE_MODEL,
}
LIVE_LEDGER_CAP = 40.0
LIVE_CALL_CAP = 0.04
LIVE_RUN_CAP = 2 * LIVE_CALL_CAP
LIVE_OUTPUT_TOKENS = 512
CHILD_ENV = (
    "PATH", "HOME", "USERPROFILE", "RUSTUP_HOME", "CARGO_HOME",
    "CARGO_TARGET_DIR", "CARGO_BUILD_JOBS", "SDKROOT", "DEVELOPER_DIR",
    "LIBRARY_PATH", "CPATH", "SYSTEMROOT",
)


class Refused(Exception):
    """A safe, fixed error message; never includes provider response text."""


def positive(value):
    if type(value) is not int or value <= 0:
        raise Refused("amount must be a positive integer in micro-USD")
    return value


class Ledger:
    """No refunds, top-ups, resets, or automatic creation on open."""

    @staticmethod
    def initialize(path, credit, attestation, cap=1000):
        path = Path(path)
        positive(credit)
        positive(cap)
        if not path.is_absolute() or attestation != "prepaid-no-auto-recharge":
            raise Refused("absolute ledger and prepaid attestation required")
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        os.close(fd)
        # A failed initialization leaves a file that cannot be reinitialized.
        with contextlib.closing(sqlite3.connect(path)) as db:
            with db:
                db.execute("PRAGMA synchronous=FULL")
                db.executescript("""
                    CREATE TABLE budget(credit INTEGER NOT NULL, stopped INTEGER NOT NULL,
                                        attestation TEXT NOT NULL, cap INTEGER NOT NULL);
                CREATE TABLE calls(id INTEGER PRIMARY KEY, time TEXT NOT NULL,
                    product TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL,
                    reserved_micro_usd INTEGER NOT NULL, spent_micro_usd INTEGER,
                    status TEXT NOT NULL, error_class TEXT);
                """)
                db.execute("INSERT INTO budget VALUES (?,0,?,?)", (credit, attestation, cap))

    def __init__(self, path):
        self.path = Path(path)
        if not self.path.is_absolute() or self.path.is_symlink():
            raise Refused("ledger must be an absolute regular file")
        if not self.path.is_file() or self.path.stat().st_mode & 0o077:
            raise Refused("ledger missing or not private")

    @contextlib.contextmanager
    def connect(self):
        db = sqlite3.connect(self.path.as_uri() + "?mode=rw", uri=True, timeout=5)
        try:
            db.execute("PRAGMA busy_timeout=5000")
            db.execute("PRAGMA synchronous=FULL")
            yield db
        finally:
            db.close()

    def reserve(self, provider, model, amount, cap):
        positive(amount)
        positive(cap)
        if amount > cap:
            raise Refused("per-call cap exceeded")
        with self.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            credit, stopped, _, ledger_cap = db.execute("SELECT * FROM budget").fetchone()
            if amount > ledger_cap:
                raise Refused("ledger per-call cap exceeded")
            used = db.execute("SELECT COALESCE(SUM(reserved_micro_usd),0) FROM calls").fetchone()[0]
            if stopped:
                raise Refused("ledger stopped")
            unresolved = db.execute(
                "SELECT 1 FROM calls WHERE status='reserved' LIMIT 1"
            ).fetchone()
            if unresolved:
                raise Refused("unresolved reservation blocks dispatch")
            if amount > credit - used:
                raise Refused("insufficient ledger credit")
            cursor = db.execute(
                "INSERT INTO calls(time,product,provider,model,reserved_micro_usd,status) "
                "VALUES (?,?,?,?,?,'reserved')",
                (datetime.datetime.now(datetime.timezone.utc).isoformat(), PRODUCT,
                 provider, model, amount),
            )
            db.commit()
            return cursor.lastrowid

    def finish(self, call, status, error_class=None):
        with self.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            if error_class:
                db.execute("UPDATE budget SET stopped=1")
            # Unknown actual spend remains NULL. Reserved funds are never returned.
            db.execute("UPDATE calls SET status=?,error_class=? WHERE id=? AND status='reserved'",
                       (status, error_class, call))
            db.commit()

    def receipts(self):
        with self.connect() as db:
            db.row_factory = sqlite3.Row
            return [dict(row) for row in db.execute("SELECT * FROM calls ORDER BY id")]


def check_live_options(
    credit_only: bool, second_family: bool, zero_cash: bool, path: Path | None
) -> None:
    if not credit_only:
        raise Refused("live judging requires --confirm-credit-only")
    if second_family and not zero_cash:
        raise Refused("second-family live judging requires --confirm-anthropic-zero-cash")
    if path is None or not path.is_absolute():
        raise Refused("live judging requires an existing absolute --ledger path")
    try:
        mode = path.lstat().st_mode
    except FileNotFoundError:
        raise Refused("live judging requires an existing ledger") from None
    if not stat.S_ISREG(mode) or stat.S_IMODE(mode) != 0o600:
        raise Refused("live judging requires a regular mode-600 ledger")


def live_judge(
    ledger: spend.SpendLedger,
    provider: str,
    prompt: str,
    *,
    zero_cash: bool = False,
    transport: spend.TransportFn,
) -> dict:
    key_env = {}
    if provider == "anthropic":
        key_path = os.environ.get("ANTHROPIC_JUDGE_KEY_FILE", "")
        if not key_path:
            raise Refused("second-family live judging requires ANTHROPIC_JUDGE_KEY_FILE")
        key_env["ANTHROPIC_JUDGE_KEY_FILE"] = key_path
    result = spend.metered_chat_json(
        ledger=ledger,
        provider=provider,
        model=LIVE_MODELS[provider],
        system_prompt=(
            'Review the scripted coordination checks and their outcomes. Return a JSON object '
            'with a single "commentary" string summarizing the evidence and any gaps. '
            'Use only the supplied summaries and do not assign a passing score.'
        ),
        user_prompt=prompt,
        max_output_tokens=LIVE_OUTPUT_TOKENS,
        role="judge",
        env=key_env,
        anthropic_zero_cash_confirmed=zero_cash,
        transport=transport,
        max_transient_retries=0,
    )
    try:
        data = json.loads(result.text)
    except json.JSONDecodeError:
        raise Refused("judge returned invalid commentary JSON") from None
    commentary = data.get("commentary") if isinstance(data, dict) else None
    if not isinstance(commentary, str) or not commentary.strip():
        raise Refused("judge returned no commentary")
    return {
        "provider": provider, "model": result.model, "commentary": commentary,
        "reservation_id": result.reservation_id,
        "reserved_usd": result.reserved_usd, "spent_usd": result.spent_usd,
    }


def judge_prompt(scenarios):
    """JSON prompt for the judge, without local retained_root paths."""
    cleaned = [{key: value for key, value in row.items() if key != "retained_root"}
               for row in scenarios]
    return json.dumps(cleaned)


def judge(ledger, provider, model, prompt, transport, reserve=1000, cap=1000):
    if MODELS.get(provider) != model:
        raise Refused("unknown judge model")
    if not isinstance(prompt, str) or len(prompt.encode("utf-8")) > 16_384:
        raise Refused("judge prompt too large")
    if not callable(transport):
        raise Refused("only injected offline transports are supported")
    call = ledger.reserve(provider, model, reserve, cap)
    settled = False
    try:
        # Exactly one attempt, after durable reservation. No retry or fallback.
        response = transport(prompt)
        if not isinstance(response, dict):
            raise Refused("invalid judge response")
        if "error" in response:
            error = response["error"]
            code = error.get("type") if isinstance(error, dict) else None
            category = "insufficient_credit" if code == "insufficient_credit" else "billing_or_provider_error"
            ledger.finish(call, "stopped", category)
            settled = True
            raise Refused(category)
        if set(response) != {"verdict"} or type(response["verdict"]) is not bool:
            raise Refused("invalid judge response")
        ledger.finish(call, "fixture-completed")
        settled = True
        return response["verdict"]
    except Refused:
        if not settled:
            ledger.finish(call, "stopped", "judge_failure")
        raise
    except Exception:
        ledger.finish(call, "stopped", "uncertain_provider_failure")
        raise Refused("judge failed; reservation retained and ledger stopped") from None


def score(scenarios):
    return bool(scenarios) and all(row["passed"] for row in scenarios)


def remove_run_root(target, recorded):
    if Path(target) != Path(recorded) or not Path(recorded).name.startswith("another-eval-"):
        raise Refused("cleanup target is not the recorded run root")
    shutil.rmtree(recorded)


def terminate_owned(process, grace=5):
    # Signal while the owned group leader is still unreaped, before PID reuse.
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        process.wait(timeout=grace)
        return "timeout"
    except subprocess.TimeoutExpired:
        return "timeout-unterminated"


def run_scenario(name, timeout=600):
    run_root = Path(tempfile.mkdtemp(prefix="another-eval-"))
    env = {key: os.environ[key] for key in CHILD_ENV if key in os.environ}
    env.update(ANOTHER_HOME=str(run_root / "home"), ANOTHER_EVAL_ROOT=str(run_root),
               TMPDIR=str(run_root), CARGO_TERM_COLOR="never")
    command = ["cargo", "test", "-p", "another-core", "--test", "coordination_scenarios",
               name, "--", "--ignored", "--exact", "--nocapture"]
    # Score only a bounded final tail; preserve the complete log for failed runs.
    timed_out = False
    completed_normally = False
    process = None
    passed = False
    try:
        with (run_root / "output.log").open("w+b") as output:
            process = subprocess.Popen(command, cwd=ROOT, env=env, stdout=output,
                                       stderr=subprocess.STDOUT, start_new_session=True)
            try:
                process.wait(timeout=timeout)
                status = "completed"
                completed_normally = True
            except subprocess.TimeoutExpired:
                timed_out = True
                status = terminate_owned(process)
            output.seek(0, os.SEEK_END)
            output.seek(max(0, output.tell() - 65_536))
            log = output.read(65_536).decode("utf-8", errors="replace")
        passed = (not timed_out and process.returncode == 0
                  and re.search(r"^test result: ok\. 1 passed; 0 failed;", log, re.M) is not None
                  and f"test {name} ... ok" in log)
        result = {"scenario": name, "passed": passed, "status": status,
                  "exit": process.returncode}
        if not passed:
            result["retained_root"] = str(run_root)
        return result
    except Exception:
        if process is not None and not completed_normally and not timed_out:
            terminate_owned(process)
        return {"scenario": name, "passed": False, "status": "launch-or-run-error",
                "exit": process.returncode if process else None, "retained_root": str(run_root)}
    except BaseException:
        if process is not None and not completed_normally and not timed_out:
            terminate_owned(process)
        print(json.dumps({"scenario": name, "passed": False, "status": "interrupted",
                          "retained_root": str(run_root)}), file=sys.stderr)
        raise
    finally:
        if completed_normally and not timed_out and passed:
            try:
                remove_run_root(run_root, run_root)
            except OSError:
                result.update(passed=False, status="cleanup-error", retained_root=str(run_root))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--second-family", action="store_true")
    parser.add_argument("--confirm-credit-only", action="store_true")
    parser.add_argument("--confirm-anthropic-zero-cash", action="store_true")
    parser.add_argument("--ledger", type=Path)
    parser.add_argument("--max-ledger-usd", type=float, default=LIVE_LEDGER_CAP)
    args = parser.parse_args(argv)
    if args.live:
        if os.environ.get("ANOTHER_EVAL_ALLOW_LIVE") != "1":
            raise Refused("live judging requires ANOTHER_EVAL_ALLOW_LIVE=1")
        check_live_options(
            args.confirm_credit_only, args.second_family, args.confirm_anthropic_zero_cash, args.ledger
        )
        if not 0 < args.max_ledger_usd <= LIVE_LEDGER_CAP:
            raise Refused("--max-ledger-usd must be positive and at most $40")
    if os.environ.get("ANOTHER_RUN_COORDINATION_EVALS") != "1":
        raise Refused("set ANOTHER_RUN_COORDINATION_EVALS=1 to run")
    scenarios = []
    for name in SCENARIOS:
        row = run_scenario(name)
        scenarios.append(row)
        if "retained_root" in row:
            print(json.dumps(row), file=sys.stderr)
    if args.live:
        ledger = spend.SpendLedger(
            args.ledger, product=LIVE_PRODUCT, eval_name="coordination-scenarios",
            max_call_usd=LIVE_CALL_CAP, max_run_usd=LIVE_RUN_CAP,
            max_ledger_usd=args.max_ledger_usd, require_existing=True, input_at_output_rate=True,
        )
        commentary = []
        judge_error = None
        providers = ("openai", "anthropic") if args.second_family else ("openai",)
        for provider in providers:
            try:
                commentary.append(live_judge(
                    ledger, provider, judge_prompt(scenarios),
                    zero_cash=args.confirm_anthropic_zero_cash, transport=spend.default_http_transport,
                ))
            except spend.SpendError as exc:
                judge_error = exc.error_class
                break
            except Refused as exc:
                judge_error = str(exc)
                break
        report = {
            "mode": "live", "scenarios": scenarios, "judge_commentary": commentary,
            "judge_error": judge_error, "passed": score(scenarios),
        }
        print(json.dumps(report, indent=2))
        return 1 if not report["passed"] else 2 if judge_error else 0

    fixtures = json.loads(FIXTURES.read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="another-eval-judge-") as tmp:
        path = Path(tmp) / "ledger.sqlite"
        Ledger.initialize(path, 2000, "prepaid-no-auto-recharge")
        ledger = Ledger(path)
        providers = ["openai", "anthropic"] if args.second_family else ["openai"]
        verdicts = []
        judge_error = False
        for provider in providers:
            try:
                verdicts.append(judge(ledger, provider, MODELS[provider], judge_prompt(scenarios),
                                      lambda _, p=provider: fixtures[p]))
            except (Refused, OSError, sqlite3.Error, ValueError):
                judge_error = True
                break
        report = {"mode": "offline-fixtures", "scenarios": scenarios,
                  "judge_verdicts": verdicts, "receipts": ledger.receipts(),
                  "judge_error": judge_error,
                  "passed": score(scenarios)}
        print(json.dumps(report, indent=2))
        return 0 if report["passed"] else 1


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except Refused as exc:
        print(str(exc), file=sys.stderr)
        raise SystemExit(2) from None
    except (spend.SpendError, OSError, sqlite3.Error, ValueError):
        print("coordination eval could not complete", file=sys.stderr)
        raise SystemExit(2) from None
