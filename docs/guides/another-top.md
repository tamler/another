# another-top

`another-top` is an optional, read-only companion binary for Another. It renders a refreshed terminal view of:

- active agents
- live holds
- pending requests
- resource leases
- flagged orphans
- recent presence or orphan transitions seen through the plugin feed since the viewer started

It does not claim work, wake agents, release holds, reap anything, start a daemon or write Another state.

## Install

Build and install it from this source tree:

```sh
cargo install --path crates/another-top
```

`another-top` becomes the external command `another top` when Cargo's bin directory is on your `PATH`.

## Approve a read-only plugin identity

`another-top` needs a plugin credential so it can poll the local plugin feed for `agent.presence`, `agent.orphaned` and `agent.orphan_cleared`.

One minimal approval looks like this:

```sh
another plugin approve another-top --owner \
  --read-projectless \
  --read-event agent.presence,agent.orphaned,agent.orphan_cleared
```

Another prints the credential file path once. Keep it private.

## Run

Pass the credential path directly:

```sh
another top --credential /path/to/.another/plugins/another-top.credential.json
```

Or set the environment variable once for your shell:

```sh
export ANOTHER_PLUGIN_CREDENTIAL=/path/to/.another/plugins/another-top.credential.json
another top
```

Useful options:

- `--once` prints one snapshot to stdout and exits
- `--refresh-secs N` changes the refresh interval from the default 2 seconds

Examples:

```sh
another top --once --credential /path/to/.another/plugins/another-top.credential.json
```

Interactive mode needs a terminal. Without one, use `--once`.

## Keys

In interactive mode:

- `q` quits
- `Esc` quits
- `Ctrl-C` quits
- every other key is ignored

## What it reads

`another-top` shells out only to read paths:

- `another plugin feed read --json --credential ... --event agent.presence,agent.orphaned,agent.orphan_cleared --limit 200`
- `another --json board --limit 50`
- `another --json resources`
- `another --json orphans --no-scan`

The `--no-scan` on `orphans` matters: `another-top` reads the current orphan report and does not trigger a new orphan scan.

## What each view shows

### Agents

The Agents table comes from `another --json board`. It shows, per agent:

- current presence label from the board, such as `live`, `hung` or `away`
- agent address
- last reported machine name
- last reported pid
- hold count
- pending request count
- unread count
- current work line, when present

The machine and pid come from the last stored presence claim. `unknown` means Another has no machine or pid to show for that row. On Windows, the claim can be partial or unknown, so `unknown` can appear more often there.

### Holds

The Holds table shows each live hold that the board reports:

- project
- agent
- held pattern
- expiry time

### Pending requests

The Pending requests table shows each request row that the board returns:

- status
- owner, or `unclaimed`
- short request id
- title

### Leases

The Leases table comes from `another --json resources`. It shows, per resource:

- kind
- name
- status
- owner, or `unknown`
- number of live leases on that resource

### Flagged orphans

The Flagged orphans section combines two different read-only reports from `another --json orphans --no-scan`:

- agent orphan flags
- resource orphans

For agent orphan flags it shows:

- agent
- orphan state
- machine
- pid
- reason
- one held-item summary

Current meanings:

- `orphaned` means Another could match the claim to this machine and found that the process is gone, or that the pid was reused with a different process-start token, while holds or resource leases still remain.
- `unknown` means Another cannot prove same-machine liveness from the stored claim. In current code this covers remote claims and partial or missing process claims.

This section is informational only. Another-top does not release anything, and the agent orphan flag is separate from the existing resource-orphan list and the `another reap` commands.

### Recent presence feed events

This section is fed by `another plugin feed read` and only shows events seen after `another-top` started:

- `agent.presence`
- `agent.orphaned`
- `agent.orphan_cleared`

Each row shows:

- timestamp
- agent
- event name
- pid
- summary

The full plugin feed JSON also carries the stored process start token as `process_started_at`, but `another-top` does not display that field.

## Missing or bad credentials

If `--credential` and `ANOTHER_PLUGIN_CREDENTIAL` are both missing, `another-top` exits 1 and prints a setup hint that names `another plugin approve` and `ANOTHER_PLUGIN_CREDENTIAL`.

If the credential path is unreadable, revoked or not approved for this Another home, or if the plugin identity lacks feed-read permission, `another-top` stops at startup and shows the underlying `another plugin feed read` error.
