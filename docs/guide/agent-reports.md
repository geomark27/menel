# Agent reports v1

Use this local interface to connect a CLI tool or provider hook to Mission Control and
Attention Center. See the [JSON Schema](agent-report-v1.schema.json) and
[ADR-0027](../adr/0027-agent-reports.md). No provider login or SDK is required by MENEL.

## Send a report

Use a dedicated, running MENEL session. The first successful report replaces inferred
agents in that session with a single logical agent until the session exits. Use a fresh
session to switch agent kinds or return to automatic detection. Leave ordinary shells
and tools without adapters on the default detection path.

From a hook in that session, pipe one UTF-8 document to the CLI and close stdin.

```sh
printf '%s\n' '{"version":1,"agent":"builder","state":"waiting","message":"Review the migration?"}' | menel-cli report --json
printf '%s\n' '{"version":1,"agent":"builder","state":"working"}' | menel-cli report --json
```

Alternatively use `menel-cli report --session 42 --file report.json --json`.
An explicit ID overrides `MENEL_SESSION_ID`. Verify the intended host and session with
`menel-cli ls --json` before reporting from outside a session. For a Windows host in WSL,
use `menel-cli.exe` and pipe stdin or supply a Windows-readable file path. For a named
host place `--host NAME` before `report`.

A successful response such as `{"accepted":true,"session":42}` confirms host acceptance.
It grants no permission and says nothing about whether a developer has seen the message.
Use `agents --json`, `attention --json` or Mission Control to inspect the result.

## Contract

| Field | Rules |
| --- | --- |
| `version` | Required integer literal `1`. |
| `agent` | Required stable kind. Use 1–64 ASCII letters, digits, dots, underscores or hyphens. |
| `state` | Required. Choose `starting`, `working`, `waiting`, `idle`, `done` or `failed`. |
| `message` | Optional for `waiting` only. Up to 512 UTF-8 bytes, nonblank, no control characters. |

The maximum document size is 4096 bytes including whitespace. Unknown and duplicate keys
are errors. The CLI also checks byte lengths and the literal version representation, which
JSON Schema cannot fully express. Never include private prompts or secrets in messages.

- Send updates in order from one reporter. Repeating the latest report is idempotent,
  even after an acknowledgement. A changed waiting message replaces the previous request.
  Leaving `waiting` clears it. The agent listing spells this state `waiting_for_input`.
- Reported agents have high confidence and a logical PID of zero. State changes use the
  existing event stream. Detection trace recording stops for the reporting session.
- Acknowledgement clears the alert only. It never sends input to the agent. A completion
  or failure report creates a notification but does not terminate the session.
- This is a local same-user interface. A session ID identifies the target and is not a
  credential. Only connect trusted adapters. No report can execute a command or merge code.
- The host advertises `agent-report-v1` over IPC v4. Old hosts receive no new request.
  Nonzero exit codes indicate failure. If a receipt times out, check the current session
  and retry only the latest state. Avoid retrying an earlier event over a newer decision.

## Example adapter

[run.py](../../examples/adapters/run.py) wraps a command in a dedicated session using
Python 3.8 or newer. It sends `working` before launch and maps the exit code to `done`
or `failed`. It inherits the terminal and never reads the command's output. It requires
a successful first report. Set `MENEL_CLI` to the client executable and optionally
`MENEL_REPORT_HOST` for a named host. Use a provider's own events for mid-run decisions.

For a smoke test, save this workspace beside a copy of the adapter. On Windows choose
the Python executable available on your PATH. The provider checks only print versions.

```toml
[workspace]
name = "adapter-demo"

[[session]]
name = "first"
command = ["python3", "run.py", "claude", "claude", "--version"]

[[session]]
name = "second"
command = ["python3", "run.py", "codex", "codex", "--version"]

[[session]]
name = "plain"
```

Preview with `menel-cli up . --dry-run`, then launch with `menel-cli up .`. Expect two
completion notifications and a regular shell. No assistant prompt is needed.
