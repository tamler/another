# Another

![Another: several agents, one project, one machine.](docs/assets/banner.png)

**Several agents, one project, one machine.**

[![ci](https://github.com/tamler/another/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/tamler/another/actions/workflows/ci.yml) [![license Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE) [![MSRV 1.88](https://img.shields.io/badge/MSRV-1.88-informational)](Cargo.toml) [macOS, Linux and experimental Windows downloads](https://github.com/tamler/another/releases)

Another is a local-first coordination service for coding agents. It records
individual actors, admitted file edits, work claims, mail and shared resources.
It does not launch agents, stop filesystem writes, or reap processes automatically.
Free and open source, always. Apache-2.0; Rust MSRV 1.88.

## Try the candidate

Each tester archive includes a guided exchange between two local test agents.
Extract it and run `node try-another.mjs` from the extracted folder (Node.js
18 or newer). The exercise uses temporary mailboxes and leaves existing
Claude Code and Codex settings alone. The guide also covers a handoff
between your own two clients and where to send feedback. In a downloaded
archive, open `START-HERE.md`. [Downloads](https://github.com/tamler/another/releases) · [Tester instructions](docs/START-HERE.md).

## Status

The original seven milestones are on main. The approved SPEC-B7 actor/lease
cutover (one lease model, owner decision Q1) is the current release candidate
for the v0.1.0 single-node queue release. The stable release is pending.
On 2 December, fresh Codex CLI and Claude Code sessions on macOS used the
guide at `774e77ae` to exchange a challenge and reply. Both found the same
admitted task. [Walkthrough results](docs/HARNESS-INTEGRATION.md#account-wide-hook-walkthrough).
The [five-platform archive checks](https://github.com/tamler/another/actions/runs/46697089737)
used the combined packaging and handoff commit `5fb47117`.

This portable-handoff branch includes `another adapter stdio --label NAME` for
harnesses that can dedicate a child process to each agent. Agents can exchange
messages, acknowledge a delivery and discover admitted work without a hook
pack. Reading a message leaves it unread until the recipient acknowledges it.
A host that launches several agents can also use the private event interface
to read each registered child's inbox on demand. The host retains each child's
proof and routes the newest unread message to that child. Older mail becomes
visible as newer messages are acknowledged.
[Integrate a host with its own backend](docs/HARNESS-INTEGRATION.md#private-integration-contract).
Real Claude Code and Codex sessions exchanged messages in both directions
through a temporary bridge. For stock clients on this candidate branch,
fresh Claude Code and Codex sessions both found the same admitted item
directly through `another serve --stdio --ready-work`. Neither client saw
the unadmitted proposal. Add `--ready-scope M6` when a client should see
ready work from only the `M6` queue scope, even if it asks for another scope.
This discovery route works in MCP-only sessions. The candidate's guarded
PreToolUse hook currently refuses the MCP call.
On Unix, a guarded Claude Code session can also discover admitted tasks
through its built-in Read tool. The operator enables one queue scope for
the Another home and gives Claude the printed marker path.
[Discover work in guarded Claude Code](docs/HARNESS-INTEGRATION.md#discover-work-in-guarded-claude-code).
Guarded Codex uses its own request file for discovery. Enable its native
inbox and add `--include-codex` when granting the queue scope. On macOS,
one stock Codex session read its inbox, found the admitted task twice and
read its inbox again. Both lookups showed one task from the granted scope.
[Discover work in guarded Codex](docs/HARNESS-INTEGRATION.md#discover-work-in-guarded-codex).
Native hook bookkeeping recognizes an explicit MCP error in either supported
response field, even when another field reports success.
Released work becomes visible to these clients once its one-hour skip expires,
provided it is still ready and unreserved.
[Connect Claude Code or Codex](docs/HARNESS-INTEGRATION.md#discover-admitted-work).
Trusted Codex hooks matched eight marker calls to their parent or child
callers in three runs. [Hook test results](docs/HARNESS-INTEGRATION.md#stock-mcp-clients).
In separate Claude Code and Codex trials, a trusted hook routed two
synthetic inbox reads to each of three callers. The parent saw the
children's bodies in their test reports. In a stock Claude Code trial
on macOS, a harness invoked the candidate hooks and delivered random test
messages to three real Another mailboxes. The parent and two children
each read their own message twice. All three deliveries stayed unread.
Use `another adapter inbox-marker`
for the marker path. An operator can also pair a guarded Claude sender with
one live local recipient on Unix. A stock Claude session submitted a draft
twice and the recipient received one message. A private plaintext draft
remains on disk. [Set up the opt-in outbox](docs/HARNESS-INTEGRATION.md#send-from-a-guarded-claude-session).
The Unix candidate also accepts a guarded Codex sender's single-file
patches through the paired outbox. On macOS, stock Codex 0.172.0 sent
to stock Claude Code 2.1.332. Both submit attempts returned one message ID,
and Claude read the matching body. In a separate stock Codex app-server
trial, the host declined a request to create an outbox draft and the file
remained absent. In the stock Codex terminal, an operator approved the
draft edit. Its bytes matched and the recipient's inbox stayed empty.
The Unix candidate adds a home-wide
Codex inbox opt-in. New sessions and children receive individual request
paths. In a separate operator-paired trial, stock Claude replied and the
original stock Codex session read that exact reply. In the child trial,
the parent reported a pre-tool denial for `spawn_agent`. Neither child
registered, so private inbox delivery to stock Codex children remains unverified.
[Enable native Codex receiving](docs/HARNESS-INTEGRATION.md#receive-in-a-guarded-codex-session).
[Codex sending instructions](docs/HARNESS-INTEGRATION.md#send-from-a-guarded-codex-session).
[Inbox acceptance criteria and field results](docs/HARNESS-INTEGRATION.md#explicit-native-inbox-reads).
The four adapter process tests passed on macOS and on the Linux VPS at
`7e7c6da7`; the macOS local-safe suite passed 1,050 tests on that revision.
Hosts choose how many adapters to keep live. See [connecting a harness](docs/HARNESS-INTEGRATION.md)
and [sizing its worker pool](docs/HARNESS-INTEGRATION.md#sizing-a-worker-pool).

Fresh native runners tested all five archives for the packaging candidate
and the combined lease and packaging candidate. [Packaging run at 3347caab](https://github.com/tamler/another/actions/runs/46678052266).
[Combined run at 831b60d9](https://github.com/tamler/another/actions/runs/46678091852).

The installed name-based Herdr integration also refused a wake while Claude
Code waited for workspace trust. The message stayed unread and the prompt
stayed open. [Field check](docs/WAKE.md#installed-build-field-check).

The installed tmux transport on macOS and Linux reported delivery with
unknown start status when it could see only the pane. With a receiver that
reported idle after delivery, `another needs` showed one stuck session.
[tmux field results](docs/WAKE.md#tmux-command-transport-field-check).

Admitted pre-tag work on main: the Q31 security fixes (M9, tamler/another#281),
the FLE-23 consolidations M-A time helpers (#287), M-B crypto helpers with
constant-time digest compare (#283), M-C git-root/path/`shell_word` helpers
(#284) and M-E forged-event test helpers (#282). Hosted Windows CI runs the
workspace tests, including CLI thread exit-status checks, and the fresh-install,
hook-pack and daemon dry-run checks. The forced small-stack test uses Unix
`ulimit`; Windows exercises the CLI with its native main-thread stack. Install
upgrades from the pre-Windows schema-v8 build are checked on Linux and macOS.
See [the v0.1.0 scope](docs/V0.1.0-SCOPE.md).

Temporary rights use **one 120-second default TTL**, with a requested checkout
duration clamped to **30 seconds through 24 hours**. Every checkout stores and
returns its duration. Expiry is effective immediately, without a sweep.
Successful completion renews only the exact admitted file generations; activity
on another file, a prompt, presence or process liveness cannot renew them.
Observed authenticated session end releases its dependent scope tree immediately.
There is no dormant countdown or keep-resource exception.

Names, `ANOTHER_AGENT` and `--agent` are selectors, never actor authority.
Name-only mutation is refused with `NO_ACTOR` by the CLI, the MCP server and the
core library itself; only the explicit repair handle described below accepts a
plain name. Private integrations use the versioned `another.agent/1` channel
through `another adapter event`. The actor proof is a typed value inside Another,
never text in a name field, so events, errors, logs and federation sync cannot
carry it. File targets are exact absolute paths; `another adapter event` makes a
relative one absolute from the folder it runs in.
File, resource, queue and request compatibility rows are projections of common
leases, with authenticated scope cleanup. Results, messages and history survive.

The reference hook adapter persists private grants and actor records, admits
structured exact-target edits, correlates completion and releases observed
sessions. Routine hooks emit only conflict notices and the short idle reminder.
Opaque shell tools are refused until a tested exact-target/private call route
exists. A native callback cannot infer a resumed epoch from a public session id:
retained private proof supports explicit resume; callbacks without current epoch
carriage refuse instead of adopting it. These are stated coverage limits, not
claims of full native runtime or human acceptance.

On 30 Nov 2026, Claude Code 2.1.332 completed a read/write smoke in a temporary
Git project: a model copied a random marker, and hook records showed actor
registration, checkout, renewal, edit completion, release and session close.
This verifies that specific Claude runtime path. Mail, requests and ready-work
discovery were not part of the smoke, and it does not establish Codex, Grok or
Cursor runtime coverage.

The first release requires fresh Claude Code and Codex sessions to hand off
work in both directions and discover admitted work using the published setup.
This remains open. Other harnesses can currently integrate through the private
actor protocol. Its [operation and retry rules](docs/AGENT-CONTRACT.md) explain
how to handle a lost reply after a message or claim may already have committed.

Cursor remains installed and **unguarded**. Its live
`2026.11.22-e9042b2` mapping is recorded; shell/CLI mutations remain
`NO_ACTOR` until tested private carriage exists. Herdr/Pi private per-agent
callback integration and stronger native shell coverage still need their actual
runtime evidence. See [the contract and coverage](docs/AGENT-CONTRACT.md).

Legacy records and experimental clients have an explicit operator repair mode:
`--unguarded-repair`. It explicitly leaves guarded participation and
cannot act as a minted actor by name. Actors never treat repair holds as
conflicts, and repair holds do not see actor file leases from edit admission, so
repair is not a mode to run alongside participating actors. Installed hooks never select it and no error falls back to
it. Old repair fixtures are not B7 conformance evidence.
Historical queue grace controls affect repair records only; participating claims
always use the common lease policy.

## Install and inspect

The `cargo install --locked --git https://github.com/tamler/another another`
command installs public `main`; follow its [public quickstart](https://toanother.one/docs/getting-started/).
This checkout is the SPEC-B7 candidate. Its separate runtime and acceptance
notes are in the [candidate guide source](site/guides/claude-code-codex/index.html)
and [candidate actor contract](docs/AGENT-CONTRACT.md).

The public quickstart builds from GitHub source. The release workflow
builds archives for macOS arm64 and x86_64, Linux x86_64 and arm64, and Windows
x86_64. Pull requests that change the release workflow or its archive test
build these archives. Manual runs also build them. A `v*` tag is
required for the automatic stable-release publication. Tester prereleases
use the verified archives from a candidate CI run. Fresh native runners verify archive
checksums and smoke-test authenticated mail and file edits. Each archive
contains the executable, `LICENSE`, `NOTICE`, `README.md`, `START-HERE.md`,
`tester-feedback.mjs` and `try-another.mjs`. After the first
release, macOS and Linux users can also download the checksum-verifying
installer. See [verification](docs/VERIFY.md).

To try the candidate on macOS or Linux, run this from the root of this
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

Before starting an adapter, you can preview what the candidate would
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
to its wrapper and executable. Use a persistent candidate installation
and a dedicated Another home if you choose to install hooks.
For Codex, review and trust new or changed hooks in `/hooks`. Configuration
presence does not prove trust or execution. Another cannot grant trust and does
not recommend `--dangerously-bypass-hook-trust`.
See [hook coverage](docs/HOOKS.md).

A development build must use its own throwaway `ANOTHER_HOME`, never the live
home. Schema migration takes a verified backup, is transactional, and refuses
unknown/newer schemas. Quiesce participating writers and upgrade the binaries,
daemon and integrations together. Legacy claims are disposed at cutover, not
adopted by name. [Upgrade safety](docs/DOCTOR.md).

In explicit operator repair mode, edit hooks match the physical checkout while
keeping its registered path spelling. If both a symlink and its resolved path
are registered, the resolved-path row is preferred to preserve older holds.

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
Register a root/child under the participant grant before admission. Checkout,
check, renew, release and completion carry actor proof, epoch and exact lease or
call references. Resume keeps identity and opens a new epoch; old callbacks cannot
change the new epoch. The facade also exposes authenticated hold/resource,
queue-next/result, mail and request operations. It does not select an actor from
a supplied display name. [Protocol](docs/AGENT-CONTRACT.md).

The default MCP catalogue contains only `another_identity` and
`another_lease`. An unbound connection reports/refuses `NO_ACTOR`; it cannot
substitute its shared root or a model-selected id. The historical catalogue is
available only when an operator explicitly starts a legacy repair service.

## Guides

- [Actor contract, leases and coverage](docs/AGENT-CONTRACT.md)
- [Read-only actor, lease and operation status](docs/STATUS.md)
- [Path holds](docs/HOLDS.md), [hook packs](docs/HOOKS.md)
- [Work queue](docs/QUEUE.md), [requests and mail](docs/REQUESTS.md)
- [Resource registry and physical cleanup](docs/RESOURCES.md)
- [Wake transports](docs/WAKE.md), [owner needs](docs/NEEDS.md)
- [Glossary](docs/GLOSSARY.md), [decisions](docs/DECISIONS.md)
- [Daemon](docs/DAEMON.md), [doctor and backups](docs/DOCTOR.md)
- [Federation](docs/FEDERATION.md), [experimental remote peers](docs/REMOTE.md)

Hub/spoke federation remains the existing signed topology. Old imported ownership
is historical/informational and never a grant of a new local actor's rights.
The hub can read relayed mail; use HTTPS or a private network for link secrecy.
Remote peers cannot reap. No deployment, DNS, credential or publication change is
part of this cutover.

`another serve --federation` without `--auth` serves only `/fed/*` and
`/health`, even when a proxy rewrites `Host` to loopback, and never mounts the
dashboard. Add `--auth` for token-gated MCP and activity routes; an explicitly
enabled dashboard on that federation listener also needs a token. Unauthenticated
rejection audits are capped at 32 rows per server store per 60 seconds. Wake
subjects and edit-denial hold values use the hook quoting rules. Foreign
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

Federated path hold authority follows the hold's node. Foreign ownership rows
are inert on this node, and ownership collisions appear in audit and sync output
(D111, tamler/another#313; see [federation](docs/FEDERATION.md#model)).

Hub backups are secret material: they contain the node's private signing key,
mail and authentication records. Keep them owner-only and protect every copy.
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
out of default CI, defaults to offline fixture mode (zero spend), and requires
explicit live opt-in, an existing durable spend ledger, per-call/run caps and
billing-confirmation flags before making paid API calls.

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
refusals, never another failure. CI also checks MSRV 1.88 and copy lint.
Automated, native runtime/device, independent review and human acceptance are
separate evidence.

For Rust callers, `another_core` exports `now_ms`, `fmt_ts`, `parse_ts` and
`parse_duration`. The duration helper returns seconds and lets the caller choose
whether to accept bare numbers. CLI durations, including `--since`, accept bare
seconds or a suffix (`s`, `m`, `h`, `d` or `w`). Federation
requests use the store's clock, including a manual clock supplied by a caller.
MCP `since` inputs also accept bare seconds. An unknown `--since` event id for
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
