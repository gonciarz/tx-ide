# Files and directories

tx keeps its files in five directories, laid out the way nvim uses the XDG Base Directory
specification (on macOS too), under the application name `tx-ide`. The library takes them as a
[`Directories`](../internal/tx_core/config/struct.Directories.html) value inside its
[`CoreConfig`](../internal/tx_core/config/struct.CoreConfig.html) and never looks them up itself;
`tx` and `txi` resolve them.

## Resolution

Each directory resolves to the first of: its flag, its `TX_*_DIR` variable, the XDG variable plus
the application name, and the XDG default.

| directory | flag | variable | default |
|---|---|---|---|
| config | `--config-dir` | `TX_CONFIG_DIR` | `~/.config/tx-ide` |
| data | `--data-dir` | `TX_DATA_DIR` | `~/.local/share/tx-ide` |
| state | `--state-dir` | `TX_STATE_DIR` | `~/.local/state/tx-ide` |
| cache | `--cache-dir` | `TX_CACHE_DIR` | `~/.cache/tx-ide` |
| run | `--run-dir` | `TX_RUN_DIR` | `$XDG_RUNTIME_DIR/tx-ide`, else `$TMPDIR/tx-ide.$USER` |

`TX_APPNAME` renames all five at once, the way `NVIM_APPNAME` does; it must match
`[A-Za-z0-9_.-]+`. Setting `TX_APPNAME=tx-dev` gives a completely separate installation (its own
records, server and socket) next to your everyday one.

Core exports all five `TX_*_DIR` variables and `TX_APPNAME` into every session it launches,
alongside `TX_SESSION_ID` and `TX_TMUX_SOCKET`. tmux does not pass the caller's `XDG_*` variables
on, so this is how a `tx` run by an agent, or a `txi hook` fired inside its session, opens the
same core as the `tx` that launched it.

The other global flags have a variable too, read when the flag is absent (flag, then variable,
then default):

| flag | variable | default |
|---|---|---|
| `--plugin-dir`, repeatable | `TX_PLUGIN_PATH`, colon-separated | `<data>/shipped`, then `<config>/plugins` |
| `--profile-dir`, repeatable | `TX_PROFILE_PATH`, colon-separated | `<data>/roles`, then `<config>/roles` |
| `--skill-dir`, repeatable | `TX_SKILL_PATH`, colon-separated | `<data>/harness/skills`, then `<config>/harness/skills` |
| `--config` | `TX_CONFIG_FILE` | `<config>/config.yaml` |
| `--env KEY=VALUE`, repeatable | `TX_SESSION_ENV`, a JSON object of strings | none |

A plugin program is started with the ones that replace a default, and with the directories, so it
resolves the core its `tx` resolved (see [Writing plugins](writing-plugins.md)). Two more
variables are not flags: `TX_BIN`, the absolute path of `tx`, which every session and every plugin
program carries so that a plugin can run tx again; and `TX_PLUGIN_TRACE`, a file that gets one
line for every plugin program started.

## What lives where

**config** holds what you write by hand, and tx never writes there on its own: everything in it is
laid over the defaults that come with the binary and the plugins, so it survives every update.
It writes there only when you run one of these:

- `tx switch <id> on|off`, or prefix+P, sets `plugins.<id>.enabled` in `config.yaml`;
- a settings panel, such as the timeline's `C`, sets `plugins.<id>.settings` in `config.yaml`;
- `tx config --minimize` rewrites `config.yaml`, keeping the file before as
  `config.yaml.bak.<seconds>`;
- `tx layout save <name>` writes `layouts/<name>.yaml`;
- `tx tune apply` writes a changed agent definition to `harness/agents/<name>.md`;
- `tx update`, once, on an install older than the update step: step 1 moves `definitions/` to
  `harness/`, step 4 moves `roles/` to `harness/roles/`, and step 5 renames `plugins.ide` to
  `plugins.ui` in `config.yaml`;
- `install --link-dotfiles` links `tmux.conf` to the repository's own.

