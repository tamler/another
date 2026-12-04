# External subagent alerting (public beta)

An agent that waits on another agent should be told when something happens, not poll for it. Alerting lets any agent, harness or outside bot subscribe to Another's events and receive each one as a signed HTTP webhook. Claude Code, Codex, Grok, Herdr, a custom host or a coordinator bot can all use it the same way; nothing in it is specific to one subscriber.

This is a **public beta** in v0.1.0. The event names, the webhook body and the signature are meant to stay; the limits at the end of this page are real and are stated plainly. The decision is recorded in [DECISIONS.md](DECISIONS.md) ("External subagent alerting") and the scope row in [V0.1.0-SCOPE.md](V0.1.0-SCOPE.md).

```bash
# The owner, at a terminal: tell a bot when any lane finishes or a PR's CI changes.
another subscribe add --owner --label lanes \
  --event lane.done,lane.blocked,pr.ci_changed,agent.blocked \
  --scope all \
  --webhook https://bot.example.net/another \
  --secret-file ~/.config/another/bot-webhook.secret
another subscribe test lanes        # one signed alert.test, now
another subscribe list              # with delivered / waiting / failed counts
another subscribe log               # time, subscription, event, outcome, HTTP status
```

The daemon (`another serve`, or `another daemon install`) delivers in the background. Where no daemon runs, `another subscribe flush` runs one delivery pass.

## How it works

1. Commands do their work and append events to the signed event log, as they always have. They never read or wait on alerting, so a subscriber that is down, slow or misconfigured cannot block or fail them.
2. Every two seconds the daemon reads the log after the point it last reached, turns events into alerts, and matches them against the subscriptions. It also watches agent sessions for the same attention reasons `another needs` shows.
3. A matching alert is written to a durable outbox (one row per subscription, event and channel) and delivered from there. The outbox survives a restart.
4. A delivery that cannot get through is retried with backoff. When it gives up, Another records an `alert.delivery_failed` event; `another doctor` and `another needs` show the subscription.

Turning alerting on does not replay history: the first pass starts at the end of the log, and a new subscription gets only events after it was created.

## Event types

Names are stable. `another subscribe types` prints this list.

| Type | When | Notable fields |
|---|---|---|
| `agent.done` | An agent's session ended (`session.ended`) | `agent`, `project` |
| `agent.blocked` | A session is blocked waiting for input: the `blocked` reason of `another needs` | `agent`, `pane`, `status: "blocked"` |
| `agent.needs_owner` | A session needs the owner for another reason of `another needs` and `another transport status --attention`: `stuck`, `gone`, `unknown`, `no_answer`, `undelivered` | `agent`, `pane`, `status` (the reason) |
| `queue.proposed` | A queue item was proposed | `item` (for example `Q12`), `scope`, `agent` |
| `queue.admitted` | An item was admitted and is ready | `item`, `scope` |
| `queue.claimed` | An item was claimed | `item`, `scope`, `agent` |
| `queue.done` | An item was closed | `item`, `scope`, `status: "completed"` or `"rejected"` |
| `queue.released` | A claim was given back or handed off | `item`, `scope`, `status: "released"` or `"handoff"` |
| `lane.done` | Emitted: a lane finished | `lane`, `receipt_path`, `status` |
| `lane.blocked` | Emitted: a lane is blocked | `lane`, `status` |
| `lane.needs_input` | Emitted: a lane needs input | `lane`, `status` |
| `review.verdict` | Emitted: a review verdict was written | `status` (for example `approve`), `pr`, `head_sha` |
| `pr.ci_changed` | Emitted: a pull request's CI state changed | `pr`, `head_sha`, `status` |
| `pr.mergeable` | Emitted: a pull request's mergeable state | `pr`, `head_sha`, `status` |
| `alert.test` | Sent only by `another subscribe test`, to that one subscription | |

An agent session alert fires once per episode: when the reason appears or changes, not again while it lasts. A session that recovers and is blocked again is a new episode.

The queue has no `blocked` state in v0.1.0. A blocked claimer shows as `agent.blocked` for its session, or as `lane.blocked` if the lane emits it.

### Emitting facts from outside

Some facts start outside Another: a lane's receipt file, a review verdict, a pull request's CI state on GitHub. `another event emit` records them so subscriptions are told through the same path:

```bash
export ANOTHER_EMIT_KEY=...   # from `another event emitter add ci-watch --owner`, shown once
another event emit pr.ci_changed --pr tamler/another#336 --head-sha 5b04c2e0 --status success
another event emit lane.done --lane lane-a --receipt-path /home/me/.lanes/lane-a/DONE.md --status completed
```

