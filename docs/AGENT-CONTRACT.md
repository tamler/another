# another.agent/1

The approved SPEC-B7 contract is checkout, renew and TTL for every temporary
right, under individually minted actors. Another is not a launcher.
The CLI/shared SQLite core is the authority; native callbacks, private
integrations and optional MCP are adapters over it.

## Private enrollment and protocol

Every actor needs explicit owner approval before it can act. A one-use invite
may be issued in advance. Without an invite, a join or new `register`
creates a pending request without creating an actor or granting access.
The owner lists invites, pending requests and actors with
`another join grants`. Approve a request ID or actor ID with
`another join approve ID --owner`, typing the ID at a terminal. Actor
approval lasts until revoked. CLI and stdio clients retry enrollment with
the returned receipt path in `ANOTHER_JOIN_GRANT_FILE`. Native hooks retry
on the next event. Custom adapters must repeat `register` with the same
participant, native key and label.

Issue an invite with `another join grant NAME --owner` and type `NAME` to
confirm. It is bound to that exact label, expires after 600 seconds and is
consumed once. The private verifier stores only a SHA-256 hash; the separate
handoff file contains the secret and the command prints its path. Pass it to
`another join --name NAME --grant-file PATH`, or set
`ANOTHER_JOIN_GRANT_FILE` for local MCP `another_join`,
`another serve --stdio --join NAME`, `another adapter stdio --label NAME`,
native hooks or custom adapters. `another join revoke ID --owner` revokes an
actor approval, invite or pending request. Every actor, including those
present before upgrade, needs approval after upgrade. Messages and history
are preserved.

On shared OVH, only Jacob may issue invites or approve actors and requests.
An agent or bot cannot approve itself or another agent. Typed confirmation
does not isolate processes sharing the same OS account. Unauthenticated
loopback HTTP has no actor authority and refuses actor mutations by name.

`another adapter enroll` creates a local integration grant in a private
directory and prints only its location and participant id. The integration
backend retains the grant; never put it or actor proof in model context,
argv, ordinary environment, logs or an outgoing message.

`another adapter event` reads a typed envelope from stdin:

- Major/minor version, request id and required features.
- Operation and payload, with participant or actor proof where required.
- Actor epoch and exact lease generation/call references for mutations.

Major 1 is required. Unknown required features or incompatible versions refuse.
Optional minor additions are additive. JSON replies include authority time,
request id and typed result/error. A timeout is unknown acknowledgement: query
or retry the same request id, never create a second write. Compatibility business
operations reserve their request id durably before execution; an interrupted
pending acknowledgement refuses instead of executing twice. A retry against a
pending reservation returns `UNKNOWN_ACK` for the first 60 seconds. After that,
the reservation is settled as `INTERRUPTED`. A failure after the business
operation may have committed can settle the receipt as `INTERRUPTED`
immediately. The original caller may see the underlying database, I/O or
serialization error. If saving the final receipt fails, the reservation can
remain pending. These outcomes can occur even when no business change occurred.
Retry an uncertain call with its original request id. On `INTERRUPTED`, inspect
the message or queue item before deciding whether a new operation is needed.

A join or proof-bearing call may also carry an optional presence claim:
host name, pid and the process start token. Another records the local node id
from the home that accepted the call, stores the host and process as a claim,
and compares pid plus start token to distinguish pid reuse. The process that
counts is the harness session process, not a short-lived hook helper. Joined
stdio uses its own long-lived Another process as that session. Hook and one-shot
CLI helpers walk past their wrapper or shell helper and report the first
non-helper ancestor they can see. On Windows the claim may be partial or
unknown. The claim never proves ownership and never authorizes process action.
Another does not start, manage, kill or clean up the process. If a same-machine
process is gone or its pid was reused while the agent still holds a path hold
or a resource lease, Another records one `agent.orphaned` event with the held
items and reports an information-only orphan flag. A later live check-in
records `agent.orphan_cleared`. Remote or otherwise unchecked agents report as
`unknown`, never orphaned, and this changes no hold or lease state.

