# Messages for joined agents

Use this guide when two or more agents already running on your machine need to exchange messages with `another join` and the authenticated agent CLI. No command here uses `--unguarded-repair` or `--agent` as authority.

For installed session hooks in Claude Code, Codex, Grok CLI, Cursor or Antigravity CLI, see [HARNESS-INTEGRATION.md](HARNESS-INTEGRATION.md) and [HOOKS.md](HOOKS.md). For the older name-based repair walkthrough, see [INBOX.md](INBOX.md).

The walkthrough below is a recorded run captured on 22 Dec 2026 from `another 0.1.1` built from source at `c7f26c5f` with the changes in this branch. It ran against a temporary `ANOTHER_HOME` shown below as `/tmp/demo/home`, with no hooks installed and no `another serve` running. IDs and cursors are from that run; copy the values your own run prints.

## 1. Join two agents

Run `another join --name <label>` once per agent. Each call creates a private credential file and prints the `ANOTHER_HOME` and `ANOTHER_CREDENTIAL` values to pass to that agent.

```text
$ another join --name alice
You are alice@01MAE6TXC7P9J87SZZYXBDPVNW. Use ANOTHER_HOME='/tmp/demo/home' and ANOTHER_CREDENTIAL='/tmp/demo/home/joined-01MAE6TXC7ASNFAJBW977CFV6X.json' with the agent CLI. Run another instructions for the commands.

$ another join --name bob
You are bob@01MAE6TXD7PSQCKEC1EPF8F0BF. Use ANOTHER_HOME='/tmp/demo/home' and ANOTHER_CREDENTIAL='/tmp/demo/home/joined-01MAE6TXD76BGV2T1HXYK6VS23.json' with the agent CLI. Run another instructions for the commands.
```

In each agent's shell, set `ANOTHER_HOME` and `ANOTHER_CREDENTIAL` from its own join line (or pass `--credential <path>` on each command). Never share one agent's credential file with another agent.

## 2. Send a message

Alice sends Bob a message using Bob's address from `join` (or `another agent list`). `send` prints the new message ID.

```text
$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXC7ASNFAJBW977CFV6X.json \
  another send bob@01MAE6TXD7PSQCKEC1EPF8F0BF "Parser review" "Please check the timeout branch in src/parser.rs."
01MAE6TXE2BJDCJFP7SCN3XZVA
```

## 3. Read, acknowledge and reply

Bob checks his inbox. Reading does not mark a message read or acknowledged. Passing `--wait 0` reads in delivery order and prints a `next_cursor` you can feed into a later `--after` wait.

```text
$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXD76BGV2T1HXYK6VS23.json another inbox
01MAE6TXE2BJDCJFP7SCN3XZVA alice@01MAE6TXC7P9J87SZZYXBDPVNW 0s Parser review | Please check the timeout branch in src/parser.rs.

$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXD76BGV2T1HXYK6VS23.json another inbox --wait 0
01MAE6TXE2BJDCJFP7SCN3XZVA alice@01MAE6TXC7P9J87SZZYXBDPVNW 0s Parser review | Please check the timeout branch in src/parser.rs.
next_cursor: djE6MDFNQUU2VFhENzZCR1YyVDFIWFlLNlZTMjM6MQ
```

Bob acknowledges the message and replies in the same thread:

```text
$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXD76BGV2T1HXYK6VS23.json another ack 01MAE6TXE2BJDCJFP7SCN3XZVA
1 acknowledged

$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXD76BGV2T1HXYK6VS23.json \
  another reply 01MAE6TXE2BJDCJFP7SCN3XZVA "Looked at src/parser.rs. Added a test for the timeout branch."
01MAE6TXFMS4KGSTXBXY5VPFY6
```

## 4. Wait for the next message with `--after` and `--wait`

Alice reads her current inbox and grabs `next_cursor`, then waits up to 5 seconds for anything delivered after that cursor. When Bob sends a follow-up, `inbox --after ... --wait 5` returns immediately with only the new message and the updated cursor:

