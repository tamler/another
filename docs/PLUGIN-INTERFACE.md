# Plugin interface proposal

Status: this source tree implements the local owner-approved identity flow plus `another plugin feed read` and `another plugin feed post`. The wider design below is still not a frozen contract.

Current code today:

- approves, revokes, lists and shows local plugin identities in `plugins/plugins.json`
- authenticates one local credential file per plugin identity
- reads the local public feed with cursor, replay, and filters for event, status, project, projectless, agent and node
- posts bounded informational events back as `plugin.note`, `plugin.summary`, `plugin.report`, or the six existing public fact types, but only when the post names an approved project
- fails closed on invalid plugin config and reports that in `another doctor`
- keeps every `source: "plugin"` event local to the node and never wake-delivers it
- accepts source plugins: outside programs that report outside state through `another event emit` with an emitter key, including `health.down` and `publish.failed`

Still proposed, not implemented here:

- `another plugin presence snapshot`
- `another plugin delivery-log read`
- presence and orphan feed rows and liveness filters
- a persisted public feed projection beyond today's mapped local event rows

## Why this exists

Another already has two extension stories:

- `another <name>` runs an external command that the owner installed.
- alert subscribers receive signed events through webhooks, inbox, hooks, wake or local MCP.

The held work needs a third thing: approved external observers that can read Another's public feed, keep their own state, and post bounded information back for people and agents to read.

The interface stays small. Another remains a communication and information channel only. It does not become a job runner, plugin host, scheduler or agent manager.

## Hard boundary

A plugin may observe and report. It may never:

- start, stop, restart, route or schedule work
- propose, admit, claim, release or complete queue items
- create, claim, release or complete requests
- acquire, renew or release holds or leases
- edit subscriptions, wake targets, transport state, daemon state or hook installs
- execute a shell command through Another
- turn a received event into authority

Receiving an event never authorizes action.

The boundary stays enforced by design:

- reads are pull only
- Another never loads or runs plugin code
- plugin credentials grant only feed reads and bounded feed posts
- there is no callback, scheduler or command dispatch surface
- plugin posted events are always informational, never authority

## Model

A plugin is an external program or service that the owner runs however they want. Another never starts it and never assumes it is present.

Another only does four things for plugins:

1. approve a plugin identity
2. authenticate that identity
3. expose read only feed and state queries to that identity
4. accept bounded informational posts from that identity

This keeps the boundary clear:

- Another owns identity, signing, public projections, retention and delivery.
- The plugin owns polling, outside API calls, correlation, comparison, summarization and presentation.
- The owner owns process lifecycle.

## Source plugins

A source plugin reads state outside Another and reports it. It has no feed credential of its own. It uses the existing emitter path:

- the owner mints an emitter key with `another event emitter add NAME --owner`
- the program calls `another event emit TYPE ...` with the key in `$ANOTHER_EMIT_KEY`
- Another records the fact as `external.<type>` with actor `emitter:NAME`, and the feed and alerts show it with `source: "external"` and `emitted_by: "emitter:NAME"`

Why the emitter path and not a new plugin post type:

- A standalone status script already uses it. It becomes a source plugin without changing the event names, fields or identity it sends.
- One fact has one attribution. A second identity for the same source would split one source's facts across `emitter:NAME` and `plugin:NAME`.
- The emitter path already holds the fixed allowlist, the per-type field checks, the 4 KiB limit and the local-only rule. Nothing about it runs, schedules or calls back.

Emitted types: `lane.done`, `lane.blocked`, `lane.needs_input`, `review.verdict`, `pr.ci_changed`, `pr.mergeable`, `health.down` and `publish.failed`. The last two describe a problem and its end with one type and a fixed status: `health.down` takes `down` or `cleared`, and `publish.failed` takes `failed` or `cleared`. Both need `subject`, which names the service or job, so a `cleared` pairs with its `down` or `failed`. They may carry a one-line `summary`. This follows the detectors (`host.pressure` with `raised` and `cleared`), so one subscription hears a problem and its end. A separate cleared type would double the allowlist and make a subscriber name two types for one problem.

