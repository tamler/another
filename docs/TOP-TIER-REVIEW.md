# Top-tier gap review (Dec 2026)

Status: proposal awaiting Jacob's decision. Nothing here is approved work. It does not change the agreed order: core PRs, then the plugin interface (#392), then FLE-63 code reduction, then presence P1 to P5, then the held features (E+F, G, H, J, K, L) rebuilt as plugins.

North star: "Agents working in the same repo or across machines can find each other, talk to each other, and stay out of each other's way, with almost no setup."

Scope rule applied to every item: Another is communication and information only. It never starts, launches, routes, restarts, chains, schedules, manages, kills, reaps or cleans up anything. Ideas that cross that line appear only under [Out of scope](#out-of-scope).

Reviewed against main at `b680c23b` on 17 Dec 2026, plus the open and recently merged PRs listed under [Already planned](#already-planned-or-held). Here and below, cli/ means `crates/another/src/` and core/ means `crates/another-core/src/`.

## Summary

Another already does things no other tool here does together: cross-harness messages (Claude Code, Codex, agy and others), path holds at the edit, a self-hosted signed hub for machines one person owns, and a durable local record. Its weak spots are in the daily loop of talking:

1. An agent cannot wait for a message. It polls, and each poll returns only the newest unread message, so order is not kept and a batch cannot be resumed from a cursor.
2. Nothing stops two agents from messaging each other in a loop, or one agent from flooding another.
3. The main messages guide still walks through the legacy repair path, so a new user learns the wrong commands.
4. Cross-machine messages wait for the next `sync --watch` pass (30 seconds in the documented example).
5. Asking a peer a question and waiting for its answer takes several commands and a polling loop.

The top five proposals address exactly these. Each has a PRD in [docs/prd/](prd/).

## Tools compared

Web research worked for this review (curl against public pages on 17 Dec 2026). Claims marked "unverified" come from general knowledge and were not confirmed on a fetched page.

| Tool | Shape | What it has that matters here | Source |
|---|---|---|---|
| Claude Code cross-session messaging | Built into one harness. Lists and messages your other Claude Code sessions on one machine (socket or named pipe) and on other machines (through Anthropic servers via Remote Control). | No setup. `ListAgents` and `@name` typeahead for discovery. Inbound controls with three outcomes: delivered, held, refused. Loop throttling per sender, duplicate drop, a 50-message queue cap, burst refusal at the sender. One-shot "tell me when you go idle or exit" notice. `offline` shown at send time. A message never counts as user consent. | code.claude.com/docs/en/cross-session-messaging |
| Claude Code agent teams | A lead session spawns teammates (owns sessions, so only the messaging part is compared). | Per-agent mailbox file; a send is reported only after the write succeeds; malformed entries are reported. | code.claude.com/docs/en/agent-teams |
| MCP Agent Mail (Rust) | Self-hosted HTTP MCP server, one machine. | Memorable identities, threads, ack, importance, advisory file reservations with a pre-commit guard, full-text search, macros that bundle common flows, a ready-made AGENTS.md blurb, contact handshakes between projects, durable inbox event cursors (`--after`, `next_cursor`, `CURSOR_EXPIRED`), a TUI and web UI. Deliberately has no broadcast. | github.com/Dicklesworthstone/mcp_agent_mail_rust README |
| Herdr | Terminal runtime that owns panes (different shape). | Marks each pane working, blocked or idle. Agents can prompt each other through its socket API and wait until another is blocked. Another already uses Herdr as a transport. | github.com/herdrdev/herdr README |
| Zipline, Polyroom, KittyClaw | Hosted chat and boards; KittyClaw launches agents. | See [COMPETITORS.md](COMPETITORS.md). Inbox of "what needs your decision", recorded approvals, hook-based wake. | COMPETITORS.md (17 Nov review) |
| A2A protocol | Agent-to-agent wire protocol. | Agent Cards for discovery and capabilities; synchronous request and response, streaming, push notifications. An A2A bridge is a VISION non-goal; only the patterns are compared. | github.com/a2aproject/A2A README |
| NATS and JetStream | Messaging system. | Subjects, request and reply with a timeout and a "no responders" error, durable consumers with explicit ack, ack wait, max deliver and replay from a sequence. | docs.nats.io (pages fetched; JavaScript rendering hid the text, so details are from general knowledge, unverified on the page) |
| Redis pub/sub and streams | Data store with messaging. | `XREAD BLOCK` to wait for new entries, consumer groups, pending entry list, `XAUTOCLAIM`, replay by ID. | redis.io/docs/latest/develop/data-types/streams (BLOCK confirmed on the page) |
| Tailscale | Mesh VPN. | Zero-config identity, MagicDNS names for every device, ACLs, `tailscale ping` that reports the path and latency. | tailscale.com/kb/1081/magicdns (MagicDNS confirmed); `ping` unverified |

## Comparison by area

| Area | Another today | Strongest pattern elsewhere | Gap |
|---|---|---|---|
| Discovery and join | `another join --name X`, joined stdio MCP, hook packs, `agent list`, `board`. Join approval in #389; presence in P1 to P4. | Claude Code: on by default, `ListAgents` and `@name` typeahead. A2A Agent Cards. Agent Mail directory and profiles. | No single "who can I reach and how do I address them" answer across nodes, and no self-described role or "working on" line. Partly planned (P1, P4). |
| Addressing | `name`, `name@project`, `name@project@node`, `name@@node`; clear ambiguity errors ([ADDRESSING.md](ADDRESSING.md)). | Claude Code adds a short identifier only when names collide. Tailscale MagicDNS. | Strong already. Minor: the cross-node form is long to type. No change proposed. |
| Delivery guarantees | Durable messages, per-recipient read and ack state, idempotent retries by request ID, signed node event logs, rollback replay. The adapter inbox returns only the newest unread message: "New arrivals can precede older unread mail on the next poll" ([AGENT-CONTRACT.md](AGENT-CONTRACT.md#read-an-actors-inbox)). | JetStream durable consumers and Redis consumer groups: ordered reads from a cursor, explicit ack, resume after a crash. Agent Mail `inbox-events --after`. | No ordered, cursor-based read and no way to resume a batch. |
| Waiting and latency | Agents poll. CLI `inbox` has no wait flag. The daemon wake loop runs every 2 seconds ([DAEMON.md](DAEMON.md)). Cross-machine: `another sync --watch --every 30` ([FEDERATION.md](FEDERATION.md)). | Redis `XREAD BLOCK`, NATS request and reply. Claude Code delivers between tool calls. | No blocking read; no ask-and-wait; cross-machine delay set by the sync interval. |
| Offline and cross-machine | Spokes push backlog and pull on next sync; days offline recover; oversized events skipped loudly. | Claude Code shows `offline` before sending and queues. | Sender is not told at send time that the recipient is away, gone or on an unsynced node. |
| Presence and liveness | Heartbeats, away and hung detection with alerts (#353). P1 to P5 planned. | Herdr working, blocked, idle. Claude Code idle-or-exit notice. | Covered by the approved presence plan. |
| Security | Per-actor private proof, join approval (#389), signed federation with replay protection, token scopes, loopback host checks. Message bodies readable by anyone with access to `ANOTHER_HOME` ([INBOX.md](INBOX.md#delivery-and-visibility)). | Claude Code inbound controls and loop throttling; Agent Mail contact policies. | No rate limit or loop guard on agent messages (core/mail.rs caps size only: 256 KiB body, 300-character subject). No per-recipient inbound policy. |
| Developer experience | Many commands, careful errors with next steps in `doctor` and `needs`. MCP guarded catalog. `another --help` still says "one project on one machine". | Agent Mail macros and a paste-in AGENTS.md blurb; Claude Code: nothing to enable. | Several calls for one round trip; error codes not catalogued. |
| Observability | `activity`, `events`, `board`, `needs`, `stats`, `doctor`. | JetStream message and consumer info; Claude Code "Waiting to be delivered" in the transcript. | No per-message trace across nodes and channels. |
| Docs | Thorough but dense. [INBOX.md](INBOX.md) opens by saying its walkthrough is "historical compatibility documentation" for `--unguarded-repair`. | Agent Mail's quick start and blurb; Claude Code's task-based guide. | No current walkthrough for joined agents sending, waiting, replying and acking, on one or two machines. |

## Scoring

Each candidate is scored 1 (little effect) to 5 (large effect) on reliability (Rel), latency (Lat), developer experience including observability (DX), security (Sec) and docs. Value is the sum (5 to 25). Effort is S (under a day), M (one to three days) or L (more). Priority is value divided by an effort factor: S = 1, M = 1.5, L = 2.5. Ties break on value, then reliability, then latency, then DX.

North star parts: **find** (find each other), **talk** (talk to each other), **stay out** (stay out of each other's way), **setup** (almost no setup).

## Ranked candidates

| Rank | ID | Candidate | Rel | Lat | DX | Sec | Docs | Value | Effort | Priority | North star | Evidence | Status |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | T1 | **Ordered inbox reads with a cursor and a wait.** Oldest-first pages from a durable cursor, and an optional wait until a new message arrives or a timeout. | 5 | 5 | 5 | 1 | 2 | 18 | M | 12.0 | talk | Redis `XREAD BLOCK` and consumer groups; JetStream durable consumers; Agent Mail `inbox-events --after`. Another: AGENT-CONTRACT.md inbox returns newest unread only; `another inbox` has no wait or cursor flag. | new. [PRD](prd/ordered-inbox-wait.md) |
| 2 | T2 | **Message loop and burst guard.** Per-sender rate limit, identical-repeat drop, per-recipient unread cap, all refused loudly at the sender. | 4 | 1 | 3 | 3 | 1 | 12 | S | 12.0 | talk, stay out | Claude Code cross-session limits (per-sender throttle, duplicate drop, 50-message cap). Another: core/mail.rs checks body and subject size only; alert delivery has rate limits ([ALERTS.md](ALERTS.md)) but messages do not. | new. [PRD](prd/message-loop-guard.md) |
| 3 | T3 | **Current messages guide for joined agents.** One recorded walkthrough of join, send, wait, reply and ack on one machine and across two, plus a paste-in agent blurb; flag the stale CLI about line. | 1 | 1 | 4 | 1 | 5 | 12 | S | 12.0 | setup, talk | Agent Mail quick start and AGENTS.md blurb; Claude Code task-based guide. Another: INBOX.md is the legacy repair walkthrough; `another --help` says "one project on one machine" while VISION says one or more machines. | new. [PRD](prd/joined-messages-guide.md) |
| 4 | T4 | **Faster cross-machine delivery.** Hub long-poll on `/fed/pull` and an immediate push after a local send, so a message reaches another machine in seconds. | 3 | 5 | 3 | 2 | 2 | 15 | M | 10.0 | talk | NATS and Claude Code Remote Control deliver promptly. Another: FEDERATION.md documents `another sync --watch --every 30`. | new. [PRD](prd/fast-cross-machine-delivery.md) |
| 5 | T5 | **Ask and wait for a reply.** One command or MCP call sends a question and returns the first reply in that thread, or exits with a distinct timeout code. | 3 | 4 | 5 | 1 | 2 | 15 | M | 10.0 | talk | NATS request and reply with timeout; A2A synchronous request. Another: `reply` exists but the asker must poll `thread`; #388 adds decision ask and answer for a bot or owner, not peer questions. | new, builds on T1 and reuses #388's thread model. [PRD](prd/ask-and-wait.md) |
| 6 | T6 | **Tailscale recipe for the hub.** Document pairing over a tailnet name, with ACL guidance. No mDNS or other broadcast, since VISION principle 7 forbids network calls the owner did not configure. | 1 | 1 | 3 | 2 | 3 | 10 | S | 10.0 | setup, find | Tailscale MagicDNS and ACLs. Another: FEDERATION.md and REMOTE.md describe URLs and invites but no private-network recipe. | new |
| 7 | T7 | **Sender-side delivery status.** At send time and in `needs`, say when a recipient is away, gone, removed or on a node not synced recently, and when a message asked for an ack and stays unread past a threshold. Information only; no resend, no wake. | 4 | 2 | 4 | 1 | 2 | 13 | M | 8.7 | talk | NATS "no responders"; Claude Code `offline` and "can't receive". Another: `send` prints `sent ... to X` regardless of recipient state. | new; uses P1 presence data when it lands |
| 8 | T8 | **Message trace.** `another trace <message-id>` lists, without bodies: created, signed, pushed, pulled, delivered, announced per channel, wake notice, read, acked, replied. | 3 | 1 | 5 | 1 | 3 | 13 | M | 8.7 | talk | JetStream message info; Claude Code "Waiting to be delivered". Another: `events` and `activity` show raw or summarized events, not one message's path. | new |
| 9 | T9 | **Error code catalog.** Stable codes with one next step each, shared by CLI, MCP and the adapter, listed in one doc. | 2 | 1 | 5 | 1 | 4 | 13 | M | 8.7 | setup | Claude Code errors page linked from each refusal; Agent Mail codes such as `CURSOR_EXPIRED`. Another: cli/mcp.rs returns strings such as `NO_ACTOR: call another_join first`; no catalog. | new |
| 10 | T10 | **Reachability check.** `another ping <node or address>` reports path, round trip through the hub, last sync, clock skew and whether the address can receive. | 3 | 2 | 4 | 1 | 2 | 12 | M | 8.0 | find, setup | `tailscale ping` (unverified); NATS no responders. Another: `peers` shows last sync; `doctor` checks peers locally. | new |
| 11 | T11 | **Agent card in the directory.** Optional self-declared role and "working on" line per actor, shown with exact address, node and liveness in one `who` view and MCP tool. | 2 | 1 | 5 | 1 | 3 | 12 | M | 8.0 | find | A2A Agent Cards; Claude Code `ListAgents`; Agent Mail profiles. Another: `agent list`, `board`. | partly planned: machine and liveness in P1, view in P4 (`another-top`). New part: the card fields and a directory tool |
| 12 | T12 | **Inbound policy per actor.** Accept, hold for the owner, or refuse messages from other projects or nodes. | 2 | 1 | 2 | 4 | 2 | 11 | M | 7.3 | stay out | Claude Code delivered, held, refused; Agent Mail contact policies. Another: join approval (#389) and token scopes cover who joins, not who may message whom. | new |
| 13 | T13 | **Message search.** Full-text search over subjects and bodies the actor can already read. | 1 | 1 | 3 | 1 | 2 | 8 | M | 5.3 | talk | Agent Mail FTS search. Another: `threads`, `thread`, no search. | new, low |
| 14 | T14 | **Per-actor message signatures.** Receivers verify which actor, not only which node, sent a message. | 1 | 1 | 1 | 4 | 1 | 8 | L | 3.2 | talk | Signed node event logs exist ([FEDERATION.md](FEDERATION.md)). | new, low |

## Already planned or held

Not new findings. Listed so the comparison is complete, with gaps noted.

| Item | Where | Gap seen in this review |
|---|---|---|
| Owner approval for each new actor | #389 (A), open | None for this review. T12 is about who may message whom, a different question. |
| Outcome filters on subscriptions | #385 (B), merged 14 Dec | None. |
| Setup and join matrix | #386 (C), merged 17 Dec | The guide in T3 should reuse its recorded runs. |
| Notification-only wakes | #390 (D) | T1's wait gives a running agent a way to receive without a wake. |
| Decisions back to the asker | #388 (I) | Decisions go to a bot or owner. A peer question with a wait (T5) is not covered. |
| Plugin interface and feed slice | #392, #395, #406, #407 | The feed has a cursor and replay; agent inboxes do not (T1). |
| Presence P1 to P5 and `another-top` | #394, #396 to #398, #408, #409 | Covers liveness. T7 and T11 read P1 data; they do not change P1 to P5. |
| FLE-63 code reduction | #393, #399, #401 | T2 and T1 should land after FLE-63 to avoid churn in core/mail.rs. |
| Held E+F, G, H, J, K, L | GAP.md, #387 | Stay held. Nothing here restarts them. |
| Cross-node queue and hub-decided holds | ROADMAP "Bigger bets" | Unchanged. |

## Out of scope

Excluded because they would make Another start, route, schedule or manage something:

- **Queue groups or "deliver to any one reviewer".** Choosing which agent gets a message is routing work.
- **Automatic redelivery by waking or resuming an agent.** Starting a turn is launching; wakes stay notification-only (#390).
- **Delayed or scheduled sends, digests on a timer.** Scheduling.
- **Removing a dead agent's mailbox or leases on a timer.** Cleanup; presence P2 only flags.
- **Starting a turn when a message arrives** (as Claude Code does for idle sessions). Launching.
- **A hosted relay, A2A bridge, mDNS discovery.** VISION non-goals or principle 7.
- **Broadcast to every agent.** In scope as messaging, but left out: Agent Mail removed it as a source of noise, and `--to` with several names already covers the real need.

## Sources

- Claude Code cross-session messaging: <https://code.claude.com/docs/en/cross-session-messaging.md> (fetched 17 Dec 2026)
- Claude Code agent teams: <https://code.claude.com/docs/en/agent-teams.md> (fetched)
- MCP Agent Mail (Rust): <https://github.com/Dicklesworthstone/mcp_agent_mail_rust> README (fetched); Python predecessor README (fetched)
- Herdr: <https://github.com/herdrdev/herdr> README (fetched)
- A2A: <https://github.com/a2aproject/A2A> README (fetched)
- NATS: <https://docs.nats.io/nats-concepts/core-nats/reqreply>, <https://docs.nats.io/nats-concepts/jetstream/consumers> (reachable; text rendered by script, details unverified)
- Redis streams: <https://redis.io/docs/latest/develop/data-types/streams/> (fetched)
- Tailscale MagicDNS: <https://tailscale.com/kb/1081/magicdns> (fetched)
- Earlier review: [COMPETITORS.md](COMPETITORS.md); site comparison at `site/compare/alternatives/`.
- Another plans: GAP.md, PRESENCE-PLAN.md, NEEDS.md and SCOPE-CHANGE.md (lane copies, 12 and 13 Dec 2026), PRs #385 to #409.
