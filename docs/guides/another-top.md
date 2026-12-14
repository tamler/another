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

Use `--once` to print one snapshot and exit:

```sh
another top --once --credential /path/to/.another/plugins/another-top.credential.json
```

## What it reads

`another-top` uses only read paths:

- `another plugin feed read --json`
- `another --json board`
- `another --json resources`
- `another --json orphans --no-scan`

Quitting just exits. The only interactive key is `q` to quit. Other keys are ignored.

## If the credential is missing

The command refuses to start and prints a short setup hint. Approve a plugin identity, then pass `--credential PATH` or set `ANOTHER_PLUGIN_CREDENTIAL`.
