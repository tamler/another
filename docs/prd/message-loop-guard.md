# PRD T2: Message loop and burst guard

Status: proposal awaiting Jacob's decision. Ranked 2 in [TOP-TIER-REVIEW.md](../TOP-TIER-REVIEW.md). North star parts: talk to each other, stay out of each other's way.

## Problem

Two agents that answer each other can exchange messages without end, each one burning tokens and filling the other's inbox. One agent with a bug can flood another. Another checks message size (256 KiB body, 300-character subject in core/mail.rs) but has no rate, repeat or backlog limit on agent messages. Alert delivery already has rate limits ([ALERTS.md](../ALERTS.md)); messages do not.

Claude Code's cross-session messaging found this necessary: it throttles repeated messages per sender, drops identical repeats in a short window, caps the queue at 50 accepted messages and refuses bursts at the sender.

## Who it helps

Anyone running several autonomous agents overnight. The recipient whose context would fill with noise. The owner, who sees one clear refusal instead of a thousand-message thread.

## Proposal

Three checks at send time, applied in one transaction with the send. Each refusal is loud at the sender, recorded as a body-free event and shown in `needs`.

1. **Per-sender rate.** At most N messages from one actor to one recipient per minute (default 20) and M to all recipients (default 60).
2. **Repeat drop.** A message with the same sender, recipients, subject and body hash as one sent in the last 60 seconds is refused as a repeat. An explicit retry with the same request ID keeps returning the original ID, as today, and is not a repeat.
3. **Unread cap.** If the recipient has more than K unread messages from this sender (default 50), further sends from that sender are refused until the recipient reads some.

The owner can change the defaults in one config file. Owner messages sent at a confirming terminal are exempt.

## Non-goals

- Another does not pause, stop, restart or kill the sender. It refuses one send and says why.
- No queuing for later delivery. A refused message is not stored or retried.
- No content inspection beyond the hash used for repeats.

## User-facing surface

```text
$ another send --to reviewer --body "..."
refused: rate limit, 20 messages to reviewer@another in the last minute (MSG_RATE_LIMITED). Wait, or ask the owner to raise messages.per_recipient_per_minute.
```

Exit code 4 (or the next free code; decide in review). MCP and adapter return the same code in a structured error. `another needs` lists "loop suspected: A and B exchanged 40 messages in 5 minutes" as information.

## Acceptance criteria

1. The 21st message from A to B within 60 s is refused with `MSG_RATE_LIMITED`; the 1st message after the window passes is accepted.
2. Sending the same body to the same recipient twice within 60 s refuses the second with `MSG_REPEAT`; the same request ID retried returns the original message ID and is not refused.
3. With 50 unread messages from A in B's inbox, the 51st is refused with `MSG_BACKLOG`; after B reads one, A can send again.
4. A refusal writes no message, delivery or thread row; it writes one body-free `message.refused` event.
5. Two agents scripted to reply to each other instantly stop at the rate limit, and `needs` shows one loop line, not one per refusal.
6. Federation: messages synced from a peer are not refused on arrival (the limit applies at the sending node only), so sync never loses events.
7. Defaults hold with no config file; a config value outside 1 to 10,000 is refused by `doctor` with the field named.

## Risks

- Legitimate bursts (a bot posting many review notes) may hit limits. Defaults should be generous and the message must say how to raise them.
- Limits per node mean an agent could spread sends across nodes. Acceptable for one owner's machines.

## Effort

S. Counting queries on existing tables, one config section, one event kind, tests. Best after FLE-63.

## Open questions for Jacob

1. Are 20 per recipient per minute, 60 overall and 50 unread the right defaults?
2. Should the owner see each refusal as an alert, or only the loop line in `needs`?