File subjects (`checkout` of a file, `edit_begin` targets) are exact absolute
paths. The serving process's folder is not the caller's, so core refuses a
relative path instead of resolving it. `another adapter event` runs in its
caller's folder and makes relative file targets absolute from there before
admission; native hooks resolve from the hook payload's `cwd`.

After a native hook admits an edit, it can warn about a matching live exclusive
hold in another checkout of the same repository. The warning uses hook context
and leaves the edit receipt and the lease unchanged.

A file that is itself a link is one subject with its target (D55). An
`edit_begin` target that is a link takes a lease on the link and one on its
target; a file `checkout` of a link takes the target's lease. Either spelling
therefore conflicts with the other, and with a compatibility hold, which
resolves the link to its target.

Inside Another the actor proof travels as a typed value bound to the call, never
as text in an agent-name field, so no event, error, log line, federation event
or database row can carry it. Only its hash is stored.

The integration grant file is created with mode `0600` in a `0700` directory on
Unix, and a grant readable by group or others is refused. On Windows there is no
mode bit and Another adds no ACL code: the grant inherits the ACL of the Another
home, which under the default per-user profile (`%USERPROFILE%\.another`) only
that user and administrators can read. A home set with `ANOTHER_HOME` in a shared
folder is not protected. That is a stated limit.

Roots and dependent children register under private participant authority.
Register/resolve returns canonical identity and private proof before admission.
A public native id, display name, `ANOTHER_AGENT` or `--agent` cannot adopt
or select an actor as mutation authority. Parent/child proofs are distinct.
A public name/id remains usable as a recipient or read-only filter.
A root's name is its label and a fresh id (`label@ROOT_ID`); a child's is its
label followed by its parent's name (`label.parent@ROOT_ID`). A new child whose
name is already taken, by a sibling with the same label or by an actor at
another depth whose dotted labels spell the same name, is refused as a
conflict; register it with a different label.

## Operations

### Read an actor's inbox

Probe for support by sending a `status` envelope with
`"required_features":["mail_inbox"]`. Older candidates reject this feature
with `INCOMPATIBLE_VERSION`. To read, send the following envelope on private
stdin. Set `operation.actor` to the registration reply's `result.proof`,
including its actual epoch.

Polling opens an existing database read-only. After an upgrade, complete
the normal database migration before starting the host's polling loop.

```json
{"major":1,"minor":0,"request_id":"poll-1","required_features":["mail_inbox"],"operation":{"operation":"inbox","actor":{"actor_id":"ACTOR_ID","session_epoch":1,"secret":"RETAINED_SECRET"}}}
```

The reply's `result` contains the actor's public address, total unread count
and newest unread message. New arrivals can precede older unread mail on the
next poll. An empty inbox returns `"message":null`.

```json
{"agent":"child.parent@ROOT_ID","unread":1,"message":{"message_id":"MESSAGE_ID","from":"parent@ROOT_ID","subject":"Review","body":"Which tests passed?"}}
```

Each poll reads the current snapshot, even when the request ID is reused.
The proof selects the recipient. Closing a parent's session revokes its
dependent children's access. Reading leaves deliveries, claims, leases and
activity untouched. The reply occupies at most 2 MiB of compact JSON including
its newline. If a stored message exceeds the budget, the message object
contains only `message_id` and `"omitted":"response size limit"`. Tell the
caller when content was omitted and let them decide whether to acknowledge.

### Acknowledge a delivery

The optional `mail_ack` feature enables the compatibility action
`{"action":"acknowledge","message_id":"MESSAGE_ID"}`. Request it in
`required_features` when relying on it. The actor proof selects the
recipient. Only a message delivered to that actor can be acknowledged.
The write records both read and acknowledged state for that delivery.
Retry an uncertain acknowledgement with its original request ID.
A subsequent poll returns the newest remaining unread message.

### Operation reference

| Operation | Effect |
|---|---|
| Register / resolve | Mint or resolve an individual root/child under retained participant proof |
| Resume | Retain identity, open a new epoch; old rights remain released |
| Checkout / check | Check conflicts and return stored timing; check creates no right |
| Edit begin / check edit | Atomically admit exact targets; revalidate the existing call without renewal |
| Edit complete | Record the correlated outcome; eligible renewal is exact-target/generation only |
| Renew / release | Authenticate exact owned live references; never revive an expired generation |
| Activity | Separate presence and one idle-episode reminder; no file renewal |
| Inbox | Read one actor's newest unread delivery with its current epoch proof |
| Session end | Close the exact epoch and dependent scope tree, releasing every right immediately |
| Compatibility | Authenticated file/resource, queue-next/result, mail and request projections |
| Status | Pure actor/lease/history projection with coverage limitations, no proof output |

