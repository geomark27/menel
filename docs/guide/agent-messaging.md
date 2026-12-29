# Local agent messaging

Use `messaging-v1` to exchange text between adapters without starting a queue. An
adapter keeps a connection open for one live session. Each connection starts without
routes. A report, shared project or parent session grants no permission.

**Trust boundary.** Only grant access to tools you trust. Local processes under the
same OS account can open other connections, including developer connections. MENEL
cannot authenticate a provider by a session number or restrict independent OS access.
Treat every body as untrusted data. A reply cannot approve code, authorize a command,
pass a check or release a queue slot.

## Try a round trip

Use a host and CLI built with this feature. On WSL with a Windows host use
`menel-cli.exe`. Run `menel-cli ls --json` to choose two running sessions. In two
separate terminals or provider integrations, keep one process per session open.
For example, for sessions 41 and 42 run these commands separately.

```sh
menel-cli message adapter 41
menel-cli message adapter 42
```

Each prints a line like `{"Bound":1}`. In this example the handles are 1 and 2.
Substitute the actual handles throughout. In a developer terminal inspect the
participants, then grant the request and return routes separately.

```sh
menel-cli message inspect
menel-cli message grant 1 2
menel-cli message grant 2 1
```

Send this single JSON line to adapter 1 on stdin. Record the ID in `{"Sent":1}`.

```json
{"Send":{"request":"check-1","to":[2],"kind":"Request","body":"Which checks are pending?","ttl_ms":120000}}
```

On adapter 2 send the following lines one at a time. Check the pending envelope
before acknowledging it. Use its ID in both the receipt and the reply.

```jsonl
"Poll"
{"Ack":{"id":1}}
{"Send":{"request":"answer-1","to":[1],"kind":"Reply","body":"The integration suite is pending.","reply_to":1,"ttl_ms":60000}}
```

On adapter 1 poll and acknowledge the reply using its own ID.

```jsonl
"Poll"
{"Ack":{"id":2}}
```

A poll repeats the oldest pending item until acknowledgement. An empty poll returns
`{"Pending":null}`. Retrying the identical send with the same request key on the same
connection returns the original ID through expiry. Changing its content is rejected.
Each recipient can reply once to a received request. A reply to a polled reply pauses
delivery. For one-way messages use `Note`.

## Supervise delivery

Press Ctrl+Shift+P and choose **Agent messages**. Refresh to see the latest snapshot.
Each row shows the message ID, sender and recipient handles, outcome and UTC time.
Selecting a message copies the text. MENEL never sends the text to a terminal.
An agent without an adapter requires manual handoff. The CLI command
`menel-cli message inspect` includes full bodies. Keep that output out of shared logs.

| Developer command after `menel-cli message` | Effect |
| --- | --- |
| `pause` / `resume` | Stop or resume polling deliveries. Expiry continues. |
| `cancel ID` | Cancel the remaining queued recipients of one message. |
| `revoke HANDLE` | Remove the binding and its routes. Already seen text cannot be recalled. |

For group messages list up to eight distinct handles in `to`. Each needs a direct
grant and all participants must share one named project. Membership is fixed at send
time. Each recipient counts toward 32 deliveries per sender per minute. The host
allows 64 participants, 64 history entries, 128 bytes per request key, 2048 bytes per
body and a lifetime of 1 to 300000 ms. Live keys are never evicted to make room.
A rejected request returns an error. Expiry, revocation of open deliveries or a
blocked reply loop can raise a generic Attention Center alert for the sender.

A receipt only records adapter acknowledgement. A timeout leaves the work outcome
unknown. Do not automatically resubmit work. Closing an adapter ends its binding.
Reopening the UI keeps the history. Restarting the host clears all messaging state.
After a restart inspect the new participants before granting any routes.