These two types are not in `post.events`. A plugin post must name an approved project, and health and publishing state is machine wide, so those facts come only through the emitter path. Plugins with a read grant for them can read them from the feed.

The source plugin owns its schedule, its outside API calls and its last state. It emits only on a change. Another never starts it, never polls for it and takes no action on what it reports.

## Registration and discovery

Registration is approval of an identity, not discovery of an executable.

Current owner record shape in `plugins/plugins.json`, editable later by helper commands:

```json
{
  "plugins": [
    {
      "name": "lane-watch",
      "created_at": "2026-12-13T09:00:00Z",
      "created_by": "owner",
      "paused": false,
      "read": {
        "projects": ["another"],
        "projectless": true,
        "events": [
          "lane.done",
          "queue.proposed",
          "queue.done",
          "review.verdict",
          "plugin.report"
        ],
        "agents": ["codex@another"],
        "nodes": ["mac-studio"],
        "statuses": ["approve", "request_changes", "done"]
      },
      "post": {
        "projects": ["another"],
        "events": [
          "review.verdict",
          "plugin.note",
          "plugin.summary",
          "plugin.report"
        ],
        "max_body_bytes": 16384,
        "max_posts_per_minute": 60
      }
    }
  ]
}
```

Rules:

- Another does not search `PATH`, load shared libraries or execute a manifest.
- A plugin name is a stable approved identity, for example `plugin:lane-watch`.
- Omitting `read` or `post`, or leaving either one empty, means deny that side of the interface.
- `post.events` may include only the six existing public fact types and `plugin.note`, `plugin.summary`, `plugin.report`.
- Core event families, including `agent.*`, `queue.*`, `process.*`, `host.*` and `alert.*`, are never grantable in `post.events`.
- `projectless: true` grants access to machine wide events whose public `project` is `null`.
- In the current CLI slice, every plugin post must name an approved project. Projectless plugin posts are refused.
- A broken or invalid `plugins/plugins.json` fails closed: plugin auth, reads and posts are refused until fixed, and `another doctor` reports the file and field.

## Authentication and transport

A plugin authenticates as an approved identity.

Implemented local CLI wire surface:

- `another plugin feed read --json`
- `another plugin feed post --json`

Still proposed, not implemented in this tree:

- `another plugin presence snapshot --json`
- `another plugin delivery-log read --json`

The implemented surface is local only CLI JSON. Loopback HTTP or MCP can wrap the same contract later, but are not required for the first agreement.

Credential model:

- the owner creates a plugin identity and a random secret bound to that identity
- Another prints the credential file path once
- only a verifier or hash is stored by Another
- revocation is immediate
- on Unix, `plugins/` is `0700` and each credential file is `0600`
- on Windows, the credential file must live under the private Another home and inherit that folder's ACL, the same rule alerts and adapter grants already use

A plugin identity is approved, authenticated and scoped, but it is never a claimant, worker or wake target.

## Public feed and state surfaces

The implemented feed read is not a raw dump of the main `events` table, but it is also not yet the persisted public projection described later in this document. Today it maps the current local public event rows into one envelope and serves the subset that exists on this node now: public external facts, `plugin.posted`, `queue.*`, `agent.done` and `alert.delivery_failed`.

### `plugin.feed.read`

Current request:

`plugin.feed.read(cursor?, replay?, events?, statuses?, projects?, projectless?, agents?, nodes?, limit?)`

Behavior:

- without a cursor, `replay=latest` returns no events and the current cursor
- `replay=from_start` replays from the oldest retained feed row the plugin may read
- with a cursor, read returns later matching events and the next cursor
- filters are additive and server side
- reads have no side effects and do not acknowledge anything
- a plugin keeps its own checkpoint outside Another

Today the cursor advances over the local mapped feed rows above. A later persisted public projection could append one ordered row for every feed visible event, including:

