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
tx dev attach <name> [view]            # attach this terminal to <name> (default: testing view or home)
tx dev stop <name>                     # stop agents, watchers, and tmux server (keeps files/logs)
tx dev rm <name>                       # stop and delete all five XDG directories for <name>
```

- **Default (`tx dev create <name>`):** uses host engine logins (`~/.claude`, `~/.codex`,
  `~/.cursor`, `~/.gemini/antigravity-cli`) so real LLM testing works immediately without
  re-authenticating. When run inside a `tx-ide` checkout, automatically overlays built binaries
  from `$CARGO_TARGET_DIR` (or `<repo>/target`, newest of `debug`/`release`) over installed plugins.
- **`--fake-engine` (preferred for manual testing):** installs a zero-auth, zero-cost **persistent**
  stand-in `fake` engine as default and isolates `CLAUDE_CONFIG_DIR` / `CODEX_HOME` /
  `CURSOR_CONFIG_DIR` into `<state>/engines/`. Default fake-engine sessions stay alive indefinitely
  until `tx stop` or `tx dev stop/rm` — populated agents do not expire before the operator tests.
  Omit `--fake-engine` only when the feature explicitly requires real LLM calls.

## Workflow

1. Build only the crate(s) you changed (e.g. `cargo build -p tx-home` or `cargo build -p tx-core`).
2. Create an isolated instance from inside your worktree, keeping `<name>` short (under ~20 chars
   so the tmux socket path stays within macOS's 104-byte limit):
   ```bash
   DEV_DATA=$(tx dev create test-feat --fake-engine)   # omit --fake-engine only for real LLM tests
   ```
   Rebuilding a plugin updates its symlink automatically; re-run `TX_APPNAME=test-feat tx update`
   if manifests, harness files, keys, or `tmux.conf` changed.
3. Populate persistent sessions and fixtures:
   - Drive the instance directly with `TX_APPNAME=<name>` — even from inside a live `tx-ide` agent
     (`tx` drops inherited live `TX_*` variables automatically whenever `TX_APPNAME` changes). If
     you edited `tx-core`, invoke `TX_APPNAME=<name> ./target/debug/tx ...` from outside the
     instance (sessions inside the instance already use the overlaid binary via `TX_BIN`).
   - Create every agent, process, artifact, or fixture the feature needs. With `--fake-engine`,
     every created agent (via `tx create` or layout `agent:` panes) runs persistently until stopped;
     move agents into realistic states with hooks:
     ```bash
     AGENT_ID=$(TX_APPNAME=test-feat tx create worker --cwd "$DEV_DATA/repos/scratch" --prompt "feature check")
     TX_APPNAME=test-feat TX_SESSION_ID="$AGENT_ID" txi hook Stop </dev/null               # -> idle
     TX_APPNAME=test-feat TX_SESSION_ID="$AGENT_ID" txi hook PermissionRequest </dev/null  # -> waiting
     TX_APPNAME=test-feat TX_SESSION_ID="$AGENT_ID" txi hook UserPromptSubmit </dev/null   # -> working
     ```
4. Have a **feature-specific testing layout/view** ready (not bare `home`), with the feature panes
   alongside a dedicated pane showing explicit **numbered manual test cases** (steps, keys/commands,
   expected outcomes). Close bare `home` unless the feature specifically tests the `home` floor
   view, so `prefix+s` -> `dev:<name>` (and `tx dev attach <name>`) lands directly in the testing
   view. Verify the testing view is open and populated agents are still running before handing off.
5. Mirror the same **numbered manual test cases** (steps, keys/commands, expected outcomes) plus the
   dev instance name and testing view name in the changes overview artifact.
6. Operator entry and teardown:
   - **Operator in `tx-ide`:** leave focus alone; tell the operator `<name>` and the testing view
     name. They press **`prefix+s`** and pick `dev:<name>` to land directly in the testing layout
     view without nesting tmux (or expand `+` if multiple views are open).
   - **External terminal (outside tmux):** `tx dev ls`, then `tx dev attach <name>` (prefers the
     non-`home` testing view automatically; pass `[view]` to pick a specific view).
   - **Stop or remove when done:**
     ```bash
     tx dev stop test-feat
     tx dev rm test-feat
     ```

## Test remote features

Never add live production remotes (such as `vps-wiktor`) to a dev instance unless the operator
explicitly asks. When they do, or when the host is `localhost`, never point the entry at the host's
everyday tx: create a separate instance there and name it in the entry.

1. On the host: `tx dev create <name> --fake-engine`.
2. In the local dev instance's `config.yaml`:
   ```yaml
   remotes:
     <host>-test: { ssh: <ssh-target>, appname: <name> }
   ```
3. `TX_APPNAME=<local> tx remote ls` must show `appname=<name>` on that line before you go on.

A dev instance has its own SSH connection to the host, so its `tx remote disconnect` and `disable`
leave the everyday tx connected.
