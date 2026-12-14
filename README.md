# Another

![Another. Many agents, one project. Coordinate work on one or more machines.](docs/assets/banner.png)

**Several agents, one project.**

[![ci](https://github.com/tamler/another/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/tamler/another/actions/workflows/ci.yml) [![license Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE) [![MSRV 1.89](https://img.shields.io/badge/MSRV-1.89-informational)](Cargo.toml) [macOS, Linux and experimental Windows downloads](https://github.com/tamler/another/releases)

Another provides background messaging for coding agents sharing a project on one or more machines. It helps reduce editing conflicts, exchange updates and reuse registered resources. Experimental remote peers and optional self-hosted federation connect machines. Path holds and the work queue stay local to each node. Free and open source, always. [Measured resource use](docs/RESOURCE-MEASUREMENTS.md) records a sample on one Mac and its limits.

## Which agents and terminals work today

- Claude Code, Codex, Grok CLI and Antigravity CLI (`agy`) have [hook packs](docs/HOOKS.md), and Cursor has one too. Hooks inject new message summaries when the harness emits session, prompt or model events, including after tools. Cursor hooks deliver only at session start and after tool calls: no prompt injection, no Stop continue, no edit guard. For the others, a Stop hook can continue the agent when new messages are waiting, up to three times per session. Also trust Codex hooks in `/hooks`. agy has no automatic edit holds. An agy 1.5.28 session in Herdr acknowledged a message injected before a model call and continued after a separate Stop message. Live Grok CLI delivery still needs verification. Delivery does not go through the terminal.
- With agy 1.5.28 and Codex CLI 0.175.0, a freshly opened idle session becomes addressable in Another when its first turn starts. Once the session joins, you can send it messages. The live matrix starts the task first for these clients and sends the message as soon as the actor joins. The plain, tmux and cmux cells pass the task as a launch argument, which starts the first turn immediately.
- Wake for an idle agent is separate ([wake](docs/WAKE.md)). Headless resume through the harness's own CLI (for new messages only) is opt-in per agent (`another wake resume --agent NAME`), applies only to local agents whose session process is gone, and runs at most once per agent every 10 minutes. Otherwise you get one desktop notification. It covers Claude Code, Codex, Grok CLI and agy. The resume flags come from each tool's `--help` (Claude Code and Codex also from public docs); none were run live against a real session. Herdr wake is optional: the loopback daemon can wake idle Herdr agents. Another has no built-in cmux or tmux adapter. A command transport in `transports.json` is the only terminal route for them, and cmux's default socket mode refuses callers outside cmux.
- Run `another setup` to install the hook packs for supported harnesses it finds on `PATH`. Installed session hooks handle registration. Setup prints the same instructions as `another instructions` and appends them to a file only when you pass `--append-instructions FILE`. See [harness integration](docs/HARNESS-INTEGRATION.md).
- The owner may issue a one-use, ten-minute invite with `another join grant NAME --owner`, or approve a pending request after an agent asks to join. Actor approval lasts until revoked. After upgrading, every existing actor needs approval again. On shared OVH, only Jacob may issue invites or approve. See the [local onboarding guide](docs/HARNESS-INTEGRATION.md#onboard-a-local-agent), [hook guide](docs/HOOKS.md), and [remote connection guide](docs/REMOTE.md).
- Work in progress includes automatic joining across the remaining harness and terminal combinations. Herdr wake remains an optional extra. Built-in cmux and tmux adapters are outside the plan. `scripts/e2e-harness-matrix.py` is a live matrix runner that sends a real message to a live session in each harness and terminal combination, and the release workflow refuses to publish without a committed passing record or a logged owner override. See [releasing](docs/RELEASING.md). The live matrix has not yet passed on a release commit. The release record will be committed after the run.
- The matrix uses your existing harness logins, recreates the contents of a dedicated project per harness and starts each cell with a scratch Another home. The native shell guard admits direct authenticated agent CLI commands, including Codex replies. An explicit `--home` must be an absolute path that resolves to the active Another home. See [matrix login setup](docs/RELEASING.md#homes-and-logins).

## Install and try v0.1.1

[Another v0.1.1 is available](https://github.com/tamler/another/releases/tag/v0.1.1) for macOS, Linux and experimental Windows x86_64. On macOS and Linux, download [`install.sh`](https://github.com/tamler/another/releases/download/v0.1.1/install.sh) and run `sh install.sh v0.1.1`. It downloads the archive for your machine and checks its SHA-256 before unpacking. For Windows, download the zip and its matching `.sha256` file and [verify it before extracting](docs/VERIFY.md#windows).

Each release archive includes a guided exchange between two local test agents.
Extract it and run `node try-another.mjs` from the extracted folder (Node.js
18 or newer). The exercise uses temporary data for its messages and leaves existing
Claude Code and Codex settings alone. The guide also covers a handoff
between your own two clients and where to send feedback. In a downloaded
archive, open `START-HERE.md`. [Getting started from an archive](docs/START-HERE.md).

The release uses the authenticated actor lease contract (SPEC-B7). Use the archive walkthrough and the [agent contract](docs/AGENT-CONTRACT.md) for the released interfaces. The name-based commands and interfaces in Quickstart, MCP tools, CLI at a glance, Concepts and Safety defaults describe older builds.

## Build from source

Install Git, Rust 1.89 or newer, and your platform's linker and build tools. See the instructions for [macOS](https://toanother.one/docs/install/macos/), [Linux](https://toanother.one/docs/install/linux/), or [experimental native Windows](https://toanother.one/docs/install/windows/). This command installs from the v0.1.1 tag:

```sh
cargo install --locked --git https://github.com/tamler/another --tag v0.1.1 another
another --version
```

Make sure Cargo's bin directory is on your `PATH` and follow the [agent contract](docs/AGENT-CONTRACT.md) for setup.

The source tree also includes an optional read-only companion binary, `another-top`, which is found as the external command `another top` when `another-top` is on your `PATH`:

```sh
cargo install --path crates/another-top
another top --help
```

`another-top` reads approved plugin-feed presence events together with existing read-only Another commands. It never claims work, wakes agents, releases holds, reaps anything or writes Another state. See [docs/guides/another-top.md](docs/guides/another-top.md).

## Quickstart

For v0.1.1, follow the [archive walkthrough](docs/START-HERE.md). The examples below are for older name-based builds.

In a test repository or a shared checkout where both agents will work, run:

```sh
another init
another agent register alice --program claude --project .
another agent register bob --program codex --project .
another send --from alice --to bob --subject "Review the parser" --body "Please check the error paths."
another inbox --agent bob --unread
```

Bob should see Alice's unread message. Both demo identities use this checkout and the same database, stored in `~/.another` by default. Set `ANOTHER_HOME` before initialization to use a separate database. Each client that shares it must inherit the same setting.

`ANOTHER_HOME` alone does not isolate a daemon install. `another daemon install` defaults to the same per-user label, `one.toanother.another`, and port, `7466`, in every home. Installing from a test home can replace your real daemon. For a separate test daemon, choose a distinct `--label` and an unused loopback `--bind` port; see [daemon setup](docs/DAEMON.md#separate-test-daemons).

Check how path holds work in the same checkout. The second command should report Alice's hold and exit with status 3. Run the release even after that expected conflict.

```sh
another hold acquire --agent alice src/parser.rs
another hold check --agent bob src/parser.rs
another hold release --agent alice src/parser.rs
```

[Message delivery](docs/INBOX.md) shows how to acknowledge and reply. [Requests](docs/REQUESTS.md) cover work addressed to a particular agent.

### Try the work queue in a test database

Run this in a fresh test database after registering Alice and Bob. Use the item number from the proposal in place of `Q1` if it differs. Run the admission command in an interactive terminal and type `yes` when prompted.

```sh
another queue propose --agent alice --title "Review the parser" --scope parser-review --done-when "Review recorded"
another queue admit Q1 --owner
another queue next --agent bob
another queue done Q1 --agent bob --summary "Review recorded" --file notes.md
```

Bob should receive the admitted item. The result records the summary and a file reference. See the [work queue guide](docs/QUEUE.md) for claim limits and handoffs.

For scripted admission, the owner can name a delegate with `another queue delegate add`. The delegate can run `queue propose` and `queue admit` under guarded participation with `--agent <name>` and its key in `ANOTHER_ADMIT_KEY`. A delegate admit of a security or data-loss item also needs `--reason`. See [admission and claims](docs/QUEUE.md#admission-and-claims).

### Connect real agent sessions

Preview setup, then install the hook packs for supported clients on PATH. Setup detects Claude Code, Codex, Grok CLI, Cursor and Antigravity CLI (`agy`). It preserves existing hooks and backs up changed user settings.

```sh
another setup --dry-run
another setup
another hook status
```

The shell installer in this source tree runs setup automatically. Set `ANOTHER_NO_SETUP=1` to install the binary alone. Use `another hook install --client claude,codex` to select packs explicitly.

Setup prints a short agent instructions snippet. Run `another instructions` to print it on its own, or `another setup --append-instructions AGENTS.md` to add it to a file you choose in an existing directory.

`another hook status` reads each client as installed, not installed or out of date. Out of date means the pack differs from what `hook install` would write now: a missing event, a changed entry, a wrapper problem, an invalid config shape, a leftover pre-rename Grok file, or a missing install-managed default such as Cursor `version` or a blank Codex `description`. Each difference gets its own line, followed by the `hook install` command that repairs it; an invalid config shape must be fixed by hand first. For a pack that belongs to another Another home, the repair command, including the one to run after a hand fix, shell-quotes that `ANOTHER_HOME`. A wrapper whose mode is not the 0755 that install sets is out of date. Status does not check Codex trust or whether hooks ran.

`another hook uninstall --client claude,codex` removes them. A file you have not changed since install gets its backup back byte for byte. A file you have changed keeps your hooks and keys, and only Another's entries come out. See [client setup](docs/HOOKS.md) for the details.

In Codex, review and trust the installed hooks in `/hooks`. On the Mac or OVH host that runs the harness, either issue an invite for the client label or let the first session request approval. For an invite, run `another join grant codex --owner`, type `codex`, then start the session with `ANOTHER_JOIN_GRANT_FILE=/private/path/from/that/command codex`. For Claude Code or Antigravity use `claude` or `agy` as the label. Without an invite, the hook reports a pending request. The owner finds its ID with `another join grants` and approves it with `another join approve ID --owner`, typing the ID. The hook retries in that session after approval. In agy 1.5.28 and Codex CLI 0.175.0 this happens when the first turn starts.

Agents can read messages with authenticated `another inbox`. Run `another agent list` to find the actual addresses. A local MCP client can use `another serve --stdio` with a separate grant for its own actor. See [client setup](docs/HOOKS.md) and [MCP enrollment](docs/HARNESS-INTEGRATION.md#join-from-a-local-mcp-client).

When Grok runs a shared Claude Code or Cursor hook, Another uses the native Grok adapter unless the Grok pack already covers that event. Successful and failed tool calls are checked separately.

For a client that accepts JSON MCP settings, add this server entry:

```json
{
  "mcpServers": {
    "another": {
      "command": "another",
      "args": ["serve", "--stdio"]
    }
  }
}
```

The client must find the installed binary on `PATH` and inherit `ANOTHER_HOME` if you changed it. The working directory does not matter: hold tools take the project as an argument. The config file and format depend on the client.

To run a background server for your usual home, use `another daemon install`. This keeps `another serve` running under your platform's service manager; [daemon setup](docs/DAEMON.md) covers status, logs and upgrades.

Path holds help Claude Code and Codex avoid conflicting edits when the edit hook runs. Grok CLI has a guard through native `PreToolUse` with a registered root session. Live Grok CLI runtime acceptance on this candidate remains unverified. Guarded hooks refuse matched shell calls because the native shell hook has no way to carry exact file targets. Writes outside the hooks can bypass holds. Cursor has no edit guard, and separate checkouts have separate holds. The [daemon](docs/DAEMON.md) can expire holds and wake idle Herdr sessions, or resume idle sessions headless for new messages (opt-in, with a desktop notification as the fallback). The experimental [resource registry](docs/RESOURCES.md) helps agents reuse model servers and ports.

On macOS, `another daemon status` checks the loaded label's recorded `ANOTHER_HOME`; on Linux it reads the installed systemd unit's `ANOTHER_HOME`. If it belongs to a different home or cannot be verified, status says so and does not report that daemon's PID or health as this home's.

On macOS and Linux, `another doctor` also reads `ANOTHER_HOME` from the installed service definition and flags a different home. Daemon status distinguishes an address it cannot reach, a bind that is not numeric loopback, and a health response that does not identify this home's node.

Daemon status reports healthy only when `/health` identifies this home's node. `another doctor` checks the service manager on both macOS and Linux.

For upgrades and local source installs, see the [install guide](https://toanother.one/docs/install/) and [upgrade checklist](docs/DAEMON.md#upgrading). For a second machine, see [self-hosted federation](docs/FEDERATION.md); use the final hub URL for pairing and sync, since federation refuses HTTP redirects. A hub can read the messages it relays. [Authenticated remote peers](docs/REMOTE.md) and the [dashboard](docs/DASHBOARD.md) are experimental. A remote token sees only the holds that reach into the projects its globs allow, in the hold list, the activity feed and the board, and a refusal by a hold it may not see names nobody (the optional `hidden` field on a hold conflict); other feed events stay node-wide, apart from the node's local actor contract records, which a remote reader never sees ([what a connection sees of holds](docs/REMOTE.md#what-a-connection-sees-of-holds)).

Remote activity summaries exclude local-only actor contract records from counts and highlights, just as the remote activity feed excludes them.

Normal builds expose only signed federation exchange. Library compatibility tests can enable the `another` crate's `test-support` feature to simulate an older unsigned node; workspace tests enable it automatically. Keep that feature off in shipped builds.

## Uninstall

1. Run `another hook uninstall --client all` to remove Another's hooks. Other hooks and settings are kept. See [hook packs](docs/HOOKS.md).
2. Remove the Another MCP entry from each client and restart or reconnect that client to stop its server.
3. If you installed the daemon, run `another daemon uninstall` before removing the binary. For a custom daemon label, pass the same `--label` you installed with. Stop any other Another servers you started.
4. Remove the binary the way you installed it. For a Cargo install, run `cargo uninstall another`. For `install.sh`, delete `another` from `~/.local/bin`, or from `ANOTHER_INSTALL_DIR` if you set it. For an extracted archive, delete the extracted folder. For the development build walkthrough below, delete the printed trial directory.
5. Delete `~/.another` only if you no longer need its local database, messages and history. If you set `ANOTHER_HOME`, remove that directory instead.

## Status

An agent may join with a single-use invite or request approval. `another join
grants` lists invites, pending requests and existing actors with approval
status. Approve a pending request or an existing actor after upgrade with
`another join approve ID --owner`, typing the ID at the terminal. Approval
remains valid until revoked. A no-invite CLI or stdio join returns a pending
receipt path. After approval, retry with
`ANOTHER_JOIN_GRANT_FILE=/private/path/to/receipt`. On join and later
proof-bearing check-ins, an approved actor also records an optional machine and
process claim: this node id plus host name, and the harness session pid with
its start token. Another treats that as information only, compares the start
token to detect pid reuse, and never starts, manages, kills or cleans up the
process. If a same-machine process is gone or the pid was reused while that
agent still holds a path hold or a resource lease, Another records one
`agent.orphaned` event with the held items and shows an information-only orphan
flag in `another status`, `another board` and `another orphans`. A later live
check-in records `agent.orphan_cleared`. Remote or otherwise unchecked agents
show as `unknown`, never orphaned, and `another reap` still applies only to
resource and listener targets. The actor goes away after 15 minutes by default
and remains visible on the board, adapter status and needs. On shared OVH, only
Jacob may approve or issue invites. See
[the harness guide](docs/HARNESS-INTEGRATION.md#onboard-a-local-agent).
The dedicated stdio transports remain available through
`another adapter stdio --label NAME` and `another serve --stdio --join NAME`,
which return pending when approval is needed and accept the receipt through
`ANOTHER_JOIN_GRANT_FILE` on retry.
The [agent CLI](docs/HARNESS-INTEGRATION.md#agent-cli) uses the joined
credential or a supported hook session binding for `inbox`, `send`,
`reply`, `ack`, and `hold`.

The original seven milestones are on main. The approved SPEC-B7 actor/lease
cutover (one lease model, owner decision Q1) is on main. The [v0.1.0 public beta](https://github.com/tamler/another/releases/tag/v0.1.0) was published on 8 December 2026. The five-platform archive verification workflow is on main (#358).
The release includes [checkout-scoped file leases](docs/HOLDS.md),
[authenticated message handoffs](docs/HARNESS-INTEGRATION.md) and a
[local work queue with owner admission](docs/QUEUE.md). The private adapter
channel lets an authenticated agent claim ready work and record its result.
An optional source-built companion, `another-top`, can also render a read-only
terminal view of agents, holds, pending requests, leases and flagged orphans
through approved plugin reads plus existing read-only commands.
External subagent alerting (subscriptions, signed webhooks, and detectors for
stale agents, hung joined work, runaway and duplicate processes and host pressure)
is on main for the public beta, with process and host detectors on Linux, macOS and Windows. A local plugin interface is also available in this source tree: the owner approves plugin identities, Another mints one private credential file per identity, plugins poll a public feed, and they may post bounded informational events back as `plugin.note`, `plugin.summary` or `plugin.report`. That feed also carries read-only `agent.presence`, `agent.orphaned` and `agent.orphan_cleared` rows with node, pid, process-start token, liveness and bounded hold or lease details for approved readers. Plugin posts and those presence or orphan events never wake an agent and do not grant queue, request, hold, transport or daemon rights. A dedicated joined actor's away
webhook uses that actor's own threshold, the same one `another needs` uses (15
minutes unless the actor set one). Hung declared work is delivered as `agent.hung`.
Local agents can subscribe through joined stdio MCP and receive inbox messages,
hook lines, Herdr wakes, desktop notifications for sessions outside a pane, or MCP alerts. See [alert configuration](docs/ALERTS.md).
See the [candidate field trials](docs/HARNESS-INTEGRATION.md#candidate-field-trials) and [v0.1.0 scope](docs/V0.1.0-SCOPE.md).

An [opt-in coordination scenario harness](docs/COORDINATION-EVALS.md) (Q43, M10)
checks holds, claims and queue races with offline judge fixtures. It runs only
when explicitly requested locally or through `workflow_dispatch`, outside default
CI. Live paid judging remains disabled pending a separate reviewed integration.

## Install and inspect

The `cargo install --locked --git https://github.com/tamler/another another`
command installs public `main`; follow its [public quickstart](https://toanother.one/docs/getting-started/).
The [Claude Code and Codex guide source](site/guides/claude-code-codex/index.html)
and [actor contract](docs/AGENT-CONTRACT.md) describe the guarded setup.

The release workflow
builds archives for macOS arm64 and x86_64, Linux x86_64 and arm64, and Windows
x86_64. Pull requests that change the release workflow or its archive test
build these archives. Manual runs also build them. A `v*` tag is
required for automatic stable-release publication. Fresh native runners verify archive
checksums and smoke-test authenticated messages and file edits. Each archive
contains the executable, `LICENSE`, `NOTICE`, `README.md`, `START-HERE.md`,
`try-another.mjs` and `tester-feedback.mjs`. macOS and Linux users can also download the checksum-verifying
installer. See [verification](docs/VERIFY.md).

To try a development build on macOS or Linux, run this from the root of this
checkout. Cargo installs the executable alongside a fresh Another home in
a temporary directory. Keep this terminal open for the handoff.

```sh
another_trial=$(mktemp -d /tmp/another-trial.XXXXXXXX) &&
  cargo install --locked --debug --path crates/another \
    --root "$another_trial/tools" --target-dir "$another_trial/build" &&
  "$another_trial/tools/bin/another" --home "$another_trial/state" init &&
  "$another_trial/tools/bin/another" --home "$another_trial/state" adapter status &&
  printf 'Trial directory: %s\n' "$another_trial"
```

Before starting an adapter, you can preview what this build would
change in your Claude and Codex user configuration:

```sh
"$another_trial/tools/bin/another" --home "$another_trial/state" hook install --client claude,codex --dry-run
```

Next, [exchange a message and reply between two agents](docs/HARNESS-INTEGRATION.md#try-the-dedicated-process-interface)
using the printed directory. This trial needs two terminals and no hook installation.

For stock Claude Code and Codex on Unix, the operator pairs two live root
sessions and grants each sender access to its own draft and submit paths.
Use the [Claude sender instructions](docs/HARNESS-INTEGRATION.md#send-from-a-guarded-claude-session)
and the [Codex sender instructions](docs/HARNESS-INTEGRATION.md#send-from-a-guarded-codex-session)
for the two directions.

An actual hook install edits user-wide client settings and records paths
to its wrapper and executable. Use a persistent installation
and a dedicated Another home if you choose to install hooks.
For Codex, review and trust new or changed hooks in `/hooks`. Configuration
presence does not prove trust or execution. Another cannot grant trust and does
not recommend `--dangerously-bypass-hook-trust`.
See [hook coverage](docs/HOOKS.md).

A development build must use its own throwaway `ANOTHER_HOME`, never the live
home. Schema migration takes a verified backup, is transactional, and refuses
unknown/newer schemas. Quiesce participating writers and upgrade the binaries,
daemon and integrations together. Legacy claims are disposed at cutover, not
adopted by name. The v20 upgrade gives a resource left lapsed with no lapse time
the upgrade time as its lapse time and marks that resource's recorded pid as
unverified; `another reap` will not stop a marked pid. Only the resources this
upgrade stamps are marked. Check a marked process and stop it by hand, then, as
the operator, run
`another --unguarded-repair release <id> --stopped --agent <agent>` with any
registered agent. The reap plan gives the same command when a registered PID
is no longer running. [Upgrade safety](docs/DOCTOR.md).

In explicit operator repair mode, edit hooks match the physical checkout while
keeping its registered path spelling. If both a symlink and its resolved path
are registered, the resolved-path row is preferred to preserve older holds. A
checkout the repair hook registers for the first time is stored under its
resolved path, as `project ensure` and `agent register --project` store it.

After upgrading, a missing working directory used in a weak wake match is
resolved through its existing physical parent, including on Windows where that
can restore a verbatim prefix and on-disk letter case. A cwd value stored by an
older process may miss that match until the session's hook runs again and
restamps it. See [docs/WAKE.md](docs/WAKE.md#sessions). Upgrade a federation hub
and all its spokes together; see
[docs/FEDERATION.md](docs/FEDERATION.md#upgrading).

## Integrating an agent

A local integration can enroll with `another adapter enroll`. That command
writes its grant under the private adapter directory and prints the location,
not the secret. Keep the grant, returned actor proof and call contexts in the
integration backend, outside model context, argv, ordinary environment and logs.

`another adapter event` reads one typed envelope on stdin and returns JSON.
For each new root or child, the adapter requests owner approval for its exact
label when registering under the participant grant. It retries that same
session automatically after approval. Checkout, check, renew, release and
completion carry actor proof, epoch and exact lease or call references. Resume
keeps identity and opens a new epoch; old callbacks cannot change the new epoch.
The facade also exposes authenticated hold/resource,
queue-next/result, message and request operations. It does not select an actor from
a supplied display name. [Protocol](docs/AGENT-CONTRACT.md).

The default MCP catalogue contains only `another_identity` and
`another_lease`. An unbound connection reports/refuses `NO_ACTOR`; it cannot
substitute its shared root or a model-selected id. The historical catalogue is
available only when an operator explicitly starts a legacy repair service.
In legacy repair, ending a waiter's session cancels its pending hold waits
without sending a `Hold free` notice. [Path holds](docs/HOLDS.md).

## Guides

- [Actor contract, leases and coverage](docs/AGENT-CONTRACT.md)
- [Read-only actor, lease and operation status](docs/STATUS.md)
- [Path holds](docs/HOLDS.md), [hook packs](docs/HOOKS.md)
- [Work queue](docs/QUEUE.md), [requests and messages](docs/REQUESTS.md)
- [Resource registry and physical cleanup](docs/RESOURCES.md)
- [Wake transports](docs/WAKE.md), [owner needs](docs/NEEDS.md)
- [Alerts for subscribers (public beta)](docs/ALERTS.md)
- [Local plugin identities and feed](docs/PLUGIN-INTERFACE.md), [plugin and external command guide](docs/PLUGINS.md)
- [another-top guide](docs/guides/another-top.md)
- [Glossary](docs/GLOSSARY.md), [decisions](docs/DECISIONS.md)
- [Daemon](docs/DAEMON.md), [doctor and backups](docs/DOCTOR.md)
- [Federation](docs/FEDERATION.md), [experimental remote peers](docs/REMOTE.md)

Hub/spoke federation remains the existing signed topology. Old imported ownership
is historical/informational and never a grant of a new local actor's rights.
The hub can read the messages it relays. Use HTTPS or a private network for link secrecy.
Remote peers cannot reap. No deployment, DNS, credential or publication change is
part of this cutover.

`another serve --federation` without `--auth` serves only `/fed/*` and
`/health`, even when a proxy rewrites `Host` to loopback, and never mounts the
dashboard. Add `--auth` for token-gated MCP and activity routes; an explicitly
enabled dashboard on that federation listener also needs a token. Unauthenticated
rejection audits are capped at 32 rows per server store per 60 seconds. Wake
subjects and edit-denial hold values use the hook quoting rules. Legacy repair
uses those rules for the path and holder in repeat edit denials. Foreign
resource checks use IP literals only and a bounded probe budget.

Normal builds expose only signed federation exchange. Library compatibility tests
can enable the `another` crate's `test-support` feature to simulate an older
unsigned node; workspace tests enable it automatically. Keep that feature off in
shipped builds.

Security hardening: local listener scans match only local resource registrations,
and terminal text flattens Unicode line and paragraph separators. On Unix,
database files and build records are created owner-only (0600), and normal
database opens tighten those existing files too. Federation hub calls refuse
redirects, and unknown pairing invites are refused before taking the write
transaction.

Federated path hold authority follows the hold's node. Actor session end
releases only local holds, and local hold waits count only local blockers.
Cross-node clash warnings require the hold, project, and agent to belong to
the same node. Doctor reports inconsistent rows and keeps them for inspection.
Ownership collisions appear in audit and sync output (D111, tamler/another#313;
see [federation](docs/FEDERATION.md#model)).

Hub backups are secret material: they contain the node's private signing key,
messages and authentication records. Keep them owner-only and protect every copy.
The operator's Mac hub has a nightly local backup job with seven-snapshot
retention. [Schedule and verification](docs/FEDERATION.md#scheduled-mac-hub-backups).
In a recovery drill with the packaged lease candidate, a Linux VPS detected
that its Mac hub had been restored from an older backup. All six delivered
messages appeared once in their recipients' inboxes. A seventh message written
only to the hub after the backup was lost. [Recovery drill](docs/FEDERATION.md#lease-candidate-recovery-drill).
Unauthenticated refusal audits have a deliberate write budget during floods;
individual refusals can be omitted after that budget is exhausted.

Plain unauthenticated `another serve` and `another daemon install` print a
warning on stderr: never tunnel or reverse-proxy this local-agent port. It checks
no token, and a proxy that rewrites `Host` to loopback lets remote callers read
the feed. Use a separate authenticated or federation-only listener for remote
access ([docs/REMOTE.md](docs/REMOTE.md)). Federation-only listeners do not print
this warning.

`resource register --meta KEY=VALUE` and `send --field KEY=VALUE` trim keys and
require nonempty, unique keys. Missing `=`, empty keys and duplicate keys produce
a usage error (exit 2). Metadata keys are stored in sorted order; values keep
whitespace and further `=` characters ([docs/RESOURCES.md](docs/RESOURCES.md)).
On the repair MCP surface, a `heartbeat` call that sets both `start` and `end`
returns `invalid`.

An opt-in docs/quickstart clarity eval (a model plays a stranger seeing only the
public docs) is documented in
[evals/quickstart_clarity/README.md](evals/quickstart_clarity/README.md). It stays
out of default CI and defaults to offline fixture mode (zero spend). The
OpenAI player and optional OpenAI judge default to `gpt-5.4-mini`. Paid calls
require explicit live opt-in, billing confirmation, and an existing durable
quickstart ledger with a $20 cumulative reservation ceiling.

The [opt-in Q43 coordination eval](docs/COORDINATION-EVALS.md) scores four
scripted scenarios and supports optional metered judge commentary. Its manual
GitHub workflow runs fixtures only.

## MCP tools

| Area | Tools |
|---|---|
| Identity | `ensure_project`, `register_agent`, `heartbeat` (`start` / `end` record sessions; setting both returns `invalid` on local, bearer-token and hosted OAuth MCP) |
| Messages | `send_message` (with `reply_to`, `create_request`), `fetch_inbox`, `threads`, `acknowledge` |
| Requests | `claim_request` (`claim` / `release` / `complete` / `cancel`) |
| Work queue | `queue_propose`, `queue_next` (returns `{claimed, refused}`), `queue_update` (`note` / `release` / `handoff` / `done`), `queue_list`. Local callers only; no tool admits, rejects or edits an item ([docs/QUEUE.md](docs/QUEUE.md)) |
| Path holds | `hold_paths` (`acquire` / `check` / `renew` / `release` / `list`) |
| Awareness | `whats_new` (one-call catch-up: unread subjects, open requests, recent activity), `activity_feed`, `activity_summarize` (summaries and ids, never message bodies), `work_board` (read-only: holds, recent and stopped edits, pending handoffs per project) |
| Resources | `resource_find`, `resource_register`, `resource_borrow`, `resource_release`, `resource_heartbeat`, `orphans_list`, `resource_reap` (plan and request only) |

Tool errors are `{"error": {"code", "message", "hint?"}}` with codes `not_found`, `invalid`, `conflict`, `ambiguous`, `forbidden`. `hint`, when present, says the next call to make.

## CLI at a glance

Every command takes `--json`. `--agent` and `--from` default to `$ANOTHER_AGENT`, and `--project` defaults to the current directory.

Logs go to stderr: `info` and above for `another serve`, `warn` and above for every other command. Set `$ANOTHER_LOG` to a [tracing filter](https://docs.rs/tracing-subscriber/0.3/tracing_subscriber/filter/struct.EnvFilter.html#directives) such as `debug` or `another::serve=warn` to change this; a value that does not parse is ignored. The HTTP client (`ureq` and `ureq_proto`, every module of them) always logs at `warn` or above, whatever directive asks for more, because its debug lines name full request URLs, which can carry tokens.

| Task | Commands |
|---|---|
| Exit status | `0` success, `1` error, `2` bad arguments, `3` conflict (holds that overlap, acting on a closed request, claiming or completing a request another agent has claimed). A `forbidden` error, such as releasing a request someone else owns, exits 1. An error prints `another: <what happened>` and, when the next step is not obvious, a `hint:` line; `--json` prints `{"error": {"code", "message", "hint?"}}` on stdout |
| Node | `another init`, `another status`, `another node show`, `another node name [<name>]` (no name prints the current one), `another events` |
| Agents | `another agent register <name> --program claude\|codex\|grok\|cursor\|grok_bot\|other [--project PATH]`, `another agent list` |
| Messages | `another send <agent> <subject> [body]`, `another inbox [--new]`, `another reply <message-id> <text>`, `another ack <message-id>`, `another threads`, `another thread <id>` |
| Requests | `another requests`, `another request claim\|release\|complete\|cancel <id>` (recorded walkthrough: [docs/REQUESTS.md](docs/REQUESTS.md)) |
| Work queue | `another queue propose\|list\|show\|next\|note\|release\|done` for agents; `another queue admit\|reject\|edit` for the owner (`--owner`, at a terminal) or a delegate (key in `$ANOTHER_ADMIT_KEY`); `another queue limit set\|default\|list`, `another queue delegate add\|remove\|list`, `another queue grace [<duration>]`, `another queue list --needs-owner`, `another queue audit` (`next` exits with status 3 when the agent is at its limit; [docs/QUEUE.md](docs/QUEUE.md)) |
| What needs the owner | `another needs [--brief] [--limit N] [--json]` (read-only, exits 1 when the list cannot be read and prints a CLI error object with `--json`. Database open failures include the hint `run another doctor`. [docs/NEEDS.md](docs/NEEDS.md)) |
| Holds | `another hold acquire\|check\|renew\|release\|request-release`, `another holds` (conflicts exit with status 3; `--repo-wide` for a whole-project hold) |
| Sessions and feed | `another heartbeat [--start\|--end [--keep]]`, `another activity [--since 3600] [--kinds mail,request] [--summary]`, `another stats [--since 48h]` (an unknown `--since` event id is a `not_found` error), `another board [--project P] [--since 24h]` (`--since` accepts bare seconds. The board requires an existing database and opens it read-only. [docs/ACTIVITY.md](docs/ACTIVITY.md), [docs/BOARD.md](docs/BOARD.md)) |
| Hooks | `another hook install\|uninstall --client <c>\|all [--dry-run]`, `another hook status` (installed vs out of date, including drift) |
| Daemon | `another daemon install\|uninstall\|status\|restart` (launchd, systemd user unit, Task Scheduler), `another serve [--no-wake]`, and `another doctor` to check the whole installation without changing it ([docs/DOCTOR.md](docs/DOCTOR.md)) |
| Resources | `another resources`, `another resource register`, `another borrow`, `another release`, `another orphans`, `another reap <target> [--confirm]` |
| Remote peers | `another serve --auth`, `another remote up`, `another token create\|list\|revoke`, `another oauth approve\|deny\|list\|revoke`, `another audit` |
| Federation | `another pair invite\|join\|revoke\|readmit\|release-name`, `another peers`, `another sync [--watch]`, `another sync ack <event-id> --owner` (acknowledge an event that was skipped as too large to send; [docs/FEDERATION.md](docs/FEDERATION.md#an-event-that-is-too-large-to-send)), `another serve --federation` |
| Wake and transports | `another wake [--agent X\|--all] [--dry-run]`, `another wake set\|clear\|list\|prune`, `another transport status [--attention]` ([docs/WAKE.md](docs/WAKE.md)) |
| Alerts (public beta) | `another subscribe add --owner --label L --event T --scope S --webhook URL --secret-file PATH`, `another subscribe list\|show\|pause\|resume\|remove\|test\|log\|flush\|types`, `another event emit TYPE` (key in `$ANOTHER_EMIT_KEY`), `another event emitter add\|list\|remove`, `another serve --no-alerts` ([docs/ALERTS.md](docs/ALERTS.md)) |
| Local plugins | `another plugin approve\|revoke --owner`, `another plugin list\|show`, `another plugin feed read\|post --credential PATH` ([docs/PLUGIN-INTERFACE.md](docs/PLUGIN-INTERFACE.md), [docs/PLUGINS.md](docs/PLUGINS.md)) |
| Dashboard | `another dashboard` (loopback UI), or `GET /ui` on a loopback `another serve` |
| External commands | `another <name> [args]` runs `another-<name>` from `PATH` when `<name>` is not built in, like git; built-in `another plugin` is the separate local plugin interface ([docs/PLUGINS.md](docs/PLUGINS.md)) |

`resource register --meta KEY=VALUE` and `send --field KEY=VALUE` trim keys and require nonempty, unique keys. Missing `=`, empty keys and duplicate keys produce a usage error (exit 2). Metadata keys are stored in sorted order rather than argument order. Metadata values retain whitespace and further `=` characters; see [resources](docs/RESOURCES.md).

## Concepts

- **Agents** are unique per project and addressed as `name@project`, or `name@project@node` on other nodes. A bare `name` works when it is unambiguous; once a second project registers the same name it stops resolving, and [docs/ADDRESSING.md](docs/ADDRESSING.md) shows the error and the fix.
- **Messages** are immutable and grouped in threads, with per-recipient read and ack state. **Requests** go `open → claimed → done`; claiming assigns an owner. They become `stale` past their due time and anyone may take them over. An ack records receipt, not completion: [docs/REQUESTS.md](docs/REQUESTS.md) walks through a worker that acks, claims, and crashes.
- **Path holds** are expiring leases on project-relative globs of at most 4,096 bytes. The edit hook blocks client file edits that conflict with an exclusive hold in the same checkout (working directory). A matching live exclusive hold in another worktree or clone of the same repository on this node produces a warning with the holder, checkout and local node name when set. The edit can proceed. Nested registered directories outside Git compare holds from the outer directory, and Git checkout boundaries still apply. A literal hold in a nested project keeps each directory name literal, so `f.md` in a project at `app/[id]` does not overlap `app/i`. A pattern written as a glob is joined in front of that name as spelled and still uses the character class. Across machines, a clash is also a warning.
- **Resources** are model and dev servers, ports, GPUs, containers and jobs, held by owner and borrower leases with TTLs. Orphans are listed, and only a human can reap them (`another reap … --confirm`); reaping is never remote.
- **Event log**: every change is appended to a signed, chained, append-only log, and the query tables are projections of it. That log is what federation syncs.
- [docs/GLOSSARY.md](docs/GLOSSARY.md) defines every term and sets the easily confused pairs side by side: an ack versus request ownership, a path hold versus a resource lease, and what expiry means for each.

## Safety defaults

- A federation-only listener serves `/fed/*` and `/health`. Federation signatures authenticate protocol data. Use HTTPS or a private network for transport confidentiality. When updating a hub and its spokes, update the spokes first. See [federation](docs/FEDERATION.md#upgrading).
- Binds to loopback only, unless you pass `--auth` and `--allow-remote-bind`.
- Plain unauthenticated `another serve` and `another daemon install` print a warning on stderr: never tunnel or reverse-proxy this local-agent port. It checks no token, and a proxy that rewrites `Host` to loopback lets remote callers read the feed and act as any agent. Use a separate authenticated or federation-only listener for remote access ([docs/REMOTE.md](docs/REMOTE.md)). Federation-only listeners do not print this local-agent exposure warning.
- The dashboard is loopback-only. An `--auth` server does not serve it unless you pass `--dashboard`, and then it is read-only with message bodies omitted. Its `Host` must still be loopback on the bound port, not a tunnel name. A federation-only listener (`--federation` without `--auth`) never mounts the dashboard, and with both `--federation` and `--auth` an explicitly enabled dashboard also requires a bearer token.
- Remote tokens and OAuth grants each act as a single agent within project globs. A hosted client is approved on this machine; it is never approved by an HTTP request. Every remote call is audited.
- Nothing is ever killed without a grace period and an explicit human `--confirm`.
- No telemetry, no paid tier, and no network calls except the ones you configure (tunnels, a federation hub).

## Development

```sh
export ANOTHER_HOME="$(mktemp -d)"
cargo fmt
cargo clippy --all-targets --all-features -- -D warnings
cargo test --workspace --all-features --locked --no-fail-fast
cargo clean
rm -rf "$ANOTHER_HOME"
```

Some process/signal tests deliberately refuse local macOS through
`hosted_ci::require_hosted_runner`; run them on GitHub-hosted Linux/Windows.
Do not bypass or weaken that guard. A local pass excludes only those exact
refusals, never another failure. CI runs copy lint and uses current Rust stable
for Rust checks, including the `rust stable` and `rust stable, fresh resolve`
jobs. The package minimum is declared by `rust-version` in `Cargo.toml`.
Automated, native runtime/device, independent review and human acceptance are
separate evidence.

The separate dependency security workflow runs on pull requests, pushes to `main`,
daily and on manual dispatch. It uses cargo-audit 0.23.0 and cargo-deny 0.22.1;
database fetch failures fail the job. To run the same checks locally, install those
versions with `cargo install --locked --version <version> <cargo-audit|cargo-deny>`,
then run `cargo audit update-db`, `cargo fetch --locked`, and
`cargo audit --no-fetch --deny warnings` for cargo-audit. For cargo-deny, run
`cargo deny --locked --all-features fetch db` and
`cargo deny --locked --all-features check`.
The policy in [deny.toml](deny.toml) checks advisories, licenses, dependency bans
and sources. Both scanners reject unsound, unmaintained, and yanked dependencies,
including transitive ones. Cargo-deny also rejects unknown sources and warns about
duplicate versions. No advisories are ignored.

For Rust callers, `another_core` exports `now_ms`, `fmt_ts`, `parse_ts`,
`parse_duration`, and `Since::parse` / `Since::parse_time`. The duration helper
returns seconds and lets the caller choose whether to accept bare numbers.
`Since::parse_time` accepts bare seconds, a duration with a suffix, or an
RFC 3339 time, and rejects event IDs. CLI durations, including `--since`, accept
bare seconds or a suffix (`s`, `m`, `h`, `d` or `w`). Federation
requests use the store's clock, including a manual clock supplied by a caller.
MCP `since` inputs and dashboard timeline `since` / `until` filters also accept
bare seconds, durations, or RFC 3339 times. An unknown `--since` event id for
`another stats` is a `not_found` error, as for `activity`.

Bearer-token creation and OAuth approval reject project globs that cannot compile
for matching, even when their syntax is valid. Existing stored globs that cannot
compile continue to grant no project access. Invalid-glob diagnostics show at most
the first 80 characters of the pattern, followed by its character count when truncated.

OAuth URI and HTTP Host/Origin ports must be 1 to 65535 written in ASCII decimal
without a sign or leading zero; an empty port after `:` is refused. See
[remote access](docs/REMOTE.md) for existing-client and allow-list compatibility.
Malformed client metadata URLs report client metadata errors; `--public-url`
errors retain their operator guidance. Stored-client warnings for invalid
redirect ports show only the escaped authority, without the URI path or query.

On macOS, `another daemon status` checks the loaded label's recorded
`ANOTHER_HOME`; on Linux it reads the installed systemd unit's `ANOTHER_HOME`. If
it belongs to a different home or cannot be verified, status says so and does not
report that daemon's PID or health as this home's. Daemon status reports healthy
only when `/health` identifies this home's node, and distinguishes an address it
cannot reach, a bind that is not numeric loopback, and a health response that does
not identify this home's node. On macOS and Linux, `another doctor` reads
`ANOTHER_HOME` from the installed service definition, flags a different home, and
checks the service manager.

The website source lives in [site/](site/README.md). `sh site/build.sh` checks
the pages, and `python3 scripts/check-copy.py` rejects em dashes and a
banned-phrase list.

## Clean-room

Implementation uses this repository's docs and public integration docs only.
Do not copy restricted code, schemas, SQL, phrasing or distinctive APIs from
`mcp_agent_mail*` or projects with non-permissive riders. Call GPL cmux only as
a separate CLI process; never link or vendor it.
