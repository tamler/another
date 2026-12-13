# Plugin interface proposal

Status: design only for the held E to L work. This is not an implemented or frozen contract.

## Why this exists

Another already has two extension stories:

- `another <name>` runs an external command that the owner installed.
- alert subscribers receive signed events through webhooks, inbox, hooks, wake or local MCP.

The held work needs a third thing: approved external observers that can read Another's event feed, keep their own state, and post information back for people and agents to read.

The interface should stay small. Another remains a communication and information channel only. It does not become a job runner, plugin host, scheduler or agent manager.

## Goals

- Let an approved plugin read a stable public event envelope with a cursor.
- Let a plugin replay history and filter by type, status and project.
- Let a plugin post facts, reports, notes and summaries.
- Reuse Another's existing event log, subscriptions and signed identities where possible.
- Keep setup small enough that a plugin can be a normal script or service the owner starts outside Another.

## Non goals

- No plugin loader or PATH discovery beyond the existing `another <name>` command dispatch.
- No process start, stop, restart, cleanup, chaining or scheduling hooks.
- No command dispatch into queue, requests, holds, wakes, transport control, reaping or daemon control.
- No policy engine and no raw database contract.

Receiving an event never authorizes action.

## Model

A plugin is an external program or service that the owner runs however they want. Another never starts it and never assumes it is present.

Another only does three things for plugins:

1. approve a plugin identity;
2. let that identity read the public event feed;
3. let that identity post bounded information back into the feed.

This keeps the boundary clear:

- Another owns facts, identity, signing, storage and delivery.
- The plugin owns polling, external API calls, comparison logic, summarization and presentation.
- The owner owns process lifecycle.

## Registration and discovery

Registration is approval of an identity, not discovery of an executable.

