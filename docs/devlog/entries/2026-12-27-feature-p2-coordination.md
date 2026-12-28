---
date: 2026-12-27
branch: feature/p2-coordination
type: feat
author: Marcos Ramos Jacome
agents: codex:orchestrator, claude:implementer
pr: pending
version: unreleased
---

# P2 worktree review, session memory and resource insights

## What changes

Local worktree review flags overlapping paths and stops the review queue on unresolved
conflicts. The app remembers the last focused session alongside its layout and announces
open requests on reconnect. The insights command joins resource samples with optional
session costs from a local file.

## Why

Developers coordinating parallel tasks need to spot overlapping changes before integration,
resume their previous context and distinguish known spending from estimates or missing data.

## Files and areas

- `crates/menel-cli/` implements worktree review, session sampling, cost reports and tests.
- `crates/menel/src/` restores focus and serialises layout writes on a background thread.
- [Alpha guide](../../guide/alpha.md) describes review order, session recovery and cost input.

## How to test

Run `make ci`. Exercise the CLI examples in the guide. The temporary Git repository tests
cover conflicts, resolution and review after integration. Reopen the UI with two projects,
check the selected session and follow any outstanding request with Ctrl+Shift+A.

## Notes and follow-ups

Review is read-only and operates on paths visible to local Git. The user supplies cost
data explicitly. Provider adapters are planned separately.
