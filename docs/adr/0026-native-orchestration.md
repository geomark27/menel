# ADR-0026 — Native, optional multi-agent orchestration (Constellation)

- **Status:** Proposed
- **Date:** 2026-12-27
- **Milestone:** M5, phased delivery across P1–P3
- **Builds on:** [ADR-0023](0023-agent-runs.md), [ADR-0016](0016-workspace-trees-and-home.md)
  and [ADR-0005](0005-agent-session.md)

## Context

A developer wants to describe a goal once. Today the developer or a lead agent must repeatedly
explain how to split work, isolate branches, launch workers, collect results and bring changes
back together. The procedure varies by agent and is easy to lose when switching tools.
Other developers already have a workflow and want MENEL to stay out of it.

P0 is our first manual example. The primary checkout holds a stability branch based on
`develop`. Memory, output continuity, input latency and reconnection each have a linked
worktree. The owner wants one review against `develop` after the four tracks converge.

## Decision

MENEL coordinates a parent task and its tracks locally. The session host owns execution
state across UI disconnects. The UI and CLI expose the same operations. Planning can come
from any compatible agent, a saved workflow or the developer. MENEL owns the procedure so
the developer never needs to include orchestration instructions in a task prompt.

### Starting and disabling a workflow

Offer a global preference and a local override for each workspace. Existing workspaces keep
their current behaviour until the owner enables orchestration. A checked-in file can propose
a plan but cannot grant permissions, enable execution or raise local resource limits.

- **Classic** leaves ordinary terminal sessions and the developer's own tools alone.
- **Assisted** previews the plan and lets the developer launch individual steps.
- **Orchestrated** schedules eligible tracks after an explicit task start, within the
  permissions and limits the developer has chosen.

Disabling scheduling stops new launches and retries. Preserve running sessions, changes and
worktrees. Show what remains active and let the developer take over. Reopening a project or
receiving terminal output alone never starts work.

### One plan across providers

A plan identifies the repository, base revision, parent branch, tracks, dependencies,
launch templates and checks. Validate unique track IDs, acyclic dependencies, available
templates and distinct worktree paths before launching. Show the commands, branches,
providers and concurrency limit. Require review for actions outside the approved plan.

An adapter may submit a structured plan or report progress through a supported interface.
Keep provider details in adapters and launch templates. A plain CLI can still run in an
isolated session with a saved or manually supplied plan. Show unavailable capabilities.
Never infer instructions, approval or a successful check from screen text, inactivity or
private conversations.

### Execution and recovery

1. Keep the integration branch in the primary checkout. Record its starting commit.
   Pause if preparing it would displace local changes. Create one branch and linked
   worktree per track from the recorded commit. A dependency that needs another track's
   changes must identify a reviewed revision before it can start.
2. Launch named child sessions under the parent using ADR-0023. Queue eligible work
   within the user's concurrency and resource limits. Prioritise interactive input.
   Surface blocked tracks, failures and requests in Attention Center at any depth.
3. Persist stable task and track IDs separately from session IDs. Record attempts,
   worktree paths, revisions and check outcomes. On reconnect, reconcile with the host
   and Git before retrying. Reuse a matching session. If ownership is unclear, pause
   and ask. A retry must never duplicate a live worker or overwrite a worktree.
4. Show the diff and focused check results for each track. A worker exiting successfully
   does not establish readiness. Require completed checks against the current changes
   and a reviewed commit before marking a track ready for integration.
5. Once all required tracks are ready, present an ordered integration queue. Flag
   overlapping paths as possible conflicts. Follow ADR-0023 §1 and leave commits,
   merges and pushes to the owner. Observe each local merge into the parent, verify
   the expected revision is included and pause on conflicts or unexpected changes.
   Preserve partial progress on failure or cancellation.
6. Run combined checks on the integrated parent revision within the approved plan.
   Invalidate stale results when the revision changes. Present one handoff for review
   against the base branch. No per-track publication or automatic cleanup.

### Delivery and acceptance

| Stage | Evidence |
| --- | --- |
| P0 | Exercise the workflow manually. Record memory, output, latency and reconnect results. Native orchestration is outside the P0 exit criteria. |
| P1 | Start a saved two-track plan without a special prompt. Find both sessions in Mission Control, resolve a request in Attention Center and disable scheduling without losing work. |
| P2 | Run isolated tracks with a concurrency limit, reconnect without duplicate launches, pause on a merge conflict and validate the combined parent after resolution. |
| P3 | Publish the versioned adapter contract. Exercise the same plan with two different providers and a plain CLI fallback. |

## Consequences

The host needs durable coordination state and tests for interrupted operations. Worktrees
isolate files but share Git metadata and machine resources. Queueing bounds concurrent work.
A provider without a planning interface needs a predefined plan or user input. Automatic
merges would require a separate decision revisiting ADR-0023.

## Alternatives considered

- Per-agent prompt recipes require repeated setup and vary across providers.
- One shared checkout lets concurrent edits interfere with each other.
- Mandatory orchestration disrupts existing workflows and ordinary shells.

## Revisit if

Revisit the host boundary if coordination must span machines, the Git model if projects
require several repositories per task, or the approval model before allowing automatic
integration or publication.