- public log backed events such as `queue.*` and `agent.done`
- public external facts such as `lane.done` and `pr.ci_changed`
- plugin posts
- synthetic attention changes such as `agent.blocked` and `agent.needs_owner`
- detector transitions such as `agent.stale`, `agent.hung`, `process.runaway`, `process.duplicate`, `host.pressure`
- presence and orphan transitions defined below
- `alert.delivery_failed`, which is already a public event

Successful and retried delivery log rows do not become feed events in slice 1. They stay in a separate read only state query so the feed remains decision oriented.

### `plugin.presence.snapshot`

Not implemented in the current CLI slice.

Presence should not require replaying every heartbeat from the start. A plugin that needs current state can ask for a bounded snapshot:

`plugin.presence.snapshot(projects?, projectless?, agents?, nodes?, liveness?, limit?)`

It returns the current visible presence and orphan state for matching actors. This is the bootstrap path for a terminal viewer or Server Ops plugin.

### `plugin.delivery-log.read`

Not implemented in the current CLI slice.

K needs retained delivery evidence, including successes and retries that are not public alert events today.

`plugin.delivery-log.read(after_seq?, subscription?, event?, limit?)`

This is read only operational state. It is local to the node, retained for a bounded window, and not wakeable.

## Event envelope

`plugin.feed.read` returns one public envelope shape for all feed rows. Fields that do not apply are `null` or omitted.

Canonical core example:

```json
{
  "cursor": "01M9...",
  "event_id": "01M9...",
  "ts": "2026-12-13T09:12:44.120Z",
  "event": "agent.orphaned",
  "source": "another",
  "emitted_by": null,
  "plugin": null,
  "project": null,
  "agent": "codex@another",
  "item": null,
  "scope": null,
  "lane": null,
  "pane": null,
  "pr": null,
  "head_sha": null,
  "status": "raised",
  "receipt_path": null,
  "subject": "codex@another",
  "summary": "joined actor lost liveness while leases or holds remained",
  "path": null,
  "node_id": "mac-studio",
  "actor_id": "act_01m9...",
  "session_epoch": 7,
  "pid": 43102,
  "process_started_at": "2026-12-13T08:57:01.000Z",
  "liveness": "orphaned",
  "leases": [
    {
      "lease_id": "lease_01m9...",
      "kind": "queue_claim",
      "project": "another",
      "key": "Q57",
      "expires_at": "2026-12-13T09:14:00.000Z"
    }
  ],
  "leases_more": 0,
  "holds": [
    {
      "hold_id": "hold_01m9...",
      "project": "another",
      "pattern": "docs/PLUGIN-INTERFACE.md",
      "expires_at": "2026-12-13T09:14:00.000Z"
    }
  ],
  "holds_more": 1
}
```

Additive envelope rules:

- `source` is one of `another`, `external` or `plugin`
- `emitted_by` carries `owner`, `emitter:<name>` or `plugin:<name>` where relevant
- `plugin` is set only on plugin posted events
- `node_id`, `actor_id`, `session_epoch`, `pid`, `process_started_at`, `liveness`, `leases`, `leases_more`, `holds`, `holds_more` are read only additive fields for presence and orphan rows and may also appear on related core rows later
- `leases` and `holds` are bounded lists; `leases_more` and `holds_more` report truncation so the envelope stays bounded
- plugin posted content appears in the feed as optional `title`, `body` and `refs` fields, but not in alert webhook or hook payloads

## Presence and orphan events

Three new read only core event types are part of this design:

- `agent.presence`
- `agent.orphaned`
- `agent.orphan_cleared`

Rules:

- only core emits them, always with `source: "another"`
- plugins can subscribe to them and filter them, but can never post them
- they never trigger queue, request, hold, lease, wake or cleanup actions
- `agent.presence` reports current observed liveness for a joined actor or approved session
- `agent.orphaned` reports that the actor is no longer live while leases or holds remain
- `agent.orphan_cleared` reports that the orphan flag cleared because the actor resumed, the session ended cleanly, or the guarded resources expired or were released by an explicit human or core path

