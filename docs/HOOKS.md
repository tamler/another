# Hook packs

Reference hooks call the Another CLI and its shared `another.agent/1` core.
Installed packs never pass `--unguarded-repair`. The ordinary path is
fail-closed for participating edits, including a missing home, incompatible
schema, unavailable binary, malformed identity or exhausted lock budget.

## Install and trust

```sh
another setup --dry-run
another setup
another hook install --client claude
another hook install --client codex
another hook status
another hook uninstall --client claude
```

Installation preserves other handlers and configuration permissions, backs up
changed files and uses a small POSIX wrapper. It edits no shell launcher.
Claude uses `~/.claude/settings.json`, Codex `~/.codex/hooks.json`, Grok
`~/.grok/hooks/another.json`, Cursor `~/.cursor/hooks.json`, and Antigravity
CLI `~/.gemini/config/hooks.json`. Another edits only its named `another`
group in the Antigravity file. The `cmux` group and other owners' settings
are preserved on install and uninstall.

`another setup` installs the packs for executable `claude`, `codex`, `grok`,
`cursor` and `agy` commands found on PATH. The shell installer runs setup
unless `ANOTHER_NO_SETUP=1` is set.
Setup prints the agent instructions, also available from `another instructions`.
Use `another setup --append-instructions AGENTS.md` to append them. Combine it
with `--dry-run` to preview the file change. MCP is optional.

Uninstall writes the newest backup without Another entries back byte for byte
when installing into that backup, with the current Another binary path,
reproduces the current file exactly. Otherwise uninstall removes Another's
entries, keeps every other hook and key, and rewrites the file as formatted
JSON. The Codex `description` goes back to its pre-install value if install
filled it. A Cursor `version: 1` that install added goes only when no hooks
remain, since Cursor requires it while any do. A file that install created has
no backup, so uninstall edits it in place. Grok's file is Another's own:
uninstall deletes it when no hooks remain. Files that are not strict JSON are
refused, as at install.

`hook status` also reports drift: how an installed pack differs from what `hook install` would write now.
- **What counts as drift:**
  - an event with no Another hook;
  - an Another entry whose command, timeout, matcher or label was changed;
  - a wrapper that is missing, is not a regular file, has a mode other than the 0755 that install sets (an execute bit for group or other does not let the owner run it), or calls a different `another` binary or home than the one running `status`;
  - a managed event whose config value is the wrong shape (for example a string where an array is required);
  - install-managed top-level defaults that `hook install` would write when they are missing (Cursor `version`, a blank Codex `description`);
  - a leftover pre-rename Grok hook file that install or uninstall for Grok would remove.
- **How it shows:** such a client reads `out of date` in text, with one line per difference. JSON gives a `drift` list, empty when current. When `hook install` can repair the pack, the last drift line is that command (the Codex trust note and a missing-binary note follow it); for a pack that belongs to another Another home, the `ANOTHER_HOME` value is shell-quoted. When a managed event has the wrong shape, status names the problem and says to fix the config first: `hook install` will still refuse until the shape is valid. The install it names for afterwards carries the quoted `ANOTHER_HOME` of a foreign home, so following it does not move the hooks.
- **What does not count:** formatting, other tools' hooks, and other keys the installer does not manage.
- **Reading only:** status reads the files and writes nothing. It opens a wrapper only if it is a regular file, and reads at most 64 KiB of it.

