# Releasing Another

A release is a tag `vX.Y.Z`. Before you tag, the live harness matrix must pass on the commit you are releasing. The matrix proves that each harness joins and receives a real message in each terminal. Delivery goes through hooks and the CLI, never through the terminal, so the terminal must not matter.

## Steps

1. Merge everything for the release. Note the commit, `TESTED`.
2. Run the matrix on macOS, where cmux and agy live, from inside cmux so the cmux cells can run:

   ```sh
   ANOTHER_MATRIX_LIVE=1 python3 scripts/e2e-harness-matrix.py
   ```

   This starts real sessions and requires `ANOTHER_MATRIX_LIVE=1`. Use the non-cmux preset below for supplementary Linux evidence.
3. Commit the record `release-gate/<version>-<first 12 of TESTED>.json` on top of `TESTED`. That commit must change nothing else.
4. Tag that receipt commit `vX.Y.Z` and push the tag. `release.yml` runs `scripts/release_gate.py`, which checks the tag points to a commit whose only change is its parent's record, and that the record passes. A missing or failing record stops the publish.

## Matrix presets and evidence

The runner has two diagnostic presets. Run them from a clean checkout with the
tested Another binary selected using `ANOTHER_MATRIX_BIN_ANOTHER`, and place
output in a directory outside the checkout. The runner reports the executable
path, its version and a SHA-256 digest of that file. The digest identifies the
binary separately from the clean checkout SHA. Never infer the binary's source
SHA from the checkout.

Run the 12 staged non-cmux cells on macOS or Linux:

```sh
ANOTHER_MATRIX_LIVE=1 python3 scripts/e2e-harness-matrix.py \
  --preset non-cmux --out-dir /path/to/evidence/non-cmux-first
```

This selects Claude, Codex, Grok and agy in plain, tmux and Herdr. Staged
delivery installs generated hooks in each isolated project and applies
session-only test flags and trust settings. It measures delivery after
staging. Use the separate probe below to test normal installation.

Probe normal setup for Claude, Codex and agy in plain terminals:

```sh
ANOTHER_MATRIX_LIVE=1 python3 scripts/e2e-harness-matrix.py \
  --preset default-setup --out-dir /path/to/evidence/default-setup-first
```

This runs `another setup` in a scratch `ANOTHER_HOME` and project, then starts
the first turn without injecting project hooks, credentials, trust or prompt
answers. The receipt records join and message outcomes, first-turn and join
timing, and observed trust or onboarding steps. Manual wiring or trust is
recorded as a gap. A cell blocked by an interactive step stays unverified until
an operator completes setup and repeats it into a new evidence directory. Do
not count wake events as joins.

Presets reject `--allow-skip`, duplicate cells and incomplete selections as
proof. The release gate remains the full 16-cell macOS matrix run inside cmux,
using the invocation in Steps above. Compare the 12-cell preset with the full
dry run before interpreting evidence. Keep first attempts and retries in
separate evidence directories.

Use a disposable account or host with no sensitive project files. Each test
owns its scratch project, harness home and Another home. The staged preset also
uses a separate installer-only home. Hooks and trust records stay in those
isolated paths. An already-approved login may be used through the operating
system credential store. Login files and API keys are never copied into test
homes. If the isolation or login boundary cannot be established, mark the cell
unverified. Herdr tests start and clean up only their own named session, never
a shared session. Receipts retain no terminal screen contents. Unsafe cleanup
is recorded as a cleanup failure.

## Unattended runs and home directories

Staged cells run with nobody at the keyboard, so each harness starts with its non-interactive approval flag, taken from its `--help`: `claude --permission-mode bypassPermissions`, `codex --dangerously-bypass-approvals-and-sandbox` (with `--dangerously-bypass-hook-trust`), `grok --always-approve`, `agy --dangerously-skip-permissions`. Without them the harness would stop at a tool prompt, or Codex's sandbox would block writes to `ANOTHER_HOME`. Keep these flags out of live configs.

Each staged cell uses a scratch `ANOTHER_HOME` and harness home, plus a dedicated scratch project. Approved login access may come from the operating system credential store. The default-setup probe has no project hook staging and runs setup only inside its scratch home and project.

