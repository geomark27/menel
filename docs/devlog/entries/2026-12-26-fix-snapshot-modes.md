---
date: 2026-12-26
branch: fix/snapshot-modes
type: fix
author: Marcos Ramos Jacome
agents: claude:orchestrator
pr: pending
version: unreleased
---

# The mouse wheel keeps working after switching tabs

## What changes

- The wheel scrolls Codex after you leave its tab and come back. Before, it walked through the
  messages already sent, as if the pointer were in the text box.
- The same holds for every full-screen program that uses the mouse, and for the other input modes a
  program sets at start: bracketed paste, focus reports, application cursor keys and keypad.
- A program that turns alternate scroll off (`ESC [?1007l`) no longer gets arrow keys from the wheel.
- `menel-cli attach` turns those modes off in your terminal when it ends.

## Why

The UI detaches a session that leaves the view and rebuilds it from a snapshot when it returns. The
snapshot had the alternate screen but not the input modes, which programs send only once. MENEL then
took Codex for a program without mouse support and turned the wheel into Up and Down.

## Files and areas

- `crates/menel-core/src/alacritty.rs`: `snapshot_vt` ends with the input modes.
- `crates/menel-core/src/grid.rs`, `alacritty/render.rs`: new mode `alt_scroll_off`.
- `crates/menel/src/input.rs`, `app.rs`: the wheel honours it.
- `crates/menel-cli/src/attach.rs`: resets the modes on the way out. The snapshot now sets them in
  the user's terminal, and the shell would get mouse reports after a detach.

## How to test

1. `make ci`.
2. Open Codex in a session with a conversation longer than the screen, switch to another tab and
   back, and use the wheel: the conversation scrolls.
3. `menel-cli attach ID` on that session, detach with Ctrl+] then d, and move the mouse: the shell
   prints nothing.

## Notes and follow-ups

- The host writes the snapshot, so the fix needs the new host running, not only the new window.
- Protocol unchanged.
- Still not in the snapshot: scrollback, scroll region, autowrap, insert mode and cursor shape.
