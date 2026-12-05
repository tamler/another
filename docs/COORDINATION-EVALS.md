# Coordination scenarios (Q43, M10)

This opt-in quality tool runs four scripted multi-agent scenarios against temporary
Another stores. It is not a v0.1.0 release requirement and does not run in default CI.
It tests queue claim races, overlapping exclusive path holds, claim release on the
owning session end or the grace rule, and admission racing a claim.

Use Python 3.11 or newer, stable Rust, and macOS or Linux. From the checkout:

```sh
python3 -m unittest discover -s scripts -p test_coordination_eval.py -v
ANOTHER_RUN_COORDINATION_EVALS=1 python3 scripts/coordination_eval.py --second-family
```

Or select **Actions / coordination scenarios / Run workflow** in GitHub. The
`workflow_dispatch` workflow uses fixtures only, requests no secrets, and has no
push or pull-request trigger. No key or live-call workflow input exists.

The wrapper runs each exact ignored Rust test separately. Exit zero, the exact
test name, and a one-test success summary are all required. A failed scenario
always makes the report fail, regardless of the judge fixture. To run just the
Rust scenarios without judging:

```sh
cargo test -p another-core --test coordination_scenarios -- --ignored
```

Actors within a scenario share one temporary home. The Rust fixtures use the
explicit repair handle for legacy queue and hold records. The `next` race includes
separate processes; other races use independent SQLite connections. Scripted
assertions alone provide the score in both modes. The JSON fixtures are synthetic
judge responses. The optional live judges receive only the scenario names and
their summarized outcomes, with local paths and logs omitted.

Each run gets a recorded temporary root through `ANOTHER_EVAL_ROOT`, `ANOTHER_HOME`
and `TMPDIR`. Successful completed runs remove it. Failed runs retain their logs
and print the exact retained root to stderr immediately and in the final report.
A timeout sends SIGTERM to only
the process group started for that scenario and waits up to five seconds. Timeout
reports retain their exact `retained_root` for diagnosis, because reaping cargo
alone does not prove every descendant has exited. Do not remove a retained root
until its processes have exited. No broad process termination or SIGKILL is used.
The wrapper prints only fixed scenario summaries and ledger rows, not raw logs.
Compilation and assertion logs live in that root until completed-run cleanup.

## Live judge commentary

Fixture runs use a disposable mock SQLite ledger and need no credentials. Live
runs use the shared JSONL spend ledger under product `another-q43-scenario-evals`.
Provision a dedicated ledger once at an absolute path on persistent local storage.
Reuse that file and its sidecar hard-stop files across runs.

```sh
python3 -c 'import sys; from evals.spend_ledger import init_ledger; init_ledger(sys.argv[1])' \
  /absolute/persistent/path/q43-spend.jsonl
```

After the owner verifies prepaid credit and confirms cash billing and
auto-recharge are off, change `ANOTHER_EVAL_ALLOW_LIVE` to `1` and add
`--confirm-credit-only` to this command. It refuses as written.

```sh
ANOTHER_EVAL_ALLOW_LIVE=0 ANOTHER_RUN_COORDINATION_EVALS=1 \
  python3 scripts/coordination_eval.py --live \
  --ledger /absolute/persistent/path/q43-spend.jsonl --max-ledger-usd 40
```

OpenAI uses the mode-600 `$HOME/.config/openai/key` and one GPT-5.4 mini call.
For a second opinion, add `--second-family` and
`--confirm-anthropic-zero-cash` after confirming Anthropic's cash balance is
$0 and auto-recharge is off. Set `ANTHROPIC_JUDGE_KEY_FILE` to an absolute
mode-600 file path. The Anthropic model is the shared catalog's judge-only
Claude Haiku model.

Each request reserves the UTF-8 request bytes, a framing allowance and up to
512 output tokens at the output-token rate. The per-call reservation cap is
$0.04 and the per-run cap is $0.08. The dedicated ledger allows at most $40 in
cumulative reservations. Lower `--max-ledger-usd` to match the owner's
allocation. The ledger tracks reservations permanently, including after
verified spend comes in below the reservation. Other products' activity on the
same provider account is outside this ledger's accounting.

There are no retries or automatic provider fallbacks. Billing or quota failures
write a persistent provider hard stop and abort judging for that run. Missing
or invalid usage retains the reservation and aborts judging. The ledger carries
UTC time, product, provider, model, reserved and spent USD, status and error class.
An unknown cost is recorded as `null`. Opening a new ledger to bypass a stop
would discard the evidence and budget history. Reconcile the existing ledger
before resuming. The JSON report's `passed` field comes only from the scripted
assertions. A scenario failure exits 1. A judge failure with passing scenarios
exits 2 and leaves their score intact.

Request parameters and pricing were checked against the [GPT-5.4 mini model guide](https://developers.openai.com/api/docs/models/gpt-5.4-mini)
and [Chat Completions reference](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create).
