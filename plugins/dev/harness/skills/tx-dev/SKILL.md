---
name: tx-dev
description: Use when creating, driving, or tearing down an isolated tx-ide dev instance to test tx or plugin changes without touching the live server or live remotes.
---

# Isolated `tx-ide` dev instances (`tx dev`)

`tx dev` bootstraps standard XDG directories for a separate `TX_APPNAME=<name>` instance with its
own tmux server, clean `config.yaml` (no `remotes:`, `plugins.assistant.enabled: false`, isolated
engine homes), a `dev:<name>` status chip, and a throwaway `<data>/repos/scratch` repo.

## Commands

```bash
tx dev create <name> [flags]   # bootstrap TX_APPNAME=<name> (auto-overlays current worktree builds)
tx dev ls [--json]             # list dev instances and live status
tx dev stop <name>             # stop agents, watchers, and tmux server (keeps files/logs)
tx dev rm <name>               # stop and delete all five XDG directories for <name>
```

Common `create` flags:
- `--fake-engine` — install a zero-auth `fake` engine as default for automated tests.
- `--engine-homes isolated|host` — isolate `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `CURSOR_CONFIG_DIR`
  in `<config>/config.yaml` (default: `isolated`; use `host` to reuse host logins). Note
  `antigravity` (`agy`) always reads `$HOME/.gemini/antigravity-cli`.
- `--clone <repo>` — fast local git clone into `<data>/repos/<basename>` with `origin` removed.
- `--from-repo <dir>`, `--target-dir <dir>`, `--profile debug|release`, `--installed` — control
  which `tx` / plugin binaries are overlaid (auto-detected from the current `tx-ide` worktree by
  default).
- `--copy-config` — copy live `config.yaml` with `remotes:` stripped.

## Workflow

1. Build only the crate(s) you changed (e.g. `cargo build -p tx-home` or `cargo build -p tx-core`).
2. Create an isolated instance from inside your worktree:
   ```bash
   tx dev create test-home
   ```
   Rebuilding a plugin updates its symlink automatically; re-run `TX_APPNAME=test-home tx update`
   if manifests, keys, or `tmux.conf` changed.
3. Drive the instance directly with `TX_APPNAME=<name>` — even from inside a live `tx-ide` agent
   (`tx` drops inherited live `TX_*` variables automatically whenever `TX_APPNAME` changes):
   ```bash
   TX_APPNAME=test-home tx ls
   TX_APPNAME=test-home tx create worker --cwd ~/.local/share/test-home/repos/scratch --prompt "hi"
   TX_APPNAME=test-home tx ui attach
   ```
   If you edited `tx-core`, invoke `TX_APPNAME=test-home ./target/debug/tx ...` from outside the
   instance (sessions inside the instance already use the overlaid binary via `TX_BIN`).
4. Stop (keeps logs/files) or remove (deletes all five XDG directories) when done:
   ```bash
   tx dev stop test-home
   tx dev rm test-home
   ```

Never add live production remotes (such as `vps-wiktor`) to a dev instance unless the operator
explicitly asks.
