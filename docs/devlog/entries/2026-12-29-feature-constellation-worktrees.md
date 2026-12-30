---
date: 2026-12-29
branch: feature/constellation-worktrees
type: feat
author: Marcos Ramos Jacome
agents: codex:orchestrator, claude:git, claude:integration-tests
pr: pending
version: unreleased
---

# Prepare isolated worktrees for a Constellation queue

## What changes

C1 adds an optional worktree plan to `menel-cli queue start`. Preview the base,
commands and paths with `--branch NEW --dry-run`. Apply with `--branch NEW --at FULL_COMMIT`.
The host prepares the parent branch and every child checkout before starting workers.
The existing queue controls still apply. Ordinary queues keep their previous behaviour.

## Why

Developers can approve one plan and inspect each agent in a separate checkout.
Rechecking the resolved commands as well as HEAD catches edits to external plans.
A failed setup preserves the work already created for the owner to inspect.

## Files and areas

IPC, host Git workers and queue reservation, CLI, client event handling, integration
tests, ADR-0028, the alpha guide and roadmap.

## How to test

Run `make ci` and follow [Prepare a worktree per track](../../guide/alpha.md#prepare-a-worktree-per-track)
in a disposable repository. Change the workspace file or add an untracked file
between preview and start. Confirm refusal before any branch or child is created.

## Notes and follow-ups

Windows native tests exercised two child sessions and refusal paths. An isolated
Windows host with a Debian guest created two linked worktrees in a temporary clone.
Two CLI adapters exchanged a request and a correlated reply. Replacing one adapter
removed its routes. The Windows message palette unit test passed. Installed UI and
live provider-specific hooks still need validation on a build with C0.

Previews and queue state live in host memory. Git commands run sequentially and
cannot roll back as a unit. The owner handles integration and cleanup.

The final `make ci` run passed with 1,751 tests passed and two ignored, including
the adapter disconnect regression. Separate Windows runs passed five worktree
integration tests, four messaging integration tests and fourteen host and palette
unit tests.