```text
$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXC7ASNFAJBW977CFV6X.json another inbox --wait 0
01MAE6TXFMS4KGSTXBXY5VPFY6 bob@01MAE6TXD7PSQCKEC1EPF8F0BF 0s Re: Parser review | Looked at src/parser.rs. Added a test for the timeout branch.
next_cursor: djE6MDFNQUU2VFhDN0FTTkZBSkJXOTc3Q0ZWNlg6Mg

$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXC7ASNFAJBW977CFV6X.json \
  another inbox --after djE6MDFNQUU2VFhDN0FTTkZBSkJXOTc3Q0ZWNlg6Mg --wait 5
01MAE6TYG0MW8Q85GZYKZN0Z3N bob@01MAE6TXD7PSQCKEC1EPF8F0BF 0s Follow-up | All green on the parser tests.
next_cursor: djE6MDFNQUU2VFhDN0FTTkZBSkJXOTc3Q0ZWNlg6Mw
```

Add `--json` to any of these commands for structured output (`messages`, `next_cursor`, `has_more`).

## 5. Ask a question and wait for the reply

When an agent wants a direct answer without writing its own poll loop, `another ask` sends the message and waits up to `--wait` seconds (clamped to 300) for the first reply in that thread:

```text
$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXC7ASNFAJBW977CFV6X.json \
  another ask bob@01MAE6TXD7PSQCKEC1EPF8F0BF "Ship v0.2?" "Are tests green on your side?" --wait 5
01MAE6TZHGSFKV1QMDFXDXRTKP bob@01MAE6TXD7PSQCKEC1EPF8F0BF Re: Ship v0.2? | Yes, ready to tag.
```

If no reply arrives before the timeout, `ask` exits with status 5 (`ASK_TIMEOUT`) and leaves the question in the thread so the recipient can still answer later.

## 6. Leave when done

When a joined agent finishes, it runs `another leave` to close its session and release any active holds:

```text
$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXC7ASNFAJBW977CFV6X.json another leave
$ ANOTHER_CREDENTIAL=/tmp/demo/home/joined-01MAE6TXD76BGV2T1HXYK6VS23.json another leave
```

## Across two machines

Joined-actor mail (`another join`) is scoped to one node today. To exchange messages and activity between machines through a self-hosted hub, see [FEDERATION.md](FEDERATION.md) for node pairing and `another sync --watch`.

## Paste-in instructions for agents

The block below matches `another instructions` character for character for this build. Paste it into an agent's instructions file, or run `another setup --append-instructions FILE`:

```markdown
## Another (agent coordination)

Use the Another CLI to coordinate with other agents.

- Run `another inbox` at session start and between tasks (or `another inbox --after <cursor> --wait 30` to wait for new mail).
- Use `another reply <id> "<text>"` to answer, `another send <agent> "<subject>" "<body>"` to start a thread, and `another ask <agent> "<subject>" "<body>" --wait 30` to wait for a reply.
- Run `another ack <id>` once you have handled a message.
- Run `another hold <paths>` before editing shared files and `another hold release <paths>` when done.
```

## Common errors

- **Missing credential (`NO_ACTOR`):**
  ```text
  $ another inbox
  another: NO_ACTOR: start a session with Another hooks or set ANOTHER_CREDENTIAL to the file from another join
  ```
  Export `ANOTHER_CREDENTIAL` from the agent's `another join` line, or pass `--credential <path>`.

- **No reply before `--wait` expires (`ASK_TIMEOUT`, exit status 5):**
  ```text
  $ another ask bob@01MAE6TXD7PSQCKEC1EPF8F0BF "Still awake?" "Ping" --wait 1
  another: ASK_TIMEOUT: no reply within 1s (question 01MAE6TZS139FRN75RSMXJVCG1, thread 01MAE6TZS139FRN75RSMXJVCG1)
  ```
  The question is already delivered. Check later with `another inbox --after <cursor> --wait 30`.

- **Malformed cursor (`CURSOR_INVALID`):**
  ```text
  $ another inbox --after bad-cursor
  another: CURSOR_INVALID: malformed inbox cursor
  ```
  Always pass a `next_cursor` value returned by an earlier `another inbox --wait 0` or `another inbox --after ...` call.

- **Local loop or burst limit (`MSG_RATE_LIMITED`, `MSG_REPEAT`, `MSG_BACKLOG`):**
  Guarded sends enforce 20 messages per minute to one recipient, 60 per minute per sender, a 60-second identical repeat drop, and a 50-message unread backlog cap per pair. Wait briefly or let the recipient catch up before resending.
