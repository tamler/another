# Resource registry

Find a registered model/dev server, port, GPU, container or long job before
starting a duplicate. Physical resource facts and processes are durable
observations. Temporary owner/borrower responsibility is a lease.

## Lease policy

Every subject uses checkout, renew and TTL: **120 seconds by default**, with a
positive requested duration clamped to **30 seconds through 24 hours**. The
chosen duration is stored and returned and renew uses that duration.
Repeated checkout is not automatic renewal. There are no resource-specific
defaults, process keepalives or independent ownership grace periods.

An authenticated integration uses the private `another.agent/1` compatibility
operations to register, borrow and release resources, with minted actor proof.
The compatibility rows project the common lease deadline. Exact release
references prevent late callbacks from releasing a replacement generation.
Names and `--agent` are selectors, not authority.

Presence, a session heartbeat, working on another file or a live process cannot
renew resource responsibility. Explicit renewal affirms an exact owned subject.
At expiry, rights cease without waiting for a sweep or physical process exit.
Borrowing a lapsed local resource takes ownership when its process or port is
alive. If the server is dead, start a new one and register it. A registration
that supplies a PID, port or endpoint can reuse the lapsed name for the
replacement. A bare registration reuses the previous location and checks it
the same way borrowing does.

## Session end

Authenticated session end releases every owner/borrower lease of that session
and its dependent children immediately, along with file, presence, queue/request
and reservation subjects. There is no `--keep` exception or dormant countdown.
Another releases the leases and leaves the server running. Once the last lease
ends, the server shows as lapsed in the resource and orphan lists. Another
agent can take over a running server. A dead server stays listed for reference
and cannot be borrowed.
A genuinely independent session needs explicit scoped registration/evidence;
a background label or different native id is not proof of independence.

## Inspecting resources

```sh
another resources
another orphans --no-scan
another doctor
another adapter status
```

Resource listings and the registered entries in the orphan list report
`liveness` for local live and lapsed resources. Lease status and liveness answer
different questions.

- `alive` means the recorded process is running or the TCP port accepts connections.
- `dead` means the recorded process is gone or all applicable loopback addresses
  refused the connection, with no positive result.
- `unknown` means the check could not establish liveness, including when the
  only PID is unverified, there is no location, or the listing runs out of probe time.

On Windows, a closed loopback port can take longer than the 100 ms TCP probe
to refuse the connection. If the probe times out, the result is `unknown`
and adoption is still refused.

JSON and MCP `resource_find` use the same values. The field is null when the
check does not apply. Foreign resources continue to use `reachable`. Listings
check at most eight probeable resources across local and foreign records, with
a 500 ms shared budget. Local TCP checks connect only to loopback. For a port
without an endpoint or with `localhost`, the IPv4 and IPv6 probes run in
parallel within the same 100 ms budget.
Wildcard addresses use loopback in the same address family. Other hostnames
and non-loopback addresses are skipped, leaving only the PID check if available.
Listings observe expired leases without changing the database. If the home has
no database yet, run `another init` first. Doctor uses the last recorded lease
state and skips the liveness checks.

A lapsed resource with no PID, port or endpoint can still be borrowed. The
result reports `unknown` because there is no process or listener to check.
When a location is recorded and the result is unknown, borrowing refuses
adoption. Start a replacement and register its location.

Resource kind/name/id, endpoint, port, PID, purpose, sharing mode and metadata
remain resource facts. A shared resource can have an owner and borrowers; an
exclusive resource refuses borrowing. All temporary references use the same
duration rule.

Repeat `--meta KEY=VALUE` for each metadata entry. Like `send --field`, keys are
trimmed and must be nonempty and unique after trimming. A missing `=`, an empty
key or a duplicate key is a `usage` error (exit 2), and nothing is registered.
Metadata keys are stored in sorted order rather than argument order. Values keep
their whitespace and any further `=` characters; an empty value is allowed. Legacy foreign events are historical/informational and cannot
adopt a new local actor's rights.

## Physical cleanup

Only a human may approve reaping on the owning machine with
`another reap <target> --confirm`. The default 600-second grace period is
for physical cleanup. It leaves lease expiry and session release unchanged.

The historical register/borrow/release/MCP catalogue requires explicit
`--unguarded-repair` and remains outside guarded participation. It prints that
scope exit. The default MCP identity/lease facade refuses mutation without a
private per-actor connection binding. [Contract](AGENT-CONTRACT.md).
