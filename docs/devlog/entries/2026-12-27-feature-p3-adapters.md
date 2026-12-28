---
date: 2026-12-27
branch: feature/p3-adapters
type: feat
author: Marcos Ramos Jacome
agents: codex:orchestrator, claude:implementer
pr: pending
version: unreleased
---

# P3 local agent reports and adapter interoperability

## What changes

Adapters can send versioned JSON to `menel-cli report`. Explicit state appears in the
existing agent list and attention queue. A repeated report gets a receipt without creating
another request. Sessions that never report retain process-based detection.

## Why

A provider or local script can identify when it needs input more accurately than a terminal
can infer from output alone. A shared contract keeps provider-specific code outside the host.

## Files and areas

- `crates/menel-ipc`, `menel-agent` and `menel-host` validate and handle reports.
- `crates/menel-cli` adds the command and interoperability tests. The desktop client
  recognises the new receipt variant.
- [ADR-0027](../../adr/0027-agent-reports.md) and the [adapter guide](../../guide/agent-reports.md)
  describe the feature, JSON Schema and example Python wrapper.

## How to test

Run `make ci` and the workspace example in the adapter guide. Verify that Claude and Codex
version probes each produce one completion alert, while the unwrapped shell stays usable.
Use `cargo test -p menel-cli --test cli two_adapters` for the scripted waiting and recovery
scenario without provider credentials.

## Notes and follow-ups

The first report takes over detection for the session until exit. Use one adapter per
dedicated session. The example checks process lifetime only. Provider-specific hooks
must send intermediate states. No remote API, command execution through reports or
automatic merges are part of the contract.
