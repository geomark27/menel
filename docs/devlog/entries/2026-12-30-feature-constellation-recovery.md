---
date: 2026-12-30
branch: feature/constellation-recovery
type: feat
author: Marcos Ramos Jacome
agents: codex:orchestrator, claude:store, claude:queue, claude:tests
pr: pending
version: unreleased
---

# Recover interrupted Constellation queues under developer supervision

## What changes

A prepared worktree queue now has a task number that survives host restarts.
Use `queue history` to inspect the recorded tracks, then `queue recover` to attach
an inactive task to a new parent. The developer reviews interruptions and chooses
when to resume. Discarding a checkpoint leaves the branches and worktrees intact.

## Why

After a crash, a command may have changed files or external state before reporting
its result. Starting the workspace again can repeat those effects. MENEL records
launch intent before the process starts, verifies Git inputs after restart and
keeps interrupted work failed. Completed checks can still release eligible consumers.

## Files and areas

- Host queue, registry, Git verifier and the versioned `recovery.json` writer.
- IPC feature `queue-recovery-v1`, CLI recovery commands and integration tests.
- [ADR-0030](../../adr/0030-queue-recovery.md), roadmap and [recovery guide](../../guide/alpha.md#recover-a-worktree-queue).

## How to test

Run `make ci`. The CLI suite exercises interrupted workers, changed plans, dirty
worktrees, stale commits, duplicate ownership, preserved checks and storage errors.
For a manual test, use a disposable host and two commands with separate markers.
Stop the host during the first command with one job slot. Restart on the same
state directory, recover and confirm that the second marker appears only after
resume. Verify that the first marker appears once. Discard the inactive task and
restart again to check that the Git worktrees remain.

## Notes and follow-ups

Plain queues are transient. Retain the original workspace definition. The host
keeps up to 32 tasks, with counts and latest session IDs per track. Recovery
cannot prove that a process outside the host stopped. Review uncertain effects
before using `--ack-interrupted`. C4 covers resource and provider constraints.
