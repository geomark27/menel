# ADR-0027 — Local agent status reports

- **Status:** Proposed
- **Date:** 2026-12-27
- **Milestone:** M5, P3
- **Builds on:** [ADR-0026](0026-native-orchestration.md), [ADR-0023](0023-agent-runs.md)
  and [ADR-0007](0007-local-ipc-security.md)

## Context

Process observations cannot reliably identify what every agent needs. Providers and local
scripts should be able to report progress and request attention without a provider SDK,
a special prompt, access to private conversations or a network service.

## Decision

Use a versioned JSON object on standard input or in an explicit file at the CLI boundary.
The CLI validates it and sends a typed request over existing local IPC. Version 1 carries
one agent kind and state per live session, with an optional attention message. The CLI
selects the session separately, using an explicit ID or MENEL_SESSION_ID. The host validates
again. This is a same-user interface, with the same trust boundary as local notifications.

Append request and receipt variants to the existing protocol behind the agent-report-v1
feature. Only the requesting client receives the receipt. Other clients see ordinary agent
and attention events and snapshots. Hosts without this feature reject the workflow at
negotiation. Existing sessions without explicit reports keep automatic detection.

After the first report, explicit state takes precedence for that session until exit. A
repeated identical status must not duplicate a pending request. Acknowledging a request
does not answer the agent. A later state transition resolves stale requests. Actual session
exit remains authoritative for process lifetime.

## Consequences

The reporting adapter must continue sending updates. A broken adapter may leave stale
status until session exit. Reports contain data only. They cannot start programs, grant
permissions, merge branches or publish results. Changes to the contract require explicit
version negotiation and compatibility tests.

## Alternatives considered

Parsing console prose would tie state to wording and language. Loading provider plugins
inside the host would give third-party code access to other sessions.

## Revisit if

Revisit identity and ordering before accepting concurrent reporters for one session,
remote reports or richer plan submissions.
