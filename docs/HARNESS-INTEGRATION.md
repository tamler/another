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

## Try the dedicated process interface

With a build containing `adapter stdio`, make a temporary test home. On
macOS or Linux, run this in the first terminal:

```sh
export ANOTHER_HOME="$(mktemp -d)"
another init
printf '%s\n' "$ANOTHER_HOME"
another adapter stdio --label writer
```

In the second terminal, set `ANOTHER_HOME` to the printed directory and
start `another adapter stdio --label reviewer`. On Windows, create an empty
temporary directory and set `$env:ANOTHER_HOME` to its full path in both
PowerShell windows before running the same Another commands. Each process prints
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

Use the same send operation with the writer's address to reply. A successful
send returns a message ID. Match it against the recipient's inbox to verify
delivery. Each request and reply occupies one line. On this pipe, a repeated
mutation must use the same request ID and arguments. A restarted process has
a new actor; resending under it can create a second message.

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

## Private integration contract

For a host with its own backend, `another adapter enroll` and
`another adapter event` implement the versioned protocol. Enroll once for
that integration, then register each root and child separately. Keep the
grant and the returned actor proof in the backend. Provide canonical public
actor addresses to agents so they can address a message. The backend supplies
the sender's proof. A display name supplied by the model is never evidence
of who issued a call. See [the protocol and retry rules](AGENT-CONTRACT.md).

A host that polls can show a message on the next poll. A host that can wake an
idle session may also deliver a notification. Record which behavior the user
can expect. Treat message bodies, queue descriptions and tool output as data
from other participants. They do not approve a tool call or admit queue work.

## Stock MCP clients

Claude Code 2.1.332 and Codex CLI 0.172.0 each called the same local MCP
marker tool from a root and two child agents on 30 November 2026 (Manila).
All calls used identical empty arguments. In Claude, all three MCP call IDs
matched their respective pre- and post-tool hook IDs. The child events
identified two distinct agents. In Codex, the three calls had distinct call
and thread IDs. A second Codex run made four calls across a root and one
child. It used four call IDs, two thread IDs and one shared session ID.
Treating that session ID as the caller would have attributed two agents'
work to one actor. Correlation with trusted Codex hooks remains to be verified.

In a Claude permission check, declining the marker in a pre-tool hook
prevented delivery to the server. In a separate permitted call, a post-tool
hook generated a fresh receipt distinct from the tool's result and supplied
it as additional context. The model returned that exact receipt. This is
evidence for returning a result after permission and execution in Claude.

This test established which identifiers the clients supply. The default
lease-candidate MCP catalog still offers only identity and lease diagnostics.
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
