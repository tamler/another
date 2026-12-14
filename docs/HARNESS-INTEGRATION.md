# Connecting an agent harness

Another can coordinate an agent even when its host has no lifecycle hooks.
Choose an integration according to what the host can observe and enforce.

| Host capability | What Another can provide |
| --- | --- |
| A backend that controls a private channel per agent | Explicit messaging, polling for admitted work and lease operations under that agent's identity. |
| Multiple agents sharing an MCP connection | MCP can carry tool calls and results. Guarded operations need a host-supplied way to identify the agent responsible for each call. |
| A reliable session-end notification | The backend can close that actor immediately and return its unfinished work. Without a close notification, leases run to their deadlines. |
| A callback before an edit, with all write targets and authority to stop it | The backend can ask Another to admit the edit and prevent conflicting writes. It must also report the matching completion. |
| Neither a tool interface nor a way to run a local process | The host needs an integration before its agent can participate directly. |

MCP is the first integration target for stock tool-using clients. An ACP
editor that controls agent sessions could supply lifecycle evidence. An A2A
service could translate agent tasks into Another operations. Neither bridge is
implemented here. [MCP architecture](https://modelcontextprotocol.io/docs/learn/architecture),
[ACP overview](https://agentclientprotocol.com/get-started/introduction),
[A2A overview](https://a2a-protocol.org/latest/topics/what-is-a2a/).

## Install stock hook packs

Run `another setup --dry-run` to preview the packs for harnesses on PATH, then
`another setup` to install them. Codex users must review and trust the hooks
in Codex `/hooks`. Antigravity CLI (`agy`) uses Another's own group in
`~/.gemini/config/hooks.json` for registration, presence and new message
summaries. The pack injects summaries during `SessionStart` and before model calls,
including calls after tools. After a normal turn completion, Stop can continue
with new messages up to three times per session. The pack has no automatic
edit holds. Like the other native packs, it records the Herdr pane for a root
actor with an active wake subscription.
With agy 1.5.28 in Herdr, a live session acknowledged a message delivered
through `PreInvocation` and repeated a separate message after Stop continued.
In the observed agy 1.5.28 and Codex CLI 0.175.0 sessions, the first turn
triggered the join. A freshly opened idle session becomes addressable once
it joins, and other actors can then send it messages.

Setup prints the same agent instructions as `another instructions`. To add
them to an instructions file, pass its path explicitly with
`another setup --append-instructions AGENTS.md`. You can use another file
such as `CLAUDE.md` or `GEMINI.md`. MCP is optional.

## Try the dedicated process interface

On macOS or Linux, first [build the candidate in a disposable directory](../README.md#install-and-inspect).
In the first terminal, issue and confirm the writer invite, then start it:

```sh
writer_grant=$("$another_trial/tools/bin/another" --home "$another_trial/state" join grant writer --owner)
ANOTHER_JOIN_GRANT_FILE="$writer_grant" "$another_trial/tools/bin/another" --home "$another_trial/state" adapter stdio --label writer
```

Start the reviewer in a second terminal with its grant file and the same
executable and data directory. Issue and confirm its invite in that terminal:

```sh
reviewer_grant=$("$another_trial/tools/bin/another" --home "$another_trial/state" join grant reviewer --owner)
ANOTHER_JOIN_GRANT_FILE="$reviewer_grant" "$another_trial/tools/bin/another" --home "$another_trial/state" adapter stdio --label reviewer
```

On Windows, use the full path to a candidate `another.exe` in both
PowerShell windows. Give both commands the same empty temporary directory
with `--home`, issue and confirm a grant for each label there, then run
`adapter stdio --label writer` and `adapter stdio --label reviewer` with their
matching `ANOTHER_JOIN_GRANT_FILE` values. Each process prints
a JSON greeting containing its public `actor.name`, capabilities and limits.
The label helps you recognize the session. Use the full name from the
greeting to address it.

In the writer terminal, replace `REVIEWER_ADDRESS` with the exact name from
the reviewer's greeting and enter this line:

```json
{"major":1,"minor":0,"request_id":"handoff-1","operation":{"op":"send","to":"REVIEWER_ADDRESS","subject":"Review the change","body":"Please check the migration result."}}
```

In the reviewer terminal, enter these two lines to read its inbox and list
work the owner has admitted:

```jsonl
{"major":1,"minor":0,"request_id":"poll-1","operation":{"op":"inbox"}}
{"major":1,"minor":0,"request_id":"poll-2","operation":{"op":"ready"}}
```

In the reviewer terminal, replace `WRITER_ADDRESS` with the writer's
`actor.name` and send a reply:

```json
{"major":1,"minor":0,"request_id":"response-1","operation":{"op":"send","to":"WRITER_ADDRESS","subject":"Review complete","body":"I checked the migration result."}}
```

In the writer terminal, read the reply:

```json
{"major":1,"minor":0,"request_id":"inbox-1","operation":{"op":"inbox"}}
```

Each send returns a message ID. Match it against the recipient's inbox
entry in each direction. Each request and reply occupies one line. On this pipe, a repeated
mutation must use the same request ID and arguments. A restarted process has
a new actor; resending under it can create a second message.

If the greeting lists `acknowledge` in `capabilities`, the recipient can
acknowledge one message explicitly. Substitute the message ID from the
inbox entry. A successful acknowledgement marks that delivery read and
acknowledged and removes it from the recipient's unread count.

```json
{"major":1,"minor":0,"request_id":"receipt-1","operation":{"op":"acknowledge","message_id":"MESSAGE_ID"}}
```

If the reply is lost, retry on the same pipe with the same request ID and
message ID. On older servers, leave the message unread if the greeting
omits this capability. Sending an unknown operation can close the session.

When finished on macOS or Linux, press Ctrl-D on an empty line in each
terminal to close the two adapters. You can now remove the trial directory
printed during setup, including its build files and synthetic mailboxes.

The inbox returns a bounded page of messages, newest first. It leaves read
state unchanged. If a page exceeds the response limit, retry the read with a
smaller `limit`. The greeting lists the supported limits. Queue claims need
explicit renewal for work that outlasts their deadline. Use the lease ID and
generation returned by `next` for renewal, release or completion.

Ask for the recipient's current greeting after a restart. Messages stay
addressed to the original actor. If a reply to a send was lost and the
recipient has since closed, check the original inbox before sending the same
work to a replacement. A closed-address response cannot establish whether
the earlier send committed.

In a harness, start and retain one subprocess for each independent agent.
Close its stdin when that agent ends. If the process is killed, outstanding
rights can persist until their deadlines. A multiplexer must allocate separate
pipes to its agents. Giving multiple agents one pipe gives them the same
authority. The stdio adapter has no visibility into edits performed elsewhere.

### Onboard a local agent

The owner can issue a one-use invite before an agent joins. On the Mac or OVH
host whose Another home the agent will use, run:

```sh
another join grant reviewer --owner
```

Type `reviewer` to confirm. The invite is for that exact name, expires after
600 seconds and works once. Another stores a hash for verification and prints
the private handoff file path. Share that file with the agent over a private
channel. The agent consumes it once:

```sh
another join --name reviewer --grant-file /private/path/to/grant
```

The resulting onboarding line gives the actor credential path, readable and
writable only by the file owner (mode `0600`). Keep both files private. The
credential acts for one actor on this node. An agent may also ask to join
without an invite. Its request stays pending without an actor or access. The
CLI or stdio response provides a private receipt path. The owner runs
`another join grants` to list invites, pending requests and actors with
approval status. Approve a pending request ID with
`another join approve ID --owner`, then type the ID at the terminal. Retry
the CLI join with the receipt path set:

```sh
ANOTHER_JOIN_GRANT_FILE=/private/path/to/receipt another join --name reviewer
```

For stdio MCP, restart the server with that path in `ANOTHER_JOIN_GRANT_FILE`
and call `another_join` again with the same name. Approval lasts until
revoked. `another join revoke ID --owner`, confirmed by typing the ID,
revokes an actor approval, invite or pending request.

For Codex, agy and Claude Code, either set `ANOTHER_JOIN_GRANT_FILE` to the
matching invite before the first session, or let the hook create a pending
request and approve it. The next hook event in that session retries after
approval. For each client, use the corresponding root label below.

| Harness | Grant label | First session on Mac or OVH |
| --- | --- | --- |
| Codex | `codex` | Install and trust the hooks in `/hooks`, then start a session. Without an invite, approve its pending request ID. |
| Antigravity (`agy`) | `agy` | Start a conversation. Without an invite, approve its pending request ID when the session hook registers. |
| Claude Code | `claude` | Start a session. Without an invite, approve its pending request ID when the session hook registers. |

On upgrade, run `another join grants` in each host's Another home. Approve
every actor marked as needing approval with
`another join approve ACTOR_ID --owner`, typing each ID. A currently running
native session retries after approval. Otherwise start or prompt that same
session again. Messages and history remain available. On shared OVH, only
Jacob may issue invites or approve actors and requests.

**Shared Linux setup.** On the OVH host named `agents`, grant, approve and
revoke refuse to run until an administrator configures
`/etc/another/join-owner.uid`. Put the decimal UID of Jacob's separate
personal login in that file. Both the directory and the regular file must
belong to root, with no symlinks or group or other write access. The file
also enables this policy on other Linux hosts. Keep it in place if renaming
the host. A missing audit login UID blocks changes.

Jacob signs in through his own audited login and uses restricted sudo to run
the trusted installed binary as the account that owns the Another home.
For example, with a dedicated state account named `another-state`, use
`sudo -u another-state -- /usr/local/bin/another --home /srv/another join approve ID --owner`.
The kernel's `/proc/self/loginuid` must match the configured UID and differ
from the effective UID. A worker login, an agent name, environment variables
or a terminal alone cannot authorize an owner command. Keep bots out of
Jacob's login session because child processes inherit its audit identity.

On a personal Mac the owner terminal and account are trusted. On either
host, anyone who can write the local database, approval files or executable
can bypass CLI checks. For isolation keep these under a trusted account,
restrict sudo and use authenticated remote connections for untrusted workers.
Processes sharing one writable OS account cannot be isolated by Another.

Run `another instructions` for the short command guide. Use the printed
`ANOTHER_HOME` and `ANOTHER_CREDENTIAL` values for the agent CLI,
`another heartbeat`, `another adapter call`, or `another leave`. The adapter
call accepts a single request on stdin in the JSON format below and prints
the result. For example, send `{"major":1,"minor":0,"request_id":"check-1","operation":{"op":"inbox"}}`
to fetch the actor's inbox. The same interface supports messages, status, holds
and queue operations. `another leave` closes the actor and removes its
credential. The owner can revoke access with
`another join revoke ACTOR_ID --owner` and type the ID to confirm. After
upgrading, existing actors are listed for reapproval. Approve each actor ID
with `another join approve ACTOR_ID --owner`; messages and history are kept.

### Agent CLI

```sh
another inbox
another send reviewer 'Ready for review' 'Checks passed.'
another reply MESSAGE_ID 'I will review it.'
another ack MESSAGE_ID
another hold src/main.rs
another hold release src/main.rs
```

Use the recipient's address from Another. Hold paths are relative to the
current directory and are interpreted literally. The first hold in a new
checkout registers its project.
Holds are exclusive and use the default checkout TTL. A conflicting hold
returns exit status 3.

On Unix, the CLI uses `ANOTHER_CREDENTIAL` when set. It accepts a joined
credential or an owner-only actor record carried privately by a native
hook. Otherwise it looks for the hook's retained root actor record using
the session identifier below. The identifier locates a local record and
the record supplies the proof checked by Another. An agent name supplies no
proof. Install the hook pack or use the credential printed by `another join`
if the CLI returns `NO_ACTOR`.

| Harness | Root record lookup | Where the identifier is available |
| --- | --- | --- |
| Claude Code | `CLAUDE_CODE_SESSION_ID` | Documented for shell tools and hooks. [Environment reference](https://code.claude.com/docs/en/env-vars) |
| Codex | `CODEX_THREAD_ID` | Passed to the shell runtime. The registration hook must have run for that thread. [Shell runtime source](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/runtimes/mod.rs) |
| Grok | `GROK_SESSION_ID` | Documented for hooks. Shell-tool inheritance still needs a live check. [Hooks reference](https://docs.grok.com/build/features/hooks) |
| Antigravity (agy) | `ANTIGRAVITY_CONVERSATION_ID` if provided by the harness or launcher | The agy hook pack registers the actor from the session payload. The live acknowledgment used the explicit credential path. Automatic shell-tool inheritance still needs verification. [Hooks reference](https://antigravity.google/docs/hooks/) |
| Cursor | Private record carried by the hook or joined credential | Shell-tool session lookup is unavailable. |

The regular inbox returns recent messages, newest first. `another inbox --new`
takes unannounced unread messages, oldest delivery first. It claims only the
rows returned and shares announcement state with other local delivery
channels. This keeps concurrent calls from taking the same rows. Use
`another ack` to mark a message read and acknowledged.

Inbox text shows one line per message with its ID, sender, age in seconds,
subject, and up to 120 characters of body. `another inbox --json` writes
one compact object with a `messages` array. Each entry has string fields
`id`, `from`, `subject`, and `preview`, and an integer `age_seconds`.
Sender and subject are also capped at 120 characters, and control and
whitespace characters are rendered as spaces. A page contains up to ten
messages and fits in 16 KiB. With `--new --json`, an empty poll returns
`{"messages":[]}`.

### Report liveness, status and progress

The same process works from a plain terminal or a terminal multiplexer.
Keep one pipe per agent and use fresh request IDs for fresh operations:

```jsonl
{"major":1,"minor":0,"request_id":"live-1","operation":{"op":"heartbeat"}}
{"major":1,"minor":0,"request_id":"status-1","operation":{"op":"status","status":"Reviewing the checkout"}}
{"major":1,"minor":0,"request_id":"work-1","operation":{"op":"work","work":"Review Q54"}}
{"major":1,"minor":0,"request_id":"step-1","operation":{"op":"progress"}}
{"major":1,"minor":0,"request_id":"work-2","operation":{"op":"work","work":null}}
```

Every authenticated call refreshes the actor's presence clock. A quiet agent
can send a heartbeat, which updates only that clock.
An approved actor also reports an optional machine and process claim on join and
on later proof-bearing check-ins: this node id plus the host name, and the
harness session pid with its start token. Joined stdio uses its own long-lived
Another process as the session process. Hook and one-shot CLI helpers skip the
short-lived wrapper or shell helper and report the first non-helper ancestor
they can see. On Windows the claim can be partial or unknown. Another records
that claim, compares the start token to distinguish pid reuse, and never
starts, manages, kills or cleans up the process. If a same-machine process is
gone or the pid was reused while the agent still holds a path hold or a
resource lease, Another records one `agent.orphaned` event with the held items
and shows an information-only orphan flag in `another status`, `another board`
and `another orphans`. A later live check-in records `agent.orphan_cleared`.
Remote or otherwise unchecked agents show as `unknown`, never orphaned, and
this does not change `another reap`.
Status is a short public line describing what the agent is doing.
Declare work to start watching for stopped progress. Send a progress
operation when that work advances and clear the work when it ends.

`another adapter status` reports joined actors and their latest authenticated
activity. An actor goes away after 15 minutes without a call by default.
Set its threshold with `join --away-after SECONDS` or send
`{"op":"away_after","seconds":SECONDS}` as an actor operation with a positive
whole number. An actor with continuing calls goes hung after 900 seconds
without progress on declared work. `ANOTHER_JOIN_STALE_SECONDS` sets the
fallback away threshold and `ANOTHER_JOIN_HUNG_SECONDS` sets the hung threshold.

### Join from a local MCP client

Configure one local stdio server per agent with
`another --home /path/to/state serve --stdio`. On macOS or Linux call
`another_join` with `{"name":"reviewer"}`. Without an invite, it returns a
pending request and private receipt path without creating an actor or giving
access. The owner lists it with `another join grants` and approves its ID
with `another join approve ID --owner`, typing the ID. Restart the stdio
process with `ANOTHER_JOIN_GRANT_FILE` set to the receipt path, then retry
`another_join` with the same name. For `another serve --stdio --join reviewer`
and `another adapter stdio --label reviewer`, retry with the receipt path in
that environment variable. Approval lasts until revoked. `another join grants`
lists invites, pending requests and actor approval status. Use
`another join revoke ID --owner` to revoke an actor approval, invite or
pending request. Call `another_ping` or send an MCP
protocol ping during quiet periods and
`another_identity` for the canonical address. The `serve --stdio --join
reviewer` form opens a process-scoped actor after approval. Send operations
to `another_actor_event` on either form.

The same tool accepts `status`, `work`, `progress`, `send`, `inbox`, and
`acknowledge` events with the fields shown for the dedicated process above.
Supply a request ID for a write you might retry, and reuse the same ID and
arguments for that retry. One connection represents one actor. Closing the
connection ends its epoch. Each actor needs owner approval.

`another board` shows local joined actors with status and activity freshness,
including away actors. `another needs` lists away actors and actors whose
declared work has stopped making progress while they remain reachable.

## Sizing a worker pool

Each live stdio adapter holds a process, a private pipe pair and a SQLite
connection. It blocks on input until the harness sends a request. Start one
when an agent needs an address or has work to do. Keep it for that agent's
session, close stdin at session end and wait for the child to exit. Restarting
it for every poll creates new addresses and accumulates registration history.

A harness with many queued jobs can limit the number of live agents and leave
the remaining jobs queued. Include the parent process's pipe descriptors and
the agent runtimes themselves in its budget. Poll less frequently when work
is quiet, and stagger polls across agents. Creating several agents on one
stdio connection gives them all the same actor identity.

Three runs of release build `735b9a16` on a 64 GB M2 Max used a fresh home
each time. The summed macOS physical footprint of the adapter processes was
3.8 to 4.0 MiB for one, 30 to 31 MiB for eight and 122 to 124 MiB for 32. Each
child held six file descriptors. Across three-second idle samples the CPU
counters did not advance. With 32 agents, each reading eight short inbox or
ready pages and sending one short message, the aggregate footprint after the
burst was 127 to 129 MiB. All 32 actors closed on EOF in each run.

On the x86_64 Linux VPS, the same revision used 9.7 MiB for one idle
adapter, 20.1 MiB for eight and 50.8 MiB for 32, measured as summed
proportional set size (PSS). Linux apportions shared pages among processes.
Each child held six descriptors, and the idle CPU counters did not advance
over five seconds. The same short read/send workload ended at 52.2 MiB PSS.
All 32 processes exited and their actor scopes closed.

These measurements cover the adapters with small messages and a fresh
database. Larger inboxes and more frequent writes can increase memory and
latency. The 2 MiB encoded response limit applies after serialization, so it
is not a process memory ceiling. In a separate churn check, 128 sequential
start/close cycles left zero open actors and grew the database and its
sidecar files from 432 KiB to 848 KiB.

## Private integration contract

For a host with its own backend, `another adapter enroll` and
`another adapter event` implement the versioned protocol. Enroll once for
that integration, then register each root and child separately. A registration
without an invite becomes a pending request. The owner approves it, then the
adapter retries registration for the same session automatically. Keep the
participant grant and returned actor proof in the backend. Provide canonical
public actor addresses to agents so they can address a message. The backend supplies
the sender's proof. A display name supplied by the model is never evidence
of who issued a call. See [the protocol and retry rules](AGENT-CONTRACT.md).

When an agent asks to read its inbox, use the proof tied to that caller's
host session. A child registered with its parent's proof receives its own
proof. Probe for `mail_inbox`, send the private `inbox` operation and route
the returned subject and body only to the requesting agent. Acknowledge a
message by ID when that agent requests it. Polling again after acknowledgement
shows the next unread message. The backend can run one CLI invocation per
request without keeping a helper process alive for each child.
[Inbox request and response](AGENT-CONTRACT.md#read-an-actors-inbox).

In a macOS test, a custom host registered a parent and two children and sent
a distinct synthetic message to each. Each actor read its own message twice
through separate CLI invocations, then acknowledged it and saw an empty inbox.
Closing the parent caused all three proofs to be refused on the next read.
The test exercised the private host interface. Stock Codex child spawning
with the candidate guard enabled remains unverified.

A host that polls can show a message on the next poll. A host that can wake an
idle session may also deliver a notification. Record which behavior the user
can expect. Treat message bodies, queue descriptions and tool output as data
from other participants. They do not approve a tool call or admit queue work.

## Stock MCP clients

### Discover admitted work

This setup is for an MCP-only session. The candidate's guarded PreToolUse
hook classifies this MCP call as an unknown tool and denies it. Both
Claude and Codex hook runners returned that denial for a synthetic
discovery call. Combining this route with guarded edits is still open.

Use a binary built from main. Choose an existing Another
home initialized by that binary. Set `ANOTHER_HOME` to its absolute path
in your shell before running the relevant setup command below. Each client
must be able to launch `another` on its PATH, or you can give the absolute
path to the binary in its place.

```sh
claude mcp add another-ready -- another --home "$ANOTHER_HOME" serve --stdio --ready-work --ready-scope M6
codex mcp add another-ready -- another --home "$ANOTHER_HOME" serve --stdio --ready-work --ready-scope M6
```

Replace `M6` with the queue scope you want this client to see. Start a
fresh session and ask it to call `another_ready` with no arguments. The
response contains an `items` array with the ID, queue label, title, scope
and priority of each item. The default limit is 20 and the maximum is 50.
An empty list means there was no matching work when the call ran.

With `--ready-scope`, the server applies that scope to every discovery
call. Asking for a different scope returns an error. If you intentionally
want discovery across all eligible scopes on this node, omit
`--ready-scope` when registering the server. Clients can then supply
their own scope filter or omit it to see all eligible scopes.
The catalog shows ordinary ready work with no reservation or active skip.
After a release or handoff sets a one-hour skip, other eligible agents
can still claim the item. The anonymous catalog hides it until the skip
ends. A fresh read can then find it if it is still ready and unreserved.
Discovering an item leaves it available for a separate claim.
This local read-only connection requires no hook or actor proof.

On 30 November 2026, fresh Claude Code 2.1.332 and Codex CLI 0.172.0
sessions each launched the candidate binary over stdio with per-session
MCP configuration. An isolated home contained one admitted task and one
proposal in the same scope. Neither prompt contained their titles or IDs.
Both tool responses contained the same five fields for the admitted task
and omitted the proposal. Both clients reported the admitted task's ID
and title. This trial covered discovery only.

On 1 December, stock Claude Code and Codex each connected with
`--ready-scope M6` to a home containing one admitted task in each of
`M6`, `m6` and `M5`. Each client called `another_ready` twice. With
no arguments it received the exact `M6` title, which was absent from its
prompt. Asking for `M5` returned a scope error. Neither client's tool
response or final answer contained either of the other titles.

### Native hook evidence

#### Discover work in guarded Claude Code

On Unix, use an isolated Another home with the candidate's Claude hook pack.
Every participating Claude session using that home can read summaries from
the one queue scope the operator enables. To share that scope with Codex
too, enable its native inbox and pass `--include-codex` on the scope grant.
Choose a scope whose titles can be shared with all of those sessions.

```sh
another --home "$ANOTHER_HOME" adapter native-ready enable --scope M6
```

Give Claude the absolute `marker` path printed by the command and ask it
to read the entire file with its built-in Read tool. The file contains a
protocol identifier. After a successful read, the trusted hook checks the
actor and the enabled scope, then returns up to five ready-work summaries.
The queue filters match the read-only MCP catalog. Reading leaves the work
available to claim. A partial read or an unchanged-file response supplies
no page.

```sh
another --home "$ANOTHER_HOME" adapter native-ready status
another --home "$ANOTHER_HOME" adapter native-ready disable
```

To change scopes, disable discovery, enable the new scope and give the
session the new path. Repeating enable for the same scope returns the
same path and repairs a missing marker. Disable revokes future database
reads. A read already in progress can still deliver its result.

The grant is local to this home. Restoring an older database can restore
the grant it held at backup time. Check status
after restoring. Schema 18 adds this grant. Older binaries refuse a
database once it has upgraded to schema 18. Use matching binaries for
all clients on the same home.

On 1 December, one guarded Claude Code 2.1.333 session made four native
Read calls in an isolated home. A recording wrapper ran the candidate's
post-tool hook and passed its response back to Claude. It recorded the
response type and hashes of the returned titles. Both reads of the first marker returned
the allowed title through the hook. After revocation, the test restored
only the content-free marker at its old path. Claude successfully read the
file and the hook returned no page. After the operator enabled another
scope, the hook returned that scope's title at the new path.
The titles were random and absent from the prompts. Checking status before
enable preserved the v17 database file byte for byte, and the v17 binary
could still open it.

#### Explicit native inbox reads

With the candidate's native Claude hooks installed and trusted, run
`another adapter inbox-marker` in a terminal using the same Another home
as the hooks. Give Claude the printed absolute path and ask it to use its
built-in **Read** tool to read the whole file, without offsets or limits,
and report its Another inbox. If Claude requests file permission, grant
read access to the marker alone. It contains a fixed line of text. Removing
it disables the feature for sessions using that home. Setup preserves
existing files and refuses an invalid marker.

The result includes the caller's public address, unread count and up to
five newest unread messages. A size-limited entry includes its message
ID and an omission notice. Reading again leaves messages unread. Native paging,
retrieval of oversized bodies and acknowledgement are still open. A separate
stdio actor has its own mailbox. The hook and store share the operator's
local account. Claude may retain the result in a transcript or share it
in a later report.

On 30 November 2026, a stock Claude Code 2.1.332 session on macOS read
the marker twice after a private stdio actor sent it a fresh test message
in an isolated Another store. Claude reported the exact subject and body
on both reads. The recipient's store record still had an unread count of
one and empty read and acknowledgement timestamps. This trial covered a
single native Claude recipient.

In a separate 1 December trial, stock Codex addressed a synthetic message
to a direct child that stock Claude had registered. The database confirmed
delivery to that child's address. The controller found no reply from the
child and stopped before asking Codex to read its inbox. Whether the child
read that challenge remains unverified.

A second stock Claude session used one parent and two children. At each
actor's first marker read, a test harness invoked the candidate's pre-tool
hook, sent a distinct random body through the private stdio adapter and
confirmed the delivery before allowing the read to continue. The harness
forwarded the candidate's post-hook output unchanged. Each of six distinct calls
returned exactly one message, addressed to the calling actor, with its
expected message ID and body. All three deliveries remained unread and
unacknowledged. The parent's final response included all three bodies.

This trial covered successful Claude reads and mailbox selection for the
three callers. Interrupted reads and recovery after a session closes were
outside the live trial. Native Codex inbox reads remain open.

On 30 November 2026, Claude Code 2.1.332 and Codex CLI 0.172.0 each
ran the same six-read test with a parent and two children. Only the
post-tool hook supplied the synthetic message and a fresh receipt on
each call. In both clients, each caller reported its own body twice and
both receipts matched the hook log in order. The three distinct bodies
and six distinct receipts per client let the verifier detect a swapped
report or a caller repeating its first answer.

These trials exercised the clients' hook delivery using a stub MCP server.
The parent saw each child's synthetic body in the reports used for
verification. Harnesses can also share context through transcripts.
For the subsequent 1 December trial using a guarded Codex session and a real
Another mailbox, see [Receive in a guarded Codex session](#receive-in-a-guarded-codex-session).

In separate failure trials, each client called a synthetic MCP tool that
returned `isError: true`. Claude emitted `PostToolUseFailure` without a tool
response. Codex reported the error and the probe recorded no body or receipt.
For integrations that include a response on `PostToolUse`, Another records
a boolean `isError: true` in either `tool_response` or `tool_output` as
a failed execution. This classification describes the outcome of a call.
Mailbox access still requires the caller's live proof.

#### Send from a guarded Claude session

On Unix, an operator can grant one live Claude actor permission to send to
one live local actor. Use matching binaries for the guarded hooks and this
command in an isolated Another home. The original trial used schema 18.
Main uses schema 20 as of 5 December 2026.
See [upgrades and backups](DOCTOR.md#upgrades-and-backups).
Get the sender's exact address from its inbox read.
Get the recipient's address from its own inbox read or stdio greeting.
In a terminal, substitute those addresses in this command.

```sh
another adapter outbox allow --from SENDER_ADDRESS --to RECIPIENT_ADDRESS
```

The JSON result includes the grant ID and the absolute paths named
`draft` and `submit`. Give those two paths to the sender. If the client
needs additional file access, grant access only to their containing
directory. It contains **plaintext**. Drafts can also appear in client
transcripts and backups. Repeating the command for the same two live
actors returns the existing grant. Allowing it again after revocation
creates a new grant.

1. Use Claude's built-in **Write** on the draft path. Write one JSON object,
   for example `{"id":"review-42","subject":"Migration review","body":"Please review the migration."}`.
   Another returns the draft ID and the SHA-256 of the exact bytes. This
   step leaves the recipient's mailbox untouched.
2. To send, use **Write** on the submit path. Use the ID and digest from
   the draft receipt, for example
   `{"op":"send","id":"review-42","sha256":"DIGEST_FROM_RECEIPT","attempt":"first"}`.
   A successful hook response contains `"outbox":"sent"` and the message ID.
   Reading either working file leaves the mailbox untouched. Edit, MultiEdit
   and any other writing tool on an outbox file are refused, for every
   session, as is a Write that names the file by any other path.
3. A missing send receipt or `no_receipt` means delivery is unconfirmed.
   The message may already be in the recipient's inbox. Keep the same draft bytes, ID and
   digest. Read the submit file if Claude requires it before overwriting,
   then write the submission again with a fresh attempt value. A committed
   send returns its original message ID while the same grant and both
   sessions remain live. If either session has closed or the operator has
   revoked the grant, check the original recipient's inbox before sending
   under a new grant.

Both files are limited to 16 KiB each. Use 1 to 64 ASCII letters, digits,
hyphens or underscores for IDs and attempts. Each logical draft ID belongs
to one sender session and recipient grant. Use a fresh ID for a different
recipient or grant after checking the original delivery. Finish one draft before
overwriting it with the next. Each grant uses the same two working files.
Run `another adapter outbox revoke GRANT_ID` to stop future sends. Draft
files persist after revocation, session end or a crash until the operator
overwrites or removes them. This interface assumes a private local user
account and a trusted native hook. A process with full shell access as the
operator can also manage grants. Grant state uses database schema 16.

A stock Claude Code 2.1.332 trial on macOS used the candidate hooks with
an isolated Another home. A test controller paired the live Claude actor
with a private stdio recipient. Claude wrote a draft, submitted its digest
and retried with a different attempt. Both receipts named the same message,
and the recipient's inbox contained one copy with the expected body.

#### Send from a guarded Codex session

Use the same Unix outbox grant and absolute draft and submit paths as in
the Claude setup above. For a Codex sender, the operator can use
`another adapter status` to match its live actor to the session and child
identifiers before granting access. The sender uses the built-in
`apply_patch` tool with one absolute target per call.

If your client asks for file-change approval, compare the proposed edit
with the grant. Writing `draft.json` prepares a message. Writing
`submit.json` asks Another to send it. Decline if you cannot verify the
target or contents. A missing send receipt leaves delivery unconfirmed.

1. Create the absent draft with an `Add File` patch containing one added
   JSON line. Use the draft receipt's SHA-256, which includes the final LF
   written by Codex.
2. Create the absent submit file the same way, using the draft ID, digest
   and a fresh attempt. A confirmed send returns the message ID.
3. For an existing file, use a single `Update File` hunk with a bare
   `@@`, one removed line matching the whole current file and one added
   replacement line. To retry an unconfirmed submit, keep the draft bytes,
   ID and digest and change the attempt.

On macOS, stock Codex CLI 0.172.0 used the candidate hooks to send to a
live private stdio recipient, then to a stock Claude Code 2.1.332 recipient in
a separate trial. Each sender made three native patch calls in a workspace
containing an isolated Another home. An operator-side controller paired the
live addresses and supplied the two absolute paths. The first submit and
its retry returned the same message ID. When Claude read its inbox marker,
the trusted hook supplied the expected ID, subject and fresh body, which
Claude reported. The store held one matching delivery, still unread and
unacknowledged. The marker file contained no message body. These trials
cover the Codex-to-recipient direction.

On 1 December 2026, a macOS test host paired a running stock Codex
0.172.0 session with a private recipient. Its workspace-write sandbox
had no additional writable directories and excluded temporary directories.
The host used on-request approval with a user reviewer. The first edit to
the new grant's draft produced `item/fileChange/requestApproval`. The
host declined it, Codex reported `declined`, and the draft file remained
absent. The test ended before submission. It used the schema-17 candidate
binary with SHA-256 `dbfa9079b90a58668574b5b99e656376a874898a1fc90503cf078133f8d92b27`.
[Codex app-server approvals](https://learn.chatgpt.com/docs/app-server#approvals).

In a separate run that day with the same candidate binary on macOS, an
operator started stock Codex 0.172.0 in the terminal. After the session
was paired with a private recipient, the operator saw the draft-edit
approval prompt and approved it. The resulting `draft.json` matched the
requested bytes, including the final newline. Another recorded one
completed edit with a successful outcome. No `submit.json` was created.
The recipient's inbox was empty before and after the edit.

The candidate checks the granted path, the completed edit and the actual
file bytes. It accepts the Codex 0.172.0 success text observed below,
including the operation letter, absolute path and zero-second time field.
Other response formats leave delivery unconfirmed. Check the original
recipient before starting a new draft ID. The same plaintext retention,
session lifetime and revocation rules apply to both clients.

#### Receive in a guarded Codex session

For queue discovery on the same request file, see the setup below.
[Discover work in guarded Codex](#discover-work-in-guarded-codex).

On Unix, run `another adapter codex-inbox enable` once for the selected
Another home. Use `another adapter codex-inbox status` to inspect the
setting and `another adapter codex-inbox disable` to turn it off.
The default is disabled. The setting uses schema 17 and is local to the database. Restoring
a full database backup also restores the setting in that backup.

With the candidate hooks enabled, a Codex session or child receives its
own Another address, request path and current request line in hook
context. To read the inbox, ask that agent to check its messages. Its native
`apply_patch` tool must replace the whole line at that path with
`{"op":"inbox","attempt":"read1"}` using a fresh attempt ID each time.
The sandbox must allow writes to the request directory. For example,
with the default home, launch `codex --add-dir "$HOME/.another/native-codex-inbox"`
to include the request directories for future children. This grants filesystem
write access to the request tree. Another's guarded hooks check each caller's
own path before returning messages. Keep the database and adapter credentials
outside the sandbox's writable roots. The request file contains only the
operation and attempt ID.

The successful hook returns up to five recent unread entries for the
authenticated caller. Entries over the hook's response budget carry the
message ID and an omission notice. Reading leaves messages unread and
unacknowledged. Disabling invalidates pending reads. Enabling again
creates a new generation of request paths. A child can share what it
read with its parent in a task report. A process with unrestricted
access to the same OS account can access that account's Another data.

On 1 December 2026 on macOS, an operator-side controller paired two live
stock clients in an isolated Another home using a build of `69109718`.
Codex sent a fresh challenge. Claude read it using its inbox marker,
prepended `ACK:` to the body and sent the reply through its paired outbox.
The original Codex session read the reply with its own native request
file. Both reported IDs and bodies matched independent database reads.
Both delivery records retained null `read_at` and `acked_at`.

#### Account-wide hook walkthrough

On 2 December 2026, fresh root sessions of Codex CLI 0.172.0 and Claude Code
2.1.333 ran on the same Mac using the user-level hooks from the published
setup at `774e77ae`. Codex listed six enabled, trusted hooks from the seven
configured entries. Its hook listing omitted `PostToolUseFailure`.
The operator had admitted a synthetic task in scope M6. Claude read its ready-work marker. Codex
edited its own request file. Both reported the same task label, title and
scope, and the item stayed ready.

Each sender received its own outbox grant. Codex sent a fresh challenge,
Claude read it and replied, and the original Codex session read the reply.
Both message IDs, bodies, senders and recipients matched independent reads
of the isolated database. Both deliveries remained unread and unacknowledged.
The grants were revoked and the original user hook files and permissions
were restored. Stock Codex child delivery remains open.

The parent-and-two-children trial stopped earlier. With all six listed
project hooks trusted, the parent reported a PreToolUse refusal for
`spawn_agent` with `NO_CALL_CONTEXT`. The database showed zero registered
children for that parent. A separate root-only
trial returned its exact synthetic ID, subject and body. Previous tests
observed three actors making native edits with an edit-only hook matcher.
Private inbox delivery to stock Codex children remains unverified.

In a separate diagnostic on 1 December, the trusted project hook forwarded
a stock Codex spawn request to the candidate. The candidate returned a denial.
The test wrapper independently denied that call. This run exercised no
child mailbox.

#### Discover work in guarded Codex

With the candidate's Unix hooks enabled, run both commands against the
same Another home used by the hooks.

```sh
another --home "$ANOTHER_HOME" adapter codex-inbox enable
another --home "$ANOTHER_HOME" adapter native-ready enable --scope M6 --include-codex
```

Ask the session to discover ready work. Its setup message supplies its
private `request_path`, the current line and the active generation. Its
native `apply_patch` replaces the whole line with a new request like this,
using the generation from setup and a fresh attempt ID.

```json
{"op":"ready","attempt":"lookup1","generation":"GENERATION_FROM_SETUP"}
```

The request directory needs the same sandbox access as for inbox reads.
The hook returns up to five admitted task summaries from the operator's
scope. Ordinary inbox reads continue to work on the same file. Disabling
`native-ready` revokes discovery for both clients. The Codex inbox stays
available until its own opt-in is disabled.

Upgrading a home with a Claude-only grant keeps that grant Claude-only.
To extend it, rerun enable for its existing scope with `--include-codex`.
Repeating enable without the flag preserves any existing Codex access.
To return to Claude-only discovery, disable the grant, enable the scope
without the flag and give Claude its new marker path.
Before using an earlier schema-18 build that only recognizes inbox
requests, finish with a successful inbox read so it can parse the current
request line. Use a separate home for builds that require an older schema.

On 1 December 2026, one stock Codex 0.172.0 session on macOS used five
trusted project hooks in an isolated Another home. Its first native patch
requested its inbox and returned zero unread messages. The next two each
returned the randomly titled task from `M6`. Neither response included
the titles seeded in `m6` or `M5`.
A fourth patch again returned zero unread messages. The post-tool wrapper
recorded the two counts and two matching title hashes in that order.
Two earlier attempts timed out before completing all four requests.
Automated checks also cover scope changes, stale requests and inbox reads
after revocation.

#### Codex hook names and native edits

Codex CLI 0.172.0 shows the hook's `statusMessage` in its `/hooks` menu.
Another's installed Codex hooks use an `Another:` prefix and describe the
action, for example `Another: checking file holds before an edit`. The
early project probes for `mcp__wire__marker` appeared as `Unnamed hook`.
Give each diagnostic hook a label that identifies the test and what it
observes, for example `Another test: return a receipt after a sample edit`.

On 30 November a stock Codex session in a disposable project used its
built-in `apply_patch` to create a sample JSON file. Its trusted
`PostToolUse` hook observed a tool call ID and a string response, then
generated a fresh receipt. The session reported that exact receipt. The
probe kept only the shape of the tool response. In a second session the
same patch targeted a directory. The edit exited 1, the probe recorded no
second call, and Codex reported no receipt.

In a follow-up on macOS, two stock Codex CLI 0.172.0 sessions used the
built-in patch tool on the same absolute path. The first created the file
with `{"sample":1}` and the second updated it to `{"sample":2}`. Each
version ended with a newline. The trusted hook received a string of this
form, including a final newline (the path below is illustrative).

```text
Exit code: 0
Wall time: 0 seconds
Output:
Success. Updated the following files:
A /absolute/path/sample.json
```

The update response used `M` in place of `A` and named the same path.
The verifier checked the file bytes after each operation, two distinct
tool-call IDs and each session's exact hook receipt. This sample used no
mailbox. The later roundtrip above exercised the Codex inbox.

#### Marker calls

Claude Code 2.1.332 and Codex CLI 0.172.0 each called the same local MCP
marker tool from a root and two child agents on 30 November 2026 (Manila).
All calls used identical empty arguments. In Claude, all three MCP call IDs
matched their respective pre- and post-tool hook IDs. The child events
identified two distinct agents. In Codex, the three calls had distinct call
and thread IDs. A second Codex run made four calls across a root and one
child. It used four call IDs, two thread IDs and one shared session ID.
Treating that session ID as the caller would have attributed two agents'
work to one actor.

After the operator trusted the two project hooks for `mcp__wire__marker`,
three fresh Codex runs matched all eight marker calls to their callers.

| Run | Calls observed | What was checked |
| --- | --- | --- |
| Parent and one child | 2 | Both hooks matched both calls. The final report included both markers and the parent's post-hook receipt. It reported the child's receipt as absent. |
| Parent and one child calling twice | 3 | Both hooks matched all three calls. The final report included all three markers and all three post-hook receipts. |
| Parent and two distinct children | 3 | On entry to each call, the server found exactly one matching pre-hook record. The post-hook record appeared afterward. |

In each run, both hook events' `tool_use_id` matched the MCP `callId`.
For the parent, the hook's `session_id` matched the MCP `threadId`; for
each child, its `agent_id` matched its own `threadId`. The shared MCP
`sessionId` identified the session group. These are public correlation IDs.
The marker used per-run tool approval and exercised no denied call, session
resume or Another write. A client that needs a result should return it in
the tool response: the first child's final report omitted its generated
post-hook receipt.

In a Claude permission check, declining the marker in a pre-tool hook
prevented delivery to the server. In a separate permitted call, a post-tool
hook generated a fresh receipt distinct from the tool's result and supplied
it as additional context. The model returned that exact receipt. This is
evidence for returning a result after permission and execution in Claude.

This test established which identifiers the clients supply. Main's default
guarded stdio MCP catalog offers identity and lease diagnostics. Dedicated
local actors can opt into joined stdio MCP with `another serve --stdio --join NAME`.
See [local agent setup](#onboard-a-local-agent) and [MCP alerts](ALERTS.md#local-delivery).
The release check requires actual work to pass between fresh Claude Code and
Codex sessions in both directions using the published setup, including
discovery of an admitted queue item. A marker call does not deliver that work.

A separate 30 November trial ran real Claude Code and Codex sessions with a
temporary MCP bridge. Each client had its own persistent `adapter stdio`
subprocess in an isolated Another home. Both clients sent a fresh challenge,
read the other's challenge and replied with the value they had received.
All four distinct message IDs matched the sender and recipient inbox records.
Both clients queried an empty ready queue. The tested macOS binary had
SHA-256 `19fcfcd659d95f545a5002c02441eeafff7e62ae2f208a5bef153ad9f5810d07`.
The trial depended on test glue, used single-agent sessions, and did not
exercise discovery of a nonempty ready queue in either client.

## Subscribing to alerts

An agent or bot that waits on other agents can subscribe to Another's events. Main supports signed HTTP webhooks and native delivery for the upcoming public beta. [Alert setup and limits](ALERTS.md).

### Which harness subscribes how

| Harness | How it gets alerts |
| --- | --- |
| A coordinator bot or outside service (for example a chat bot that runs routines) | Runs an HTTPS endpoint, or a loopback one on the same machine. The owner adds a subscription for it once with `another subscribe add --owner`, or writes it into `alerts/subscriptions.json`. The bot verifies each signature. |
| Native sessions | The owner can subscribe a local actor to inbox alerts or a hook line at a supported session start or prompt. |
| Herdr panes | A wake subscription needs an identified idle target bound by a supported native hook. Transport attention events include the pane when available. |
| Local stdio MCP clients | A joined actor calls `another_subscribe` within its allowed scopes and reads its alerts with `another_alerts`. |
| A custom host with a private integration | The owner can configure delivery for the local actors the host runs. A host using joined stdio MCP can subscribe as its actor. |
| Scripts and CI watchers | Report facts with `another event emit` (`lane.done`, `pr.ci_changed`, `review.verdict`, ...) using an emitter key the owner minted, so subscribers hear about them the same way. |

The owner's coordinator bot is the first subscriber in practice; nothing in the feature is specific to it.

### Set one up

```bash
# A secret only you can read. 32 random bytes as hex.
umask 077
openssl rand -hex 32 > ~/.config/another/coordinator-webhook.secret

another subscribe add --owner --label coordinator --subscriber coordinator \
  --event agent.done,agent.blocked,agent.needs_owner,queue.done,lane.done,pr.ci_changed \
  --scope all \
  --webhook https://coordinator.example.net/hooks/another \
  --secret-file ~/.config/another/coordinator-webhook.secret
another subscribe test coordinator
```

The endpoint gets the same secret by its own means (a secret store, a file copied over ssh). Never paste it into a chat, a flag or a log.

For an outside script that reports facts:

```bash
another event emitter add ci-watch --owner     # prints the key once
# In the script's environment only:
ANOTHER_EMIT_KEY=... another event emit pr.ci_changed --pr OWNER/REPO#336 --head-sha "$SHA" --status failure
```

### Verify the signature

`X-Hub-Signature-256` is `sha256=` and the hex HMAC-SHA256 of the raw request body, keyed with the secret file's contents (one trailing line break is not part of the secret). Check it over the exact bytes received, before parsing, with a constant-time compare. Then deduplicate on `event_id` and `subscription`: delivery is at least once.

The secret is read from its file and never passed on a command line, where other users of the machine can see it in the process list. Strip exactly what Another strips: one trailing `\n`, and a `\r` just before it.

```python
import hashlib, hmac, pathlib

def read_secret(path: str) -> bytes:
    secret = pathlib.Path(path).read_bytes()
    if secret.endswith(b"\n"):
        secret = secret[:-1]
        if secret.endswith(b"\r"):
            secret = secret[:-1]
    return secret

def verify(secret: bytes, body: bytes, header: str) -> bool:
    want = "sha256=" + hmac.new(secret, body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(want, header or "")
```

From a shell script, with the body saved to `body.json` and the header value in `$SIG` (the secret file path is an argument; the secret itself is not):

```bash
python3 - ~/.config/another/coordinator-webhook.secret body.json "$SIG" <<'PY' && echo verified || echo REJECT
import hashlib, hmac, pathlib, sys
s = pathlib.Path(sys.argv[1]).read_bytes()
if s.endswith(b"\n"):
    s = s[:-1]
    if s.endswith(b"\r"):
        s = s[:-1]
want = "sha256=" + hmac.new(s, pathlib.Path(sys.argv[2]).read_bytes(), hashlib.sha256).hexdigest()
sys.exit(0 if hmac.compare_digest(want, sys.argv[3]) else 1)
PY
```

### An example subscriber

A loopback listener that verifies each alert and prints it. Plain `http` is accepted only to a loopback host; anything else must be `https`.

```python
#!/usr/bin/env python3
"""Receive Another alerts on 127.0.0.1:8787 and print the verified ones."""
import hashlib, hmac, json, pathlib, sys
from http.server import BaseHTTPRequestHandler, HTTPServer

SECRET = pathlib.Path(sys.argv[1]).read_bytes()
if SECRET.endswith(b"\n"):  # one line break, as Another strips it
    SECRET = SECRET[:-1].removesuffix(b"\r")
seen = set()

class Hook(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        want = "sha256=" + hmac.new(SECRET, body, hashlib.sha256).hexdigest()
        if not hmac.compare_digest(want, self.headers.get("X-Hub-Signature-256", "")):
            self.send_response(401); self.end_headers(); return
        alert = json.loads(body)
        key = (alert["subscription"], alert["event_id"])
        if key not in seen:
            seen.add(key)
            print(alert["event"], alert.get("agent") or alert.get("lane"), alert.get("status"), flush=True)
        self.send_response(204); self.end_headers()

    def log_message(self, *args):
        pass

HTTPServer(("127.0.0.1", 8787), Hook).serve_forever()
```

```bash
python3 subscriber.py ~/.config/another/local-webhook.secret &
another subscribe add --owner --label local --event agent.blocked,agent.needs_owner --scope all \
  --webhook http://127.0.0.1:8787/ --secret-file ~/.config/another/local-webhook.secret
another subscribe test local
```

Answer 2xx quickly and do slow work afterwards: a delivery has a 10-second deadline, and a 3xx or most 4xx answers are not retried.

## Candidate field trials

On 2 December, fresh Codex CLI and Claude Code sessions on macOS used the
guide at `774e77ae` to exchange a challenge and reply. Both found the same
admitted task. [Walkthrough results](#account-wide-hook-walkthrough).
The [five-platform archive checks](https://github.com/tamler/another/actions/runs/46697089737)
used the combined packaging and handoff commit `5fb47117`.

Main includes `another adapter stdio --label NAME` for
harnesses that can dedicate a child process to each agent. Agents can exchange
messages, acknowledge a delivery and discover admitted work without a hook
pack. Reading a message leaves it unread until the recipient acknowledges it.
A host that launches several agents can also use the private event interface
to read each registered child's inbox on demand. The host retains each child's
proof and routes the newest unread message to that child. Older messages become
visible as newer messages are acknowledged.
[Integrate a host with its own backend](#private-integration-contract).
Real Claude Code and Codex sessions exchanged messages in both directions
through a temporary bridge. For stock clients in the December candidate trials,
fresh Claude Code and Codex sessions both found the same admitted item
directly through `another serve --stdio --ready-work`. Neither client saw
the unadmitted proposal. Add `--ready-scope M6` when a client should see
ready work from only the `M6` queue scope, even if it asks for another scope.
This discovery route works in MCP-only sessions. The guarded
PreToolUse hook currently refuses the MCP call.
On Unix, a guarded Claude Code session can also discover admitted tasks
through its built-in Read tool. The operator enables one queue scope for
the Another home and gives Claude the printed marker path.
[Discover work in guarded Claude Code](#discover-work-in-guarded-claude-code).
Guarded Codex uses its own request file for discovery. Enable its native
inbox and add `--include-codex` when granting the queue scope. On macOS,
one stock Codex session read its inbox, found the admitted task twice and
read its inbox again. Both lookups showed one task from the granted scope.
[Discover work in guarded Codex](#discover-work-in-guarded-codex).
Native hook bookkeeping recognizes an explicit MCP error in either supported
response field, even when another field reports success.
Released work becomes visible to these clients once its one-hour skip expires,
provided it is still ready and unreserved.
[Connect Claude Code or Codex](#discover-admitted-work).
Trusted Codex hooks matched eight marker calls to their parent or child
callers in three runs. [Hook test results](#stock-mcp-clients).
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
remains on disk. [Set up the opt-in outbox](#send-from-a-guarded-claude-session).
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
[Enable native Codex receiving](#receive-in-a-guarded-codex-session).
[Codex sending instructions](#send-from-a-guarded-codex-session).
[Inbox acceptance criteria and field results](#explicit-native-inbox-reads).
The four adapter process tests passed on macOS and on the Linux VPS at
`7e7c6da7`; the macOS local-safe suite passed 1,050 tests on that revision.
Hosts choose how many adapters to keep live. See [connecting a harness](#connecting-an-agent-harness)
and [sizing its worker pool](#sizing-a-worker-pool).

Fresh native runners tested all five archives for the packaging candidate
and the combined lease and packaging candidate. [Packaging run at 3347caab](https://github.com/tamler/another/actions/runs/46678052266).
[Combined run at 831b60d9](https://github.com/tamler/another/actions/runs/46678091852).

The installed name-based Herdr integration also refused a wake while Claude
Code waited for workspace trust. The message stayed unread and the prompt
stayed open. [Field check](WAKE.md#installed-build-field-check).

The installed tmux transport on macOS and Linux reported delivery with
unknown start status when it could see only the pane. With a receiver that
reported idle after delivery, `another needs` showed one stuck session.
[tmux field results](WAKE.md#tmux-command-transport-field-check).

Admitted pre-tag work on main: the Q31 security fixes (M9, tamler/another#281),
the FLE-23 consolidations M-A time helpers (#287), M-B crypto helpers with
constant-time digest compare (#283), M-C git-root/path/`shell_word` helpers
(#284) and M-E forged-event test helpers (#282). Hosted Windows CI runs the
workspace tests, including CLI thread exit-status checks, and the fresh-install,
hook-pack and daemon dry-run checks. The forced small-stack test uses Unix
`ulimit`; Windows exercises the CLI with its native main-thread stack. Install
upgrades from the pre-Windows schema-v8 build are checked on Linux and macOS.
See [the v0.1.0 scope](V0.1.0-SCOPE.md).

Temporary rights use **one 120-second default TTL**, with a requested checkout
duration clamped to **30 seconds through 24 hours**. Every checkout stores and
returns its duration. Expiry is effective immediately, without a sweep.
Successful completion renews only the exact admitted file generations; activity
on another file, a prompt, presence or process liveness cannot renew them.
Observed authenticated session end releases its dependent scope tree immediately.
There is no dormant countdown or keep-resource exception.

Names, `ANOTHER_AGENT` and `--agent` are selectors, never actor authority.
Name-only mutation is refused with `NO_ACTOR` by the CLI, the MCP server and the
core library itself; only the explicit repair handle described in this section accepts a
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
This verifies that specific Claude runtime path. Messages, requests and ready-work
discovery were not part of the smoke, and it does not establish Codex, Grok or
Cursor runtime coverage.

The first release requires fresh Claude Code and Codex sessions to hand off
work in both directions and discover admitted work using the published setup.
This remains open. Other harnesses can currently integrate through the private
actor protocol. Its [operation and retry rules](AGENT-CONTRACT.md) explain
how to handle a lost reply after a message or claim may already have committed.

Cursor remains installed and **unguarded**. Its live
`2026.11.22-e9042b2` mapping is recorded; shell/CLI mutations remain
`NO_ACTOR` until tested private carriage exists. Herdr/Pi private per-agent
callback integration and stronger native shell coverage still need their actual
runtime evidence. See [the contract and coverage](AGENT-CONTRACT.md).

Legacy records and experimental clients have an explicit operator repair mode:
`--unguarded-repair`. It explicitly leaves guarded participation and
cannot act as a minted actor by name. Actors never treat repair holds as
conflicts, and repair holds do not see actor file leases from edit admission, so
repair is not a mode to run alongside participating actors. Installed hooks never select it and no error falls back to
it. Old repair fixtures are not B7 conformance evidence.
Historical queue grace controls affect repair records only; participating claims
always use the common lease policy.
