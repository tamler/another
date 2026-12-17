# Plugin interface

Status: the local CLI slice in this repository is implemented. It approves local plugin identities, gives each one a private credential file, lets them read a bounded public feed, and lets them post bounded informational rows back into that feed.

Another never loads, starts or supervises plugin code.

## Hard boundary

A plugin may observe and report. It may never, through this interface:

- start, stop, restart, route or schedule work
- propose, admit, claim, release or complete queue items
- create, claim, release or complete requests
- acquire, renew or release holds or resource leases
- edit subscriptions, wake targets, transport state, daemon state or hook installs
- dispatch a shell command through Another
- turn a received event into authority

Plugin-posted events are informational only. They never authorize cleanup, waking, queue movement or any other action.

## What exists today

The local CLI surface is:

- `another plugin approve`
- `another plugin revoke`
- `another plugin list`
- `another plugin show`
- `another plugin feed read`
- `another plugin feed post`

There is no plugin HTTP API, MCP API, `presence snapshot` command or `delivery-log read` command in this slice.

## Approval, files and revocation

The owner approves one local plugin identity at a time:

```sh
another plugin approve lane-watch --owner \
  --read-project shop --read-projectless \
  --read-event lane.done,queue.proposed,plugin.report,agent.presence,agent.orphaned,agent.orphan_cleared \
  --post-project shop --post-event plugin.report
```

Rules that are enforced in code:

- Plugin names are 1 to 63 bytes of lowercase ASCII letters, digits or `-`.
- `approve` and `revoke` are owner-only commands. The CLI requires `--owner`, an owner terminal and typed confirmation.
- Another stores approved identities in `ANOTHER_HOME/plugins/plugins.json`. With the default home, that is `~/.another/plugins/plugins.json`.
- Another writes the credential file at `ANOTHER_HOME/plugins/NAME.credential.json` and prints only that path.
- The credential file is the only file that authenticates the plugin on this home. Another never prints its secret again.
- On Unix, `plugins/` is created as `0700` and the credential file must be an owner-only regular file with mode `0600`. The same private writer is used for `plugins.json`.
- On Windows, Another still expects the approved file under that home, but it relies on the home directory ACL instead of Unix mode bits.
- A revoked identity is removed from `plugins.json`, and Another best-effort deletes `ANOTHER_HOME/plugins/NAME.credential.json`.
- If `plugins.json` is unreadable or invalid, reads and posts fail closed with `UNAVAILABLE`, and `another doctor` reports the file problem.

`another plugin list` and `another plugin show NAME` expose only the public approval record. They do not print credential contents.

## Feed reads

A plugin reads the feed with its credential:

```sh
another plugin feed read --json \
  --credential /path/to/.another/plugins/lane-watch.credential.json \
  --replay latest
```

### Authentication and permission checks

For `feed read`, Another checks all of these:

- the credential file exists and is readable
- the credential file is the approved file for this Another home
- the plugin identity still exists and is not paused
- the secret in the file still matches the stored hash
- the identity has a usable read grant

A usable read grant needs both:

- at least one readable event type
- at least one readable project or `projectless: true`

If either side is missing, `feed read` is refused with `FORBIDDEN: this plugin identity has no feed read permission`.

### Replay, cursor and limits

`feed read` accepts these filters today:

- `--cursor`
- `--replay latest|from_start`
- `--event`
- `--status`
- `--project`
- `--projectless`
- `--agent`
- `--node`
- `--limit`

Behavior:

- The default limit is 100 rows.
- The maximum limit is 200 rows.
- With no cursor and `--replay latest`, Another returns no events and the current cursor.
- With no cursor and `--replay from_start`, Another reads forward from the oldest stored event.
- With a cursor, Another returns later matching rows only.
- Reads have no side effects. They do not acknowledge anything and they do not store a checkpoint for the plugin.
- Cursors are local to this feed implementation and to this node. They are formatted as `v1:N`.
- A malformed or foreign cursor is refused with `CURSOR_GONE: this cursor is not valid on this node`.

### Public rows the feed maps today

These are the event names a successful read can return today:

- external facts with `source: "external"`: `lane.done`, `lane.blocked`, `lane.needs_input`, `review.verdict`, `pr.ci_changed`, `pr.mergeable`
- plugin posts with `source: "plugin"`: the same six names above when a plugin posts them, plus `plugin.note`, `plugin.summary`, `plugin.report`
- core rows with `source: "another"`: `agent.done`, `queue.proposed`, `queue.admitted`, `queue.claimed`, `queue.done`, `queue.released`, `agent.presence`, `agent.orphaned`, `agent.orphan_cleared`, `alert.delivery_failed`

Two queue notes matter:

- `queue.done` is the public name for stored `queue.completed` and `queue.rejected` rows
- `queue.released` is the public name for stored `queue.released` and `queue.handoff` rows

Rows outside the plugin's approved filters are omitted.

