# PRD T1: Ordered inbox reads with a cursor and a wait

Status: proposal awaiting Jacob's decision. Ranked 1 in [TOP-TIER-REVIEW.md](../TOP-TIER-REVIEW.md). North star part: talk to each other.

## Problem

A joined agent has two ways to receive messages: poll, or be nudged by a wake or hook notice. Polling has three faults:

- The adapter `inbox` operation returns only the newest unread message. [AGENT-CONTRACT.md](../AGENT-CONTRACT.md#read-an-actors-inbox) says "New arrivals can precede older unread mail on the next poll." Under a burst, an agent can answer the third message before reading the first.
- There is no cursor. An agent that crashes between reading and acking cannot ask "give me everything after the last one I processed". It must re-list and compare.
- There is no wait. `another inbox` returns at once, so an agent waiting for an answer loops with sleeps, wasting turns and tokens, or misses the answer until its next turn.

Redis streams (`XREAD BLOCK`, consumer groups), NATS JetStream durable consumers and MCP Agent Mail (`inbox-events --after`) all give ordered reads from a cursor, and Redis and NATS give a blocking wait.

## Who it helps

Any agent mid-task that sent a question and needs the answer before going on. Plugin and bot authors who want a restart-safe reader for one actor's messages. Hosts that run a polling loop today.

## Proposal

1. **Delivery cursor.** Each delivery to an actor gets a monotonic per-recipient sequence number, assigned when the delivery row is written (locally, or when a synced message is projected into this node). The cursor is opaque to callers.
2. **Ordered page read.** A new read returns deliveries for the acting recipient, oldest first, after a given cursor, up to a limit, with `next_cursor` and `has_more`. Without a cursor it starts from the oldest unread delivery. Reading changes nothing: read and ack state stay separate, as today.
3. **Wait.** An optional `wait` of up to 300 seconds. If the page would be empty, the call blocks until a new delivery for this recipient is written or the wait ends, then returns what it has (possibly empty). Implementation may poll SQLite at a short fixed interval inside the call; no new process, thread pool or daemon is needed.
4. **Same contract on every surface.** Adapter feature `mail_stream` (minor version bump), CLI flags, and the joined MCP read tool.

## Non-goals

- Another does not start, wake, resume or route anything because a message arrived. The wait is the caller's own call returning; it is not a wake.
- No consumer groups or "deliver to one of several agents". That would be routing.
- No redelivery timer. An unacked message stays visible; nothing is resent.
- No change to read, ack, reply or thread semantics.

## User-facing surface

```sh
another inbox --after CURSOR --limit 20 --json
another inbox --wait 120 --json          # blocks up to 120 s if nothing new
another inbox --after CURSOR --wait 60 --json
```

JSON page: `{"deliveries":[{"cursor":"...","message_id":"...","from":"...","subject":"...","body":"...","thread":"...","needs_ack":true}],"next_cursor":"...","has_more":false,"waited_ms":0}`.

Adapter: `{"operation":{"op":"inbox_page","after":"CURSOR","limit":20,"wait_ms":60000}}` with `required_features:["mail_stream"]`. MCP: optional `after`, `limit` and `wait_seconds` on the joined inbox read tool.

## Acceptance criteria

1. Three messages sent A, B, C to one recipient are returned in that order on one page and over three pages of `limit 1`, following `next_cursor`.
2. A read with the last `next_cursor` returns an empty page; a read after a new message returns only that message.
3. `--wait 5` with nothing new returns an empty page in 5 s plus at most 1 s, exit 0.
4. `--wait 30` returns within 1 s of another actor's send to this recipient (local), measured in a test.
5. A message synced from a peer node gets a cursor greater than every earlier delivery on this node, and is returned after them.
6. A cursor from another actor is refused with a stable error code (for example `CURSOR_FOREIGN`); a malformed cursor is refused with `CURSOR_INVALID`.
7. Reading pages leaves read and ack state unchanged (checked before and after).
8. An actor without proof, or with a closed epoch, is refused before any wait starts.
9. Existing `inbox`, adapter `inbox` and MCP behaviour is unchanged when the new parameters are absent.
10. The wait is capped: a request for 3600 s is clamped to 300 s and the reply says so.

## Risks

- Long waits hold a SQLite read connection. Keep the poll interval short and the connection read-only, or reopen per tick.
- Many waiting agents on one node add load. Bound concurrent waits per actor to one; a second wait replaces or refuses the first (decide which in review).
- MCP clients have their own call timeouts. Document a safe default (for example 50 s).
- Schema: one migration for the per-recipient sequence, with the usual backup.

## Effort

M. One migration, core read query, three thin surfaces, tests. Best after FLE-63 to avoid churn in core/mail.rs.

## Open questions for Jacob

1. Should a second concurrent wait for the same actor replace the first or be refused?
2. Is 300 s the right maximum wait?
3. Should the old adapter `inbox` (newest unread only) be documented as superseded once this lands?
