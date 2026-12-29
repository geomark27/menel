# ADR-0026 — Native, optional multi-agent orchestration (Constellation)

- **Status:** Proposed
- **Date:** 2026-12-27
- **Milestone:** M5, C0–C7 after P0–P3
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

### Who decides

The developer sets the goal, approves the plan and retains control over execution and
delivery. Existing agents can propose plans, collaborate, implement and review changes.
MENEL launches selected tools, routes messages and enforces the approved workflow at
the host boundary. MENEL does not supply a model or require a particular provider.

Record the approved plan revision, participants, allowed operations, communication
routes, checks and limits. Show who requested each operation, what ran and why a step
is waiting. Pause affected steps for developer review when scope, provider, permissions
or limits would expand. A revised plan invalidates approvals for changed operations.
Keep unaffected work visible. The developer can redirect remaining work, cancel pending
steps or explicitly stop selected processes without discarding changes.

The host owns execution across UI disconnects. UI and CLI expose equivalent controls.
[ADR-0029](0029-agent-messaging.md) defines independent, opt-in messaging.
[Status reports](0027-agent-reports.md) describe agent state. [Host queues](0028-host-queue.md)
account for process lifetime. Only verified workflow evidence advances dependencies.
These controls cannot constrain external tools beyond the permissions they enforce.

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

P0–P3 supplied the manual trial, session controls, Git inspection and report interface.
The flat host queue is a starting point. The following stages are proposed. Each must
preserve ordinary terminal use with orchestration disabled.

| Stage | Acceptance scenario |
| --- | --- |
| C0 · Messaging | With scheduling off, exchange a correlated reply across providers and revoke access. Verify the failure cases in ADR-0029. |
| C1 · Worktrees | Preview the base commit and paths. Start two visible tracks from one parent. Refuse a collision or dirty checkout that would lose work. Preserve partial setup for inspection. |
| C2 · Dependencies | Reject cycles before launching. Run independent tracks in parallel. Block a dependent track on failed checks or a stale input revision, even after a success message. Resume only with verified prerequisites. |
| C3 · Recovery | Restart the host mid-task. Reconcile recorded attempts with live sessions, Git and checks. Pause uncertain work for confirmation without replaying commands, messages or merges. |
| C4 · Resources | Enforce concurrency and supported CPU, memory and spend limits. Distinguish measured, estimated and unavailable usage. If a required limit cannot be enforced, block launch and ask. Offer a reassignment within approved providers and models without silently transferring context. |
| C5 · Integration | Review each diff and check result. Detect conflicting changes, observe owner merges and rerun combined checks on the final parent revision. Produce one review against the base. |
| C6 · Supervision | From the UI, trace a blocked track to its dependency, messages, resource use and session. Pause, redirect or cancel pending work and verify the CLI reports the same state. |
| C7 · Native workflow | Use a goal once with two compatible providers, then a saved plan with a plain CLI. Exercise Classic, Assisted and Orchestrated modes and the workspace override without repeated orchestration prompts. |

Each stage includes the controls needed to inspect and stop its own operations. C6
brings them together in one view. C7 connects the complete workflow to user preferences.
No stage enables orchestration implicitly.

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
