# Plugins and external commands

Another now has three separate plugin surfaces:

- `another plugin ...` is the built-in local plugin interface for owner-approved identities that read the public feed and post bounded informational events. Another never runs plugin code. See [plugin interface](PLUGIN-INTERFACE.md).
- A source plugin reads state outside Another and reports it with `another event emit` and an emitter key. See [Source plugins](#source-plugins).
- `another <name> [args...]` still runs an executable called `another-<name>` when `<name>` is not one of Another's own commands. It works the way `git <name>` finds `git-<name>`.

The rest of this guide is about the external command dispatch path.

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

The built-in interface is local only in this slice. The owner approves identities and mints one credential file per plugin:

```sh
another plugin approve lane-watch --owner \
  --read-project shop --read-projectless \
  --read-event lane.done,queue.proposed,plugin.report \
  --post-project shop --post-event plugin.report
```

Another prints only the credential file path. The file itself stays under the private Another home. On Unix, `plugins/` is `0700` and each credential file is `0600`.

With that credential, a plugin can poll the feed or post a bounded informational event. In the current CLI slice every post must name an approved project:

```sh
another plugin feed read --json --credential /path/to/.another/plugins/lane-watch.credential.json --replay latest
another plugin feed post --json --credential /path/to/.another/plugins/lane-watch.credential.json \
  --event plugin.report --project shop --summary "CI gate mismatch" --title "nightly check"
```

Reads are pull only and have no side effects. Posts are informational only. Plugins cannot claim queue work, edit holds, wake agents, edit subscriptions, or dispatch commands through Another. Plugin-posted events can match webhook, inbox, hook and local MCP subscriptions, but never wake delivery. `another doctor` reports an invalid `plugins/plugins.json` and the interface fails closed until the file is fixed.

Revoke an identity and its credential file with:

```sh
another plugin revoke lane-watch --owner
```

## Source plugins

A source plugin is a program that reads state outside Another, such as lane receipts, a publishing tool or server health, and reports what it finds as facts. It is the same thing as a standalone script that calls `another event emit`: there is no new command, credential or daemon. The script keeps its event names, fields and emitter identity, and every fact it sends is recorded as `external.<type>`, attributed to `emitter:<name>`, and delivered to subscriptions like any other emitted fact ([ALERTS.md](ALERTS.md#emitting-facts-from-outside)).

To turn a standalone script into a source plugin:

1. The owner mints its key once: `another event emitter add server-ops --owner`. The script reads the key from `$ANOTHER_EMIT_KEY` and never puts it in argv or a log.
2. The script emits one of the eight emitted types. `health.down` and `publish.failed` need `--subject` and a status: `down` or `failed` when the problem starts, `cleared` when it ends.
3. The script keeps its own last state and emits only when it changes. Another records what it is sent; it does not compare, deduplicate or expire facts.
4. The owner runs the script however they like: by hand, from cron, or from a systemd timer. Another never starts, schedules, watches or restarts it, and a fact it records never makes Another do anything. It is only delivered.

Lane receipts, one `lane.done` per new receipt:

```sh
for receipt in "$LANES"/*/DONE.md; do
  lane=$(basename "$(dirname "$receipt")")
  [ -e "$STATE/$lane.done" ] && continue
  another event emit lane.done --lane "$lane" --receipt-path "$receipt" --status completed \
    && touch "$STATE/$lane.done"
done
```

Server health, emitted only when the result changes:

```sh
if curl -fsS --max-time 10 https://web-1.example.com/health >/dev/null; then now=cleared; else now=down; fi
last=$(cat "$STATE/web-1" 2>/dev/null || echo cleared)
if [ "$now" != "$last" ]; then
  another event emit health.down --subject web-1 --status "$now" --summary "https health check: $now" \
    && echo "$now" > "$STATE/web-1"
fi
```

Postiz publishing works the same way. The script asks Postiz for each post's state in its own code, then reports a change for that post:

```sh
another event emit publish.failed --subject "postiz:$post_id" --status failed --summary "LinkedIn rejected the post"
another event emit publish.failed --subject "postiz:$post_id" --status cleared --summary "published on retry"
```

A summary is one line for people. Keep tokens, URLs with credentials and message bodies out of it.

A source plugin that also wants to read the feed, for example to see what it last reported after a restart, can get a plugin identity with a read grant for those types. Reading and emitting stay separate: the emitter key cannot read, and a plugin credential cannot emit `external.*` facts.

## Not in this step

These still need their own follow-up design and review:

- listing external commands (`another help` does not show them);
- MCP tool add-ons;
- plugin loaders, callbacks, schedulers or process execution;
- hold and request policy hooks.