Generic file/presence checkout uses the common core directly. Business subjects
must use the corresponding authenticated admission/projection operation: a
generic queue checkout cannot bypass item admission or the owner's limit.
Ordinary mail wake reservations for participating actors still require private
carriage. For M12 alert wakes, a subscribed root actor's native hook binds its
Herdr session using its private proof. The dispatcher checks that the bound
session is current and idle before it delivers a notification. See [ALERTS.md](ALERTS.md).

Compatibility operations replace sender/worker identity with authenticated proof.
They expose common lease metadata with the business projection. Queue/resource
completion or release carries exact current references. Common expiry is
materialized into unfinished queue/request responsibility during writes, without
a caller exemption or extra grace. Resource facts/processes and durable
messages/results/history remain after ownership ends.

## One record and clock

Every temporary subject uses:

`lease_id, generation, owner_actor_id, subject_kind, subject_key,
session_scope_id, session_epoch, last_update_at, ttl_seconds, expires_at,
released_at, evidence_source`.

The one default is **120 seconds**. A positive checkout request is clamped to
**30 seconds through 24 hours**, stored and returned. Renew uses the stored
duration. At `now >= expires_at`, or after release, the right is ineffective
without a sweep. Fresh checkout performs conflict checks and gets a new
generation. Request replay returns the original result without moving its
deadline.

An actor/file has one backing lease shared by retained intent and admitted
operations. Pre on a live file does not renew it. Successful completion, or a
confirmed targeted execution failure, can renew only the exact admitted
still-live generations. Denial, missing Post, unknown/empty target sets,
another file, read/search, stage, process liveness and presence cannot renew it.
Completed or expired call receipts are history, not permission to execute again.

Presence is a separate lease. After the default TTL without attributed activity,
the actor is unused/stale. The next attributable hook advises:

> You were inactive. Release what you no longer need; re-check expired leases before writing.

Evaluate the prior episode before new activity. The reminder neither extends nor
releases rights and sends no wake. A pure status view does not acknowledge it.
Long requested leases retain their actual deadlines.

## Lifecycle and IO limits

Observed authenticated session end closes admission and releases all scoped
rights in one transaction, including dependent children whose own end never
arrived. A child end closes its branch, not parent/siblings. A remapped id or
background label proves no independent lifetime. No dormant countdown or
keep-resource flag delays release. Missing signals rely only on TTL.

Resume requires retained proof and a fresh epoch. Old end/completion callbacks
cannot touch a replacement epoch. A late outcome can remain history without
restoring a right. Native adapters retain the epoch proof they received; they
cannot infer a resumed epoch from public ids or silently adopt it after cache
loss. Private callback carriage must establish a resumed binding explicitly.

Pre is admission-time only. TTL does not stop OS writes or guarantee final
dispatch/permission revalidation. A native operation may outlive its lease.
Reacquire/reconcile file/base/diff versions before further writes; ownership does
not prove hunk authorship. Pre's 300+2700 ms and Post's 50 ms waits are IO budgets,
not ownership clocks. Physical reap grace (600 seconds) is cleanup only.

## Reference profiles and coverage

Claude/Codex use shared root session ids and child `agent_id`. A stock Claude
root without child indicators resolves to root; known child discriminator loss
or contradiction refuses. Grok child-start and remapped sessions bind dependent
child scopes. SubagentStop/Stop alone never closes the session.

Cursor remains installed, quiet and unguarded. The live
`2026.11.22-e9042b2` map has root session/conversation equality, child remapping
to the Task child UUID, parent `tool_output.agentId` and child-transcript
corroboration. No tool-hook `agent_id` or unobserved subagent-start/stop event
is invented. Permission denial is not execution. The observed late interrupt
failure after sessionEnd cannot revive rights; `is_interrupt` is untrusted.
Unstable `hook_ppid` is not shell proof. Cursor shell/CLI mutation stays
`NO_ACTOR`.

