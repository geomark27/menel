---
date: 2026-12-29
branch: feature/constellation-messaging
type: feat
author: Marcos Ramos
agents: codex:orchestrator, claude:protocol, claude:broker, claude:cli, claude:integration
pr: pending
version: unreleased
---

# Local agent messaging for Constellation

## What changes

C0 adds opt-in local messaging. Adapters exchange requests, receipts and replies
over a dedicated connection. The command palette shows history and delivery controls.
The host expires pending deliveries and raises attention alerts without running tools.

## Why

Agents need to exchange text across providers without typing into a shell or
confusing a report of completion with permission to act.

## Files and areas

IPC, host routing, attention IDs, CLI, command palette and the messaging guide.

## How to test

Run `make ci` and follow [the round trip](../../guide/agent-messaging.md).
Retry the original request. Pause a group delivery, revoke one recipient and resume.

## Notes and follow-ups

Handles last for one adapter connection. History is memory-only. An isolated test host
routed a synthetic word from OpenCode (DeepSeek Flash) to Claude Sonnet through
a temporary JSON-lines harness. The reply correlated, a revoked group member
received nothing and retries returned the original ID. A restart cleared the routes
and history. The harness used external provider processes and dedicated test sessions.
Validate the installed Windows UI and provider lifecycle hooks before closing C0.
