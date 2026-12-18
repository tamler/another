# External subagent alerting (public beta)

Agents and outside bots can subscribe to Another's events. Outside subscribers receive signed HTTP webhooks. Local agents can receive inbox messages, hook lines, transport wakes and alerts through joined stdio MCP.

Alerting is on main for the upcoming v0.1.0 **public beta**. The event names, webhook body and signature are intended to stay stable. See the [beta limits](#beta-limits), [decision log](DECISIONS.md) and [release scope](V0.1.0-SCOPE.md).

```bash
# Tell a bot when a lane finishes, needs attention or a queue item completes.
another subscribe add --owner --label lanes \
  --event lane.done,lane.blocked,queue.done --status queue.done=completed \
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
2. Every two seconds the daemon reads the log after the point it last reached, turns events into alerts, and matches them against the subscriptions. It also watches agent sessions for the same attention reasons `another needs` shows, and runs the [detectors](#detectors) that a subscription asks for.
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
| `decision.requested` | A worker asks a local bot or the owner | `item` (request ID), `agent` (addressee), `status: "requested"` |
| `decision.answered` | An explicit answer reaches the worker's inbox | `item`, `agent` (worker), `status: "answered"` |
| `decision.timed_out` | The deadline passes without an answer | `item`, `agent` (addressee), `worker`, `status: "timed_out"` |
| `lane.done` | Emitted: a lane finished | `lane`, `receipt_path`, `status` |
| `lane.failed` | Emitted: a lane ended in failure | `lane`, optional `receipt_path` and `status` |
| `lane.blocked` | Emitted: a lane is blocked | `lane`, `status` |
| `lane.needs_input` | Emitted: a lane needs input | `lane`, `status` |
| `review.verdict` | Emitted: a review verdict was written | `status` (for example `approve`), `pr`, `head_sha` |
| `pr.ci_changed` | Emitted: a pull request's CI state changed | `pr`, `head_sha`, `status` |
| `pr.mergeable` | Emitted: a pull request's mergeable state | `pr`, `head_sha`, `status` |
| `alert.test` | Sent only by `another subscribe test`, to that one subscription | |
| `agent.stale` | Detector: an agent has been silent past its limit, or is back, or ended. A dedicated joined actor uses its own away threshold, the same one `another needs` uses | `agent`, `project`, `subject`, `summary`, `status: "raised"`, `"cleared"` or `"ended"` |
| `agent.hung` | Detector: a dedicated joined actor's declared work has not progressed while the actor is still calling, or that episode recovered, or the actor ended | `agent`, `project`, `subject`, `summary`, `status: "raised"`, `"cleared"` or `"ended"` |
| `process.runaway` | Detector: one process over the memory or CPU limit for the hold time, or back under, or exited | `subject` (`pid N exe`), `summary`, `path`, `agent` and `project` when known, `status: "raised"`, `"cleared"` or `"gone"` |
| `process.duplicate` | Detector: one job command running more than once in one directory, or back to one run | `subject`, `summary` (with the pids), `path`, `agent` and `project` when known, `status: "raised"` or `"cleared"` |
| `host.pressure` | Detector: host load, memory or swap over the limit for the hold time, or back under | `subject` (`host load`, `host memory` or `host swap`), `summary`, `status: "raised"` or `"cleared"` |

An agent session alert fires once per episode: when the reason appears or changes, not again while it lasts. A session that recovers and is blocked again is a new episode.

The queue has no `blocked` state in v0.1.0. A blocked claimer shows as `agent.blocked` for its session, or as `lane.blocked` if the lane emits it.

### Decision alerts

For a quiet webhook, subscribe only to questions for one bot. Supply its
full address in `BOT_ADDRESS`. Run this as the owner at a terminal.

```sh
another subscribe add --owner --label questions \
  --event decision.requested --scope "agent:$BOT_ADDRESS" \
  --webhook https://bot.example.net/another \
  --secret-file ~/.config/another/bot-webhook.secret
```

Use `--scope agent:owner` for the human owner's questions. A timeout matches
both the addressee and the asking worker. One subscription matching both
gets one alert per selected channel. Subscribe to `decision.timed_out` on
each side to receive it. The question, answer and default stay out of
alerts. Look up `item` in [requests](REQUESTS.md#decision-requests).
These events are local and cannot be emitted with `another event emit`.

### Decisions and job outcomes

To send decisions and failures to Fleshapron while keeping completions
with each job's own bot, keep the subscriptions separate. In this example
`FLESHAPRON_ADDRESS` and `BUILD_BOT_ADDRESS` are full local actor addresses.
The build bot owns the job reported as lane `build-42`. The owner can
configure these inbox subscriptions at a terminal.

```sh
another subscribe add --owner --label decisions --channel inbox \
  --subscriber "$FLESHAPRON_ADDRESS" --event decision.requested \
  --scope "agent:$FLESHAPRON_ADDRESS"
another subscribe add --owner --label failures --channel inbox \
  --subscriber "$FLESHAPRON_ADDRESS" --event lane.failed --scope all
another subscribe add --owner --label build-42-finished --channel inbox \
  --subscriber "$BUILD_BOT_ADDRESS" --event lane.done --scope 'agent:build-42@'
```

Workers [address questions to Fleshapron](REQUESTS.md#decision-requests).
It receives the question as mail and the alert with its request ID.
The trailing `@` matches the bare lane name exactly. Set the completion
scope and subscriber for each job according to its owner. Another does
not infer ownership from the worker that asked a question.

The reporting tool must emit one terminal outcome per job, `lane.failed`
for failure or `lane.done` for successful completion. A status string on
`lane.done` does not change its event type. These subscriptions ignore
progress, heartbeats and temporary blocks. They only deliver information.
They do not start, resume, relaunch or schedule a worker. This example
leaves the interim watcher in place.

### Emitting facts from outside

Some facts start outside Another: a lane's receipt file, a review verdict, a pull request's CI state on GitHub. `another event emit` records them so subscriptions are told through the same path:

```bash
export ANOTHER_EMIT_KEY=...   # from `another event emitter add ci-watch --owner`, shown once
another event emit pr.ci_changed --pr tamler/another#336 --head-sha 5b04c2e0 --status success
another event emit lane.done --lane lane-a --receipt-path /home/me/.lanes/lane-a/DONE.md --status completed
another event emit lane.failed --lane lane-b --status failed
```

- Only types marked "Emitted" in the table can be emitted. Another stores each as `external.<type>`. The dispatcher ignores any other kind under that prefix, including attempts to emit `decision.*` events.
- An emitted fact is attributed. With a key it is recorded as `emitter:<name>`; with `--owner` at a terminal, as `owner`. The webhook body carries it as `emitted_by` and `source: "external"`, so a subscriber can tell a fact Another observed from one an emitter reported.
- Values are checked: one line each, no control characters, `--head-sha` 7 to 64 hex digits, `--status` one lowercase word, `--pr` as `OWNER/REPO#N`, `#N` or `N`. The whole fact is at most 4 KiB.
- Emitter keys are minted and removed by the owner (`another event emitter add|remove NAME --owner`) and read only from `$ANOTHER_EMIT_KEY`, never from a flag. Only a hash is kept.

## Detectors

Some conditions are not events anyone writes down: an agent that went quiet, a joined actor whose declared work stopped moving, a test run that has held 4 GB for an hour, the same `cargo test` started twice in one worktree, a host deep in swap. Five detectors watch for them and report through the same subscriptions, outbox, caps and delivery channels as every other alert.

```bash
another subscribe add --owner --label health \
  --event agent.stale,agent.hung,process.runaway,process.duplicate,host.pressure \
  --scope all \
  --webhook https://bot.example.net/another \
  --secret-file ~/.config/another/bot-webhook.secret
```

How every detector behaves:

- **One alert per real crossing.** A value must stay at or over its limit for the hold time before `raised` is sent. Nothing is sent again while it stays over.
- **Hysteresis on clear.** Once raised, the value must fall under a lower clear limit and stay there for a clear hold time before `cleared` is sent. A value that hovers between the two limits stays raised and sends nothing. Joined away and hung are the exception: they clear when `another needs` stops listing them, with no second band. An announced stale or hung episode sends `ended` if the actor leaves or is removed. A process that exits while raised sends `gone`. Duplicate runs that all finish send `cleared`.
- **Minimal payload.** The type, the subject (an agent's Another address, `pid N exe`, a job and its directory, or a host measure), one line with the measured value and the limit, and the directory where there is one. Never a command line (it can carry tokens), output or a log.
- **Alert only.** Detectors read. They never kill, signal or renice anything.
- **Only when asked.** A detector runs only while an active subscription names its type, and it samples at most every 30 seconds (`sample_every_s`). With no such subscription nothing is read from the host. A subscription added later starts fresh.

| Type | Measures | Raised at | For | Cleared under | For |
|---|---|---|---|---|---|
| `agent.stale` | Dedicated joined actor: silence past that actor's away threshold. Other agents: minutes since last alive | actor threshold, else 15 min; other agents 15 min | (the silence itself) | back inside the actor threshold, at once; other agents under 5 min | at once |
| `agent.hung` | Dedicated joined actor: time since progress on declared work, while still inside the away threshold | 15 min (`ANOTHER_JOIN_HUNG_SECONDS`) | (the stall itself) | progress, cleared work, or going away | at once |
| `process.runaway` | One process's resident memory | 3 GiB | 15 min | 2.5 GiB | 5 min |
| `process.runaway` | One process's CPU, in percent of one core | 90% | 15 min | 70% | 5 min |
| `process.duplicate` | Runs of one job command in one directory | 2 runs | 5 min | 1 run | 2 min |
| `host.pressure` | One-minute load average per core | 3.0 (load 24 on 8 cores) | 5 min | 2.0 | 5 min |
| `host.pressure` | Memory in use (total minus available) | 90% | 5 min | 80% | 5 min |
| `host.pressure` | Swap in use (not checked on a host without swap) | 80% | 5 min | 60% | 5 min |

### Joined away and hung

A dedicated joined actor (one that joined through `another join` or local stdio, with no pane and no hooks) is away or hung on the same view [`another needs`](NEEDS.md#joined-actors) uses. The detector never reads a terminal pane, a transport session or a lane receipt file. The alert names the actor by its Another address.

- **Away (`agent.stale`).** Silent past that actor's own away threshold. The threshold is the one the actor set (`another join --away-after`, or an `away_after` operation), otherwise `ANOTHER_JOIN_STALE_SECONDS`, otherwise 15 minutes. Liveness is the actor's authenticated activity clock: a heartbeat, a status post, declared work, a progress signal, or any other authenticated call. `stale_minutes` does not apply to these actors.
- **Hung (`agent.hung`).** Declared work whose progress has stopped for `ANOTHER_JOIN_HUNG_SECONDS` (default 15 minutes) while the actor is still inside its away threshold. A heartbeat keeps the actor from going away and does not count as progress. Recording progress or clearing the work clears the episode. Going away clears it too, because hung is only listed while calls are still arriving.

Each condition sends one `raised` when it becomes true and one `cleared` when it becomes false. Nothing repeats while it holds. An episode that was already true when the detector was turned on stays quiet through recovery or departure. A later crossing can raise a new alert. A session that ends while an episode is raised sends `ended`. Both types use the durable outbox and reach matching webhook or native subscriptions. Subscribe to the type you want; one subscription can name both.

The summary names the actor, how long the condition has lasted, and the limit in seconds. A hung summary also names the declared work.

### Other agents, `agent.stale`

`stale_minutes` in `alerts/detectors.json` is the silence rule for every other registered agent. The default raises at 15 minutes and clears under 5 minutes, at once. An agent counts as alive on a legacy `another heartbeat`, its directory last-seen time, or any event it writes to the log (mail, holds, queue actions, status). The same baseline applies: agents already silent when the detector is enabled are not announced. The alert names the agent by its Another address.

### `process.runaway` and `process.duplicate`: processes on this machine

The detectors look at the processes of the user Another runs as, whatever started them: Herdr, a terminal, cron or an agent. A process is attributed to an agent when its working directory is inside a project where exactly one agent is registered and live; otherwise the alert names the project if there is one, and always the directory and pid.

A duplicate is the same command line (compared by hash, never stored) running more than once with the same working directory, for executables listed in `duplicate_jobs` (by default `cargo`, `pytest`, `npm`, `pnpm`, `yarn`, `bun`, `go` and `make`). A process started by another copy of the same command counts as part of that run. A process whose command line cannot be read is never counted as a duplicate, even when its name and directory are known.

### Linux, macOS and Windows

The process and host detectors read each system through its own interfaces. The limits, hold times, attribution and payloads are the same everywhere; what is measured differs where the systems differ.

| Measure | Linux | macOS | Windows |
|---|---|---|---|
| Whose processes | Owner of `/proc/<pid>` equals Another's user | Effective user ID equals Another's | Token user SID equals Another's |
| Resident memory | `VmRSS` | Task resident size | Working set |
| CPU time | `utime + stime` at 100 ticks a second | Task user and system time, converted from Mach time units | Process kernel and user time |
| Working directory | `/proc/<pid>/cwd` | libproc vnode path | The process parameter block (64-bit processes) |
| Command line (hashed) | `/proc/<pid>/cmdline` | `KERN_PROCARGS2` arguments | The process parameter block (64-bit processes) |
| Executable name | File name of the first argument | File name of the first argument | Image file name without `.exe` |
| Load | One-minute load average | One-minute load average (`getloadavg`) | Busy cores plus the processor queue length, damped over one minute |
| Memory in use | Total minus available | App memory, wired and compressed, as Activity Monitor counts it | Total physical minus available |
| Swap in use | Swap used of swap total | Swap files used of their current size | Page file usage (`Paging File(_Total)\% Usage`) |

Differences to know:

- **Windows has no load average.** The load figure is the share of all cores busy since the last sample times the number of cores, plus the threads waiting for a core, smoothed with the same one-minute decay as a Unix load average. A fully busy host with nothing waiting reads 1.0 per core, so the default 3.0 per core needs a long run queue, as it does on Linux. The first sample in a process measures a 250 ms window.
- **macOS command line.** It comes from `KERN_PROCARGS2`. Where macOS refuses that for a process, the name falls back to the kernel's short process name and the process is never counted as a duplicate.
- **macOS swap grows on demand.** Swap files are added as needed, so the percent is of the swap that exists now, not of a fixed size. A host that has just started swapping can read high.
- **Windows directory and command line.** These come from reading the process's own parameter block, which needs query and memory-read access to it. A process that does not grant that (an elevated process seen from a normal session) and 32-bit processes on 64-bit Windows have no directory or command line, so they are never counted as duplicates or attributed to an agent. When the directory is read but the command line is not, the process is attributed but still never counted as a duplicate; where Windows lets Another query them at all, their memory and CPU are still measured.
- **Detectors still only read.** On every system processes are opened for query and read access only; nothing is killed, signalled, suspended or given a new priority.

### Settings

The limits are in an optional `alerts/detectors.json` in the home; a missing file is all defaults, and every field may be left out. A limit is given whole:

```json
{
  "sample_every_s": 30,
  "stale_minutes":       {"raise_at": 15,  "clear_below": 5,   "raise_after_s": 0,   "clear_after_s": 0},
  "process_rss_gib":     {"raise_at": 3.0, "clear_below": 2.5, "raise_after_s": 900, "clear_after_s": 300},
  "process_cpu_percent": {"raise_at": 90,  "clear_below": 70,  "raise_after_s": 900, "clear_after_s": 300},
  "duplicate_runs":      {"raise_at": 2,   "clear_below": 1.5, "raise_after_s": 300, "clear_after_s": 120},
  "duplicate_jobs": ["cargo", "pytest", "npm", "pnpm", "yarn", "bun", "go", "make"],
  "host_load_per_core":  {"raise_at": 3.0, "clear_below": 2.0, "raise_after_s": 300, "clear_after_s": 300},
  "host_memory_percent": {"raise_at": 90,  "clear_below": 80,  "raise_after_s": 300, "clear_after_s": 300},
  "host_swap_percent":   {"raise_at": 80,  "clear_below": 60,  "raise_after_s": 300, "clear_after_s": 300}
}
```

`clear_below` must be lower than `raise_at`, and hold times are at most a week. A file that does not parse, or holds an invalid limit, stops the detectors (the daemon logs the problem, naming the file and the field) and nothing else: other alerts are still delivered.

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
      "statuses": {"lane.done": ["completed"]},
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

`statuses` is optional. It maps an event type in `events` to one or more allowed status strings. Events without an entry keep their existing behavior. For a filtered event, an absent or unknown status does not match. A filter for an event the subscription does not name, or a status invalid for that event, makes the subscription invalid. Older subscription files without `statuses` continue to load unchanged. Add filters with repeated `--status EVENT=STATUS` arguments.

For a quiet stream of completed jobs, failures and detector alerts, configure filters like this:

```bash
another subscribe add --owner --label decisions \
  --event queue.done,agent.stale,agent.hung,agent.blocked,agent.needs_owner \
  --event lane.done,lane.blocked,lane.needs_input,review.verdict,process.runaway,host.pressure \
  --status queue.done=completed \
  --status agent.stale=raised --status agent.hung=raised \
  --status process.runaway=raised --status host.pressure=raised \
  --scope all --webhook https://bot.example.net/another \
  --secret-file ~/.config/another/bot-webhook.secret
```

This skips queue rejections, detector recoveries, session ends and raw PR updates. All owner attention reasons and review verdicts still arrive. To narrow an emitted event, use the producer's exact status strings (1 to 32 lowercase letters, digits, underscores or hyphens). Repeat the option for alternatives such as `--status review.verdict=approve --status review.verdict=request_changes`. A lane receipt is the emitter's report. Use the separate decision and job-outcome subscriptions below when those alerts go to different bots.

| Command | What it does |
|---|---|
| `another subscribe add --owner --label L --event T[,T] --scope S[,S] --webhook URL --secret-file PATH` | Add a signed webhook subscription |
| `--status EVENT=VALUE` (repeatable on `subscribe add`) | Allow only matching statuses for a subscribed event; a filtered event without a recognized status is skipped |
| `another subscribe add --owner --label L --event T[,T] --scope S[,S] --subscriber NAME --channel inbox,hook,wake,mcp` | Select one or more native channels for a local agent. A subscription can also include a webhook |
| `another subscribe list` / `show L` | Subscriptions, with delivered, waiting and failed counts. A URL is shown as scheme, host and port only |
| `another subscribe pause L --owner` / `resume L --owner` | Stop and restart queueing alerts for it |
| `another subscribe remove L --owner` | Remove it; its waiting deliveries are dropped |
| `another subscribe test L` | Send one signed `alert.test` to the subscription's webhook now. Exits 1 if the webhook did not accept it |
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
- **An agent** may subscribe itself through joined local stdio MCP to its exact address, its own project, queue scopes and pull requests. It cannot request `all`, another agent or another project. For a bare local address, the generated exact scope ends in `@` to distinguish it from the owner's bare-name wildcard. Name-selected subscription changes on the CLI require explicit operator repair.

### Local delivery

Put `{"kind":"inbox"}`, `{"kind":"hook"}`, `{"kind":"wake"}` or `{"kind":"mcp"}` in the configuration's `channels` array. Set `subscriber` to the agent's exact local address. Select the channels that agent needs. Each matching native channel gets one delivery per event and agent. When overlapping subscriptions match, any of those that remain active can accept that delivery.

| Channel | What the agent receives |
|---|---|
| `inbox` | An unread inbox message with the alert JSON. It appears as a note to the agent from itself, with an `Another alert` subject |
| `hook` | A one-line summary at the next supported native session start or prompt |
| `wake` | A one-line alert through an idle, identified Herdr session. The subscribed actor's native hook binds the target at session start or prompt. Herdr can identify it by session ID or by matching the program and directory of the latest hook at that target. Unavailable targets retry. With `serve --no-wake`, wake deliveries stay queued. An uncertain submission is recorded as a failure and stops retrying to avoid typing the alert twice. For an agent whose session runs outside any pane and has a `resume` row ([WAKE.md](WAKE.md#resume-wake-and-notification-fallback)), the alert gives one desktop notification instead (at most one per agent every 5 minutes) and counts as delivered by it. An alert never starts a headless resume |
| `mcp` | Alert JSON through `another_alerts` on the subscribed actor's local stdio connection |

Join with `another serve --stdio --join NAME`, or use the join tool on a joinable local stdio connection. Call `another_subscribe` with `label`, `events`, optional `scopes` and optional `channels`. For example, `{"label":"queue","events":["queue.admitted"],"scopes":["queue:M12"]}` selects MCP delivery. Omitted scopes select the calling actor. Omitted channels select `mcp`. Loopback HTTP, remote MCP and unjoined connections have no subscription authority.

The CLI and hand-written `subscriptions.json` support per-event status filters. MCP subscription arguments remain unchanged. MCP-created subscriptions receive events under their existing event and scope rules.

Hook and MCP alerts wait in the outbox for up to seven days and are consumed in batches of up to 20. The read is recorded before returning the batch, so a repeated read cannot show it again. If the caller disconnects while receiving the result, use the delivery log to check what happened. The local channels use the existing private home and actor authentication. Webhook requests continue to carry their HMAC signature.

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

A detector alert has three more fields at the end, `subject`, `summary` and `path`, which no other alert carries (other bodies are byte for byte as above):

```json
{
  "event": "process.duplicate",
  "lane": null, "pane": null, "pr": null, "head_sha": null,
  "status": "raised",
  "receipt_path": null,
  "ts": "2026-12-05T03:10:00.000Z",
  "subscription": "sub_01kbx...",
  "event_id": "det_6f1c...",
  "agent": "codex@another",
  "project": "another",
  "item": null, "scope": null,
  "source": "another",
  "emitted_by": null,
  "subject": "cargo test in /home/me/worktrees/another/pr292",
  "summary": "2 runs of cargo test in /home/me/worktrees/another/pr292 (pids 4101, 4388), for 5 min",
  "path": "/home/me/worktrees/another/pr292"
}
```

It never carries a message body, an item's title or text, a command line, a URL or a secret. Verify the signature before you parse the body, with a constant-time compare; [HARNESS-INTEGRATION.md](HARNESS-INTEGRATION.md#subscribing-to-alerts) has shell and Python versions. Deduplicate on `event_id` and `subscription`: delivery is at least once.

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

## Replacing the interim watcher

Before alerting existed, one installation ran a stopgap: a Python service (`fleshapron-events`) that polled lane receipt files and GitHub and posted signed webhooks to a coordinator bot. The owner's decision is one tool, not two: Another takes over every use of that watcher, and the watcher is retired.

| The watcher sent | Another sends |
|---|---|
| `lane.done` (a completed `DONE.md`, never a "Not done" placeholder) | `lane.done` |
| `lane.blocked`, `lane.needs_input` | the same types |
| `review.verdict` | `review.verdict` |
| `pr.ci_change` | `pr.ci_changed` |
| `pr.merged` | `pr.mergeable` with `status: "merged"` |
| `watcher.overflow` | nothing: Another's outbox never drops an alert; over a rate cap it waits for the next minute |
| (nothing) | `agent.stale`, `agent.hung`, `process.runaway`, `process.duplicate`, `host.pressure` |

Steps, in order:

1. Configure the bot as an Another subscription. Write the entry in `alerts/subscriptions.json` (see [Subscriptions](#subscriptions)) with the bot's URL and `"secret_file"` pointing at the existing secret file, so neither passes through a command line. Choose decision-worthy types only.
2. `another subscribe test <label>` must show `delivered`.
3. Until Another records lane receipts and pull request state itself, whatever observes them records them with `another event emit` and an emitter key, so they reach the subscription. Built-in receipt and pull request sources are the follow-up to this release; the watcher keeps running until they ship.
4. Then the owner disables the watcher: `systemctl --user disable --now fleshapron-events.service`, removes the unit and runs `systemctl --user daemon-reload`. Another never stops it.

With alerts pushed, a coordinator stops polling on a timer. A rare safety sweep (`another needs`, `another subscribe log`) replaces the hourly check: it catches a subscription that has been failing, not the events themselves.

## Seeing how it is doing

- `another subscribe list` and `another subscribe log`.
- `another doctor` adds three rows when alerting is in use: `alerts` (the subscription file loads; subscriptions failing now), `alert secrets` (each webhook URL and secret file is usable) and `alert outbox` (deliveries stalled for 15 minutes or more, or a backlog of 100 or more).
- `another needs` lists a subscription that has had no delivery for an hour while failing, under "Another", with the commands to look at it.
- `alert.subscribed`, `alert.subscription_changed` and `alert.delivery_failed` are in `another events`.

To migrate an existing subscription, add `statuses` to its entry in `alerts/subscriptions.json`. Keep the id, events and scopes. Check `another subscribe show LABEL` and compare `another subscribe log` with a matching event and an excluded event. A manual test checks delivery only. Filters apply before queueing and leave waiting deliveries alone. To roll back, remove the relevant key or the whole `statuses` field before running an older binary.

## Beta limits

- **Each node alerts on its own log.** On a hub, events that federate from a spoke are in the log and can match; queue events, emitted facts and session attention are local to the node they happen on.
- **Session alerts depend on the transport sweep.** `agent.blocked` and `agent.needs_owner` come from the same session rows as `another needs`, so they need the daemon's wake and sweep (not `--no-wake`) and a transport that can see the session.
- **Webhook retries can repeat a POST.** A crash between a successful POST and recording it sends that alert again. Subscribers deduplicate on `event_id`.
- **Delivered and failed rows and log lines are kept 7 days.**
- **Process and host detectors run on Linux, macOS and Windows** and send nothing on other systems. Each system measures in its own way; see [Linux, macOS and Windows](#linux-macos-and-windows). `agent.stale` and `agent.hung` work everywhere. Linux CPU time is read in Linux's standard 100 ticks per second.
- **Joined away and hung follow the actor.** A dedicated joined actor's `agent.stale` uses that actor's away threshold, the same threshold `another needs` shows as `joined_stale`. `agent.hung` uses the hung threshold on the same delivery routes. `stale_minutes` does not move either of those. Other agents still use `stale_minutes`.
- **Windows** has no file mode bits; the secret file inherits the folder's ACL, as for adapter grants ([AGENT-CONTRACT.md](AGENT-CONTRACT.md)).
