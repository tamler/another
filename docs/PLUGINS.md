# Plugins and external commands

Another now has two separate plugin surfaces:

- `another plugin ...` is the built-in local plugin interface for owner-approved identities that read the public feed and post bounded informational events. Another never runs plugin code. See [plugin interface](PLUGIN-INTERFACE.md).
- `another <name> [args...]` still runs an executable called `another-<name>` when `<name>` is not one of Another's own commands. It works the way `git <name>` finds `git-<name>`.

The rest of this guide is about the external command dispatch path, then the built-in local plugin interface.

## Write one

Any executable works. This one prints a short report from the read-only work board:

```sh
#!/bin/sh
# another-busy: which agents hold something right now
another --json board "$@" | jq -r '.projects[] | .project as $p | .holds[] | "\($p)  \(.agent)  \(.pattern)"'
```

Save it as `another-busy` in a directory on your `PATH`, make it executable (`chmod +x another-busy`), then run `another busy`. On Windows the file must be `another-busy.exe`.

## The rules

- **Built-in commands always win.** `another status` is Another's `status` even if `another-status` is on `PATH`. The same holds for every alias and for `help`. A new built-in in a later release takes the name over from an external command with the same name.
- **The name comes first.** `another busy --json` runs `another-busy --json`. In `another --json busy`, `busy` is not the first argument, so it is not looked up; Another reports an unknown command. Options before the name are not passed on. To point an external command at another data directory, set `ANOTHER_HOME` in its environment.
- **Plain names only.** `<name>` must be 1 to 63 characters, using lowercase ASCII letters, digits and hyphens, and must not start with a hyphen. So it can never be a path (`../x`), an option, a hidden file or another case spelling of a built-in.
- **Where it looks.** Only absolute entries in `PATH` are searched, in order, and the first match is run. An empty entry or `.` is skipped, so a file in the current directory is never run because of how `PATH` is written. On Unix the file must be a regular file with an execute bit; a match you are not allowed to run (the execute bit is only for its group or others) is skipped for the next one, as the shell does. On Windows only `another-<name>.exe` is run, never a `.bat` or `.cmd` (those would go through `cmd.exe`).
- **How it runs.**
  - The arguments after the name are passed unchanged, with no shell: `$(…)`, `;` and `*` stay literal.
  - Stdin, stdout and stderr are the terminal's.
  - The exit status is the external command's. On Unix, Another replaces itself with the command (`exec`), so a signal is reported the same way.
  - If the file exists but cannot be started, Another prints `could not run <path>` and exits 126.
- **Not found.** If no `another-<name>` exists, the result is the same as before this feature: `unrecognized subcommand`, with a spelling suggestion, exit 2.

## What Another gives it, and what it does not

- Another adds nothing to the environment and passes no database path, token or message body. The command sees the environment you started `another` with, exactly as if you had run `another-<name>` yourself.
- Another does not open, create or migrate the database before running it.
- There is no time or output limit. The command is interactive, like any program you run.
- The external command talks to Another through the documented CLI (`another --json …`) or MCP. The SQLite schema, internal types, federation formats and the text (non-JSON) output are not a stable interface. Treat `--json` output as unstable as well, until a versioned extension contract exists.

## Trust

An external command is a program you chose to install. It runs with your user's permissions: it can read your files and credentials and use the network. It is not sandboxed, and Another does not check where it came from. Install only commands you have read or trust, in a directory only you can write to. Dispatch adds nothing beyond running the program yourself. One thing does differ: a directory on `PATH` that someone else can write to now also lets them add `another <name>` commands. Keep `PATH` to directories only you can write to.

## Local plugin identities

The built-in interface is local only in this slice. It is an identity and feed surface, not a loader or scheduler.

### Approve one identity

The owner approves one identity at a time and chooses its read and post grants:

