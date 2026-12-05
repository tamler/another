# Roadmap

Updated 2 Dec 2026. This page tracks current work against the approved v0.1.0 plan and the owner's 30 Nov handoff acceptance clarification. [VISION.md](VISION.md) says what Another is for and lists its non-goals. [V0.1.0-SCOPE.md](V0.1.0-SCOPE.md) records what v0.1.0 must have, may have, freezes and cuts, and the 1 Dec 2026 tag date. It remains the source of truth for that scope. Decisions are in [DECISIONS.md](DECISIONS.md).

## What Another is

Another coordinates coding agents on a local machine. On main, agents can exchange mail and coordinate edits by name. The SPEC-B7 candidate in PR #296 adds authenticated actors for edits, work claims, mail and shared resources. Its default MCP tools cover identity and leases. Ordinary two-way handoff between Claude Code and Codex, discovery of ready work, and a documented route for other harnesses remain v0.1.0 acceptance requirements.

It is not an inbox or a mail tool for people. A self-hosted hub can connect a few machines one person owns. What Another will not do is listed under Non-goals in [VISION.md](VISION.md).

## Current state

This is what is on `main` today. Where a done condition from the 17 Nov plan is still open, it says so. The SPEC-B7 lease and actor-admission changes under PR #296 are a separate candidate, not part of this `main` inventory. The portable handoff results below name the build and clients tested.