Stock shell calls are refused until actual per-call private carriage or a tested
ancestry/call association exists. Ancestry can identify a session, not a shared
child. A returning actor's matched Pre/private callback must refresh its context
before mutation. Only concurrent live actors count toward handle-less ambiguity;
idle registrations are not extra candidates. No match means refusal, not a sole
recent actor fallback. Herdr/Pi callback/carriage support needs actual evidence.

The default MCP catalogue has only identity and lease facade tools. An unbound
connection reports/refuses `NO_ACTOR`; no model-selected id substitutes for a
private connection context. The historical broad catalogue is an explicitly
selected legacy repair surface, not a default integration.

### Portability and native handoff evidence

On 30 Nov 2026 (Manila), Claude Code 2.1.332 and Codex CLI 0.172.0
each invoked the same local stdio MCP marker tool. The tool accepted no
arguments. A root and two subagents in each client made three calls.
Claude's MCP requests carried a distinct `claudecode/toolUseId` on each call.
Its pre- and post-tool callbacks carried the matching `tool_use_id` on all
three. The two child callbacks carried distinct `agent_id` values. Codex sent distinct
`callId` and `threadId` values across its three calls. This test did not
compare Codex hook values or exercise mail delivery or retries. In a separate
Claude check, a hook declined the call and the marker server received nothing.

For a harness integrator, the existing `adapter event` protocol works over
stdin and stdout even when the host has no hooks. Its backend retains the
private grant, registers each actor and supplies proof for that actor's
operations. A host with no lifecycle events can perform explicit operations
and let leases expire. Immediate release requires a reliable end signal.
Enforcing edits made through other tools requires the host to report and
honor edit admission before writing. A host that shares a tool connection
among agents needs trusted per-call attribution for guarded operations.

The M6 release check requires a first-party interface as well. A developer
must be able to exchange work between fresh Claude Code and Codex sessions
in both directions, and discover admitted work, using the published setup.
The marker test establishes a candidate route for correlating native calls.
It does not satisfy the handoff check.

## Cutover, legacy repair and evidence

An operator can expose a local catalog of admitted work to an MCP client
with `serve --stdio --ready-work`. The unbound client can see IDs, labels,
titles, scopes and priorities of ordinary ready items available to any
agent on that node. A reservation or an active one-hour skip excludes an
item. Discovery uses the same skip expiry as `queue next`. Scope filters
narrow the result. A connection with
this visibility acquires no identity, lease or right to claim an item.

Migration uses verified backup plus a transactional schema/catalog step.
Unknown/newer schemas refuse. Quiesce participating writers; upgrade the binary,
daemon and integrations together. Existing legacy current claims are disposed,
not adopted by name; durable facts are retained. Decision D113 and schema versions 15 to 18
were assigned by the architect at merge.

`--unguarded-repair` is an explicit visible operator scope exit for historical
records and observations. Its named labels cannot mutate a minted actor. It is
never an automatic fallback or an installed hook option. The rule is enforced in
the core library, not only at the CLI: a store handle refuses every mutation
selected by a plain name (`NO_ACTOR`) unless it is the explicit repair handle
(`Store::unguarded_repair`), which the CLI, MCP server and hook runner take only
under `--unguarded-repair`. Repair-mode holds are pre-contract records, not
contract leases. An actor never treats a repair hold as a conflict, for edit
admission or for a compatibility `hold`. A repair hold yields only to an actor
hold taken through the compatibility `hold` operation; it does not see actor file
leases from edit admission. That gap is why repair is a visible exit from guarded
participation, never a mode to run alongside participating actors.
Read filters and legacy wake/delivery bookkeeping still select by name. M12
hook alert reads use the hook's private actor proof. Joined MCP subscriptions
and reads use the connection's private actor proof.

Manual-clock core tests, CLI/MCP tests and native payload fixtures are separate
from live client/device proof, measured latency, independent implementation
review and human acceptance. This first PR does not claim guarded-finite native
conformance, a tested stock shell route, publication or release acceptance.
