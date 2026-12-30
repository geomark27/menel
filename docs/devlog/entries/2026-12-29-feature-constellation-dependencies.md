---
date: 2026-12-29
branch: feature/constellation-dependencies
type: feat
author: Marcos Ramos Jacome
agents: codex:orchestrator, claude:workspace, claude:git, claude:tests
pr: pending
version: unreleased
---

# Schedule Constellation tracks after verified prerequisites

## What changes

Worktree queues accept `depends_on` and `check`. Independent tracks share the job
limit. Each prerequisite must pass a visible check at a verified Git revision.
Use `queue dependencies` to inspect progress and `queue recheck` to request a new
check at an explicitly reviewed commit.

## Why

Agents can finish before their changes are reviewed. Rechecking the input chain
keeps stale results, failed checks and status messages from releasing consumers.

## Files and areas

Workspace parser, IPC, session host, Git verification, CLI, integration tests,
ADR-0028, roadmap, alpha guide and the example under `examples/dependencies`.

## How to test

Run `make ci` and follow [the example](../../guide/alpha.md#schedule-tracks-with-dependencies).
Move one producer branch while the other worker runs. Confirm that the consumer
waits until the developer requests a check at the new revision and it passes.

## Notes and follow-ups

The host keeps evidence in memory. Consumers receive references through
`MENEL_INPUTS`. Automatic integration and recovery after restart remain separate work.

Validation on 2026-12-29 included 1,765 passing tests and two ignored in
`make ci`, four passing native Windows integration tests and a separate Windows
host with Debian workers. The downstream process received both inputs after the
two checks passed. The repository example also completed on a Linux host.