- Only the six emitted types above can be emitted. Another's own types (`agent.*`, `queue.*`, `alert.*`) cannot: an emitted fact is stored as `external.<type>`, and the dispatcher reads only those six from that prefix. A row of any other `external.*` kind is ignored.
- An emitted fact is attributed. With a key it is recorded as `emitter:<name>`; with `--owner` at a terminal, as `owner`. The webhook body carries it as `emitted_by` and `source: "external"`, so a subscriber can tell a fact Another observed from one an emitter reported.
- Values are checked: one line each, no control characters, `--head-sha` 7 to 64 hex digits, `--status` one lowercase word, `--pr` as `OWNER/REPO#N`, `#N` or `N`. The whole fact is at most 4 KiB.
- Emitter keys are minted and removed by the owner (`another event emitter add|remove NAME --owner`) and read only from `$ANOTHER_EMIT_KEY`, never from a flag. Only a hash is kept.

## Subscriptions

A subscription has an id, a label, a subscriber (who the alerts are for), event types, scopes and a channel. They live in `alerts/subscriptions.json` in the Another home, a file the owner can read and edit:

```json
{
  "subscriptions": [
    {
      "id": "sub_01kbx...",
      "label": "lanes",
      "subscriber": "coordinator-bot",
      "created_by": "owner",
      "created_at": "2026-12-04T09:00:00.000Z",
      "events": ["lane.done", "pr.ci_changed"],
      "scopes": ["all"],
      "channels": [
        {"kind": "webhook", "url": "https://bot.example.net/another", "secret_file": "/home/me/.config/another/bot-webhook.secret"}
      ],
      "paused": false
    }
  ]
}
```

A hand-written entry needs `id`, `label`, `subscriber`, `events`, `scopes` and `channels`. An entry without `created_by` is shown as `config`. A file that does not parse, or a file that is missing while deliveries wait, stops all queueing and delivery until it is fixed or put back (waiting deliveries stay queued and are not failed; removing a subscription with `another subscribe remove` rewrites the file, and only then are its waiting deliveries failed as removed); `another doctor` fails its `alerts` row and says which file.

| Command | What it does |
|---|---|
| `another subscribe add --owner --label L --event T[,T] --scope S[,S] --webhook URL --secret-file PATH` | Add a subscription. Checks the types, scopes, URL and secret file first |
| `another subscribe list` / `show L` | Subscriptions, with delivered, waiting and failed counts. A URL is shown as scheme, host and port only |
| `another subscribe pause L --owner` / `resume L --owner` | Stop and restart queueing alerts for it |
| `another subscribe remove L --owner` | Remove it; its waiting deliveries are dropped |
| `another subscribe test L` | Send one signed `alert.test` now; exits 1 if it was not delivered |
| `another subscribe log [--subscription L] [--limit N]` | The delivery log |
| `another subscribe flush` | One delivery pass, where no daemon runs |
| `another subscribe types` | The event types |

### Scopes and who may subscribe

| Scope | Matches |
|---|---|
| `all` | Every event |
| `agent:NAME` | An agent: `name@project` exactly, or `name` in any project. Emitted facts match on `lane` too |
| `project:SLUG` | Every event of one project |
| `queue:SCOPE_ID` | Queue items with that scope id, for example `queue:M7` |
| `pr:OWNER/REPO#N` | One pull request. `pr:#N` matches that number in any repository |

A subscription matches when any of its scopes do. Authority follows [AGENT-CONTRACT.md](AGENT-CONTRACT.md): contract-minted actors authorize actions and names are selectors only.

- **The owner** may subscribe anything. On the command line that is `--owner` at a terminal with a typed yes, the same rule as queue admission. Editing `subscriptions.json` is also the owner's act.
- **An agent** may subscribe only to what it may read: itself (`agent:` its own address, the default), its own project, queue scopes and pull requests. Not `all`, not another agent, not another project. On the command line a name is authority only under `--unguarded-repair`, as for every other name-selected change; without it, `--agent` is refused with `NO_ACTOR`. An agent may pause, resume or remove only subscriptions it created.

## Webhook delivery

Each alert is one `POST` with `Content-Type: application/json` and these headers:

| Header | Value |
|---|---|
| `X-Hub-Signature-256` | `sha256=` and the lowercase hex HMAC-SHA256 of the exact body bytes, keyed with the secret file's contents |
| `X-Another-Event` | The event type |
| `X-Another-Delivery` | The event id (stable across retries) |

The body (fields that do not apply are `null`):

```json
{
  "event": "pr.ci_changed",
  "lane": "lane-a",
  "pane": null,
  "pr": "tamler/another#336",
  "head_sha": "5b04c2e0",
  "status": "success",
  "receipt_path": null,
  "ts": "2026-12-04T09:12:44.120Z",
  "subscription": "sub_01kbx...",
  "event_id": "01KBX...",
  "agent": null,
  "project": null,
  "item": null,
  "scope": null,
  "source": "external",
  "emitted_by": "emitter:ci-watch"
}
```

It never carries a message body, an item's title or text, a URL or a secret. Verify the signature before you parse the body, with a constant-time compare; [HARNESS-INTEGRATION.md](HARNESS-INTEGRATION.md#subscribing-to-alerts) has shell and Python versions. Deduplicate on `event_id` and `subscription`: delivery is at least once.