Proposed owner record, stored in an owner-only file such as `plugins/plugins.json` and later editable by helper commands:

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
        "events": ["lane.done", "lane.blocked", "lane.needs_input", "review.verdict"]
      },
      "post": {
        "events": ["lane.done", "lane.blocked", "lane.needs_input", "review.verdict", "plugin.report"],
        "projects": ["another"]
      }
    }
  ]
}
```

Rules:

- Another does not search `PATH`, load shared libraries or execute a manifest.
- A plugin name is a stable approved identity, for example `plugin:lane-watch`.
- The owner can pause or revoke a plugin without touching the external process.
- `another plugin list` and `another plugin show NAME` can later report approved identities. They do not promise the binary exists or is healthy.

## Authentication

A plugin authenticates as an approved identity.

Smallest viable model:

- the owner creates the identity;
- Another prints a credential file path once, like `join` does today;
- the credential is scoped to that plugin identity only;
- only a hash or public verifier is stored;
- the owner can revoke it at any time.

Emitter keys are not enough because they can only post narrow external facts and do not authorize feed reads. `another join` is not right either because a joined actor looks like a worker with presence and session state.

A plugin identity is approved, authenticated, and read or post scoped, but it is never a claimant, worker or wake target.

## Event envelope

The feed should expose the same public fields alert subscribers already receive, plus cursoring metadata. A plugin does not read raw event-log rows, message bodies, queue text, secrets or receipt contents.

Proposed envelope:

```json
{
  "cursor": "01M9...",
  "event_id": "01M9...",
  "ts": "2026-12-13T09:12:44.120Z",
  "event": "pr.ci_changed",
  "source": "another",
  "emitted_by": null,
  "plugin": null,
  "project": "another",
  "agent": null,
  "item": null,
  "scope": null,
  "lane": null,
  "pane": null,
  "pr": "tamler/another#387",
  "head_sha": "40f2ef5",
  "status": "success",
  "receipt_path": null,
  "subject": null,
  "summary": null,
  "path": null
}
```

Notes:

- `cursor` is opaque and monotonic on one node.
- `event_id` stays stable for dedupe.
- `source` is one of `another`, `external`, or `plugin`.
- `emitted_by` carries `owner`, `emitter:<name>` or `plugin:<name>` where relevant.
- `plugin` is only set on plugin-posted information.
- Existing alert fields stay byte compatible where possible so webhook consumers and plugin readers see the same public shape.

## Read API

The interface is pull only. Another never calls plugin code.

Proposed operation:

`plugin.feed.read(cursor?, replay?, events?, statuses?, projects?, limit?)`

Behavior:

- without a cursor, `replay=latest` returns no events and the current cursor;
- `replay=from_start` replays from the oldest retained event the plugin may read;
- with a cursor, read returns later matching events and the next cursor;
- filters are additive and server-side;
- reads have no side effects and do not acknowledge anything;
- a plugin keeps its own checkpoint outside Another.

First-slice filters: exact `events`, `statuses` and `projects`.

## Post-information API

Plugins may post only bounded information. The post API is not general command execution.

Two families are enough:

1. existing observed fact types, for source-style plugins:
   - `lane.done`
   - `lane.blocked`
   - `lane.needs_input`
   - `review.verdict`
   - `pr.ci_changed`
   - `pr.mergeable`
2. plugin-native information types:
   - `plugin.note`
   - `plugin.summary`
   - `plugin.report`

Proposed operation:

`plugin.feed.post(event, project?, scope?, lane?, pr?, head_sha?, status?, title?, summary?, body?, refs?, dedupe_key?)`

Rules:

- all fields are validated the same way `event emit` validates public facts today;
- `body` is bounded plain text or Markdown, size capped;
- `refs` is a bounded list of public pointers such as PR, commit, queue item, file path or URL;
- `dedupe_key` is optional and idempotent per plugin identity;
- a post is recorded as a signed event with `source: "plugin"` and `emitted_by: "plugin:<name>"`;
- the post does not change queue, request, hold or transport state.

The plugin post path is for information only. A posted `success`, `approve`, `done` or `merged` line is evidence for a human or another reader. It is never authority to merge, release, admit, claim, wake or clean up.

## Delivery to subscribers

Plugin posts should go through the same delivery system people already use for alerts: webhook, inbox, hook line and local MCP.

Subscriptions match by event type and existing scopes, plus one new optional scope form, `plugin:NAME`, for subscribers that want reports from one plugin only.

First-slice restriction: `plugin.note`, `plugin.summary` and `plugin.report` are deliverable by webhook, inbox, hook and local MCP, but not by wake. That keeps plugin output informational.

## Permissions

Each approved plugin identity carries explicit permissions:

- readable projects
- readable event types
- postable event types
- postable projects
- optional size caps lower than the global maximum

Denied by design:

- queue propose, admit, next, release, done
- request create, claim, release, complete, cancel
- hold acquire, renew, release
- wake, transport, daemon, reap, setup, hook install, external command dispatch
- subscription edits
- detector, source or scheduler control
- any process execution through Another

A plugin can be very trusted by the owner as a local program. The interface still refuses these operations so the trust boundary stays simple and reviewable.

## Error behavior

Keep errors small and explicit.

- `UNAUTHENTICATED`: missing, invalid or revoked credential
- `FORBIDDEN`: filter, project or post type outside the plugin's approval
- `CURSOR_GONE`: requested replay point is older than retained history
- `INVALID`: malformed event, field, status, PR, SHA, path, body or dedupe key
- `TOO_LARGE`: payload or reply would exceed the interface cap
- `PAUSED`: plugin identity exists but is paused by the owner
- `RATE_LIMITED`: write budget exceeded
- `UNAVAILABLE`: local dispatcher or storage problem

Errors do not partially apply. A refused post appends nothing. A read either returns a stable batch and next cursor, or fails.

## Hard boundary: what the interface refuses

This interface refuses to:

- run a plugin when an event arrives;
- run any shell command on a plugin's behalf;
- start or stop a lane, review or CI job;
- schedule a follow-up run;
- restart a failed session;
- route mail or claims to a worker automatically;
- chain one plugin's output into another command;
- clean up worktrees, processes, resources or subscriptions.

How it stays refused:

- pull reads only, no callback execution path;
- no plugin host inside the daemon;
- no transport, wake, queue, request or hold permissions in a plugin credential;
- no "on event do X" config surface;
- plugin-posted information is never treated as authority by core commands.

## Rebuilding the held items as plugins

| Held item | What it reads | What it posts | Why the interface is enough |
|---|---|---|---|
| E + F: lane or review files and GitHub PR state | External lane receipts, external review files, GitHub read-only API; optionally the feed for dedupe checkpoints | The six existing fact types: `lane.done`, `lane.blocked`, `lane.needs_input`, `review.verdict`, `pr.ci_changed`, `pr.mergeable` | All observation stays outside Another. Another only authenticates the source and records the public facts. No built-in source watcher is needed. |
| G + H: job brief record, lifecycle, artifacts and gate reports | `queue.*`, lane facts, review verdicts, PR facts, and earlier `plugin.note` or `plugin.report` entries | `plugin.note` for the brief record, `plugin.summary` for lifecycle ticks, `plugin.report` for artifacts and gates | The plugin can correlate existing events and add its own bounded records. Core state stays unchanged. |
| J: report display and grouped owner updates | `plugin.report`, `plugin.summary`, `agent.blocked`, `agent.needs_owner`, `queue.*` | `plugin.summary` rollups addressed by subscription scope, plus optional per-project owner digests | Grouping and presentation are plugin logic. Another already knows how to deliver subscribed information. |
| K: compare signed delivery with FLE-43 | alert delivery events and logs exposed through the public feed, plus plugin-posted copies of watcher observations during the overlap window | `plugin.report` mismatch reports, pass or fail summaries, cutover evidence | Comparison is analysis, not orchestration. The plugin reads, compares and reports. Another takes no cutover action. |
| L: document and exercise five owner handoffs | queue claim and release events, owner-facing reports, and explicit handoff notes posted through the same interface during the exercise | `plugin.note` checklist steps, `plugin.report` exercise results, and `plugin.summary` owner-facing recap | The exercise is recorded as information. No special handoff workflow needs to be wired into core commands. |

## Why this serves the north star

The north star is: agents working in the same repo or across machines can find each other, talk to each other, and stay out of each other's way, with almost no setup.

This interface helps because plugins find the same signed feed other tools already use, talk back through the same event and subscription path, stay out of the way because they cannot claim or route work, and need only one approved identity and one credential.

## Proposed first implementation slice

1. Owner-approved local plugin identities with revocable credential files.
2. One pull read operation over the public event envelope with cursor, replay and filters for type, status and project.
3. One post operation for the six existing fact types plus `plugin.report`.
4. Subscription matching for plugin posts using existing scopes and the new `plugin:NAME` scope.
5. No wake delivery, plugin loader, scheduler or remote auth in the first slice.

That slice is enough to move E and F out of core and to let G through L build on the same interface.

## Open questions for Jacob

1. Should plugin-posted events federate like ordinary information, or stay local like today's `external.*` and `alert.*` records?
2. Is the first slice local-only by design, or should an owner-approved remote token be in scope from day one?
3. Should `plugin.note` and `plugin.report` allow Markdown with links, or plain text only?
4. Should plugins be allowed to post the six existing fact types directly, or should those remain exclusive to owner and emitter keys with plugins limited to `plugin.*`?
5. Is `plugin:NAME` enough for subscriber targeting, or is a second scope such as `report:KIND` worth the added surface?
