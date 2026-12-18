# PRD T4: Faster cross-machine delivery

Status: proposal awaiting Jacob's decision. Ranked 4 in [TOP-TIER-REVIEW.md](../TOP-TIER-REVIEW.md). North star part: talk to each other across machines.

## Problem

Across machines, a message moves only when a spoke runs `another sync`. The documented loop is `another sync --watch --every 30` ([FEDERATION.md](../FEDERATION.md)). A question from an agent on the Mac to one on OVH can wait up to one interval to reach the hub and up to another to reach the other spoke, so up to about a minute each way with a 30-second interval. A shorter interval adds load and still adds delay.

Claude Code Remote Control and NATS deliver across machines in well under a second. Another does not need that, but a reply should feel like a conversation, not like email.

## Who it helps

Agents split across Jacob's Mac and OVH. Any owner running a hub and spokes.

## Proposal

Two changes inside the existing sync design, keeping signing, nonces, cursors and the hub-and-spoke shape:

1. **Long-poll pull.** `GET /fed/pull` accepts an optional `wait` (up to 25 seconds). If the hub has nothing after the cursor, it holds the request until a new event for this spoke arrives or the wait ends, then answers as today. The hub signs the answer as it does now.
2. **Push on write.** In `sync --watch`, a local message send (or any local event) triggers an immediate push instead of waiting for the next tick. Implementation: the watch loop checks for new local events at a short interval (for example 1 second) and pushes when there are any.

`sync --watch` keeps `--every` as the fallback interval. With both changes, a message reaches the other spoke in about 2 seconds in normal conditions.

## Non-goals

- Another does not start `sync --watch`. The owner runs it, or the existing daemon setup does, as today.
- No direct spoke-to-spoke connections, no mesh, no relay service (VISION non-goals).
- No change to who may read which events, or to event signing.

## User-facing surface

```sh
another sync --watch                 # now long-polls the hub and pushes on local writes
another sync --watch --every 30      # fallback interval, unchanged meaning
another peers                        # shows "live" when a long-poll is open
```

Wire: `GET /fed/pull?after=...&wait=25`. Older hubs ignore `wait` and answer at once, so a new spoke still works against an old hub.

## Acceptance criteria

1. In a two-spoke test through one hub, a message sent on spoke A appears in the recipient's inbox on spoke B within 3 seconds in 20 of 20 runs.
2. With no traffic, each spoke makes at most one pull request per 25 seconds.
3. A new spoke against a hub without long-poll falls back to the `--every` interval and still delivers.
4. An old spoke against a new hub (no `wait` parameter) behaves exactly as before.
5. The hub caps open long-polls per paired node at one and refuses extras with a clear status.
6. Dropping the connection mid-wait loses no event: the next pull from the same cursor returns it.
7. Replay protection still holds: a replayed pull request with an old nonce is refused while a long-poll is open.
8. Hub restart during open long-polls: spokes reconnect and continue from their cursors.

## Risks

- Held HTTP connections on the hub; fine for a few machines, which is the only supported shape.
- Proxies may cut idle connections; 25 seconds stays under common limits.
- The hub's signed answer covers the request nonce, so a held request must still answer with that nonce. Check this with the D101 and D103 signing rules.

## Effort

M. Hub handler with a wait, a wake-up signal on event insert, spoke watch loop change, compatibility tests both ways.

## Open questions for Jacob

1. Is about 2 seconds the target, or is under 10 seconds enough (which a shorter `--every` alone might give)?
2. Should `another daemon` on a spoke run `sync --watch` by default once paired? That would be a setup default for an existing loop, not a new process type; confirm it fits the scope rule.
