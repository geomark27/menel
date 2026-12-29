# ADR-0029 — Local messaging between agents under developer control

- **Status:** Proposed
- **Date:** 2026-12-28
- **Milestone:** M5, C0
- **Builds on:** [ADR-0007](0007-local-ipc-security.md), [ADR-0027](0027-agent-reports.md)
  and [ADR-0028](0028-host-queue.md)

## Context

In a manual trial, Codex located an existing Claude session, read its visible prompt,
sent a request through terminal input and observed a reply. This works across providers.
It also risks sending text to a shell after the agent exits, disclosing unrelated output
or confusing an echoed prompt with a reply. A developer needs to see who asked for what,
which recipients responded and where to intervene.

## Decision

The local session host routes explicit messages between enrolled participants. The
developer selects existing sessions or approves new launches of installed tools. MENEL
supplies transport and controls. Agents supply reasoning and choose how to answer.
Messaging works independently of the [Constellation scheduler](0026-native-orchestration.md).

### Participation and permissions

- Start with messaging off. Direct messaging permits a specific pair to communicate.
  Group messaging expands to a visible snapshot of approved recipients in one workspace.
  Joining later grants no access to earlier messages. Replies go to the sender by default.
- In orchestrated mode the approved plan can narrow these routes by task, track and
  attempt. A parent relationship, shared directory or matching group name grants no access.
  A developer may enable direct messaging with scheduling disabled.
- Bind each adapter connection to a host-issued participant handle for one live session
  and agent instance. Derive the sender from that binding. Reject stale handles, ambiguous
  targets and routes outside the grant. Invalidate bindings on exit, replacement or
  revocation. Never retarget by session name or trust an ID in the body as identity.
- Show the developer pending deliveries and the effective routes. Allow inspection, pause,
  cancellation of pending delivery and revocation. Recheck grants before delivery.
  Revocation blocks future delivery. Already delivered data cannot be recalled.
  Stopping a running process is a separate explicit action.

### Delivery and visibility

Negotiate a separate versioned IPC capability. Keep report v1 unchanged. A message has a
client request ID, destination, kind (note, request or reply), bounded text, optional
reply reference and expiry. The host records a message ID, sender, concrete recipients,
time and applicable task references. Reject invalid or oversized input before enqueueing.
Deduplicate retries by sender binding and request ID through expiry. Reject a changed
payload under the same key. Preserve order per recipient and track each outcome separately.

| Observation | Meaning |
| --- | --- |
| Queued | The host accepted the message for an approved route. |
| Delivered | A recipient adapter acknowledged receipt. Human review and execution remain unknown. |
| Replied | That recipient returned an explicit reply referencing the request. |
| Rejected, cancelled or expired | Show the reason and any earlier receipt. A timeout leaves the outcome of work unknown. |

Render message bodies as inert text. Never paste into a PTY, simulate Enter, inspect
private conversations or run commands as a delivery fallback. For an unsupported agent,
show the limitation and let the developer copy a message manually. Keep ordinary terminal
controls separate. Older clients and hosts continue to support their existing operations.

Keep a bounded, inspectable in-memory history across UI reconnects. Show sender, target,
time and outcome in CLI and UI. Route actionable failures to Attention Center. Exclude
message bodies from diagnostics and durable logs by default. Do not collect terminal
transcripts, credentials or environment snapshots. Host restart ends C0 bindings and
pending delivery. C3 may persist coordination metadata and must reconcile before resuming.

### Limits of autonomy

Treat all content as untrusted data. Messages and reports cannot grant permissions,
approve plans, release queue slots, satisfy dependencies, attest checks or authorize Git
operations. Only the developer can expand the approved scope. Bound message size, queue
depth, rate, fan-out, automatic reply depth and request lifetime. Count each recipient
against the budget. Reject excess traffic visibly and pause automatic exchanges on loops.
Never automatically resend an unanswered request as a new task.

These controls govern MENEL-mediated operations. Same-user local IPC does not isolate
a hostile process with the developer's OS permissions. A worktree does not sandbox files,
network access or provider tools. Show these limits before granting autonomy.

## Acceptance

1. With scheduling off, exchange a request and correlated reply between two different
   providers. Reconnect the UI and retry the same request without duplicate delivery.
2. Revoke one group recipient while paused. Resume and confirm only the remaining
   recipients receive the message. Reject a forged sender and a reused session name.
3. Exercise timeout, a reply loop, host restart and an unsupported CLI. Surface the
   outcome without replaying work or writing terminal input.
4. Send a message claiming approval and report "done" from a live process. Verify
   permissions, queue capacity, dependency readiness and Git state remain unchanged.

## Consequences

Adapters must explicitly support receipt and reply. This costs integration work and
leaves plain terminals with manual handoff. A bounded history can lose older exchanges.

## Alternatives considered

Screen scraping couples delivery to terminal focus and rendering. Reusing status reports
would conflate session state with addressed messages and break existing adapters.

## Revisit if

Revisit trust and retention before cross-machine routing, multiple OS users, persistent
message bodies or unattended interaction with a terminal-only agent.
