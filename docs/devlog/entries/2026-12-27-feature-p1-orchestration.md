---
date: 2026-12-27
branch: feature/p1-orchestration
type: feat
author: Marcos Ramos Jacome
agents: codex:orchestrator, claude:implementer
pr: pending
version: unreleased
---

# P1 attention, mission control and workspace launches

## What changes

Attention jumps reveal nested sessions and suppress duplicate acknowledgements.
Mission Control lists sessions across projects in the command palette.
Workspace launches support previews and an optional active-session limit per invocation.

## Why

Parallel work needs a reliable path from an alert to the right terminal. Developers also
need to see the launch plan and control how many sessions start on a shared machine.

## Files and areas

- `crates/menel/src/` handles session selection, live palette rows and attention.
- `crates/menel-cli/` implements preview, launch limits, help and tests.
- [Alpha guide](../../guide/alpha.md) covers shortcuts and batch examples.

## How to test

Run `make ci` and `make gallery-diff`. Follow the guide with a parent and two children.
Verify the preview leaves the host stopped, the second child is deferred at two slots,
and increasing to three preserves the live IDs. Open Mission Control, filter by project
and press Enter. Check that Ctrl+Shift+A opens an outstanding request only once.

## Notes and follow-ups

This is assisted launch control. Deferred sessions need another explicit invocation.
Persistent scheduling and automatic retries remain outside this change.
