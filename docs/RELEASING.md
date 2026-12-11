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

Every cell uses a scratch `ANOTHER_HOME` and a scratch project. All harnesses use a scratch `HOME` except agy on macOS, which uses the caller's normal `HOME` for Keychain login and can read personal settings and global hooks. The runner installs agy's matrix hooks in the scratch project's `.agents/hooks.json` and trusts that project for the session with `--settings`. The runner selects the harness `HOME` automatically with no CLI override.

The first prompt keeps turn 1 busy: the harness polls `another inbox` in a bounded shell loop, so it is mid-turn, not idle at its prompt, when the runner sends. Hooks fire during that turn and the loop reads the inbox too, so the message gets through by either path. The runner never types into the terminal. The reply must start with the token because `another inbox` previews only 120 characters.

## What the runner does

For each of 16 cells (claude, codex, grok, agy, each in herdr, cmux, tmux and plain) it makes a scratch git project, a scratch `ANOTHER_HOME` and a scratch `HOME`, installs hooks with `another setup` (then always `another hook install --client <name>`, so a harness that is off `PATH` still gets its pack), starts the harness interactively in that terminal, waits for the session to join, sends one message with a unique token from a second joined actor, and passes only if the session replies with the token before `--timeout` (default 240 seconds). Then it closes every session, socket and temp dir.

- herdr: `herdr workspace create` (scratch `HOME`, scratch `ANOTHER_HOME` and a PATH shim) then `herdr agent start --kind <harness> -- <args>` (the harness approval flag, any extra flags, then the prompt). The extra flags are `--dangerously-bypass-hook-trust` for codex and `--settings` with workspace trust followed by `-i` for agy. Herdr forwards what follows `--` as native harness arguments. The shim sits first on PATH, clears inherited config and session variables, sets the harness `HOME` and scratch `ANOTHER_HOME`, and runs the real harness. The shim leaves a marker file. If the harness joined without it (macOS `path_helper` can reorder PATH), the cell fails.
- tmux: a private `-L` socket, killed at the end.
- plain: a pty.
- cmux: only when the runner itself runs inside cmux. The cmux socket is cmuxOnly and the runner never changes that setting. Outside cmux the cell is a skip with that reason.

The idle-wake cases (`<harness>/wake`) are a stub today: the runner always records a skip for them without creating a scratch cell or needing credentials, whether or not the build has the headless resume wake, because the driver is not wired yet. A skip in a wake cell does not fail the run or block a release. Do not read a wake skip as a pass.

Results are `pass`, `fail` or `skip` with a reason. The exit code is non-zero on any fail, and on any skip outside the wake cells unless you name it with `--allow-skip harness/terminal`. A record that allows skips cannot gate a release: `release_gate.py` needs all 16 cells to pass.

## Scratch homes and logins

The runner installs hooks with a scratch `HOME` and gives every cell its own project and `ANOTHER_HOME`. It copies only the login files listed below, when present, into the scratch `HOME` at the same relative path with mode 0600.

| Harness | Copied |
|---|---|
| claude | nothing: claude cells use an Anthropic API key, see below |
| codex | `.codex/auth.json` |
| grok | `.grok/auth.json` |
| agy | On macOS, nothing. Elsewhere, `.gemini/antigravity-cli/antigravity-oauth-token` is required. |

On macOS, only the agy process uses your normal `HOME` so agy can use your existing Keychain login. The runner moves the generated agy hook file into the scratch project's `.agents/hooks.json` and trusts that project for the session with `--settings`. This applies to agy on all platforms. The runner leaves the global hooks file untouched. agy still loads any global hooks normally and can write its usual session data in your normal home on macOS. The scratch-home login on other platforms may show agy's first-run setup.

The runner removes inherited config and session variables (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `ANTHROPIC_*`, `ANTIGRAVITY_*`, `ANOTHER_*`, `HERDR_*`, `CMUX_*`, `TMUX`). Paths are resolved first so project trust entries match the real path on macOS (`/private/var/...`). The Herdr and cmux control commands keep your environment to find their config and sockets.

**Claude cells use an Anthropic API key.** Supply it with `--anthropic-key-file PATH` (default `~/.config/anthropic/key`). The runner stores a mode-0600 copy inside the cell and configures `apiKeyHelper` in the scratch settings. The mode-0700 helper returns the key directly to Claude Code. The runner prepares fresh onboarding and trust state in the scratch `.claude.json` and removes staged files during cell cleanup. The key stays out of command arguments, environment variables and release records. The record carries `"auth": "api-key"`. A missing or empty key file fails the cell.

**Codex hook trust.** The runner pre-writes the scratch `HOME/.codex/config.toml` to enable hooks and trust the scratch project, then starts Codex with `--dangerously-bypass-hook-trust` for that invocation. Each Codex cell records this in `notes`.

The sender is a second joined actor (`another join --name matrix-sender`) that sends with `ANOTHER_CREDENTIAL=<path> another send`. Builds without the agent CLI (v0.1.1) fall back to `another --credential <path> adapter call`; that fallback is marked in the script and goes away once the agent CLI is in the minimum release. The agent CLI shows no one else's acknowledgement without that actor's credential, so the runner passes a cell only on a reply: a message from the recipient in the sender's own inbox whose body or preview carries the token. The prompt tells the harness to acknowledge and reply.

## Record schema (version 1)

```json
{
  "schema": 1, "kind": "live",
  "commit": "<full sha tested>", "version": "0.1.2", "dirty_tree": false,
  "host": {"system": "Darwin", "machine": "arm64", "release": "..."},
  "tools": {"another": "...", "git": "...", "claude": "...", "codex": "...", "grok": "...", "agy": "...", "herdr": "...", "cmux": "...", "tmux": "..."},
  "allowed_skips": [], "finished": "2026-12-11T12:00:00+0800",
  "cells": {"claude/tmux": {"status": "pass", "reason": "recipient replied with token", "auth": "api-key"}, "claude/plain": {"status": "pass", "reason": "recipient replied with token", "auth": "api-key"}}
}
```

The runner records `recipient replied with token`; the checker also accepts `recipient acknowledged`. `cells` holds all 16 `harness/terminal` keys and may hold the four `harness/wake` keys.

## Owner override

If the matrix cannot run and the owner decides to release anyway, the owner sets the repository variable `RELEASE_GATE_OVERRIDE` to `<tag> by <owner>: <reason>` (for example `v0.1.2 by jacob: hotfix for a data-loss bug`). It applies to that one tag, and the workflow prints a warning with the name and reason in the run log. Remove the variable afterwards.

## Tests

`python3 scripts/test_release_gate.py` checks the record checker with fixtures and the runner with fake harness and terminal binaries. CI runs it. It does not start a real harness.