Presence cadence in the feed:

- emit on join or first observation
- emit when `session_epoch`, `pid`, `process_started_at` or `liveness` changes
- emit when the bounded lease or hold summary changes
- emit at most one unchanged refresh every 5 minutes per live actor when a readable presence consumer exists

This keeps the feed bounded while still letting cold readers prove continuity with `plugin.presence.snapshot`.

Orphan detection availability:

- orphan checks run whenever the node has an approved reader or subscriber for presence or orphan families
- they do not depend on a webhook subscription in `alerts/subscriptions.json`
- detecting an orphan records information only; it never reaps, kills, releases or wakes

## Filters, permissions and subscriptions

Read filters and permission scopes support:

- `events`
- `statuses`
- `projects`
- `projectless`
- `agents`
- `nodes`
- `liveness`

Subscription targeting keeps existing scopes and adds:

- `plugin:NAME` for one plugin's posts
- `node:NODE_ID` for machine specific presence, orphan and host events

`agent.presence`, `agent.orphaned` and `agent.orphan_cleared` are subscribable through `another subscribe` with `all`, `agent:NAME`, `project:SLUG` and `node:NODE_ID` scopes. Presence delivery is for state transitions and bounded refreshes only, not raw heartbeats. None of these event types are delivered by wake.

## Post API

Plugins may post only bounded information. The post API is not general command execution.

Allowed event types:

- existing public fact types: `lane.done`, `lane.blocked`, `lane.needs_input`, `review.verdict`, `pr.ci_changed`, `pr.mergeable`
- plugin native information types: `plugin.note`, `plugin.summary`, `plugin.report`

Proposed request:

`plugin.feed.post(event, project?, scope?, lane?, pr?, head_sha?, status?, title?, summary?, body?, refs?, dedupe_key?)`

Rules:

- every plugin post is stored as `source: "plugin"` and `emitted_by: "plugin:<name>"`
- posting never changes queue, request, hold, lease, transport or daemon state
- `summary` is required, single line and at most 300 characters
- `title`, when present, is single line and at most 200 characters
- `body`, when present, is UTF 8 text up to 16 KiB after normalization, may be multi line, normalizes `CRLF` to `LF`, and rejects control and bidi override characters
- `refs` is an optional list of at most 20 typed public pointers such as PR, commit, queue item or relative file path, each item at most 200 characters
- raw URLs are out of scope in slice 1 so alert payloads never carry them by accident
- secrets, tokens, message bodies, command lines and receipt contents are invalid everywhere in a plugin post
- `dedupe_key` is optional, scoped to the plugin identity, retained for 7 days, and returns the existing event on exact replay; reusing the key with different normalized content fails with `CONFLICT`

## Delivery to subscribers

Plugin posts go through the same delivery system people already use for alerts: webhook, inbox, hook line and local MCP.

Wake rule:

- no `source: "plugin"` event is ever deliverable by wake
- this includes plugin posted `lane.done`, `lane.blocked`, `lane.needs_input`, `review.verdict`, `pr.ci_changed` and `pr.mergeable`
- only webhook, inbox, hook and local MCP may carry plugin posted events

Privacy rule:

- webhook, inbox, hook and wake style alert payloads stay metadata only
- they may include `event`, `status`, routing fields, `plugin`, `event_id`, `ts` and the bounded `summary`
- they do not include `title`, `body`, raw refs, URLs, secrets, queue text, command lines or receipt contents
- a read capable plugin can fetch the full post later by `event_id` through `plugin.feed.read`

## Error behavior

Keep errors small and explicit.

- `UNAUTHENTICATED`: missing, invalid or revoked credential
- `FORBIDDEN`: filter, project or post type outside the plugin's approval
- `CURSOR_GONE`: requested replay point is older than retained feed history
- `INVALID`: malformed field, status, PR, SHA, path, ref, body or scope
- `CONFLICT`: reused `dedupe_key` with different normalized content
- `TOO_LARGE`: request or reply would exceed the configured cap
- `PAUSED`: plugin identity exists but is paused by the owner
- `RATE_LIMITED`: write budget exceeded, default 60 posts per minute per plugin
- `UNAVAILABLE`: local projection or storage problem

