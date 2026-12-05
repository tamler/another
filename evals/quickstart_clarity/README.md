# Quickstart Clarity Eval (M10)

An opt-in evaluation harness in which an LLM plays a first-time stranger trying to install Another and complete its core workflow using only public documentation (`README.md`, `site/docs/install/index.html`, `site/docs/getting-started/index.html`, and `docs/VERIFY.md`).

This eval is kept out of default CI. It runs locally by explicit command or in GitHub Actions via `workflow_dispatch` (`.github/workflows/eval-quickstart-clarity.yml`).

## What the stranger can and cannot see

`evals/quickstart_clarity/bundle.py` enforces an explicit public-doc allowlist:

- Default corpus: `README.md`, `site/docs/install/index.html` (`<main>` text only), `site/docs/getting-started/index.html` (`<main>` text only), and `docs/VERIFY.md`.
- Optional extra public docs (`--extra-doc`): only explicitly allowlisted public user guides (`docs/HOOKS.md`, `docs/HOLDS.md`, `docs/QUEUE.md`, `docs/DOCTOR.md`, `docs/DAEMON.md`, `docs/NEEDS.md`, `docs/BOARD.md`, `docs/REQUESTS.md`, `docs/ADDRESSING.md`, `docs/GLOSSARY.md`, `examples/README.md`, and public `site/docs/` pages).
- Rejected with `IsolationViolationError`: lane files (`.lanes/*`, `CHARTER.md`, `SPEND-RULES.md`, `STATUS.md`, `DONE.md`), internal engineering docs (`AGENTS.md`, `CLAUDE.md`, `docs/DECISIONS.md`, `docs/V0.1.0-SCOPE.md`, `docs/SPEC.md`), symlinks, dotfiles, and any path escaping the repo root.

## Running offline fixture tests (zero spend)

Run the full unit and fixture suite (no network calls, no API keys required):

```bash
python3 -m unittest discover -s evals/tests -v
```

Run the harness in default `fixture` mode (always uses an isolated temporary fixture ledger, ignores `ANOTHER_EVAL_LEDGER`, refuses `--ledger`, and excludes simulated usage from actual `totals.spent_usd`):

```bash
python3 evals/quickstart_clarity/runner.py --mode fixture --judge anthropic
```

Records replay historical responses. Fixture model selection exercises the current request and pricing code.

## Running live opt-in evals (after merge and key setup)

Live paid API calls are disabled by default and fail closed unless all of the following are provided:

1. `--mode live`, `ANOTHER_EVAL_ALLOW_LIVE=1`, AND explicit credit-only / no-auto-recharge confirmation (`--confirm-no-auto-recharge` or `ANOTHER_EVAL_NO_AUTO_RECHARGE_CONFIRMED=1`).
2. An explicit, **already-provisioned** absolute durable spend ledger path via `--ledger /abs/path/to/spend.jsonl` or `ANOTHER_EVAL_LEDGER=/abs/path/to/spend.jsonl`. Provision once before the first live run with `python3 evals/quickstart_clarity/runner.py --init-ledger /abs/path/to/spend.jsonl`. Live mode fails closed if the ledger file is missing rather than creating an empty ledger. On GitHub Actions, hosted runners and Actions caches are ephemeral and cannot guarantee billing-stop continuity, so `mode: live` fails closed unless a persistent runner provides an authoritative pre-existing file via `vars.ANOTHER_EVAL_DURABLE_LEDGER` outside runner temp directories.
3. Reserve up to $0.55 per call and $1.10 per run by default (`--max-call-usd` and `--max-run-usd`). Use a dedicated quickstart ledger with `--max-ledger-usd 20` to cap cumulative reservations on the single OpenAI key. The runner defaults to $20 and accepts a smaller ceiling. Reuse the existing quickstart ledger and its hard-stop sidecars if already provisioned.
4. Provider keys on an authorized host or CI secret (never copied onto the `agents` server, never printed; validated against whitespace, newlines, and control characters before header construction):
   - OpenAI uses `OPENAI_API_KEY` or a mode-`0600` file at `$HOME/.config/openai/key`. The player and optional OpenAI judge default to `gpt-5.4-mini`. Select `gpt-6.1-terra` or `gpt-6.2-sol` to try a larger model. The deprecated `gpt-5.4-nano` remains priced for compatibility.
   - The optional Anthropic judge (`--judge anthropic`) defaults to judge-only `claude-haiku-4-5-20251001`. Set `ANTHROPIC_JUDGE_KEY_FILE` to an absolute path to a mode-`0600` file. After verifying $0 cash balance and disabled auto-recharge, replace the OpenAI judge choice with `--judge anthropic` and add the operator-approved `--confirm-anthropic-zero-cash` flag.

