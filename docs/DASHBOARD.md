# Local dashboard

A human view of one Another node: who is working, what they hold, and what they have said. It is part of the `another` binary. The page, its CSS and its script are embedded. Nothing is downloaded when you open it, and nothing is sent anywhere.

**Status:** The dashboard is present, but frozen for v0.1.0 and treated as experimental. It stays in the tree and gets only admitted security and data-loss fixes.

## Open it

While `another serve` is running on loopback without `--auth`:

```text
http://127.0.0.1:7466/ui
```

If agents talk to Another over stdio and no HTTP server is running, start a dashboard-only server. It uses the same database and does not take the MCP port:

```bash
another dashboard
```

That listens on `127.0.0.1:7468` and opens a browser. `--no-open` only prints the URL. `--bind` must be a loopback address. `--json` prints `{"url","mode"}` and does not open a browser.

`another serve --no-dashboard` leaves the UI off. `another serve --stdio` has no HTTP server, so no dashboard.

## What you see

- **Overview.** Counts for the last hour and the last day, who is live right now, and anything that wants a look (conflicting holds, stale requests, holds about to lapse).
- **Agents.** Program, project, unread messages, last seen. Presence is derived: **live** (active and seen within 10 minutes, or active with no last-seen time yet), **idle** (active and seen within 6 hours), otherwise **offline**. Offline for more than a day is folded away until you ask to see it. A busy install collects a lot of those.
- **Holds.** Who has which path, exclusive or shared, and when it lapses. Overlapping holds are marked. A clash with the same project name on another machine is a warning, not a lock.
- **Requests.** Open, claimed and stale, with sender and recipients. Closed ones stay behind a toggle.
- **Edits.** The last day of the edit hook's record: files it held for an agent before an edit, and edits it stopped because another agent held the file. Later edits under the same hold write nothing, so they are not listed. `another board` shows the same record per project from the command line; see [BOARD.md](BOARD.md).
- **Mail tab.** Threads, oldest message first inside a thread. Bodies of messages written on this node are shown. Messages that arrived from another node stay redacted.
- **Resources.** Live and lapsed leases: model servers, dev servers, ports, GPUs, containers, jobs.
- **Timeline.** Filter by text, agent, project, kind (`mail`, `request`, `hold`, `resource`, `session`, `federation`, `sync`, `system`) and a time range. Both `since` and `until` accept bare seconds, a duration relative to now such as `1d`, or an RFC 3339 time. Both filters reject event IDs. Use `since=all` to remove the lower bound. The Mail tab and timeline apply the same rules for showing message bodies.
- **Peers.** Paired nodes, if you federate. An empty list is a normal single machine.

The page keeps itself current with a server-sent event stream and falls back to polling.

## What you can change

The dashboard is read-only except for two actions, and only on the unauthenticated loopback server:

| Action | When |
|---|---|
| **Release hold** | The owner is offline, stale, or idle for at least 30 minutes. A clash with another hold is not enough while that owner is still here |
| **Expire request** | The request is open or claimed. It becomes `stale` and can still be claimed |

Each one asks for a confirm in the page. The request is a JSON body `{"confirm": true}` plus the header `X-Another-Confirm: 1`. `Origin` must be `http://` and the same port this process bound: `http://127.0.0.1:7466`, `http://localhost:7466`, or `http://[::1]:7466` when the server is on port 7466. A different port is refused. If the bind is not `127.0.0.1`, the exact bound host and port is accepted too (`http://127.0.0.2:7468`).

`Host` on the page, the read APIs, and the live stream must be `127.0.0.1`, `localhost`, or `[::1]` (with or without a port), or that exact bound address. `+80` and `0080` are not ports. A browser page on another name cannot read or submit them, including after DNS rebinding. The event log records the reason `dashboard`. Release is hidden when the hold's owner is not in the agent list.

Holds and requests that belong to another node are not yours to release or expire.

## Authenticated and remote servers

`another serve --auth` does not mount `/ui`. A tunnel in front of that port would otherwise publish the whole node, and loopback is not proof of a local human once a tunnel is involved.

`--dashboard` together with `--auth`, still on loopback, serves a **read-only** page and **omits message bodies**. Actions are not available. The process prints a warning, because a tunnel to that port would expose the redacted view. That view is node-wide: unlike a token's tools and feed ([REMOTE.md](REMOTE.md#what-a-connection-sees-of-holds)), it is not confined to any project globs. Treat it as a separate trust boundary, not as a privacy guarantee.

A federation-only listener (`--federation` without `--auth`) never mounts the dashboard, even with `--dashboard`. With both `--federation` and `--auth`, dashboard routes require a bearer token as well as the loopback Host check. Use a separate local dashboard listener for browser access.

`--dashboard` with a non-loopback `--bind` is refused, even when `--auth` and `--allow-remote-bind` are set.

`GET /activity` is unchanged: summaries and ids, never message bodies. The audit log still stores the size of a body, not the body.
