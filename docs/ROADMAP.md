# Roadmap

Updated 8 Dec 2026. [VISION.md](VISION.md) describes the project. [V0.1.0-SCOPE.md](V0.1.0-SCOPE.md) records the approved release scope and acceptance conditions. [DECISIONS.md](DECISIONS.md) records the decisions behind it.

## What Another is

Another provides background messaging for coding agents sharing a project on one or more machines. SPEC-B7 (designed in #296 and merged in #329) puts participating file edits, queue claims and shared resources under the authenticated actor lease contract. The portable handoff and archive work landed in #329. The default guarded MCP catalog covers identity and leases. Local agents can opt into a dedicated joined stdio MCP connection.

It is not an inbox or a mail tool for people. A self-hosted hub can connect a few machines one person owns. What Another will not do is listed under Non-goals in [VISION.md](VISION.md).

## Current state

The inventory below describes main. The field trials name the builds tested.

- **Queue with admission and atomic `next`** (M1, M2). Admission records who approved an item and when. `next` hands one ready item to one agent and enforces the owner's claim limit. Participating claims end on authenticated session close or lease expiry. Results and handoffs remain in the event log. [Queue guide](QUEUE.md).
- **Upgrade safety** (M3, #260 and #261). A checked backup before any migration, unknown schemas refused, development builds kept to their own homes, and `another doctor` reports a build and database mismatch.
- **Path holds scoped to a checkout** (M4, D92). Supported native hooks admit exact edit targets with private actor proof and deny conflicts or unavailable state. Q57 preserves literal bracketed directories in nested checkouts (#356). #351 stabilizes the separate slow-glob sync regression test. [Hold guide](HOLDS.md).
- **Herdr transport adapter and command transports** (M5, D90, D93, D95). The installed build observed Codex start after a Herdr wake and refused a wake while Claude Code waited for workspace trust. On macOS and Linux, an installed command transport delivered a line through tmux to a controlled receiver. When the receiver stayed idle, Another recorded a failed wake and showed the stuck session. The 8 December field check recorded a delivered wake to stock Codex in Herdr as `not_started` and showed the idle session as `stuck`. A fresh control started. The confirmed-gone signal ships switched off. [Field checks](WAKE.md#installed-build-field-check).
- **Native hooks and harness handoff** (M6, #329). Guarded Claude Code and Codex hooks bind private actors, enforce edits and can show subscribed alert lines. The harness guide covers bidirectional mail, ready-work discovery and no-hook options. [Harness integration](HARNESS-INTEGRATION.md).
- **`another needs`** (M7, D94). One read-only list of what waits on the owner, and the read-only scan in `another doctor` for lapsed resources and unregistered listeners.
- **Daemon on macOS and Linux** (M8, D71). Wake and expiry run in the background.
- **Federation as it exists** (M9). Signed event logs, pairing, and hub and spoke sync of messages, holds and activity. The Q26 to Q31 fixes landed: pairing proves key possession (D101), the hub signs its invites and answers (D103), peer hold patterns are bounded (D102), oversized events are skipped loudly, and the Q31 pre-tag P2 security findings are closed (#281). Cross-node holds are still warnings only (D26), and queue claims are local to one node.
- **FLE-23 consolidations M-A, M-B, M-C and M-E** (#287, #283, #284, #282). Shared time helpers, shared crypto helpers with constant-time digest compare, shared path and git-root helpers, and test-support helpers for forged events. #294 completed M-A's bare-seconds follow-through.
- **Docs alignment** (#285, #289). The README, guides, CLI help and site describe background messaging for agents. #289 includes the #288 audit.
- **Security fixes on main.** #290 closed P3 findings that needed no wire change. #307 added a warning for an unauthenticated loopback listener. #308 binds signed sync requests to one hub and rejects replays. #309 summarizes unauthenticated audit refusals omitted by the write budget. #310 records the canonical binary path for hooks. #313 implemented federated hold ownership and collision reporting (D111).
- **FLE-23 follow-through.** M-K part 1, M-Y, M-W, M-N, M-Z, M-O, M-AD and M-P have merged (#295, #291, #298, #299, #300, #303, #302 and #306). The daemon status and doctor follow-through (M8 F2, #297) has also merged.

**30 November Claude Code field trial.** Claude Code 2.1.332 exercised one guarded read/write path on the SPEC-B7 candidate. [Hook field evidence](HOOKS.md).

**1 and 2 December portable handoff trials ([draft PR #328](https://github.com/tamler/another/pull/328)).** Stock Codex sent a message to stock Claude Code on macOS. Retrying returned the same ID, and Claude reported the matching body. In an operator-paired trial on 1 December, Codex sent a fresh challenge, Claude replied and Codex read the reply. On 2 December fresh root sessions found the same admitted M6 item and completed a two-way handoff with the published user-level hooks at `774e77ae`. Automated tests covered private inbox paths for a parent and two children. The stock child trial stopped at a guarded spawn refusal before either child registered. [Setup and field evidence](HARNESS-INTEGRATION.md#stock-mcp-clients).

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

The [v0.1.0 public beta](https://github.com/tamler/another/releases/tag/v0.1.0) was published on 8 December 2026.

## Public beta features on main

- **Local agent join (M11, Q54 and Q56).** A local agent can join through the CLI or stdio MCP without hooks or a transport. Authenticated calls refresh presence. Away actors stay listed until they leave or the owner removes them. Explicit work and progress signals drive hung detection. #353 delivers joined away and hung transitions through subscriptions. [Joined actor attention](NEEDS.md#joined-actors).
- **External subagent alerting (M12).** #337 added scoped subscriptions, signed webhooks and a durable outbox. #345 added detectors. #352 extended process and host detection to macOS and Windows alongside Linux. #354 and #355 added native inbox, hook and Herdr wake delivery and scoped joined stdio MCP subscriptions and reads. Lane and pull request facts can be supplied by an authorized emitter. [Alert setup and beta limits](ALERTS.md).

## Release evidence

- **L2 (M10).** All five builds and native archive-consumption jobs passed in the candidate run at `a4e54fcf`. The verification workflow merged in #358 as `e770839a`. [Candidate archive run](https://github.com/tamler/another/actions/runs/47539692945).
- **L3 (M10).** The declared Rust minimum is 1.89, raised in [#292](https://github.com/tamler/another/pull/292). The locked all-target workspace check, build and fresh install passed on `fc5b453a` with Rust 1.89. The locked check also passed on `b8134be7`, the head of [#362](https://github.com/tamler/another/pull/362). The Rust 1.89 workspace run on `230d68e2` passed 1,448 tests and ignored six. Seventeen tests require GitHub-hosted runners. The other failure passed on rerun with a temporary directory outside the home directory.
- **L4 (M10).** The [v0.1.0 tag run](https://github.com/tamler/another/actions/runs/48031252912) passed at `c5df399b` and published the public beta. [PR #366](https://github.com/tamler/another/pull/366) records checksum verification and a packaged handoff using the published Linux x86_64 archive.
- **L10 (M1), L12 (M4) and L15 (M6).** The fresh fleet run, two-client guarded edit exercise and release-commit handoff rerun were declined. The earlier evidence above still applies to the builds tested. The scope retains the written acceptance conditions.
- **L11 (M3).** The read-only Mac receipt found installed Another 0.1.0 from 27 November 2026 with schema v13, matching that binary. This is an installed-build receipt. Main uses schema v20.
- **L7 (M11 and M12).** The Linux field run at `f158bd62` and the 8 December macOS arm64 walkthrough at `fc5b453a` verified no-hook CLI and stdio MCP join, scope isolation, and signed away and hung alerts with one raise and one clear per episode.
- **L17 (M8 and M9).** The Linux and macOS upgrade rehearsals moved from the published [tester-20261203-2](https://github.com/tamler/another/releases/tag/tester-20261203-2) (`35e35cfb`) to `fc5b453a`. Both migrated schema v19 to v20, preserved state and holds, and confirmed that the tester refused the upgraded database. Read-only receipts record recent sync from both sides.
- **M5.** On `fc5b453a`, a wake reached stock Codex in Herdr and the session stayed idle. Another recorded `not_started` and showed the session as `stuck`. A fresh control started. [Wake field checks](WAKE.md#stock-herdr-field-check).
- **M4 and M9.** [#313](https://github.com/tamler/another/pull/313) and D111 covered the main cases. [#363](https://github.com/tamler/another/pull/363) closed the remaining ownership gaps and merged to main as `70071824`. [Issue #134](https://github.com/tamler/another/issues/134) is closed.
- **Dependency security.** [#362](https://github.com/tamler/another/pull/362) updated `serde_json` for RUSTSEC-2026-0649 and RUSTSEC-2026-0650 and merged to main as `4d10dd83`. The [dependency security check](https://github.com/tamler/another/actions/runs/47983146201) passed on main.

## Queue receipt pointers

Merged PRs record the implementation for Q4 (#289), Q6 (#292), Q55 (#346), Q56 (#349 and #350), Q57 (#356) and Q58 (#354 and #355), and Q59 (#358). Q54 spans CLI and MCP join (#343 and #344), defaults (#349 and #350), and joined detector delivery (#353). The Q2 repeat-deny regression (L16) merged in #357 as `49d91a90`. These pointers support queue reconciliation against each item's done condition.

## Bigger bets, after the foundation

These features still need a spec and the owner's admission. The cross-node queue is planned for v0.2.0.

- **Cross-node queue and shared holds decided by the hub.** Each item and each held path has a home node. Local work is decided locally and shared work by the hub, so a cut-off spoke keeps working on what it has and never guesses. This replaces D24 and D26 as D85 records. The hub-decided lease timing in closed #70 is design input.
- **Opt-in Cursor edit guard** (#147, scope N3). Cursor gets the same hold check as Claude Code and Codex, behind a flag, failing open.
- **Opt-in pre-commit hold guard that refuses** (scope N4). A commit that touches a path someone else holds is refused. The advisory version in closed #159 is design input.
- **Queue view and "hub unreachable" banner on the dashboard** (scope N5).
- **Rex adapter** (scope N2), once the owner has beta access.

## Top-tier proposals (review, Dec 2026)

Status: proposals awaiting Jacob's decision. None is approved or scheduled. They do not reorder approved work: core PRs, then the plugin interface, then FLE-63, then presence P1 to P5, then the held features as plugins. Each one is communication or information only. Full comparison, scores and the out-of-scope list: [TOP-TIER-REVIEW.md](TOP-TIER-REVIEW.md).

Value is the sum of five 1 to 5 scores (reliability, latency, developer experience, security, docs). Priority is value divided by effort (S = 1, M = 1.5, L = 2.5).

| Rank | Proposal | Value | Effort | Priority | PRD |
|---|---|---|---|---|---|
| 1 | Ordered inbox reads with a cursor and a wait | 18 | M | 12.0 | [ordered-inbox-wait.md](prd/ordered-inbox-wait.md) |
| 2 | Message loop and burst guard | 12 | S | 12.0 | [message-loop-guard.md](prd/message-loop-guard.md) |
| 3 | Current messages guide for joined agents | 12 | S | 12.0 | [joined-messages-guide.md](prd/joined-messages-guide.md) |
| 4 | Faster cross-machine delivery (hub long-poll, push on write) | 15 | M | 10.0 | [fast-cross-machine-delivery.md](prd/fast-cross-machine-delivery.md) |
| 5 | Ask and wait for a reply | 15 | M | 10.0 | [ask-and-wait.md](prd/ask-and-wait.md) |
| 6 | Tailscale recipe for the hub | 10 | S | 10.0 | |
| 7 | Sender-side delivery status (away, gone, unsynced, unread too long) | 13 | M | 8.7 | |
| 8 | Message trace by ID | 13 | M | 8.7 | |
| 9 | Error code catalog | 13 | M | 8.7 | |
| 10 | Reachability check (`another ping`) | 12 | M | 8.0 | |
| 11 | Agent card in the directory (partly planned in P1 and P4) | 12 | M | 8.0 | |
| 12 | Inbound policy per actor | 11 | M | 7.3 | |
| 13 | Message search | 8 | M | 5.3 | |
| 14 | Per-actor message signatures | 8 | L | 3.2 | |

Suggested fit, for Jacob to decide: the guide (3) can go any time as docs. Items 1, 2 and 5 touch core/mail.rs, so they fit after FLE-63. Item 4 touches federation and can run beside presence work.

## Changes to this page

The ranked draft that was here before 17 Nov, and the table that mapped it to the v0.1.0 scope, are in this file's git history.
