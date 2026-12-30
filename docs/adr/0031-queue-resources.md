# ADR-0031 — Resource limits and approved alternatives for queues

- **Status:** Proposed
- **Date:** 2026-12-30
- **Milestone:** M5, C4
- **Builds on:** [ADR-0026](0026-native-orchestration.md), [ADR-0028](0028-host-queue.md),
  [ADR-0030](0030-queue-recovery.md) and [ADR-0005](0005-agent-session.md) §7

## Context

A queue bounds how many tracks run at once and nothing else. Several agents can exhaust the
memory of a laptop or spend more than the developer intended. When a provider is unavailable
or too expensive, the developer has to abandon the task and write another plan.

The host samples CPU time and resident memory of each session tree about once per second,
natively and inside WSL. It cannot impose either as an operating system limit yet. Providers
do not report spend to MENEL. The only source is a cost file supplied by the developer.

## Decision

### Limits belong to the queue

An optional `[queue]` table declares `memory_mb`, `cpu_cores` and `spend_usd` for all tracks
together, and a `mode`. Concurrency stays in `--jobs`. The reserved per-session `budget` key
of ADR-0005 keeps its meaning for a later stage.

| Mode | Behaviour |
| --- | --- |
| `pause` (default) | Withhold launches and pause the queue, with an attention item |
| `warn` | Raise the attention item only |
| `enforce` | Requires an operating system limit. The host refuses the queue while it has none |

Neither available mode kills or slows a running process. The developer decides that.

### When a launch is withheld

In `pause` mode, with a CPU or memory limit:

- Withhold the next launch while an active track has no sample yet, so launches are staggered.
- Withhold it while the measured total is at or over the limit.
- Pause when the total stays at or over the limit for 5 seconds. Shorter peaks only delay.
- Pause when an active track has no sample for 10 seconds. Missing is never zero.

Refuse the queue at preview when the host cannot sample that environment at all.

With a spend limit, before launching a worker that declares a provider:

- Pause when the known total is at or over the limit. Reported and estimated amounts both
  count and are shown apart.
- Pause when a finished worker with a provider has no cost. Workers still running are listed
  as pending, so concurrency bounds how far a queue can overshoot.

Resume checks again and pauses again while the cause remains. Raising a limit is an explicit
request that does not resume the queue.

### Approved alternatives

A track may declare its provider and model, and complete alternative commands with their own.
These are the only approved combinations. The preview shows all of them. MENEL does not verify
that a command uses the provider it declares.

The developer can reassign a track that has never started. The host replaces program, arguments
and environment. The alternative gets only its own declared environment, never the one of the
original command, which may hold credentials of another provider. Worktree, branch, dependencies
and check stay. Nothing is reassigned automatically.

### Recovery

The fingerprint of a recoverable queue covers its limits and alternatives when it declares any.
Older checkpoints keep matching. After a host restart, limits and assignments return to the
reviewed plan and costs must be supplied again. Until then a spend limit reports them missing.

### Protocol

A separate negotiated feature, `queue-resources-v1`, carries launch, recovery and controls.
A client never sends limits to a host that would ignore them. Queues without limits or
alternatives keep using the existing messages.

## Consequences

Sampling reacts after the fact. A process can exceed a limit between samples and memory can
grow after a launch was admitted. Resident memory counts shared pages once per process, so the
total errs on the high side. A spend limit is only as current as the last cost file.

## Alternatives considered

- Killing on breach loses work and needs prior consent per ADR-0005.
- Treating missing data as zero would make a limit look respected when nobody checked it.
- Reusing `agent_template` from ADR-0023 couples this stage to R5. Complete commands are
  explicit and can be reviewed as they are.
- Reading provider session files for spend depends on private formats.

## Revisit if

Revisit `enforce` once Job Object and cgroup limits are verified under ConPTY and WSL, and the
spend source when a provider offers a supported usage interface.