```sh
another plugin approve lane-watch --owner \
  --read-project shop --read-projectless \
  --read-event lane.done,queue.proposed,plugin.report,agent.presence,agent.orphaned,agent.orphan_cleared \
  --post-project shop --post-event plugin.report
```

What this does in the current build:

- writes the approval record to `ANOTHER_HOME/plugins/plugins.json`
- mints one credential file at `ANOTHER_HOME/plugins/lane-watch.credential.json`
- prints only the credential path, once

On Unix, `plugins/` is `0700` and credential files are `0600`. On Windows, Another relies on the home directory ACL instead of Unix mode bits.

`another plugin list` shows approved identities, and `another plugin show NAME` shows one approval record. Neither prints credential contents.

### Read the feed

Use the credential file with `feed read`:

```sh
another plugin feed read --json \
  --credential /path/to/.another/plugins/lane-watch.credential.json \
  --replay latest
```

Useful filters that exist today:

- `--cursor`
- `--replay latest|from_start`
- `--event`
- `--status`
- `--project`
- `--projectless`
- `--agent`
- `--node`
- `--limit`

Current feed behavior:

- The default limit is 100 rows. The maximum is 200.
- With `--replay latest` and no cursor, Another returns no rows and the current cursor.
- With `--replay from_start`, Another reads forward from the oldest stored row.
- Reads have no side effects.
- The cursor format is `v1:N` and is valid only on the node that produced it.

The current feed maps public rows for:

- external facts: `lane.done`, `lane.blocked`, `lane.needs_input`, `review.verdict`, `pr.ci_changed`, `pr.mergeable`
- plugin posts: those same names when a plugin posts them, plus `plugin.note`, `plugin.summary`, `plugin.report`
- core rows: `agent.done`, `queue.proposed`, `queue.admitted`, `queue.claimed`, `queue.done`, `queue.released`, `agent.presence`, `agent.orphaned`, `agent.orphan_cleared`, `alert.delivery_failed`

Presence and orphan feed rows can include `node_id`, `pid`, `process_started_at`, `liveness`, bounded `holds` and bounded `leases`.

There is no `another plugin presence snapshot` command and no `another plugin delivery-log read` command in this slice.

### Post bounded information

Use the same credential with `feed post`:

```sh
another plugin feed post --json \
  --credential /path/to/.another/plugins/lane-watch.credential.json \
  --event plugin.report \
  --project shop \
  --summary "CI gate mismatch" \
  --title "nightly check" \
  --ref pr:tamler/another#398
```

The current build accepts only these event names from plugins:

- `lane.done`
- `lane.blocked`
- `lane.needs_input`
- `review.verdict`
- `pr.ci_changed`
- `pr.mergeable`
- `plugin.note`
- `plugin.summary`
- `plugin.report`

Current limits that matter to callers:

- `summary` is required, one line, and 1 to 300 bytes
- `title`, when present, is one line and 1 to 200 bytes
- `body`, when present, is normalized to LF line endings and checked against the grant's `max_body_bytes` limit, up to 16 KiB
- at most 20 typed refs
- optional `dedupe_key`, kept for 7 days per plugin identity
- per-plugin rate limit from the grant's `max_posts_per_minute`

Posts are informational only. They never move queue items, change holds or leases, edit subscriptions, wake agents or dispatch commands through Another.

Plugin-posted rows can match webhook, inbox, hook and local MCP subscriptions, but never wake delivery. The same wake block applies to `agent.presence`, `agent.orphaned` and `agent.orphan_cleared`.

### Revoke one identity

Revoke an identity and remove its credential file with:

```sh
another plugin revoke lane-watch --owner
```

After revocation, the old credential is rejected.

## Not in this step

These still need their own follow-up design and review:

- listing external commands from `another help`
- MCP tool add-ons for the external command dispatch path
- plugin loaders, callbacks, schedulers or process execution
- plugin HTTP or MCP surfaces
- plugin presence snapshots or delivery-log reads
- hold and request policy hooks