`config.yaml` (the defaults for `tx create` in its `agent:` block, the build output `tx gc` may
delete in `worktree:`, the colours in `theme:`, and which plugins are on, with their settings, in
`plugins:`) holds only the keys you change: `tx config` prints the result with your values
marked, and `tx config --defaults` every default. The only things that edit the file for you are
`tx switch`, which you run to turn a plugin on or off, and a settings panel, such as the
timeline's `C` under `plugins.timeline.settings`, each rewriting just the setting it changed,
and `tx config --minimize`, which you run once after upgrading an install older than the split:
that install wrote every default into the file, and `--minimize` drops each value equal to
today's default, keeping the file before as `config.yaml.bak.<seconds>`. Dropping those changes
nothing tx does. A value the older install wrote that is no longer the default (the list of what
it wrote is frozen in `tx-core/seeded.yaml`) stays in your file, since tx cannot tell whether you
kept it on purpose, and `--minimize` names each one:
`agent.effort: high — an older install wrote this; today's default is 3; delete the line to follow tx`.
A value that names a role that no longer exists, as the old `agent.roles: [COMMON, DEVELOPER]`
does, is no matter of taste: its line starts with `breaks tx create: there is no role DEVELOPER`,
and `tx create` fails until you delete it.
`tx update` says how many values of the file only repeat a default, until none does.
`tmux.conf` is sourced last by the IDE's tmux server, and `nvim/tx.lua` runs last in every nvim
view, so what they set wins over what tx ships. `roles/` (your own
roles, never pruned, overriding a shipped role of the same name), `harness/` (your own
`agents/`, `skills/` and `mcp.json`, each agent, skill or MCP server overriding a shipped one of the same name), `layouts/` (one `<name>.yaml` per
saved pane layout, opened by `tx layout open <name>`; `tx layout path <name>` prints the file,
and `tx layout save <name>` writes one from a view), `themes/` (one `<name>.yaml` per theme of
your own, see [The look and the theme](theme.md)), `presets/` (your own presets, one
`<name>.yaml` each: see "Presets and the selection" below) and `plugins/` (your own plugins, one
directory `<id>/` with a `plugin.yaml` each: the second plugin root, which tx reads and never
writes).

**`nvim/tx.lua`** is plain Lua, run last in every nvim that a tx view starts (an editor view
whose program is `nvim`, a diff, a tour): after your own nvim config and after tx's runtime.
This override also runs when the nvim plugin is disabled. With the plugin enabled, the
file can replace or delete the `<leader>aq` and `<leader>aQ` question mappings (or bind custom keys to `require("tx-ask").queue` and `.review`, as the shipped Neovim config does with `q` and `<M-q>`). Plugins that your own config loads lazily still load after it, and a
tour sets its own keys (`]n`, `[n`, `<leader>cn`, `<leader>cN`, `<leader>cl`) when it opens,
which is after the file too. An example:

```lua
-- ~/.config/tx-ide/nvim/tx.lua
vim.opt.relativenumber = true                             -- an option, for tx's views only

-- A mapping of your own.
vim.keymap.set("n", "<leader>w", "<cmd>write<cr>", { desc = "Save" })

-- tx's own mappings are set by now, so one can be dropped or moved.
if vim.g.tx_ask_loaded then
  vim.keymap.del({ "n", "x" }, "<leader>aQ")
end
```

The file applies to newly opened nvim views: `tx update` does not reload it in an nvim that is
already running, so reopen the view, or run `:luafile ~/.config/tx-ide/nvim/tx.lua` there.

**data** holds everything durable tx writes:

```text
agents/<id>/agent.json      the agent's record
agents/<id>/archive/        the engine's archived transcripts
log.jsonl                   one {"ts","actor","type","msg"} line per mutation
worktrees/<repo-key>/…      the agents' git worktrees; `tx gc` empties their build output
plugins/<id>/               each plugin's own data (artifacts, home, assistant, tutor, …)
shipped/<id>/               the plugins tx ships, each a directory with a `plugin.yaml`: the
                            first plugin root, written by `tx update --bundles`
shipped/.selection          which plugins are laid out there, written by `tx setup` alone
shipped/.stamp              the tx and the build they were laid out from
roles/ harness/             core's roles, and its agent definitions, skills and MCP servers
bin/ keys/ conf/ nvim/      helper scripts, key fragments, the theme, the nvim runtime
                            (these six: the published resources, written by `tx update`)
tmux.conf                   the server's config, composed by the `ui` updater on `tx update`
update-version              the last update step run, written by `tx update`
```