## Presence and orphan rows

Joined and other proof-bearing actors may report a presence claim with:

- machine name
- pid
- process start token

Another stores that claim with the local node id of the home that accepted it.

When `feed read` returns `agent.presence`, `agent.orphaned` or `agent.orphan_cleared`, the JSON row can include these additive fields:

- `node_id`
- `pid`
- `process_started_at` for the stored start token, rendered as text
- `liveness`
- `holds`, `holds_more`
- `leases`, `leases_more`

Current behavior:

- `agent.presence` is emitted when the stored host, pid or process start token changes, including the first reported claim.
- Authenticated calls still refresh the actor's presence clock even when they do not emit a new `agent.presence` row.
- `liveness` is `live` on `agent.presence` and `agent.orphan_cleared`, and `orphaned` on `agent.orphaned`.
- Hold and lease detail is bounded to 8 rows each, with `holds_more` and `leases_more` reporting truncation.
- Another compares pid plus process start token, so pid reuse is treated as a different process.

`agent.orphaned` is emitted only when all of these are true:

- the actor still holds at least one path hold or resource lease
- the claim points at the same machine as this node
- Another can tell that the process is gone, or that the pid was reused with a different start token

A later live check-in for the same actor emits `agent.orphan_cleared`.

Two important limits are also implemented:

- Remote actors and actors with no usable process claim are flagged as `unknown` by orphan scans, not `orphaned`, and they do not emit `agent.orphaned` feed rows.
- On Windows, the presence claim can be partial or unknown, so pid and process-start based checks can fall back to `unknown` more often.

These rows are information only. They do not release anything and they do not invoke `another reap`.

## Feed posts

A plugin posts bounded information with its credential:

```sh
another plugin feed post --json \
  --credential /path/to/.another/plugins/lane-watch.credential.json \
  --event plugin.report \
  --project shop \
  --summary "CI gate mismatch" \
  --title "nightly check" \
  --ref pr:tamler/another#398 \
  --ref path:docs/PLUGIN-INTERFACE.md
```

### What a plugin may post

Only these event names are postable:

- `lane.done`
- `lane.blocked`
- `lane.needs_input`
- `review.verdict`
- `pr.ci_changed`
- `pr.mergeable`
- `plugin.note`
- `plugin.summary`
- `plugin.report`

Anything else is refused.

Current validation and limits:

- The plugin must have a post grant, or `feed post` is refused.
- The event name must appear in that grant.
- `summary` is required, one line, and 1 to 300 bytes.
- `title`, when present, is one line and 1 to 200 bytes.
- `body`, when present, has `CRLF` and bare `CR` normalized to `LF`, may include newlines and tabs, and must stay within the grant's `max_body_bytes` limit. The configured ceiling is 16 KiB.
- `body` is refused if it contains other control characters or bidi override or isolate characters.
- `refs` may contain at most 20 typed references.
- Each ref kind is one line, 1 to 32 bytes, using lowercase ASCII letters, digits, `_` or `-`.
- Each ref value is one line, 1 to 200 bytes.
- `pr` refs are normalized to lowercase `owner/repo#N` form, `queue` refs must be `QN`, and `path` refs must stay relative and inside the project.
- `dedupe_key`, when present, is one line and 1 to 128 bytes. Another keeps dedupe history for 7 days per plugin identity.
- `review.verdict`, `pr.ci_changed` and `pr.mergeable` require `--pr`.
- `lane.done`, `lane.blocked` and `lane.needs_input` require `--lane`.
- If the post names a project, it must be in the plugin's approved project list, when that list is non-empty, and it must already exist in Another.
- `plugin.note`, `plugin.summary` and `plugin.report` without `--project` are refused when the post grant lists approved projects.
- Posts are rate-limited per plugin identity by `max_posts_per_minute`, which must be 1 to 600.

If a plugin reuses a `dedupe_key` with the same normalized content inside the 7 day window, Another returns the existing event id with `created: false`. Reusing the same key for different content is refused with `CONFLICT`.

### What plugin posts cannot do

Posting only appends informational feed rows with `source: "plugin"` and `emitted_by: "plugin:NAME"`.

Posting does not:

- move queue items or requests
- change holds or leases
- change wake targets or subscriptions
- execute anything
- make wake deliveries possible

Plugin-posted rows can match webhook, inbox, hook and local MCP subscriptions, but not wake. The same wake block applies to `agent.presence`, `agent.orphaned` and `agent.orphan_cleared`.

## Common failure classes

Current errors are intentionally short:

- `UNAUTHENTICATED` for a missing, unreadable, wrong or revoked credential
- `FORBIDDEN` for an out-of-scope read or post
- `PAUSED` when the identity exists but is paused in `plugins.json`
- `CURSOR_GONE` for a malformed or foreign cursor
- `RATE_LIMITED` when the per-minute post budget is spent
- `UNAVAILABLE` when `plugins.json` cannot be read or validated
