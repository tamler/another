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

## Unattended runs and scratch homes only

Cells run with nobody at the keyboard, so each harness starts with its non-interactive approval flag, taken from its `--help`: `claude --permission-mode bypassPermissions`, `codex --dangerously-bypass-approvals-and-sandbox` (with `--dangerously-bypass-hook-trust`), `grok --always-approve`, `agy --dangerously-skip-permissions`. Without them the harness would stop at a tool prompt, or Codex's sandbox would block writes to `ANOTHER_HOME`. These flags are used only inside a scratch `HOME` with a scratch `ANOTHER_HOME` and a scratch project. The runner has no real-home mode, and you must never add these flags to a live config.

The first prompt keeps turn 1 busy: the harness polls `another inbox` in a bounded shell loop, so it is mid-turn, not idle at its prompt, when the runner sends. Hooks fire during that turn and the loop reads the inbox too, so the message gets through by either path. The runner never types into the terminal. The reply must start with the token because `another inbox` previews only 120 characters.

## What the runner does

For each of 16 cells (claude, codex, grok, agy, each in herdr, cmux, tmux and plain) it makes a scratch git project, a scratch `ANOTHER_HOME` and a scratch `HOME`, installs hooks with `another setup` (then always `another hook install --client <name>`, so a harness that is off `PATH` still gets its pack), starts the harness interactively in that terminal, waits for the session to join, sends one message with a unique token from a second joined actor, and passes only if the session replies with the token before `--timeout` (default 240 seconds). Then it closes every session, socket and temp dir.

- herdr: `herdr workspace create` (scratch `HOME`, `ANOTHER_HOME` and a PATH shim) then `herdr agent start --kind <harness> -- <args>` (the prompt, after the approval flag for that harness listed above, plus `--dangerously-bypass-hook-trust` for codex or `-i` for agy). Herdr forwards what follows `--` to the harness as native arguments, so a small shim named like the harness sits first on PATH, clears inherited config and session variables, sets the scratch homes and runs the real harness. The shim leaves a marker file; if the harness joined without it (macOS `path_helper` can reorder PATH), the cell fails.
- tmux: a private `-L` socket, killed at the end.
- plain: a pty.
- cmux: only when the runner itself runs inside cmux. The cmux socket is cmuxOnly and the runner never changes that setting. Outside cmux the cell is a skip with that reason.

The idle-wake cases (`<harness>/wake`) are a stub today: the runner always records a skip for them without creating a scratch cell or needing credentials, whether or not the build has the headless resume wake, because the driver is not wired yet. A skip in a wake cell does not fail the run or block a release. Do not read a wake skip as a pass.

Results are `pass`, `fail` or `skip` with a reason. The exit code is non-zero on any fail, and on any skip outside the wake cells unless you name it with `--allow-skip harness/terminal`. A record that allows skips cannot gate a release: `release_gate.py` needs all 16 cells to pass.

## Scratch homes and logins

The runner never edits live harness config. Per cell it copies only these login files into the scratch `HOME` at the same relative path, always as a copy and never a link, and only if they exist. A missing agy login file fails the agy cell with that reason:

| Harness | Copied |
|---|---|
| claude | nothing: claude cells use an Anthropic API key, see below |
| codex | `.codex/auth.json` |
| grok | `.grok/auth.json` |
| agy | `.gemini/antigravity-cli/antigravity-oauth-token` (mode 600, required) |

There is no real-home mode, because it would mean writing hooks into live config. A harness that cannot log in from a scratch home (for example one that keeps its login in the macOS keychain) fails its cell; log it in with a file-based credential for the run instead. The runner removes inherited config and session variables (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `ANTHROPIC_*`, `ANTIGRAVITY_*`, `ANOTHER_*`, `HERDR_*`, `CMUX_*`, `TMUX`) from every scratch environment. Paths are resolved first, so the project trust entries match the real path on macOS (`/private/var/...`). The herdr and cmux control commands keep your own environment so they find their config and socket; the harness command itself always runs with the scratch `HOME` and `ANOTHER_HOME`.

**Claude cells use an API key, never the subscription login.** The runner copies neither `.claude.json` nor `.claude/.credentials.json`. It reads the key from `--anthropic-key-file PATH` (default `~/.config/anthropic/key`) and puts `ANTHROPIC_API_KEY` only into that cell's scratch environment (through a 0700 launcher script in the scratch dir, so the key is in no command line). It pre-writes the scratch `~/.claude.json` with `hasCompletedOnboarding`, the project trust flag and `customApiKeyResponses.approved` holding the last 20 characters of the key, so Claude Code starts with that key without an approval prompt or onboarding. The key is never printed or logged, is redacted from captured failure output, and is not in the record; the record only says `"auth": "api-key"` on claude cells. If the key file is missing or empty, claude cells fail with that reason.

**Codex hook trust.** Codex does not trust hooks from a fresh home. The runner pre-writes the scratch `HOME/.codex/config.toml` (enables hooks, trusts the scratch project) and starts codex with `--dangerously-bypass-hook-trust`, which applies to that one invocation, whose home holds only the hooks generated for the run. The real `~/.codex` is never read or written. Each codex cell carries this in its record `notes`.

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
