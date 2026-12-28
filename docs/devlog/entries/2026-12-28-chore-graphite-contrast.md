---
date: 2026-12-28
branch: feature/graphite-contrast
type: feat
author: Marcos Ramos
agents: claude:orchestrator
pr: pending
version: unreleased
---

# Graphite contrast palette

## What changes

- The default palette is a darker neutral grey with more contrast: the terminal goes from
  `#303030` to `#262626` and the window from `#292929` to `#1E1E1E`. Menus, borders and selected
  rows move down with them. There is still no blue tint.
- Primary text is brighter (`#E3E3E3` to `#F2F2F2`) and the accent cyan is more vivid (`#8FBBC0`
  to `#78CDD5`), in the interface, the cursor, links and the terminal's cyan.
- Inactive marks are dimmer (`#B2B2B2` to `#999999`), so they stand apart from secondary text.
- Dim terminal text (SGR 2) keeps 80 % of its intensity instead of 66 %.
- Status and project colours do not change.

## Why

The light grey palette of v0.5.2 left little contrast between the text, the accent and the
background. This iteration keeps the neutral greys and widens that distance. On the graphite
background, dim cyan and grey text needed a softer attenuation to stay legible.

## Files and areas

- `crates/menel/src/view/theme.rs`: token values.
- `crates/menel-core/src/grid.rs`: `Theme::menel`.
- `crates/menel-core/src/alacritty/render.rs`, `tests.rs`: dim attenuation and a test for dim
  default, cyan and grey text.
- `crates/menel/src/links.rs`, `crates/menel/src/search.rs`: colours drawn over the terminal.
- `docs/product/ui.md`: token values.

## How to test

1. `cargo test -p menel -p menel-core`, then `make ci`.
2. `make gallery-diff` and look at `target/gallery-diff/index.html`: scenes change colour and none
   changes layout.
3. `make run` and check an agent session with dim text, a text selection, a search and a link.

## Notes and follow-ups

- The terminal's bright black stays at `#B2B2B2`, lighter than the interface's `DIM`, so it is
  still legible when a program also dims it.
- Programs that paint their own colours do not follow the palette.
