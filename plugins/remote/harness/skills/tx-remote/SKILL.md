---
name: tx-remote
description: Use when asked to list, spawn, open, message, stop, or toggle remote agents on another host (e.g. `studio`). Covers `<host>:<agent>` addressing, spawning on the remote host's own harness, and opening the local tmux proxy for the operator.
---

# Remote agents (`tx remote`)

Remote agents live on the host where they were created — that machine is the single source of truth
for their `tx` record, tmux session, harness, repos, worktrees, and archive. Locally, `tx remote`
connects over a shared compressed SSH ControlMaster and renders each opened remote agent inside a
normal local `tx` tmux session (`<agent>@<host>`, labeled `<host>:<agent>` with its
separate `remote:<host>` tag).

## Host requirements: raise sshd `MaxSessions`

All traffic of one local tx instance to a host shares one SSH ControlMaster connection (socket
under `/tmp/tx-<uid>/`). Each
open remote pane holds one SSH session on it for as long as the pane stays open, and every
`tx remote` RPC takes one more briefly. sshd allows only `MaxSessions` sessions per connection
(default 10); past that, opening a pane fails with `channel N: open failed: administratively
prohibited`. On every remote host serving more than a handful of open panes, raise it in
`/etc/ssh/sshd_config` (or a drop-in under `/etc/ssh/sshd_config.d/`) and reload sshd:

```
MaxSessions 64
```

## Discover hosts and running remote agents

```bash
tx remote ls                        # configured hosts, SSH targets, enabled/disabled, tag
tx remote agents                    # running agents on all enabled hosts (`<host>:<agent>`)
tx remote agents <host> [--ended]   # running or ended agents on one host
tx remote artifacts <host>:<agent>  # artifacts touched by a remote agent
tx remote enable|disable|toggle <host>
```

## Reach another tx instance on the host

An entry talks to the host's everyday tx. With `appname` it talks to the instance of that name
(its `TX_APPNAME`), and everything tx runs on the host for the entry stays in that instance:

```yaml
remotes:
  studio: studio.example                                    # the everyday instance
  studio-test: { ssh: studio.example, appname: my-test }    # a separate one, same machine
```

- The instance must exist on the host (`tx dev create my-test` there); otherwise every command
  fails with `no tx instance 'my-test' on this host` and creates nothing.
- `tx remote ls` ends the line of such an entry with `appname=<name>`: check it before you send,
  stop or create anything.
- Give a different instance a new entry name. Changing `appname` (or `ssh`) of an entry in use
  leaves its open proxies and its watcher on the old instance.

## Spawn a remote agent and expose it locally

Every remote agent uses the **remote host's own** harness (`--agent`, roles, skills, MCP), repos,
and worktrees. `--cwd` must be a checkout path on the remote host (check `tx remote agents <host>`
for existing repo paths if unsure).

```bash
tx remote create <host>:<name> --cwd <remote-repo> --tag <scope> \
  --agent developer --prompt "<single-line task>"
tx remote open <host>:<name> --detach
```

- Always pass `--detach` when running from `tx-assistant` or another background agent so the local
  proxy session (`<name>@<host>`) starts and connects cleanly without yanking the
  operator's current pane.
- Tell the operator the `<host>:<name>` target and that they can jump straight into it via
  `prefix+s` (or `tx remote open <host>:<name>`).
- Pass `--engine`, `--model`, `--effort`, or extra `--tag` flags to `tx remote create` just like
  `tx create`; they forward verbatim to the remote host's `tx`.

## Open, message, stop, and disconnect

```bash
tx remote open <host>:<agent> [--show focus|open|attach-to|popup] [--detach]
tx remote attach <host>:<agent>                   # open and attach directly outside tmux
tx remote send [--via <label>] <host>:<agent> -- "<message>"
tx remote interrupt <host>:<agent>
tx remote stop <host>:<agent>                     # stops the remote agent, closes its proxy
tx remote disconnect <host>                       # drops SSH; open local proxies keep scrollback
```

`tx kill <agent>@<host>`, or prefix+X on the proxy's pane, stops the remote agent as well.
Closing a local proxy session (`q` while disconnected or `tx process close <agent>@<host>`)
only closes the local proxy — it never stops the remote agent. When the remote agent ends, its
proxy closes on its own; if someone is attached, it shows the ended notice until they leave.
