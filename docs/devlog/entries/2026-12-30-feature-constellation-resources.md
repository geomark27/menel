---
date: 2026-12-30
branch: feature/constellation-resources
type: feat
author: Marcos Ramos
agents: claude:orchestrator, claude-haiku:workspace, claude-sonnet:host, claude-haiku:cli, claude-sonnet:tests
pr: pending
version: unreleased
---

# Limit what a Constellation queue may use and reassign its pending tracks

## What changes

A queue can declare limits for memory, CPU and spend in a `[queue]` table. The preview
shows them. When a limit is reached, MENEL withholds the next launches, pauses the queue
and raises an attention item with the reason. It never kills a running process.

A session can declare its provider and model, and alternative commands. The developer can
move a track that has not started to one of those approved alternatives.

New commands: `queue resources`, `queue spend`, `queue limits` and `queue reassign`.
Queues without these keys behave as before.

## Why

Parallel agents can exhaust the memory of a laptop or spend more than intended, and a
queue only bounded how many ran at once. When a provider was unavailable, the only way
out was to abandon the task and write another plan.

A limit is only useful if missing data is visible. A session without a sample, or a
finished agent without a cost, counts as unknown and stops new launches. It is never zero.

## Files and areas

- [ADR-0031](../../adr/0031-queue-resources.md) and the IPC feature `queue-resources-v1`.
- `menel.toml` parsing in `menel-workspace`, for queues only.
- Limits, samples, costs and reassignment in the host queue. Recovery covers the plan.
- CLI commands and previews. Integration tests and `examples/resources`.
- [Guide](../../guide/alpha.md#limit-resources-and-reassign-tracks) and roadmap.

## How to test

Run `make ci`. For a manual test, preview `examples/resources` under a parent in a clean
repository, start it and read `queue resources`. Set a memory limit below the current use
with `queue limits` and check that the queue pauses while the running session continues.
Raise it and resume. Reassign a pending track and check the command it runs.

## Notes and follow-ups

- Limits are checked against samples taken about once per second. They are not operating
  system limits, so a process can exceed one between samples. `mode = "enforce"` is refused.
- Resident memory counts shared pages once per process and errs on the high side.
- Spend comes from the file the developer supplies. MENEL does not verify providers or models.
- After a host restart, changed limits and assignments return to the reviewed plan and costs
  must be supplied again.
- Seen while running the agents: Claude Code waiting at a permission prompt was reported as
  `working` instead of `waiting`. Agent detection needs a separate fix.
