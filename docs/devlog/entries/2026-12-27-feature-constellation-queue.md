---
date: 2026-12-27
branch: feature/constellation-queue
type: feat
author: Marcos Ramos Jacome
agents: codex:orchestrator, claude:implementer
pr: pending
version: unreleased
---

# Constellation host queue for child sessions

## What changes

Start a queue of independent child commands with an explicit parent and job limit.
The host refills slots after successful exits and pauses on failure. The desktop
command palette and CLI can inspect, pause and resume the queue.

## Why

A fixed batch required another launch for every newly available slot. The host can
advance the queue while clients disconnect and observe the actual process outcome.

## Files and areas

- `menel-ipc` and `menel-host` implement the negotiated queue protocol and lifecycle.
- `menel-cli` and `menel` expose launch, status and control operations.
- [ADR-0028](../../adr/0028-host-queue.md), the roadmap and the
  [guide](../../guide/alpha.md) explain the scope and sample plan.

## How to test

Run `make ci`, `make gallery-diff` and the commands in the queue guide. Verify a failed
command pauses pending work, a later resume advances without retrying, and closing the
CLI or UI leaves the host running. Confirm an agent completion report cannot release a slot.

## Notes and follow-ups

Queue state is in memory. Explicit launch is CLI-only. Keep the parent session alive
and use pre-existing worktrees for isolated files.
