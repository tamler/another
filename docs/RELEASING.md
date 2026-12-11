# Releasing Another

A release is a tag `vX.Y.Z`. Before you tag, the live harness matrix must pass on the commit you are releasing. The matrix proves that each harness joins and receives a real message in each terminal. Delivery goes through hooks and the CLI, never through the terminal, so the terminal must not matter.

## Steps

1. Merge everything for the release. Note the commit, `TESTED`.
2. Run the matrix on macOS, where cmux and agy live, from inside cmux so the cmux cells can run:

   ```sh
   ANOTHER_MATRIX_LIVE=1 python3 scripts/e2e-harness-matrix.py
   ```

   It starts real sessions and uses your logins, so it refuses to run without `ANOTHER_MATRIX_LIVE=1`. On Linux run the same command; the cmux cells and agy may be unavailable there, and Linux is an extra check, not the record that gates the release.
3. Commit the record `release-gate/<version>-<first 12 of TESTED>.json` on top of `TESTED`. That commit must change nothing else.
4. Tag that receipt commit `vX.Y.Z` and push the tag. `release.yml` runs `scripts/release_gate.py`, which checks the tag points to a commit whose only change is its parent's record, and that the record passes. A missing or failing record stops the publish.

## Unattended runs and home directories

Cells run with nobody at the keyboard, so each harness starts with its non-interactive approval flag, taken from its `--help`: `claude --permission-mode bypassPermissions`, `codex --dangerously-bypass-approvals-and-sandbox` (with `--dangerously-bypass-hook-trust`), `grok --always-approve`, `agy --dangerously-skip-permissions`. Without them the harness would stop at a tool prompt, or Codex's sandbox would block writes to `ANOTHER_HOME`. Keep these flags out of live configs.

Every cell uses a scratch `ANOTHER_HOME`. The harness process uses the caller's normal `HOME` for its existing login and a dedicated project at `~/another-matrix/projects/<harness>`.