Uninstall deletes the current wrapper once no remaining client config
references `another-hook.sh`. Install and uninstall also clean up entries left
by development builds from before the project was renamed (they referenced
`wyres-hook.sh`, and Grok's file was `~/.grok/hooks/wyres.json`): install
replaces them with current entries, and uninstall removes them.
`another hook status` counts legacy `wyres-hook.sh` configs as installed.
`another doctor` warns about them, and rerunning
`another hook install --client <client>` upgrades them.

Grok also executes hooks from Claude Code and Cursor config files. To keep one
Grok event from running Another twice, those entries stand down when
`GROK_HOOK_EVENT` is set and the Grok pack has a runnable wrapper for that
event. A runnable `PostToolUse` wrapper only covers successful tool calls.
Failed tool calls use the separate `PostToolUseFailure` entry. When the Grok
pack lacks a runnable wrapper for the event, the shared entry uses the native
Grok adapter and its canonical `agent@session` or `child.agent@session` actor.
The default `grok@<project>` address applies only in explicit
`--unguarded-repair` mode.

Codex requires the user to review/trust new or changed hooks in `/hooks`.
Configuration presence is not execution evidence. Another cannot grant trust,
and does not recommend `--dangerously-bypass-hook-trust`.

In observed Codex CLI 0.175.0 runs, a freshly opened idle session became
addressable in Another when its first turn started. You can send messages once
the session joins. The live matrix submits the task first to start that turn.

## Antigravity CLI

Start a fresh `agy` conversation and use `/hooks` to inspect the active
entries. Another reads `conversationId` and the working directory from the
hook input. It joins on `SessionStart`, records presence on
`PreInvocation` and `Stop`, and closes the actor when it receives
`SessionEnd`.
In agy 1.5.28, a freshly opened idle session becomes addressable in Another
when its first turn starts. You can send messages once the session joins.
The live matrix submits the task first in Herdr. The plain, tmux and cmux cells
pass the task as a launch argument, which starts the first turn immediately.
It injects summaries of new messages as system messages at `SessionStart`
and `PreInvocation`, including the next model call after a tool.
`PostToolUse` has no context injection field. The pack leaves delivery after
tools to `PreInvocation`.
`SessionEnd` and `turn-completion` are included for compatibility with the
observed CLI configuration. The agy 1.5.27 plugin validator reports both as
unknown events. Immediate actor close depends on the harness emitting
`SessionEnd`.
Automatic edit holds require
verified edit arguments and outcomes and are unavailable with this pack.
See the [Antigravity hook reference](https://antigravity.google/docs/hooks/?tab=cli).

## Setup evidence

The live `non-cmux` matrix stages Another's generated hook pack in a scratch
project and supplies the session flags needed for unattended testing. A pass
shows that the staged hooks can join and receive a message in that cell. It
does not show that a normal installation or the harness's default trust flow
is ready to join.

The separate `default-setup` probe runs `another setup` through the ordinary
setup path in an isolated scratch home and project. It does not install project
hooks, grant trust, inject credentials or answer prompts. Its receipt records
whether registration and message delivery happened, when the first prompt was submitted,
and any observed trust or first-turn prompt. If setup needs hand wiring or a
manual trust step, the probe flags a gap. Only a matching reply proves a
successful join. A test environment must have an approved login available to
the harness through its operating system credential store. Login files and API
keys are never copied into the scratch home.

## Identity and private storage

The owner can issue a one-use, ten-minute invite before a hook enrolls an
actor. Run `another join grant codex --owner` for Codex,
`another join grant agy --owner` for Antigravity, or
`another join grant claude --owner` for Claude Code, then type the exact name
to confirm. Set `ANOTHER_JOIN_GRANT_FILE` to that private handoff file for the
first session. On Mac and OVH, use the Another home where the harness runs.

Without an invite, the first hook registration creates a pending request with
no actor or access. The owner sees it with `another join grants` and approves
its ID using `another join approve ID --owner`, typing the ID at the terminal.
The next hook event in the same session retries after approval. Actor
approval lasts until revoked. `another join revoke ID --owner`, confirmed by
typing the ID, revokes an actor approval, invite or pending request. On
upgrade, every existing actor needs approval again. Use `another join grants`
to find actors marked as needing approval, then approve each actor ID.
Messages and history remain available.

Hook root names use the client labels `codex`, `agy`, and `claude`. A child
actor is named `child-` followed by the first 12 lowercase hexadecimal
characters of SHA-256 of its native child ID. The child is bound beneath its
approved root by the hook's retained proof.

`another join grants` lists invites, pending requests and actors with their
approval status without exposing secrets. Approval is per actor and persists
until revoked.

On the shared OVH host, only Jacob may issue invites or approve actors and
requests. Agents and bots cannot approve themselves or one another. This
owner boundary does not isolate processes that share the same OS account.

The CLI enrolls the adapter locally and mints an individual canonical root
`agent@session` or child `child.agent@session` before admission. Native ids,
names, model labels, `ANOTHER_AGENT` and `--agent` are not ownership proof.
Private participant grants and returned actor/epoch records live below
`ANOTHER_HOME/adapters/v1/CLIENT/`, with private directories and files.
A lost/corrupt grant refuses; it does not adopt legacy claims by name.

Claude/Codex tool hooks share a root session and identify children with
`agent_id`. A registered Claude root with no child indicators is a root.
Known child metadata with a missing/contradictory discriminator refuses rather
than crediting root. A byte-identical missing-child payload remains a stated
profile risk. Grok remapped child sessions are dependent scopes, bound by the
parent's child-start evidence. SubagentStop/Stop is not session end.

A native callback without epoch carriage cannot infer a newer resumed epoch.
The adapter retains the proof it received. Same-identity resume is available
through the authenticated private contract; stock callbacks that cannot prove
that resumed context refuse. A new native id is not evidence that a child has an
independent lifetime.

## Event behavior

| Event | Effect |
|---|---|
| Session/child start | Register or resolve under private adapter authority; record attributed presence |
| Prompt/read/search | Record presence without renewing or releasing files. Hooks with message delivery show a short notice once per new message at session start, prompt or successful post-tool, where supported. |
| Structured edit Pre | Atomically check out exact targets and store call references. A conflict in this checkout or an unknown identity denies the edit. After admission, matching live exclusive holds in sibling checkouts of the same repository can add a warning. |
| Repeat Pre | Reuse the live lease without moving its deadline; completed/expired calls are not execution authority |
| Successful Post | Complete the correlated call and renew only its exact, still-live generations |
| Permission denial, unknown failure, missing Post | No file renewal; the existing deadline remains |
| Stop | Claude Code, Codex, Grok CLI and agy can continue with new messages. An active continuation suppresses another. Another caps this at three continuations per session. |
| Session end | Close the authenticated epoch and release its complete dependent scope tree immediately |
| Late Post/failure | Record old outcome history without restoring released or expired rights |

Sibling checkout warnings appear in the PreToolUse notice and include the
holder, checkout and machine when known. The lookup is local and best effort.
Like cross-machine warnings, the hook checks each edit independently and can repeat the same warning on later edits.
See [Holds and checkouts](HOLDS.md#holds-and-checkouts).

## Check it live

Run `another hook status` with the home you normally use for the install.
Use its drift list to check the configuration. For Codex, review and trust
the installed hooks in `/hooks`. To verify execution, start a fresh client
process from a scratch Git project with its own Another home. The installed
wrapper honors `ANOTHER_HOME` from the client environment.

```sh
trial=$(mktemp -d) && mkdir "$trial/project" &&
  git init -q "$trial/project" && cd "$trial/project" &&
  export ANOTHER_HOME="$trial/state" && another init
```

From that shell, launch the client whose current hook pack you want to check.
Ask it to create `hello.txt` with a distinctive marker using its native
structured edit tool. End the session normally and run
`another --json activity --since 10m` from the same shell. Check the file
contents and look for actor registration, checkout, edit completion, lease
release and session close. A successful Post can also record a renewal.
Remove the scratch directory after the check.

## Runtime evidence

On 30 Nov 2026, a Claude Code 2.1.332 session completed a read/write smoke in a
temporary Git project. The model copied a random marker through an edit, and
the hook records showed actor registration, checkout, renewal, edit completion,
release and session close. This is evidence for that specific Claude runtime
path only. It did not exercise messages, requests, ready-work discovery, the default
MCP catalogue, Codex, Grok or Cursor; it is not evidence for those paths.

The one default TTL is **120 seconds**, with requested checkout durations clamped
to **30 seconds through 24 hours**, stored and returned. Renew uses the stored
duration. No heartbeat, process poll, writer timer, stage or in-flight reference
adds another ownership clock. Presence is a separate subject.

Pre waits 300 ms and may use another 2700 ms when SQLite remains locked, within
a 3-second total bound. Post uses a short 50 ms store budget and may leave an
outcome unconfirmed; it cannot extend the prior lease because of a failure.
These are IO budgets, not lease clocks.

### Earlier name-based checks

**Results on 16 Nov 2026,** with Another 0.1.0 on macOS, using the former name-based ping and hold check:

| Client | Result |
|---|---|
| Claude Code 2.1.325 | all three checks pass |
| Codex CLI 0.169.0 | hooks already trusted under `/hooks`. The model named the ping, and session start and end were recorded. The model took its hold itself, so the edit hook found that hold and took none of its own; `PreToolUse` ran for `apply_patch`. Automatic hold acquisition by the edit hook was not verified, so this does not count as all three checks passing. |
| Grok CLI 1.0.77 | session start, digest announcement, edit guard hold and session end all ran. A headless `grok -p` did not approve the write (even with `--permission-mode acceptEdits`), and the model did not name the ping in two runs, so delivery of the digest to the model is not confirmed for headless Grok. Check it in an interactive session. |
| Cursor | not checked (not installed on the test machine) |

**Refresh attempted on 27 Nov 2026,** with the installed Another 0.1.0 on macOS, using separate temporary projects and `ANOTHER_HOME` directories, without Herdr. These attempts used the existing user hook configuration; no hooks were installed and no client configuration or hook trust was changed. The temporary directories were removed afterwards. These attempts used the former name-based check and provide no runtime evidence for the guarded hook path.

| Client | Observed result |
|---|---|
| Claude Code 2.1.332 | `claude -p` with `--no-session-persistence --tools Write --permission-mode acceptEdits` exited 1: `Not logged in`. Activity recorded a prompt notice for the seeded message and session end. Session start, model receipt of `PING-1`, editing and edit-hook holds were not confirmed. |
| Codex CLI 0.171.0 | `codex exec --ephemeral --sandbox workspace-write` exited 1: `failed to initialize in-process app-server client: Operation not permitted`. No lifecycle hook activity or file creation was observed. Digest delivery, session start/end and edit-hook holds remain unchecked. |
| Grok CLI 1.0.92 (b06756fd6256) | `grok --no-memory --no-subagents --max-turns 2 -p` exited 1: `Couldn't create session: Permission denied` (`FS_PERMISSION_DENIED`). No lifecycle hook activity or file creation was observed. Digest delivery, session start/end and edit-hook holds remain unchecked. |
| Cursor | not checked (absent from PATH) |
| Gemini | not checked |

## New messages through hooks

Messages reach a running session through the harness's own hook output.
Depending on the harness, delivery can happen during `SessionStart`, at a prompt,
after a successful tool call or when the agent is about to stop.

- **Only new messages.** A message is claimed once, by whichever channel (hook, wake)
  reaches it first, and is never injected again. Claiming marks it announced. It
  does not mark it read or acknowledged: the agent does that with `another ack MESSAGE_ID`.
- **Short.** One line per message, `sender: subject`, at most 5 messages and 600
  characters in all. What does not fit is counted: `N more: another inbox`. Bodies
  are never injected. The line says the text was written by the sender.
- **Stop continues the agent.** For Claude Code, Codex and Grok CLI the Stop hook
  answers `{"decision":"block","reason":...}` when there are new messages, so the agent
  carries on with them instead of going idle. Two guards stop a loop: it does not
  block when the harness says a Stop hook already kept the agent going
  (`stop_hook_active`), and a claimed message is never claimed again. A third
  guard caps the loop two agents can start by answering each other: a session is
  continued by Stop at most 3 times (`MAX_STOP_CONTINUES`). After that its new
  messages still arrive at the next session start, prompt or tool call, but Stop
  lets the agent go idle.
- **Fails open.** A missing or broken home, a locked database or an unknown
  session prints nothing and exits 0. Edit hooks still fail closed.
- **Subagents** never claim the session's messages. Cursor has no Stop hook in the pack
  and its prompt hook can only answer `continue`, so Cursor gets messages at session
  start and after tool calls.

On macOS and Linux, native pre-tool hooks admit direct shell calls to the
same Another executable for the agent CLI's `inbox`, `send`, `reply`,
`ack`, `hold` and `heartbeat` commands. The CLI still authenticates the
actor. Run each as a separate shell call with the executable's absolute path
and literal arguments. If you pass `--home`, use an absolute path that resolves
to the active Another home. The hook checks `--home` only when it appears in
the command. The hook cannot verify how a shell resolves a bare `another`
name. Shell loops, chaining, expansions, redirection and wrappers still
require authenticated shell call context.

Hooks that deliver messages share the same text format (`mail_delivery.rs`) and
wrap it in the harness's own reply format.

| Harness | Events used | Messages go in as | Stop can continue | Status |
|---|---|---|---|---|
| Claude Code | SessionStart, UserPromptSubmit, PostToolUse, Stop | stdout text at start and prompt; `additionalContext` after a tool; `decision: block` at Stop | yes, `stop_hook_active` guard | envelope matches the existing pack; Stop block per Claude Code's public hook docs; not run live here |
| Codex | SessionStart, UserPromptSubmit, PostToolUse, Stop | `hookSpecificOutput.additionalContext`; `decision: block` at Stop | yes, `stop_hook_active` guard | Codex CLI 0.175.0 joined at the first turn in live Herdr runs. Requires `/hooks` trust. |
| Grok CLI | SessionStart, UserPromptSubmit, PostToolUse, Stop | as Claude Code | yes, `stop_hook_active` (its docs say Claude's `decision` and `reason` work unchanged) | from Grok 1.0.104's own hook reference; not run live here |
| Cursor | sessionStart, postToolUse | `additional_context` | no Stop in the pack | prompt hook claims nothing; not run live here |
| agy | SessionStart, PreInvocation, Stop | `injectSteps` system messages at SessionStart and before model calls, `reason` at Stop | yes, on normal turn completion with `continuationActive: false` | agy 1.5.28 joins at the first turn. In Herdr it acknowledged a PreInvocation message and repeated a Stop message on continuation. |

The agy pack returns `{}` at SessionStart and PreInvocation when no new
summary is available. Stop can continue only with new messages, an explicit
`terminationReason: "NO_TOOL_CALL"`, no reported error, and
`continuationActive: false`. After three continuations in a session or when
any condition fails, it returns `{"decision":"stop"}`. Messages waiting at
a canceled, failed, or otherwise abnormal Stop remain available to later hooks.
The compatibility `turn-completion` callback also returns `{"decision":"stop"}`.

The automated tests drive synthetic hook input. The matrix release gate
covers the other harness and terminal combinations.

## Quiet output and idle reminder

Routine hooks emit no queue or wake digest and no messages except the new messages above.
They emit only actual conflict
notices, the short stale-actor reminder, and required native control JSON.
The notice budget is 1000 characters.

After 120 seconds without attributed activity, the actor is unused/stale.
Before recording returning activity, show once for that episode:

> You were inactive. Release what you no longer need; re-check expired leases before writing.

The reminder neither extends nor releases rights and sends no wake. Read-only
status can show it without acknowledging it. Longer requested checkouts keep
their actual deadlines. Reads/searches do not mean the actor moved on.

## Shell coverage and queue lines

Shell Pre is installed too. An opaque shell/script/build may write and cannot be
admitted by guessing paths. The required ordering is matched Pre, then an actual
private per-call handle or proven callback/ancestry association, then epoch and
generation validation at commit. Ancestry identifies a session, not a
shared-process child. No ordinary environment injection is assumed.

Until that carriage is implemented/tested, stock shell mutation routes visibly
refuse `NO_CALL_CONTEXT`/`NO_ACTOR`. The private integration channel can
declare exact targets without model-selected actor names. Ambiguity is among
live concurrent actors only; idle registrations are not additional candidates.
There is no fallback to the one name that happens to be visible.

Edit tools are admitted only on targets read from one source. Patch headers
are read only for Codex `apply_patch`. Another writer whose input also
carries a patch, an `apply_patch` call with two different patches, and one
whose path field names a file its patch headers do not are refused
`NO_CALL_CONTEXT` and take no lease.

The old automatic queue lines and D96 digest behavior are superseded. Query the
queue explicitly; proposed items still require admission before a claim.
[Queue](QUEUE.md), [contract](AGENT-CONTRACT.md).

## Cursor

Keep the shipped install quiet and unguarded. The live profile is
`cursor-agent 2026.11.22-e9042b2`: root `session_id == conversation_id`;
Task children remap session/conversation/generation to a child UUID, corroborated
by the parent's `tool_output.agentId` and
`.../subagents/CHILD.jsonl` transcript. Tool hooks do not carry `agent_id`.
Documented subagent start/stop events did not fire and are not prerequisites.

Hook deny produces `postToolUseFailure/permission_denied`. The corrected
interrupt probe produced sessionEnd followed by a late failure with
`is_interrupt:false`; that field is not trusted. `hook_ppid` varied, so it is
not shell proof. Cursor shell/CLI mutations remain `NO_ACTOR` until actual
private carriage is tested. Payload mapping is not guarded runtime acceptance.

## Explicit legacy repair

`--unguarded-repair` is an operator's visible exit from guarded participation.
It can inspect/import or repair historical name-based observations and expose
the experimental legacy catalogue. Its requested views are not native hook
injections, and its advisory records cannot mint or adopt contract rights.
It cannot mutate a minted actor by selecting its name. No installed hook uses
it; no internal error selects it automatically.

### Waiting for a held file

Installed hooks deny conflicting edits without recording a wait. The three-second
database lock budget is separate from hold conflicts. An explicit
`--unguarded-repair` pre-edit run can deny the edit and record a legacy wait.
Repeat attempts against the same blockers use a backoff from 30 to 300 seconds.
Release of the blocking hold or an expiry sweep rechecks the checkout, including replacement
holds. Once every blocker clears, the waiter receives one `Hold free` inbox
message and the wait is cleared. The notice leaves the file free for another
agent to claim. If Another cannot record the wait, the denial says that no ping
will follow. If delivery fails, Another records `hold.notify_failed` and clears
the wait.

A legacy session end cancels the waiter's waits before it sweeps expired holds
or releases the waiter's own holds. A remote end cancels waits only within the
token's projects. Each cancellation records `hold.wait.finished` with reason
`session_end`, so the next conflict starts a fresh wait. See [Path holds](HOLDS.md).