**The shipped plugins.** `tx update --bundles DIR --binaries DIR [--link]` lays them out from a
checkout: `DIR` holds one `<id>/plugin.yaml` per plugin (the checkout's `plugins/`), and
`--binaries` is where the built programs are (`target/release`). For each plugin it installs the
manifest, every resource the manifest lists and every program a `bin` names: the bundle's own
`bin/<name>` when that file is there (a script), else `<binaries>/<name>`. A program found in
neither stops the update before anything is written, and names the package to build. The plugins
are the ids under `plugins` in `.selection` (`{"preset": "full", "plugins": ["mockup", …]}`,
`"preset": null` for an explicit list); without that file, every bundle of `DIR`. `tx update`
only reads it. The `install` script runs both for you, `tx setup` to choose and then this
`tx update`: see [Install](index.md#install).

**Presets and the selection.** `tx setup --bundles DIR [--preset NAME | --plugins a,b,c |
--upgrade] [--list]` chooses among the bundles of `DIR` that read (one that does not is named and
left out) and is the only writer of `.selection`. A preset is a set of tiers and ids. Three
ship: `headless` (the plugins of tier `core`), `ui` (`core` and `ui`) and `full` (all three
tiers). Yours are `<config>/presets/<name>.yaml`, and one with a shipped name replaces it:

```yaml
description: The IDE without the timeline and the graph
tiers: [core, ui]
plugins: [tour]          # added
exclude: [timeline, graph]
```

Every key is optional. A file that does not read (an unknown key, say) is no preset: it is named
on stderr and left out, unless the run uses its name (`--preset <name>`, or `full` when nothing
else is asked), which then fails with the file and its error, even for a shipped name: it never
turns into the shipped preset. A preset selects exactly its tiers and `plugins` without its
`exclude`; an id under `plugins` that has no bundle in `DIR` is an error. `--plugins a,b,c` selects by id and adds, transitively, what
each plugin `requires` when that has a bundle, saying `tx setup: <a> requires <b>: added` on
stderr; a requirement without a bundle is only named. `--list` prints
`<name><TAB><ids separated by spaces>` per preset, the shipped ones first, and writes nothing.

With none of these flags, and stdin and stderr both terminals, it shows a checklist on stderr:
one row per bundle (a tick box, the id, the tier, the description, and `needs <program> (not
found)` for each program of its `needs` that is not on `PATH`) and a last row offering to link
`~/.config/nvim`, `~/.tmux.conf` and the IDE keys (`<config>/tmux.conf`) to the checkout, unticked. It starts with `full` ticked.
`j`/`k` or the arrows move, `g` and `G` jump to the first and last row, space toggles a row
(ticking a plugin ticks what it requires, unticking one unticks what requires it), `1`, `2` and
`3` tick exactly `headless`, `ui` and `full`, Enter accepts, and `q` or Escape leaves without
writing anything (exit 1). The header names the preset the ticks equal, or `custom`. With no
plugin ticked Enter does not accept (the header says `nothing is selected`; the dotfiles row is
no plugin). Without a terminal the selection is `full`. A run never records an empty selection:
`--plugins` without an id is a usage error (exit 2), and a preset that selects no plugin of `DIR`
fails (exit 1).

The result is recorded as `{"preset": <name>, "plugins": [<the resolved ids, sorted>]}`, with
`"preset": null` for `--plugins` and for ticks that are no preset's exact set; of two presets
that hold the same plugins the checklist records the one last picked with `1`, `2` or `3`. It is
also printed, for the installer: `plugin<TAB><id>` per id, then `option<TAB>link-dotfiles<TAB>true`
when that row was ticked. `<config>/config.yaml` is never written: a plugin's defaults are the
`settings` of its manifest, read when tx runs.

`--upgrade` asks nothing. It resolves the recorded preset again
against `DIR`, so a plugin new in a later version arrives with `full`; a recorded list
(`"preset": null`) is kept, without the ids that have no bundle any more, each named on stderr;
an install that recorded nothing becomes `full`. A recorded preset whose file is gone does not
stop it: its plugins are kept as a list and `"preset": null` is recorded, and so is one whose
file does not read (named on stderr). Only an install that recorded nothing stops at a `full.yaml`
that does not read, as every run that implies `full` does.

The Neovim runtime moved from ide into nvim. Run `install --upgrade` to refresh the selection.
The ide and full presets include nvim. A recorded explicit list containing ide gains nvim
once if the old ide bundle supplied the runtime. Custom presets keep their exact selection.
If yours names individual plugins, include nvim for editor integration and tours.

Each file goes in through a temporary file and a rename, so a program that is running keeps the
file it started from, and a file that did not change is left alone. A file a plugin no longer
names is removed; so is the directory of a plugin that is no longer selected, after the plugin
was retired (below). With `--link` the files are symbolic links to their sources, for a checkout
you develop in: a rebuild is live at once. Without it, every program just copied is run once with
`--tx-probe`, all at the same time: on macOS the first run of a new program file is slow, and this
pays for it during the update instead of on the first key; a shipped program answers
`--tx-probe` by exiting 0. Last, `.stamp` records `{"tx_version", "api", "bundles", "binaries",
"linked"}`: the shipped plugins link the same core as `tx`, so they must come from its build.

**The published resources.** On every run `tx update` writes the six directories `bin`, `keys`,
`conf`, `nvim`, `roles` and `harness` itself, so an install without the `ui` plugin has its
roles and harness too. The `ui` updater then generates `conf/theme.tmux` and `conf/theme.lua`
from `config.yaml`'s `theme:` section (and your own themes under `<config>/themes/<name>.yaml`),
and tmux's `client-dark-theme` / `client-light-theme` hooks regenerate them through
`tx _theme-apply` when the terminal's background changes (see
[The look and the theme](theme.md)). The sources, in order: core's own roles and harness, then every
active plugin's resources in plugin order (a plugin's `agents/…` lands under `roles/`). A later
source replaces an earlier one of the same name, so a plugin of your own can replace a shipped
role. `bin/` and `keys/` files are executable. A file in those directories that no source
accounts for is removed (only `keys/.installed`, the `ui` updater's record, stays), so keep
nothing of your own there; a symbolic link is removed itself and never followed, and when one of
the six directories is itself a symbolic link `tx update` refuses, publishes nothing and runs no
updater. It refuses the same way while `config.yaml` holds settings a plugin cannot take (an
unknown key action, say): that plugin is in error, and publishing without it would remove its
files from under a running server. `tx update` names the plugin and the setting
(`tx: update: <config>/config.yaml: plugins.<id>.settings…`) and exits 1; fix the file and run it
again.

**Updaters and retiring.** After that, each active plugin's updater runs: for an installed
plugin, its `update` program, whose lines are shown as `<id>: <line>`; the line
`tx-update: respawn-agents` asks for the respawn message instead; a program that does not exit 0
is named (`tx: update: <id>: exit <n>`), the others still run, and `tx update` exits 1. What an
updater generated would outlive its plugin, so the same program is run with
`TX_PLUGIN_RETIRE=1` to take it back: for an installed plugin that is disabled, on every
`tx update`, and for a shipped plugin that left the selection, before its directory is removed.
A plugin you delete by hand gets no retire: disable it and run `tx update` first.

`update-version` says which update steps have run; absent reads 0. When a tx release
needs something done once per machine (files moved, a setting rewritten, leftovers removed),
it ships an update step; `tx update` runs each pending step in order and stamps its number after
each, so a failure leaves the stamp at the last success and a re-run continues from there. Steps
check before they act, so running one twice (a `config` shared across machines) does no harm. A
fresh install (a `data` that is empty apart from `shipped/` and the stamp, no subdirectory in
`config`) is stamped at the latest version without running any. An install of v0.1.0 runs steps 1
and 2 after `git pull` and `install --upgrade`. Step 2, "plugins run as their own programs",
changes no file and asks for a respawn, because agents started before the upgrade keep reporting
through `txi hook`, and a respawned agent uses its engine's own program. While the stamp is behind, every other verb prints
`tx: N update steps pending: run tx update` on stderr once and carries on; when a
step says so, `tx update` also asks you to respawn the running agents.
Step 1 moves `config/definitions/` to `config/harness/` (it stops when both exist, for you to
merge them) and removes `data/definitions/`; respawn the running agents after it.

`log.jsonl` is a notification trail, not the record: each line is at most 512 bytes and written
with a single append, so `tail -f` never sees a torn line. On an event, re-read the agent with
`tx show`.

**state** holds `locks/` (`create.lock` and one `<id>.lock` per agent, taken with `flock`) and
`profiles/<id>.md`, the combined role text handed to each agent's engine.

**cache** holds `plugins-index.json`: what the last scan of the plugin roots found, kept so
that a run reads one file instead of every manifest. It is rebuilt whenever a root, a manifest or
the version of tx changed, and safe to delete.

**run** holds `tmux.sock`, tx's server. The directory is mode 0700, and the socket path must
stay at or under 100 bytes, within the Unix socket path limit.

## Remote hosts

`remotes:` in `config.yaml` names the machines whose agents `tx remote` lists, opens and messages.
Each runs its own tx; the entry's name is how you address it (`studio:worker`). An entry is an ssh
target, or a mapping:

```yaml
remotes:
  studio: studio.example
  studio-test: { ssh: studio.example, appname: my-test }
```

| key | meaning | default |
|---|---|---|
| `ssh` | the ssh target | required |
| `enabled` | whether tx connects to it (`tx remote enable`, `disable`) | `true` |
| `tx` | the `tx` program on the host | `tx` |
| `tag` | the tag that marks its agents here | `remote:<entry>` |
| `appname` | the tx instance on the host: its `TX_APPNAME` | the everyday one |

With `appname`, everything tx runs on the host for that entry uses that instance, whatever `TX_*`
variables the login shell there exports. An instance the host does not have is refused, not
created: make it there first, with `tx dev create my-test`. Two entries may name the same machine;
what tx caches, watches and opens is kept per entry. Use a new entry name for another instance: a
proxy or watcher that already runs keeps the `ssh` and `appname` it started with.

The ssh connection is shared by everything one local instance does with an entry, over a socket in
`/tmp/tx-<uid>/`: `ssh-<entry>.sock`, or `ssh-<TX_APPNAME>@<entry>.sock` for an instance other than
`tx-ide`, so that no instance closes the connection of another. A name too long for a socket path
is replaced by its hash: `ssh-<hash>.sock`, or `ssh-@<hash>.sock`.
