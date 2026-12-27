---
date: 2026-12-26
branch: feature/p0-stability-performance
type: feat
author: Marcos Ramos Jacome
agents: codex:orchestrator, codex:review, claude:review
pr: pending
version: unreleased
---

# P0 terminal stability and performance

## What changes

The host bounds the raw prompt and trace buffer at 2 KiB per participating session during
large output bursts. Terminal output and signal scanning still receive the full stream.
New tests check concurrent output, reconnection and input latency.
The roadmap records the agreed order for multi-agent work and the P0 integration plan.

## Why

Appending whole chunks before trimming left a large allocation alive per tracked session.
The burst regression reproduced a retained capacity of 131072 bytes for 2048 bytes of data.

## Files and areas

- `crates/menel-host/src/agents.rs` handles the raw tail and regression tests.
- `crates/menel-host/tests/host.rs` covers the three remaining tracks.
- `docs/roadmap.md` describes priorities and checks.
- [ADR-0026](../../adr/0026-native-orchestration.md), the ADR index and the product vision
  document the proposed orchestration workflow. P0 exercises it manually.

## How to test

Run `cargo test -p menel-host --lib prompt_tail` and `make ci`. The tests check the retained
suffix around the size limit, empty chunks, capacity after bursts and a split prompt.

The host integration suite injects 64 bursts into each of four synthetic backend sessions
and checks every byte and sequence number through exit. A real shell test forces eviction
from an eight-byte replay ring and verifies the restored screen and subsequent live stream.

For the manual latency probe, run the following on an otherwise idle machine.

```sh
cargo test -p menel-host --test host input_round_trip -- --ignored --nocapture
```

## Measurement notes

Debian on WSL, debug build, 2026-12-27. Five warmups and 100 probes per phase.
The loaded phase requests a 128-line background burst before each foreground command.
The measured interval starts at IPC input and ends at the shell response marker.
Rendering and keyboard handling are outside this measurement.

| Phase | Median (µs) | p95 (µs) | Maximum (µs) |
| --- | ---: | ---: | ---: |
| Idle | 217.0 | 361.9 | 2676.7 |
| With background bursts | 275.9 | 379.4 | 578.3 |

These samples are a local baseline. Repeat under comparable conditions before attributing
changes to a particular revision.
