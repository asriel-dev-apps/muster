# muster

A terminal multiplexer built for working with AI coding agents.

muster keeps your shells and agents running in a background server — detach,
close your laptop, reattach later — and treats agent activity as a first-class
signal: it detects what each agent is doing, shows the state at a glance, and
lets you jump straight to the pane that needs you.

## Features

- **Persistent sessions** — a background server owns every PTY; clients attach
  and detach freely over a Unix domain socket
- **Panes and tabs** — split horizontally/vertically, move focus, zoom, resize
- **Agent awareness** — each pane's agent state (`working` / `blocked` /
  `done` / `idle`) is detected via a layered pipeline: explicit reports over
  the socket API, output heuristics (configurable in `agents.toml`), process
  inspection, and quiet-timeout fallback
- **Jump navigation** — one key jumps to the oldest unattended `done`
  (or `blocked`) pane, across tabs; jump back just as fast
- **Sidebar & badges** — tab/agent tree with live state dots, unread
  `done` / `blocked` badges
- **Desktop notifications** — OSC 9 to your terminal while attached, native
  notifications while detached, with a fully configurable policy and a
  custom-command hook
- **Built-in git diff viewer** — review the focused pane's working tree by
  hunk, stage/unstage/discard hunks, watch mode with auto-reload
- **Fully configurable keys** — change the prefix, rebind everything in
  `config.toml`, discover bindings with the built-in key hint popup
- **Copy mode** — vim-style navigation, selection, and search over scrollback;
  copies via OSC 52 and the OS clipboard

## Install

```sh
cargo install --path .
```

Requires a terminal with 256-color support; truecolor is used when
`COLORTERM` advertises it.

## Quick start

```sh
muster                 # start (or attach to) the default session
muster --session work  # named sessions are fully isolated
muster ls              # list sessions
muster kill-server     # stop a session's server
muster diff            # standalone diff viewer for the current directory
```

Default prefix is `ctrl+b`:

| Keys | Action |
|---|---|
| `prefix %` / `prefix "` | split horizontally / vertically |
| `prefix ←↑↓→` | move focus |
| `prefix c` / `prefix n` / `prefix p` | new / next / previous tab |
| `prefix z` | zoom pane |
| `prefix d` | detach |
| `prefix b` | toggle sidebar |
| `prefix J` / `prefix B` / `prefix o` | jump to done / blocked / back |
| `prefix g` / `prefix G` | diff view (working tree / staged) |
| `prefix [` | copy mode |
| `prefix r` | resize mode |

Press the prefix and wait to see every available binding.

## Configuration

`~/.config/muster/config.toml` (or `$MUSTER_CONFIG`):

```toml
[keys]
prefix = "ctrl+a"

[keys.normal]
"prefix s" = "toggle_sidebar"
"prefix x" = "none"            # unbind a default

[notifications]
enabled = true
on = ["done", "blocked"]
focused_pane = false
min_working_secs = 10
backend = "auto"               # auto | native | osc | bell | none

[notifications.hooks]
command = ""                   # e.g. "my-notify {pane} {state} {agent}"
```

Agent detection patterns live in `~/.config/muster/agents.toml` and merge
over the built-in profiles.

### Agent integration

Panes export `MUSTER_PANE_ID` and `MUSTER_SOCK`, so any process can report
its own state:

```sh
muster report --state done
```

For Claude Code, `muster integration install claude` wires this up through
hooks automatically.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
