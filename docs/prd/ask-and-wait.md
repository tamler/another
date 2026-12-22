# PRD T5: Ask and wait for a reply

Status: proposal awaiting Jacob's decision. Ranked 5 in [TOP-TIER-REVIEW.md](../TOP-TIER-REVIEW.md). North star part: talk to each other.

## Problem

An agent that needs a quick answer from a peer ("did the migration finish?", "which port is your dev server on?") must send, note the message ID, then poll `thread` until a reply appears, then parse it. Most agents do this badly: they poll too fast, give up too early, or forget the question.

NATS request and reply sends a message with a reply subject and returns the first answer or a timeout. A2A offers synchronous request and response. #388 adds `decision ask` and `decision answer` for questions to a bot or the owner, with a timeout default; it does not cover a quick peer question, and it records a decision rather than returning an answer to a waiting caller.

## Who it helps

Agents coordinating mid-task. Owners, who see fewer "are you there?" loops.

## Proposal

`another ask` sends one message that asks for a reply and then waits, using T1's wait, for the first reply in that thread from any of the recipients. It prints the reply and exits 0, or exits with a distinct code on timeout. The question and any late reply stay in the thread as ordinary messages.

If T1 has not landed, `ask` may poll the thread at a fixed short interval inside the call; behaviour is the same.

## Non-goals

- Another does not wake, start or resume the recipient. If the recipient is not running, the ask times out; T7 (sender-side status) can say why.
- No routing to "whoever is free"; the caller names recipients.
- No retries or reminders on a timer.
- Not a replacement for #388. Decisions with a default and an approver stay in `decision ask`.

## User-facing surface

```sh
another ask --to db-agent --body "Did the migration finish?" --wait 120
# prints the reply body; exit 0
# on timeout: "no reply from db-agent@shop in 120 s (ASK_TIMEOUT). The question stays in thread 01M...". exit 5 (or the next free code)
another ask --to a,b --wait 60 --json   # {"message_id":...,"thread":...,"reply":{...}|null,"timed_out":bool}
```

MCP: `another_ask` with `to`, `subject`, `body`, `wait_seconds`. Adapter: `{"op":"ask",...,"wait_ms":...}` behind a feature flag.

## Acceptance criteria

1. A replies in the thread 2 s after B's ask: B's `ask` returns that reply within 1 s of it being written, exit 0.
2. No reply within `--wait 3`: exit with the timeout code after 3 s plus at most 1 s; the question remains in both inboxes.
3. A reply in a different thread, or a new message from A not in the thread, does not end the wait.
4. With two recipients, the first reply ends the wait and the JSON names who replied; a later reply arrives as an ordinary message.
5. A reply from a cc recipient ends the wait only if Jacob answers open question 2 with yes; the test covers whichever rule is chosen.
6. The question is sent exactly once even if the wait is interrupted (Ctrl-C) and the command rerun with the same request ID.
7. `ask` refuses without actor proof, and refuses `--wait` above the T1 maximum with the clamp stated.
8. Across nodes (with T4), an ask to a spoke agent gets its reply in one call when both sides are syncing.

## Risks

- Agents may use `ask` with long waits and block their own turn. Keep the maximum equal to T1's and document short waits.
- Overlap with #388. Keep names and docs clearly separate: `ask` returns an answer to a waiting caller; `decision` records an approval.

## Effort

M standalone, about S once T1 is in. One command, one MCP tool, tests.

## Open questions for Jacob

1. Should `ask` require T1 first, or ship with its own internal poll?
2. Should replies from cc recipients count?
3. Is a separate exit code for timeout acceptable, given the existing exit code table?