- **Queue with admission and atomic `next`** (scope M1, M2). Proposed, ready, claimed and done; only the owner or a delegate admits; `next` hands one item to one agent and refuses an agent at its limit; results, handoffs and claim release are events. See [QUEUE.md](QUEUE.md). Not yet done: the three-day fleet run from this queue, and release of a claim on the transport's confirmed-gone signal (only Claude Code claims are bound to a session today).
- **Upgrade safety** (M3, #260 and #261). A checked backup before any migration, unknown schemas refused, development builds kept to their own homes, and `another doctor` reports a build and database mismatch.
- **Path holds scoped to a checkout** (M4, D92). Main's supported edit hooks enforce holds for Claude Code and Codex, subject to the limits in [HOOKS.md](HOOKS.md). Several admitted hold fixes are still open pull requests (see below).
- **Herdr transport adapter and command transports** (M5, D90, D93, D95). The installed build observed Codex start after a Herdr wake and refused a wake while Claude Code waited for workspace trust. On macOS and Linux, an installed command transport delivered a line through tmux to a controlled receiver. When the receiver stayed idle, Another recorded a failed wake and showed the stuck session. A delivered wake that leaves a stock Herdr agent idle remains unverified. The confirmed-gone signal ships switched off. [Field checks](WAKE.md#installed-build-field-check).
- **Hook packs** (M6, D96, D97). Claude Code and Codex see new messages and queue lines at session start and at a prompt, with no transport needed. The Grok pack exists (N1).
- **`another needs`** (M7, D94). One read-only list of what waits on the owner, and the read-only scan in `another doctor` for lapsed resources and unregistered listeners.
- **Daemon on macOS and Linux** (M8, D71). Wake and expiry run in the background.
- **Federation as it exists** (M9). Signed event logs, pairing, and hub and spoke sync of messages, holds and activity. The Q26 to Q31 fixes landed: pairing proves key possession (D101), the hub signs its invites and answers (D103), peer hold patterns are bounded (D102), oversized events are skipped loudly, and the Q31 pre-tag P2 security findings are closed (#281). Cross-node holds are still warnings only (D26), and queue claims are local to one node.
- **FLE-23 consolidations M-A, M-B, M-C and M-E** (#287, #283, #284, #282). Shared time helpers, shared crypto helpers with constant-time digest compare, shared path and git-root helpers, and test-support helpers for forged events. #294 completed M-A's bare-seconds follow-through.
- **Docs alignment** (#285, #289). The README, guides, CLI help and site describe background messaging for agents. #289 includes the #288 audit.
- **Security fixes on main.** #290 closed P3 findings that needed no wire change. #307 added a warning for an unauthenticated loopback listener. #308 binds signed sync requests to one hub and rejects replays. #309 summarizes unauthenticated audit refusals omitted by the write budget. #310 records the canonical binary path for hooks. #313 implemented federated hold ownership and collision reporting (D111).
- **FLE-23 follow-through.** M-K part 1, M-Y, M-W, M-N, M-Z, M-O, M-AD and M-P have merged (#295, #291, #298, #299, #300, #303, #302 and #306). The daemon status and doctor follow-through (M8 F2, #297) has also merged.

**Separate SPEC-B7 lease candidate (PR #296; not on `main`).** The candidate replaces name-based participating edit admission with private actor proof and exact file targets; conflicts and unavailable actor state deny the edit. Its routine hooks emit conflict notices and an idle reminder, not mail or queue digests, and participating message-driven wake reservations refuse. A Claude Code 2.1.332 smoke verified one candidate read/write path on 30 Nov; this is not evidence for `main`, Codex runtime, mail or queue coverage. The candidate also carries the owner-added M6 acceptance requirement: ordinary bidirectional Claude Code ↔ Codex handoff and ready-work discovery without a user-authored private adapter, with a documented harness-independent interface and explicit capabilities for harnesses without hooks. The root-session field check passed on the portable candidate. Owner release acceptance remains open.

**Portable handoff candidate ([draft PR #328](https://github.com/tamler/another/pull/328)).** Stock Codex sent a message to stock Claude Code on macOS. Retrying returned the same ID, and Claude reported the matching body. In a separate operator-paired trial on 1 December, Codex sent a fresh challenge, Claude replied and the original Codex session read the reply. On 2 December both fresh root sessions found the same admitted M6 item and completed a two-way handoff with the published user-level hooks at `774e77ae`. Automated tests cover individual request paths for a parent and two children after a Unix home-wide opt-in. In the stock child trial, the parent reported a guarded pre-tool refusal for its spawn call. Neither child registered. Inbox delivery to stock Codex children remains open. [Setup and field evidence](HARNESS-INTEGRATION.md#stock-mcp-clients).

Custom hosts can now use private, on-demand inbox calls for individually
registered agents. On macOS, a parent and two children each received their
own message twice, acknowledged it, and lost access when the parent closed.
[Private host setup and field results](HARNESS-INTEGRATION.md#private-integration-contract).

In the portable handoff candidate, operators can restrict a client's read-only
MCP catalog to one queue scope with `serve --stdio --ready-work --ready-scope SCOPE`.
On 1 December, stock Claude Code and Codex each
retrieved the allowed title and received an error when requesting another scope.
In a separate guarded session, stock Claude read the allowed task twice, received
no title after revocation and read a different task after the operator changed scopes.
In a guarded stock Codex session on macOS, two native request-file edits
returned only the allowed task. Inbox reads succeeded before and after
those lookups.

The [29 November Mac and VPS field check](FEDERATION.md#mac-and-linux-vps-field-check) verified message delivery in both directions on installed builds. In a separate two-node restore that day, the spoke detected the rollback and replayed its message. On 1 December the [packaged lease candidate](FEDERATION.md#lease-candidate-recovery-drill) also recovered across those two machines. The Linux spoke detected the restored Mac hub and replayed its events. All six delivered messages appeared once in their recipients' inboxes. A seventh, unsynced hub message was lost. The production Mac hub now has a nightly local backup. Its first calendar-triggered snapshot passed an offline restore check. [Schedule and verification](FEDERATION.md#scheduled-mac-hub-backups).

On 29 November, the Apple Silicon archive from the [PR #293 packaging run](https://github.com/tamler/another/actions/runs/45997392693) (PR head `d4eaab69`) matched its accompanying SHA-256 checksum. Its binary initialized an isolated home on a Mac, registered two agents and delivered a message. A conflicting hold check exited 3 while the path was held and exited 0 after release. The Linux x86_64 archive from the same run also matched its SHA-256 checksum on the VPS. Its binary initialized a separate test home, registered two agents, delivered one message, and enforced the hold conflict and release. A queue proposal was admitted through the owner prompt, then `next` claimed it for Bob. A second `next` was refused at Bob's one-item limit. Both checks exercised development archives on existing machines.

A later [PR #293 native-runner packaging check](https://github.com/tamler/another/actions/runs/46283285650) used fresh Apple Silicon, Linux x86_64 and Windows x86_64 GitHub runners. Each consumed a checksummed archive for commit `a6e9e41a`, then exercised the binary's send/receive and hold paths.

The combined packaging and lease check at `e457e442` built five archives and exercised three on fresh runners. Those runners verified delivery between private actors and file ownership before and after release. [Combined run at e457e442](https://github.com/tamler/another/actions/runs/46289299963).

On 1 December, fresh native runners exercised all five archives for each candidate. Coverage included both macOS architectures, both Linux architectures and Windows x86_64. The [combined handoff and packaging run at 5fb47117](https://github.com/tamler/another/actions/runs/46697089737) subsequently exercised all five archives. The 2 December root-session walkthrough used guide build `774e77ae`. [Packaging run at 3347caab](https://github.com/tamler/another/actions/runs/46678052266). [Combined run at 831b60d9](https://github.com/tamler/another/actions/runs/46678091852).

No release has been tagged and no prebuilt binary is published yet.

## Near term: the foundation

These are in progress or next. They land on `main` as part of getting to the first tag. The scope page still governs what the tag requires.

- **External subagent alerting, public beta** (M12; added by the owner on 4 Dec 2026). Agents, harnesses and outside bots subscribe to lane, agent, queue and pull request events and are told by a signed webhook instead of polling. The first pull request has subscriptions, emitted facts, the signed webhook, the durable outbox, and doctor and needs rows. The second adds four detectors on the same path: stale joined agents, runaway processes, duplicate runs in one directory, and host pressure, with the migration note for retiring the interim watcher. The process and host detectors read Linux, macOS and Windows (gap-audit L9, owner decision 5 Dec 2026). Built-in lane receipt and pull request sources, native channels (inbox, hook line, wake) and MCP tools follow. [ALERTS.md](ALERTS.md).

- **Prebuilt binaries** (D105, M10). In progress. People install a binary instead of building from source. Publishing a tag or a GitHub Release is the owner's call. The 17 Nov scope named macOS and Linux archives; Windows x86_64 prebuilds are added by the D32 amendment in PR #293, approved by the project owner on 27 Nov 2026 at 4:30 PM Manila.
- **Universal local agent join** (M11, Q54 and Q56). Required for the first tag. An agent without hooks joins through the CLI or local stdio MCP, exchanges local mail and can post a status line. Authenticated calls and explicit heartbeat refresh presence. An away actor stays visible in the board, adapter status and `another needs`. Away and hung alerts use the [outbound alerting path in #337](https://github.com/tamler/another/pull/337).
- **Remaining security fixes** (D106). Open work includes pinned dependency audit checks (#292), remote hold confinement (#314) and shared federation HTTP policy (#318). Issue #134 remains open.
- **Duplication cleanup (FLE-23).** The [27 Nov admissions table](V0.1.0-SCOPE.md#admitted-27-nov-2026-by-the-pm-delegate-fle-23-follow-through) records completed items and the conditions for work still open, including any schema, wire or hook contract changes.
- **One lease model before the first tag** (D109, SPEC-B7). Holds, resource leases and queue claims share one record, one renewal rule and one session-end rule. This lands before the first tag.
- **Hold and hook fixes revived from open pull requests.** Each was admitted and needs a rebase and review:
  - #165: MCP resolves a local caller's project paths the same way the CLI does.
  - #179: nested projects outside git see each other's holds.
  - #163: `another hook status` reports drift from what `install` would write.
  - #149: when a waiting agent's session ends, its waits end too.
  - #171: live checks of the Claude Code, Codex and Grok hooks, with recorded results.

## Bigger bets, after the foundation

None of these is started on `main`. Each needs a spec and the owner's admission first. The cross-node queue is v0.2.0 work; its implementation starts only after the v0.1.0 tag, as the scope page already says.

- **Cross-node queue and shared holds decided by the hub.** Each item and each held path has a home node. Local work is decided locally and shared work by the hub, so a cut-off spoke keeps working on what it has and never guesses. This replaces D24 and D26 as D85 records. The hub-decided lease timing in closed #70 is design input.
- **Opt-in Cursor edit guard** (#147, scope N3). Cursor gets the same hold check as Claude Code and Codex, behind a flag, failing open.
- **Opt-in pre-commit hold guard that refuses** (scope N4). A commit that touches a path someone else holds is refused. The advisory version in closed #159 is design input.
- **Queue view and "hub unreachable" banner on the dashboard** (scope N5).
- **Rex adapter** (scope N2), once the owner has beta access.

## Changes to this page

The ranked draft that was here before 17 Nov, and the table that mapped it to the v0.1.0 scope, are in this file's git history.