The staged matrix prompt gives the harness the absolute path to the tested Another executable and asks it to poll the inbox with separate shell calls. The native guard admits these direct agent CLI calls, so Codex can read, acknowledge and reply with its authenticated session. The reply body or inbox preview must equal the token after trimming surrounding whitespace. Extra text fails the check. Hook delivery alone cannot pass a staged cell. See [native hook delivery](HOOKS.md#new-messages-through-hooks).

## What the runner does

For each selected staged-delivery cell, the runner creates an isolated project, harness home and scratch `ANOTHER_HOME`. Keep personal files outside those paths. It generates the selected harness pack in a separate installer-only home and places the hook file into the project. It starts the harness, waits for registration, sends a message with a unique token from a second joined actor, and passes only if the session replies with that token before `--timeout` (default 240 seconds). Cleanup closes owned sessions and removes their sockets and scratch files. Presets write evidence outside the checkout so the receipt does not dirty the tested source tree.

- Each Herdr cell starts a headless `another-matrix-<tag>` session with private configuration and sockets. It creates one workspace and waits for interactive readiness. In the observed versions, agy 1.5.28 and Codex CLI 0.175.0 join Another when their first turn starts. Once the editor is ready, the runner submits the task with `herdr agent prompt`. The task polls for the message while the runner waits for the actor to join and then sends the message through Another. For Claude Code and Grok CLI, the runner waits for the actor to join and sends the message before submitting the task. Codex skips its startup update check. If Herdr reports Codex blocked at startup, the runner briefly waits for it to become ready. Agy needs a signed in CLI that has completed initial setup, including any theme and data use prompts. The PATH shim starts the harness with a private `HOME` and scratch `ANOTHER_HOME` after clearing inherited config and session variables. A missing shim marker fails the cell. Cleanup closes the cell's workspace, stops and deletes the named session, and removes the scratch configuration and sockets.
- tmux: a private `-S` socket in a fresh directory. Cleanup targets only the session named `m` on that socket.
- plain: a pty.
- cmux: only when the runner itself runs inside cmux. The cmux socket is cmuxOnly and the runner never changes that setting. Outside cmux the runner refuses to start that cell and exits nonzero even with an allowed skip.

For agy and Codex, the plain, tmux and cmux cells pass the task as a launch argument to start the first turn immediately.

The idle-wake cases (`<harness>/wake`) are a stub today: the runner always records a skip for them without creating a scratch cell or needing credentials, whether or not the build has the headless resume wake, because the driver is not wired yet. A skip in a wake cell does not fail the run or block a release. Do not read a wake skip as a pass.

Results are `pass`, `fail` or `skip` with a sanitized reason. Receipts record the preset, tested binary path, version and digest, clean source SHA, first-turn and join timings, and trust observations. They do not retain terminal screen contents. Cleanup failures are explicit. A preset exits non-zero on any failed or skipped cell. Preset evidence cannot gate a release because `release_gate.py` still requires all 16 cells to pass.

## Homes and logins

Use a disposable account or host for live runs. Harness sessions use isolated homes and projects. Only an explicitly approved operating system credential store may provide login access. The matrix never copies login files or API keys.

| Harness | Project hooks and trust |
|---|---|
| Claude | Staged `.claude/settings.json` supplies hooks. Any test permission and trust settings apply only to its isolated session and project. |
| Codex | Staged `.codex/hooks.json` supplies hooks. Session overrides enable hooks and trust the scratch project for the staged delivery run. |
| Grok | Staged `.grok/hooks/another.json` supplies hooks. The test launcher uses process-scoped folder trust for the scratch checkout. |
| agy | Staged `.agents/hooks.json` supplies hooks. Workspace trust is scoped to the test session. |

For staged delivery, each harness uses a scratch home and project. Trust is scoped to that scratch project for the session. The default-setup probe does not grant trust or modify the operator's trust files. A recognized trust prompt blocks a passing result. The probe only recognizes some English prompts. An unrecognized prompt may appear as a timeout.

`first_turn_ms` measures prompt submission from launch, with zero for a launch argument. It cannot tell when a model began processing that prompt. `join_ms` measures the first observed registration from launch. A null value means the corresponding step was never reached.

The staged harness launcher removes inherited identity and session variables and assigns scratch homes. It supplies no API key and copies no login files. Approved logins are available only through the operating system credential store. Herdr control commands run with private configuration and the cell's own named session. cmux control commands use the caller's environment for discovery.

The sender is a second joined actor (`another join --name matrix-sender`) that sends with `ANOTHER_CREDENTIAL=<path> another send`. Builds without the agent CLI (v0.1.1) fall back to `another --credential <path> adapter call`; that fallback is marked in the script and goes away once the agent CLI is in the minimum release. The agent CLI shows no one else's acknowledgement without that actor's credential, so the runner passes a cell only on a reply: a message from the recipient in the sender's own inbox whose body or preview carries the token. The prompt tells the harness to acknowledge and reply.

## Record schema (version 1)

```json
{
  "schema": 1, "kind": "live",
  "commit": "<full sha tested>", "version": "0.1.2", "dirty_tree": false,
  "preset": "non-cmux",
  "host": {"system": "Darwin", "machine": "arm64", "release": "..."},
  "binary": {"path": "...", "version": "another ...", "sha256": "..."},
  "tools": {"another": "...", "git": "...", "claude": "...", "codex": "...", "grok": "...", "agy": "...", "herdr": "...", "tmux": "..."},
  "allowed_skips": [], "finished": "2026-12-11T12:00:00+0800",
  "cells": {"claude/tmux": {"status": "pass", "joined": true, "received": true, "join_ms": 1200, "first_turn_ms": 0, "trust": "scratch project trust and bypassPermissions", "reason": "recipient replied with token"}}
}
```

The default-setup receipt uses `preset: "default-setup"` and only the Claude,
Codex and agy plain cells. Its trust and first-turn fields describe what the
probe observed. Reasons are sanitized and screen text is never included.

The full release record remains the existing schema with all 16 `harness/terminal` keys and optional wake keys. Diagnostic preset receipts are separate evidence and cannot satisfy the release checker.

## Owner override

If the matrix cannot run and the owner decides to release anyway, the owner sets the repository variable `RELEASE_GATE_OVERRIDE` to `<tag> by <owner>: <reason>` (for example `v0.1.2 by jacob: hotfix for a data-loss bug`). It applies to that one tag, and the workflow prints a warning with the name and reason in the run log. Remove the variable afterwards.

## Tests

`python3 scripts/test_release_gate.py` checks the record checker with fixtures and the runner with fake harness and terminal binaries. CI runs it. It does not start a real harness.
