---
name: tx-dev
description: Use when creating, driving, or tearing down an isolated tx-ide dev instance to test tx or plugin changes without touching the live server or live remotes.
---

# Isolated `tx-ide` dev instances (`tx dev`)

`tx dev` bootstraps standard XDG directories for a separate `TX_APPNAME=<name>` instance with its
own tmux server, clean `config.yaml` (no `remotes:`, `plugins.assistant.enabled: false`), a
`dev:<name>` status chip, and a throwaway `<data>/repos/scratch` repo.

## Commands

```bash
tx dev create <name> [--fake-engine]   # bootstrap and start TX_APPNAME=<name> (auto-overlays current worktree builds)
tx dev ls [--json]                     # list dev instances and live status
tx dev attach <name> [view]            # attach this terminal to <name> (default view: home)
tx dev stop <name>                     # stop agents, watchers, and tmux server (keeps files/logs)
tx dev rm <name>                       # stop and delete all five XDG directories for <name>
```

- **Default (`tx dev create <name>`):** uses host engine logins (`~/.claude`, `~/.codex`,
  `~/.cursor`, `~/.gemini/antigravity-cli`) so real LLM testing works immediately without
  re-authenticating. When run inside a `tx-ide` checkout, automatically overlays built binaries
  from `$CARGO_TARGET_DIR` (or `<repo>/target`, newest of `debug`/`release`) over installed plugins.
- **`--fake-engine`:** installs a zero-auth, zero-cost stand-in `fake` engine as default and
  isolates `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `CURSOR_CONFIG_DIR` into `<state>/engines/` —
  ideal for agents testing `tx` UI or core plumbing without burning tokens.

## Workflow

1. Build only the crate(s) you changed (e.g. `cargo build -p tx-home` or `cargo build -p tx-core`).
2. Create an isolated instance from inside your worktree, keeping `<name>` short (under ~20 chars
   so the tmux socket path stays within macOS's 104-byte limit):
   ```bash
   tx dev create test-home --fake-engine   # or omit --fake-engine for real LLMs
   ```
   Rebuilding a plugin updates its symlink automatically; re-run `TX_APPNAME=test-home tx update`
   if manifests, harness files, keys, or `tmux.conf` changed.
3. Populate and drive the instance:
   - **Agents / scripts:** drive it directly with `TX_APPNAME=<name>` — even from inside a live
     `tx-ide` agent (`tx` drops inherited live `TX_*` variables automatically whenever `TX_APPNAME`
     changes) — and create every session, process, view, or artifact the feature needs for manual
     testing:
     ```bash
     TX_APPNAME=test-home tx ls
     TX_APPNAME=test-home tx create worker --cwd ~/.local/share/test-home/repos/scratch --prompt "hi"
     TX_APPNAME=test-home tx process open notes --kind shell --cwd ~/.local/share/test-home/repos/scratch -- sh
     ```
     If you edited `tx-core`, invoke `TX_APPNAME=test-home ./target/debug/tx ...` from outside the
     instance (sessions inside the instance already use the overlaid binary via `TX_BIN`).
   - **Operator in `tx-ide`:** `tx dev create <name>` starts the dev tmux server in the background
     with its `home` view open (leaving focus alone). Tell the operator `<name>` and what is
     prepared inside it; they press **`prefix+s`** and pick `dev:<name>` (`home`) to switch into it
     without nesting tmux.
   - **External terminal (outside tmux):** `tx dev ls` to list instances, then
     `tx dev attach <name>` to enter one directly.
4. Stop (keeps logs/files) or remove (deletes all five XDG directories) when done:
   ```bash
   tx dev stop test-home
   tx dev rm test-home
   ```

Never add live production remotes (such as `vps-wiktor`) to a dev instance unless the operator
explicitly asks.
