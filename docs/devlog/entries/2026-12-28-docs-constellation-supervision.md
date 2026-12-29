---
date: 2026-12-28
branch: docs/constellation-supervision
type: docs
author: Marcos Ramos Jacome
agents: codex:orchestrator
pr: pending
version: unreleased
---

# Define developer supervision and agent messaging for Constellation

## What changes

ADR-0029 proposes local agent messaging. ADR-0026 defines who can authorize work
and how to verify each of the eight proposed Constellation stages.

## Why

A manual exchange between Codex and Claude showed that terminal input can connect
providers. Developers need explicit recipients and a reliable distinction between
a reply, a completed check and permission to act.

## Files and areas

ADR index, ADR-0026, ADR-0029, product vision and roadmap.

## How to test

Follow the roadmap links to both decisions. Check that C0 works independently of
scheduling in the design and that C5 keeps integration with the owner.

## Notes and follow-ups

Documentation only. The C0–C7 scenarios are acceptance criteria for future work.
