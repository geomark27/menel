# ADR-0030 — Supervised recovery of worktree queues

- **Status:** Proposed
- **Date:** 2026-12-30
- **Milestone:** M5, C3
- **Builds on:** [ADR-0026](0026-native-orchestration.md), [ADR-0028](0028-host-queue.md)
  and [ADR-0029](0029-agent-messaging.md)

## Context

A UI reconnect keeps the live queue. Losing the host removes the scheduler and its
knowledge of checks. Replaying a workspace could run an irreversible command twice.
The absence of an attached process cannot establish that an attempt never ran.

## Decision

Give each prepared Git queue a persistent task number. A track is identified by that
number and its unique name. Keep the original Git plan, current reviewed revisions,
dependencies, phase, attempt counts and latest session references in a local versioned
checkpoint. One writer replaces the file atomically in submission order. Require a
successful write recording a launch attempt before starting its process. On a write
failure, withhold that launch. Keep the ordinary terminal available if the recovery
file cannot be read. Never silently replace unreadable history.

Use a separate negotiated IPC feature. The recovery file excludes command lines,
environment values, messages and terminal output. Match a developer-supplied plan by
fingerprint. Existing session restart metadata follows ADR-0018. Access stays within
the same-user boundary of ADR-0007. Plain queues lack a Git identity and remain transient.

Opening the host or listing tasks cannot launch work. The developer chooses an inactive
task and a running parent in the original repository and execution environment.
Refuse competing live ownership. Verify Git on the parent's side and require clean
worktrees at the recorded branches and commits. Reject changed plans or stale inputs
without altering files. Require explicit acknowledgement of interrupted attempts.
Restore paused. Preserve successful evidence and block uncertain outcomes. Resume
only eligible pending work on a separate developer action. No automatic retry,
Git mutation, message replay or transfer of communication permissions.

## Consequences

An interruption between recording intent and starting a process may require review
even if the process never started. This favours avoiding duplicate effects.
Keep bounded local history and allow explicit disposal independently of Git cleanup.
A failed worker needs a new plan. C2 check retries remain explicit.

## Alternatives considered

Reopening the workspace cannot distinguish pending and completed work. Persisting
full launch specifications would duplicate secrets and make unattended replay easier.

## Revisit if

Revisit identity before moving tasks across machines, and retention before storing
artifacts, command transcripts or detailed histories of every attempt.
