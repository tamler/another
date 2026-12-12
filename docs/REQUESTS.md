# Mail and requests

Messages, threads, read/acknowledgement state, request history and results are
durable facts. Temporary responsibility and delivery/wake reservations are
leases; an acknowledgement is not ownership or completion.

## Actor authority

A sender/worker is a contract-minted root or child actor. An integration carries
private actor proof and epoch through `another adapter event`, outside model
context, argv, ordinary environment and logs. Names and `--agent` can identify
recipients or filters; they cannot authorize the sender or worker.

Authenticated compatibility send replaces sender identity with proof. It can
create a request and set an optional business due time. Request claim/update
uses the same private channel. Release/completion validates the current exact
claim reference; a late callback cannot act on a replacement generation.
The creator's cancellation authority remains distinct from worker ownership.

## Decision requests

Use a decision when one local actor or the human owner needs to answer a
question. With the worker's private credential selected, run

```sh
another decision ask --to "$BOT_ADDRESS" --question "Which build should I test?" \
  --timeout 900 --default "Wait for the owner"
```

Use the bot's full local actor address or the literal `owner`. The command
returns the request ID. The question is a one-line mail subject (up to 300
characters). `another requests --json` shows the question in `title`, the
addressee in `decision_to`, and any `due_at` and `decision_default`. A bot
also receives the opening message. The human owner uses the request list
and can subscribe to [decision alerts](ALERTS.md#decision-alerts).

When Fleshapron handles decisions, use its full local actor address even
if another bot owns the job. For example, with that address in
`FLESHAPRON_ADDRESS`, the worker can ask

```sh
another decision ask --to "$FLESHAPRON_ADDRESS" --question "Which target?"
```

Fleshapron can subscribe to `decision.requested` for that address and
answer with its own credential. The literal `owner` selects the human,
so it does not select Fleshapron. The [quiet subscription example](ALERTS.md#decisions-and-job-outcomes)
sends failures to Fleshapron and completions to the bot that owns each
job. Progress stays quiet. Asking a question leaves job ownership alone.

With the addressed bot's credential selected, answer using the request ID.

```sh
another decision answer "$REQUEST_ID" --answer "Test build B"
```

The local owner may answer either kind of decision by adding `--owner` at a
terminal and confirming. The answer goes to the worker as a reply in the
original thread. An owner reply uses the worker's local mailbox with an
explicit owner subject. The signed event records the owner as the author.
The request becomes `done` and its `note` contains the answer. A normal mail
reply, acknowledgement, claim or completion cannot decide the question.

The optional timeout is a positive number of seconds from creation.
Without it the question stays open until answered. The first answer before
the deadline wins. At or after the deadline a request sweep, alert pass or
attempted answer closes it as `cancelled` and records the optional default
in `note`. Without a default the note stays empty. This emits one
`decision.timed_out` and no answer. Silence never grants approval, even if
the default says yes. Another takes no action on either text.

## Claim timing

One checkout policy applies to file, presence, resource, queue/request and
reservation subjects: **120 seconds by default**, positive requested duration
clamped to **30 seconds through 24 hours**, stored and returned. Renew names an
exact live reference and uses its stored duration.

Request responsibility expires at its common deadline without another grace or
a sweep. Due dates and reminder scheduling are business clocks, never another
ownership timer. A business stale observation cannot grant takeover while a
different actor's common lease remains live. Presence, mail, prompts, process
liveness and file work cannot renew the request claim.

Observed authenticated session end immediately releases all responsibility in
that epoch and its dependent scopes. There is no keep-resource exception or
dormant countdown. Missing end signals rely on ordinary TTL. Messages, read/ack
state, history and results are retained.

## Explicit views and notices

```sh
another inbox --agent ACTOR --unread
another requests
another thread THREAD
another adapter status
```

Use actual public addresses/ids returned by the integration when selecting a
view. Requested status is not a keepalive or an actor credential. Ambiguous
shell identity does not prevent read-only status.

Routine hooks do not inject inbox/queue/wake digests. Their only context notices
are actual conflicts and the one unused/stale reminder. The idle threshold is
the default TTL; the reminder does not renew/release a request or send a wake.
Read-only projections do not claim notifications, acknowledge reminders or
alter ownership.

Business notices about a completed/released request remain durable mail.
A future transport's temporary reservation must use the same common lease and
actual private actor context; unconverted reservation routes refuse for
participating actors. A durable delivered/sent marker is not an ownership clock.

## Legacy compatibility

The historical name-based CLI/MCP catalogue is available only through explicit
`--unguarded-repair`, outside guarded participation. It prints that scope
exit, cannot select a minted actor by name, and is never used by installed
hooks or as an error fallback. Existing experimental remote clients cannot
mutate new actor state with old bearer/name identity alone.

Legacy business due/reminder/history data survives migration, while old current
work claims are not adopted. [Contract](AGENT-CONTRACT.md), [queue](QUEUE.md),
[hooks](HOOKS.md).
