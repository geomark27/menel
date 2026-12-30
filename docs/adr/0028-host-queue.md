# ADR-0028 — A bounded queue of child sessions

- **Status:** Proposed
- **Date:** 2026-12-27
- **Builds on:** [ADR-0026](0026-native-orchestration.md), [ADR-0023](0023-agent-runs.md)

## Context

A launch limit on a single invocation of `up` leaves deferred work for another invocation.
A developer running several independent commands needs slots to refill even when the
client disconnects, with a way to stop scheduling without losing active work.

## Decision

Add a capability-gated local queue to the session host. The CLI resolves a flat saved
workspace into a fixed list of commands. An explicit start supplies a running parent
session and a positive concurrency limit. Children inherit the parent's group. Track
identity is the parent ID plus the unique name within the queue. Only one queue can
belong to a parent at a time. The host handles launches, counts booting and running
sessions and advances on process exit. Agent reports never free slots.

The owner may inspect, pause and resume the queue from another client. A failure pauses
pending launches. Resume continues the remaining work without retrying completed tracks.
Clear requires no active workers and discards only queue metadata and pending launches.
Parent exit stops new launches. Host shutdown cannot launch work. Queue state survives
client disconnects in memory. A host restart never replays commands or restores a queue automatically.

Append IPC variants behind a feature bit. Replies go to the requesting client. Existing
clients see ordinary sessions. Queue status omits launch arguments and environment values.

### Optional Git preparation (C1)

[ADR-0026](0026-native-orchestration.md) adds a separate `worktree-queue-v1` operation.
The host retains one in-memory preview per live parent. Match the resolved queue and
the full Git plan before applying. Run Git through the existing per-session worker in
the parent environment. Reserve the queue slot during setup and honour a pause before
launching. On failure preserve partial work and report it to the requester. Only a
verified set of worktrees enters the scheduler. Ordinary queue starts keep their
existing semantics. See the [CLI workflow](../guide/alpha.md#prepare-a-worktree-per-track).

### Checked dependencies (C2)

Opt in with session rules in a worktree plan. Use separate `dependencies-v1`
requests and replies so older hosts cannot silently drop constraints. Validate
the graph in the loader and again in the host. Include checks and edges in the
preview comparison. Schedule eligible tracks in declaration order. A check is
a visible session with its own exit status and consumes a normal queue slot.

Verify Git inputs through the per-session Git worker. Revalidate the entire
prerequisite chain before dispatch and after checks. Keep reviewed revisions
and the worker and check identities. A new revision needs an explicit
recheck before any consumer has started. Preserve pauses and reject changes to
inputs already consumed. See [dependency controls](../guide/alpha.md#schedule-tracks-with-dependencies).

### Supervised recovery (C3)

[ADR-0030](0030-queue-recovery.md) adds a checkpoint for prepared worktree queues.
A developer can attach an inactive task to a new parent after the host verifies the
original plan and Git inputs. Recovery always pauses. Plain queues remain transient.

## Consequences

Use dedicated flat plans of finite commands. Nested plans and integration remain future steps.
A successful exit only releases capacity. It does not authorize integration or publication.

## Alternatives considered

A CLI polling loop stops when the client closes and can race concurrent launchers.
Starting deferred commands on ordinary workspace open would change existing behaviour.

## Revisit if

Revisit queue identity and persistence before supporting worker retries.