The first prompt gives the harness the absolute path to the installed Another executable and asks it to poll the inbox with separate shell calls. The native guard admits these direct agent CLI calls, so Codex can read, acknowledge and reply with its authenticated session. The reply must start with the token because `another inbox` previews only 120 characters. Hook delivery alone cannot pass a cell. See [native hook delivery](HOOKS.md#new-messages-through-hooks).

## What the runner does

For each of 16 cells (claude, codex, grok, agy, each in herdr, cmux, tmux and plain), the runner locks the harness's dedicated project directory and deletes its contents before initializing a fresh Git project and scratch `ANOTHER_HOME`. Keep personal files outside these directories. The runner generates the selected harness's pack with `another hook install --client <name>` in an installer-only scratch home and writes the current hook file into the project. It starts the harness interactively, waits for the session to join, sends one message with a unique token from a second joined actor, and passes only if the session replies with the token before `--timeout` (default 240 seconds). Cleanup closes the session and removes its socket, scratch directories and project contents, including `.git`. The empty project directory stays in place for the next run.

- Each Herdr cell starts a headless `another-matrix-<tag>` session with private configuration and sockets. It creates one workspace and waits for interactive readiness. In the observed versions, agy 1.5.28 and Codex CLI 0.175.0 join Another when their first turn starts. Once the editor is ready, the runner submits the task with `herdr agent prompt`. The task polls for the message while the runner waits for the actor to join and then sends the message through Another. For Claude Code and Grok CLI, the runner waits for the actor to join and sends the message before submitting the task. Codex skips its startup update check. If Herdr reports Codex blocked at startup, the runner briefly waits for it to become ready. Agy needs a signed in CLI that has completed initial setup, including any theme and data use prompts. The PATH shim starts the harness with the caller's `HOME` and scratch `ANOTHER_HOME` after clearing inherited config and session variables. A missing shim marker fails the cell. Cleanup closes the cell's workspace, stops and deletes the named session, and removes the scratch configuration and sockets.
- tmux: a private `-L` socket, stopped at the end.
- plain: a pty.
- cmux: only when the runner itself runs inside cmux. The cmux socket is cmuxOnly and the runner never changes that setting. Outside cmux the cell is a skip with that reason.

For agy and Codex, the plain, tmux and cmux cells pass the task as a launch argument to start the first turn immediately.

The idle-wake cases (`<harness>/wake`) are a stub today: the runner always records a skip for them without creating a scratch cell or needing credentials, whether or not the build has the headless resume wake, because the driver is not wired yet. A skip in a wake cell does not fail the run or block a release. Do not read a wake skip as a pass.

Results are `pass`, `fail` or `skip` with a reason. Failed Herdr, tmux and cmux cells capture up to 40 lines, capped at 4 KiB, from the cell's screen before cleanup. The runner strips terminal escapes and redacts recognized credentials before storing the text in `notes.screen_tail`. Review that text before sharing a failure record. Terminal cleanup problems appear in a separate note. The exit code is non-zero on any fail, and on any skip outside the wake cells unless you name it with `--allow-skip harness/terminal`. A record that allows skips cannot gate a release: `release_gate.py` needs all 16 cells to pass.

## Homes and logins

Log in to each harness before the run. Sessions can read your personal settings and run your global hooks. A run uses a few short real turns of your existing subscriptions per cell. Harnesses can write their normal history and session state. On macOS Claude and agy can use their existing Keychain logins.

| Harness | Project hooks and trust |
|---|---|
| Claude | `.claude/settings.json` supplies hooks. A session-only `--settings` file supplies the bypass-permissions confirmation setting. The stable project gets a persistent trust entry. |
| Codex | `.codex/hooks.json` supplies hooks. Two `-c` overrides enable hooks and trust the dedicated project with an inline TOML table such as `projects={"/path/to/project"={trust_level="trusted"}}`. `--dangerously-bypass-hook-trust` applies to the invocation, including personal hooks. |
| Grok | `.grok/hooks/another.json` supplies hooks. The launcher sets `GROK_FOLDER_TRUST=0` for the process in the scratch checkout. Grok's `--trust` would persist a grant. |
| agy | `.agents/hooks.json` supplies hooks. Session-only `--settings` trusts the workspace. |

The owner chose stable per-harness project paths and a persistent trust grant for the dedicated Claude project. Claude's interactive trust prompt reads `~/.claude.json`. The runner inserts or updates the project's `hasTrustDialogAccepted` entry and preserves the surrounding file bytes. It rereads the state immediately before the atomic rename and retries the edit if the state changed. An existing grant leaves the file and its modification time untouched.

The runner checksums `~/.claude/settings.json`, `~/.codex/config.toml`, `~/.codex/hooks.json`, `~/.grok/config.toml`, `~/.grok/trusted_folders.toml`, Grok's user hook JSON files, `~/.gemini/config/hooks.json` and `~/.gemini/antigravity-cli/settings.json` around each interactive cell. A changed, added or removed file fails the cell.

The harness launcher removes inherited config, authentication and session variables, including `CODEX_HOME`, `CLAUDE_CONFIG_DIR`, XDG config, data, state, cache and runtime paths, `ANTHROPIC_*`, `CLAUDE_CODE_*`, `ANTIGRAVITY_*`, `ANOTHER_*`, `HERDR_*`, `CMUX_*` and `TMUX`. It then sets `ANOTHER_HOME` to the cell directory. The runner supplies no API key and stages no login files. It resolves project paths before setting trust to match canonical paths on macOS. Herdr control commands run in the cell's private scratch environment. cmux control commands use the caller's environment for discovery.

The sender is a second joined actor (`another join --name matrix-sender`) that sends with `ANOTHER_CREDENTIAL=<path> another send`. Builds without the agent CLI (v0.1.1) fall back to `another --credential <path> adapter call`; that fallback is marked in the script and goes away once the agent CLI is in the minimum release. The agent CLI shows no one else's acknowledgement without that actor's credential, so the runner passes a cell only on a reply: a message from the recipient in the sender's own inbox whose body or preview carries the token. The prompt tells the harness to acknowledge and reply.

## Record schema (version 1)

```json
{
  "schema": 1, "kind": "live",
  "commit": "<full sha tested>", "version": "0.1.2", "dirty_tree": false,
  "host": {"system": "Darwin", "machine": "arm64", "release": "..."},
  "tools": {"another": "...", "git": "...", "claude": "...", "codex": "...", "grok": "...", "agy": "...", "herdr": "...", "cmux": "...", "tmux": "..."},
  "allowed_skips": [], "finished": "2026-12-11T12:00:00+0800",
  "cells": {"claude/tmux": {"status": "pass", "reason": "recipient replied with token"}, "claude/plain": {"status": "pass", "reason": "recipient replied with token"}}
}
```

The runner records `recipient replied with token`; the checker also accepts `recipient acknowledged`. `cells` holds all 16 `harness/terminal` keys and may hold the four `harness/wake` keys.

## Owner override

If the matrix cannot run and the owner decides to release anyway, the owner sets the repository variable `RELEASE_GATE_OVERRIDE` to `<tag> by <owner>: <reason>` (for example `v0.1.2 by jacob: hotfix for a data-loss bug`). It applies to that one tag, and the workflow prints a warning with the name and reason in the run log. Remove the variable afterwards.

## Tests

`python3 scripts/test_release_gate.py` checks the record checker with fixtures and the runner with fake harness and terminal binaries. CI runs it. It does not start a real harness.
