# PRD T3: Current messages guide for joined agents

Status: proposal awaiting Jacob's decision. Ranked 3 in [TOP-TIER-REVIEW.md](../TOP-TIER-REVIEW.md). North star parts: almost no setup, talk to each other.

## Problem

A new user who looks for how agents exchange messages finds [INBOX.md](../INBOX.md). Its first line says the walkthrough is "historical compatibility documentation" that needs `--unguarded-repair` and must not run beside participating actors. The current path (`another join`, the printed credential, joined stdio MCP) is spread across [HARNESS-INTEGRATION.md](../HARNESS-INTEGRATION.md), a 1,086-line guide, and [REQUESTS.md](../REQUESTS.md), which is dense with contract terms. `another --help` still describes "agents working on one project on one machine", while VISION and the north star cover several machines.

MCP Agent Mail ships a short quick start and a ready-made block to paste into AGENTS.md or CLAUDE.md. Claude Code's guide is organized by task ("message another session", "see which sessions Claude can reach").

## Who it helps

New users and the agents they start. Maintainers answering "how do I make two agents talk".

## Proposal

1. A new guide, `docs/MESSAGES.md`, for the current joined path only, as a recorded run on an installed build:
   - two agents join (`another join --name ...`), with the approval step from #389 once it merges;
   - send, read, reply, ack, follow a thread;
   - the same exchange between two machines through a hub (link to FEDERATION.md for pairing);
   - what to do on the common errors, with the exact text.
2. A short block for agents to paste into their instructions, generated from `another instructions` so it cannot drift.
3. INBOX.md keeps its legacy walkthrough under a clear "Legacy repair" heading and links to MESSAGES.md at the top.
4. A note in the guide's open questions listing the stale `--help` about line for a later code PR. This docs PR does not change code.
5. When T1 and T5 land, the guide gains the wait and ask steps.

## Non-goals

- No new commands or behaviour. Docs only.
- Nothing about launching or managing agents; the guide starts from agents the user already runs.
- No rewrite of HARNESS-INTEGRATION.md beyond adding a link.

## User-facing surface

`docs/MESSAGES.md`, a link from README.md, START-HERE.md and INBOX.md, and a site guide page if the site owner wants one.

## Acceptance criteria

1. Every command in MESSAGES.md is copied from a recorded run on a named build, with the build and date stated, as INBOX.md does today.
2. No command in MESSAGES.md uses `--unguarded-repair` or `--agent` as authority.
3. The paste-in block matches `another instructions` output for that build, character for character.
4. `python3 scripts/check-copy.py` and `sh site/build.sh` exit 0.
5. A reader with only MESSAGES.md completes a two-agent exchange on one machine (checked by a fresh lane following it literally and recording the result).
6. INBOX.md's first screen links to MESSAGES.md.

## Risks

- The join flow changes with #389; record the run after it merges or mark the approval step as pending.
- Two guides can drift. Keep INBOX.md as legacy only and say so.

## Effort

S. One recorded run, one new page, three links.

## Open questions for Jacob

1. Should MESSAGES.md wait for #389 to merge so the recorded run includes approval?
2. Should the `--help` about line be fixed in the next code PR that touches cli.rs, or in its own small PR?