First live run on the authorized host, after approval. Provision the ledger once if needed, then substitute the operator-approved live opt-in value and credit-only confirmation flag below.

```bash
python3 evals/quickstart_clarity/runner.py --init-ledger /var/lib/another-eval/quickstart-clarity.jsonl

ANOTHER_EVAL_ALLOW_LIVE='<approved-live-opt-in>' \
python3 evals/quickstart_clarity/runner.py \
  --mode live \
  --ledger /var/lib/another-eval/quickstart-clarity.jsonl \
  --max-ledger-usd 20 \
  --player-model gpt-5.4-mini \
  --judge openai \
  '<approved-credit-only-confirmation-flag>' \
  --output /tmp/clarity-report.json \
  --receipt-out /tmp/clarity-receipt.json
```

For two calls at 60,000 input tokens each and the full 3,000 and 2,000 completion token limits, estimated standard-rate spend is $0.1125 with Mini, $0.145 with Terra, or $0.29 with Sol. Reservations use serialized UTF-8 bytes plus framing and the full completion allowance, including reasoning tokens. At the 250,000-byte request limit, two Sol calls reserve at most $1.066384.

## Spend ledger, retry policy, and Fleshapron receipt

`evals/spend_ledger.py` implements a shared reserve-then-spend ledger (reusable by sibling eval harnesses) modeled on `compoundinterest.ing` `analyst-budget.server.ts`:

- Durable JSONL file with an exclusive `<ledger>.lock` directory and `fsync` on every append. Lock acquisition waits over a bounded window (1s for reservations, 5s for outcome writes) to tolerate brief sibling contention without ever auto-deleting a crashed lock. Never cache or copy `<ledger>.lock` across runs or hosts.
- Conservative pre-call reservations (never refunded on crash or timeout).
- Hard stop (`BillingHardStopError`) on any HTTP 402, `insufficient_quota`, credit-balance, or billing error with zero retries. Before acquiring the JSONL lock for the outcome write, a lock-free atomic sidecar sentinel (`<ledger>.<provider>.hard_stop`) is written and fsynced so sibling contention or a JSONL append failure never loses a billing stop for future processes.
- **Retry and reservation policy (`SPEND-RULES.md` rule 4)**: Transient non-billing retries intentionally reuse the **single unchanged reservation** rather than reserving again per attempt. To make a single reservation safe against double-billing, retries are restricted strictly to explicit pre-execution server rejections (`HTTP 502`, `HTTP 503`, `HTTP 529`, or parsed JSON non-billing `rate_limit_exceeded` / `rate_limit_error` / `overloaded_error` `HTTP 429` with zero billing/quota markers). Any ambiguous or post-send failure where the provider could have executed and billed the request (`TimeoutError`, dropped connections, `HTTP 500`, `HTTP 504`, ambiguous `HTTP 429`) fails closed with **zero retries** while keeping the conservative reservation permanent.
- Every row and `--receipt-out` entry includes the weekly Fleshapron receipt fields: `time`, `product`, `provider`, `model`, `reserved_usd`, `spent_usd`, `status`, and `error_class`. Actual live spend is tracked in `totals`; simulated fixture runs are excluded from `totals` and tracked separately in `simulated_totals`.