Errors do not partially apply. A refused post appends nothing. A read either returns a stable batch and next cursor, or fails.

## Rebuilding the held items as plugins

| Held item | What it reads | What it posts | Why the interface is enough |
|---|---|---|---|
| E + F: lane or review files and GitHub PR state | External lane receipts, external review files, GitHub read only API, plus the public feed for dedupe and presence | The six existing public fact types | All observation stays outside Another. Another only authenticates the source and records the public facts. |
| Server Ops status collector | Lane receipts, Postiz publishing state, server health | `lane.*`, `health.down`, `publish.failed` through `another event emit` as a source plugin | The collector keeps its emitter key, event names and fields. Another records and delivers; it does not run or schedule the collector. |
| G + H: job brief record, lifecycle, artifacts and gate reports | `queue.*`, lane facts, review verdicts, PR facts, presence and earlier plugin posts | `plugin.note`, `plugin.summary`, `plugin.report` | The plugin correlates existing facts and adds bounded records. Core workflow stays unchanged. |
| J: report display and grouped owner updates | `plugin.report`, `plugin.summary`, `agent.blocked`, `agent.needs_owner`, `agent.presence`, `agent.orphaned`, `queue.*` | `plugin.summary` rollups addressed by subscription scope | Grouping and presentation stay in plugin logic. Another only delivers information. |
| K: compare signed delivery with FLE-43 | public feed rows plus `plugin.delivery-log.read` | `plugin.report` mismatch reports and cutover summaries | Comparison is read and report only. No transport or cutover action comes from the plugin. |
| L: document and exercise five owner handoffs | queue claim and release facts, presence, orphan flags, owner facing reports and explicit handoff notes | `plugin.note`, `plugin.summary`, `plugin.report` | The exercise is recorded as information. No special handoff command path is needed. |

## Why this serves the north star

The north star is: agents working in the same repo or across machines can find each other, talk to each other, and stay out of each other's way, with almost no setup.

This interface helps because plugins find the same signed public information stream other tools already use, talk back through the same event and delivery path, stay out of the way because they cannot claim or route work, and need only one approved identity and one local credential.

## Proposed first implementation slice

1. Owner approved local plugin identities with revocable credentials and fail closed `plugins/plugins.json` validation.
2. `plugin.feed.read` over one persisted public cursor with filters for event, status, project, projectless, agent, node and liveness.
3. `plugin.presence.snapshot` for current state bootstrap.
4. Read only core `agent.presence`, `agent.orphaned` and `agent.orphan_cleared` rows with the additive liveness, pid, process start, actor and bounded lease and hold fields.
5. `plugin.feed.post` for the six existing public fact types plus `plugin.note`, `plugin.summary` and `plugin.report`, with bounded summary, title, body and refs.
6. Subscription delivery for plugin posts and presence or orphan events by webhook, inbox, hook and local MCP, never by wake.
7. `plugin.delivery-log.read` for bounded local delivery evidence needed by K.

That slice is enough to move E and F out of core and to let G through L build on the same informational surface.

## Open questions for Jacob

1. Should plugin posted events federate like ordinary information, or stay local like today's `external.*` and `alert.*` records?
2. Should `agent.presence` refresh rows federate to a hub, or should cross machine Server Ops rely on node local readers only in the first slice?
3. Do we want successful and retried delivery log rows to stay in `plugin.delivery-log.read`, or should a later slice also project a public delivery summary feed?
4. Is the CLI JSON surface enough for slice 1, or should loopback HTTP be part of the first implementation contract?
5. Should full plugin post bodies and refs remain feed only forever, or do we eventually want a second authenticated fetch API for subscribers that do not have general feed read access?