### Retry policy

| Outcome | What happens |
|---|---|
| 2xx | Delivered |
| 3xx | Failed at once. Redirects are never followed |
| 408, 429, 5xx, no answer (refused, timeout, TLS error) | Retried |
| Other 4xx | Failed at once |
| Secret file unreadable or loosened | Retried, so it can be fixed in time; nothing is sent |

Retries wait 5 seconds, then double each time up to 5 minutes, with jitter (each wait is between half and all of that). After 8 attempts the delivery is failed and an `alert.delivery_failed` event is recorded with the subscription, the event, the attempts and the last HTTP status. One attempt has a 10-second deadline, and the wait before a retry counts from the answer.

At most 30 deliveries per subscription and 120 in all go out in any minute. More wait for the next minute; nothing is dropped. An event is queued once per subscription and channel, so re-reading the log never sends it twice. A delivery being sent is claimed by the dispatcher sending it, so two dispatchers on one home (the daemon and `another subscribe flush`) never send the same one; a claim lapses a minute after the attempt's deadline, so a dispatcher that stopped mid-send leaves the delivery to the next pass, and its late answer, if any, changes nothing. A paused subscription's waiting deliveries hold no place in the queue. The dispatcher reads the subscription file again for every delivery, so a subscription added, paused or removed while an earlier delivery is being sent takes effect for the next one; a subscription that appears mid-pass is held to the rate caps like any other.

## Security notes

- **Secrets stay in files.** A subscription names a secret file, never the secret. The file must be an absolute path to a regular file of 16 bytes to 4 KiB; one trailing line break is not part of the secret. On Unix a file that group or others can read is refused when subscribing, and a delivery that finds it loosened is not sent. Errors and the doctor row give the mode, never the contents. Another never prints or logs a secret.
- **HTTPS only**, except to a loopback host (`127.0.0.1`, `::1`, `localhost`). A URL with a user name or password is refused; put credentials in the secret file. Everything that shows a URL (`list`, `show`, the owner confirmation) shows only its scheme, host and port, then `/...` if it has a path or query; a user name, password, path or query is never shown (any of them can carry a token), and errors about a URL never quote it. The HTTP client's own debug and trace logging, which names each request's full URL, is held at `warn` whatever `$ANOTHER_LOG` says, including a directive for one of its modules such as `ureq::run=trace`. Any HTTPS host is accepted, including private addresses the machine can reach: subscribing is for the owner and for agents on this machine, and there is no destination allowlist in the beta.
- **No redirects.** Webhooks use the shared HTTP client policy that refuses redirects (the same as federation since #318).
- **Private files.** `alerts/` is `0700`; `subscriptions.json` and `alerts.db` are `0600`.
- **Local only.** Subscriptions, the outbox, `alert.*` records and emitted `external.*` facts stay on the node that has them; none of them federate.
- **Only on the local daemon.** The dispatcher runs in `another serve` on a loopback server without `--auth` (the same rule as waking), never on a server published for remote peers or a federation-only server. `another serve --no-alerts` turns it off.
- **Same-user trust.** Any process running as you can edit the home, as it can edit the database. Alerting does not defend against that; it keeps agent names from being authority, keeps secrets out of argv and logs, and keeps Another's own event types from being emitted.

## Seeing how it is doing

- `another subscribe list` and `another subscribe log`.
- `another doctor` adds three rows when alerting is in use: `alerts` (the subscription file loads; subscriptions failing now), `alert secrets` (each webhook URL and secret file is usable) and `alert outbox` (deliveries stalled for 15 minutes or more, or a backlog of 100 or more).
- `another needs` lists a subscription that has had no delivery for an hour while failing, under "Another", with the commands to look at it.
- `alert.subscribed`, `alert.subscription_changed` and `alert.delivery_failed` are in `another events`.

## Beta limits

- **One channel in this release: the signed webhook.** Native channels (an inbox message to a named agent, a hook-pack line at session start or prompt, and a wake through the transport) and MCP tools so an agent can subscribe itself are the next step and are not in this build. An agent subscribes itself from the command line only under `--unguarded-repair`.
- **Each node alerts on its own log.** On a hub, events that federate from a spoke are in the log and can match; queue events, emitted facts and session attention are local to the node they happen on.
- **Session alerts depend on the transport sweep.** `agent.blocked` and `agent.needs_owner` come from the same session rows as `another needs`, so they need the daemon's wake and sweep (not `--no-wake`) and a transport that can see the session.
- **At least once, not exactly once.** A crash between a successful POST and recording it sends that alert again. Subscribers deduplicate on `event_id`.
- **Delivered and failed rows and log lines are kept 7 days.**
- **Windows** has no file mode bits; the secret file inherits the folder's ACL, as for adapter grants ([AGENT-CONTRACT.md](AGENT-CONTRACT.md)).
