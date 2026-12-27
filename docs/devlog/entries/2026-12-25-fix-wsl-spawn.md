---
date: 2026-12-25
branch: fix/wsl-spawn
type: fix
author: Marcos Ramos Jacome
agents: claude:orchestrator
pr: pending
version: unreleased
---

# Programs in WSL sessions find your PATH

## What changes

- A WSL session that runs a program directly (`menel-cli spawn -- claude`, `menel.toml`, a
  profile) finds what your own terminal finds: `~/.local/bin`, nvm, cargo. Before, `claude` and
  `codex` were not found unless the full path and `PATH` were passed by hand.
- A program that cannot start is a failure. The session ends with exit code 127 (not found) or
  126 (cannot run, or its folder is missing) and shows the reason on its screen. Before, it ended
  without a code and with an empty screen, and `menel-cli wait` said `done`.

## Why

`wsl.exe -e` starts the guest without a shell, so its `PATH` lacks what the startup files add. An
orchestrator that launched an agent in WSL got `done` for a session that had never started.

## Files and areas

- `crates/menel-guest/src/login_path.rs` (new): asks the user's interactive login shell for its
  `PATH` once, when the guest starts, on its own thread and for at most 5 s.
- `crates/menel-guest/src/stdio.rs`: adds that `PATH` to sessions that do not bring one, except
  login shells, which work out their own. Reports the exit code and the reason of a failed start.
- `crates/menel-cli/src/wait.rs`: an end without an exit code counts as `failed`, as its help
  says. This also covers a guest older than this change.
- `docs/guide/alpha.md`.

## How to test

1. `make ci`.
2. In a WSL session: `menel-cli.exe spawn --parent "$MENEL_SESSION_ID" --name t -- claude </dev/null`
   opens Claude Code.
3. The same with a program that does not exist: `menel-cli.exe wait ID` says `failed exit=127` and
   the session shows why.

## Notes and follow-ups

- The shell has to be interactive: nvm and most installers write to `.bashrc` or `.zshrc`.
- A tool installed in a new folder while the guest runs is found on the second try: a program that
  is not found makes the guest ask for the `PATH` again.
- If the shell does not answer, the `PATH` stays as it was before this change.
- Protocol unchanged.
