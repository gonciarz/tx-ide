<p>
  <img src="docs-site/assets/tx-mark.svg" alt="tx" width="80" height="44">
</p>

# tx-ide

**tx-ide** is an IDE in tmux for a swarm of interactive coding agents. Each agent is an engine's
own CLI — **Claude Code**, **Codex**, **Cursor** or **Antigravity** — unwrapped: it runs in a git
worktree and branch of its own, with a durable record on disk, inside a detached session on tx's
**own** tmux server. It outlives the command that started it: attaching shows its native terminal,
detaching leaves it running, and an ended agent respawns into the same worktree and conversation.
Agents and the operator message each other with `tx send`. Every action — whether taken by the
operator, a key binding or an agent — goes through one front end: `tx`.

<p align="center">
  <img src="docs/media/home-and-agent.gif" alt="The tx-ide home screen, starting a new agent with prefix+n, entering its unwrapped terminal, and opening the home popup with prefix+m" width="880">
  <br>
  <em>The home (<code>tx ui attach</code>), starting an agent in its own worktree (<code>prefix+n</code>), entering its native terminal, and popping the home back up (<code>prefix+m</code>).</em>
</p>

How it all works is in the guide at <https://tx-devs.github.io/tx-ide/guide/>, next to the
`tx-core` API docs. `tx help` lists every verb and flag.

## Tour

Everything around the core is a plugin. Enable only what you want, toggle plugins live with
`prefix+P`, or inspect every shortcut on an interactive keyboard with `prefix+?`.

### Home, views & saved layouts

- **The home** (`tx ui attach`, `prefix+m`): projects, their agents and other processes, live; one key
  starts, enters, unfolds, stops or resumes an agent. Animated backdrops (`home-themes`) cycle
  with `b`.
- **The assistant** (`prefix+/`): a resident agent (`tx-assistant`) that knows tx, asked one line
  from any pane and told which pane you are in — start agents, write layouts, change defaults or
  ask about a key.
- **Processes** run agents, shells, editors and other programs. Core lists them with
  `tx process ls`. Run `tx process` for options.
- **Views** own layouts of windows and panes. Run `tx ui view` for the IDE commands or
  `prefix+s` to switch views. Save any arrangement as
  YAML (`tx layout save`), or press `w` then `n` in the home and let `layout-author` write one from
  a one-line description.
- **Unified lists**: the process picker (`prefix+t`), timeline (`prefix+T`), board (`prefix+b`)
  and artifacts menu (`prefix+A`) share one set of keys — `f` focuses the pane showing an agent,
  `a` attaches it into a pane you pick, `p` opens it in a full-screen popup.

<p align="center">
  <img src="docs/media/layout-open.gif" alt="Opening a saved pane layout with tx layout open: a developer agent on the left, nvim on its worktree top-right, and a shell bottom-right" width="880">
  <br>
  <em><code>tx layout open workbench</code>: a developer agent, nvim on its worktree, and a shell, arranged in one command.</em>
</p>

### Artifacts, diff review & code tours

- **Artifacts** (`prefix+A`, `tx artifact`): durable, versioned deliverables — `document`, `diff`
  and `tour` — that outlive an agent's worktree.
- **Diff review in nvim**: open an agent's diff artifact in `diffview.nvim`, queue review comments
  on specific lines across files (`Space a Q`), send the batch straight back to the agent
  (`Space a q`) with file and line context, and `:DiffviewRefresh` its revision.

<p align="center">
  <img src="docs/media/code-review.gif" alt="Opening a diff artifact with prefix+A, queueing inline review comments in nvim diffview, and sending them back to the agent" width="880">
  <br>
  <em>Diff review in nvim: <code>prefix+A</code> opens the diff, <code>Space a Q</code> queues inline comments, and <code>Space a q</code> delivers them to the agent.</em>
</p>

- **Code tours** (`tx tour`): ask an agent for a walkthrough of a change or subsystem; open the tour
  artifact from `prefix+A`, step through stops with `]n` / `[n`, and read each stop's note with
  `Space c n`.

<p align="center">
  <img src="docs/media/code-tour.gif" alt="Opening a code tour artifact from prefix+A, walking stops with ]n and reading full diagnostic notes with Space c n" width="880">
  <br>
  <em>Interactive code tour: an agent pins its reasoning directly onto the code as ordered stops in nvim.</em>
</p>

### Watching the swarm

- **The agent graph** (`prefix+g`): agents arranged by lineage depth with live pulsing edges for
  every message between them and you. Send (`s`), fork (`F`), stop (`x`), respawn (`r`), open
  artifacts (`A`), focus (`f`) or open (`Enter`) straight from the graph.

<p align="center">
  <img src="docs/media/swarm-graph.gif" alt="The live agent graph (prefix+g) showing messages pulsing between the operator and agents" width="880">
  <br>
  <em>The live graph (<code>prefix+g</code>): sending a message with <code>s</code> and watching inter-agent traffic travel its edges.</em>
</p>

- **The timeline** (`prefix+T`): swimlanes of each agent's working and idle turns and messages
  (`]` / `[` zoom).
- **The issue board** (`prefix+b`): the checkout's GitHub issues as a kanban via `gh`, showing the
  agents tagged `issue-<n>` on each card; `s` starts a `developer` agent on an issue, `/` filters
  in GitHub search syntax.
- **Attention** (`prefix+Space`): agents waiting on you (`▲`) or finishing a turn (`○`) appear on
  the status line and trigger desktop notifications (OSC 9 on iTerm2, Ghostty and WezTerm, else
  `notify-send` on a Linux desktop, or a custom command); `prefix+Space` jumps to the next one.

<p align="center">
  <img src="docs/media/timeline-and-board.gif" alt="The timeline swimlanes (prefix+T) and GitHub issue board (prefix+b) starting an agent on an issue" width="880">
  <br>
  <em>The timeline (<code>prefix+T</code>) and GitHub issue board (<code>prefix+b</code>): pressing <code>s</code> on an issue starts a tagged agent and moves the card to In progress.</em>
</p>

Also in the box: **mockups** (`tx mockup`) for ratatui UI brainstorming with an agent, the
**tutor** (`tx tutor start`, or `L` in the home) for a ten-minute hands-on walkthrough,
**`tx nuke`** (`prefix+Q`) for a clean server restart, and **`tx gc`** to reclaim build outputs
(`target/`, `node_modules/`, …) from ended agents' worktrees.

## Install

tx runs on macOS and Linux. You need **Rust 1.92+** (`cargo`), **tmux**, **jq** and **git**.
Use tmux 3.8 or later: older versions can crash their whole server when a control client, which
remote agents use, is still starting. On a Linux desktop, **wl-clipboard** (`wl-copy`, Wayland)
or **xclip** or **xsel** (X11) carries tmux copies to the clipboard; the local-model engine
(`engine-neywa`) needs a Mac with Apple silicon.

```sh
git clone https://github.com/tx-devs/tx-ide ~/tx-ide
~/tx-ide/install --dry-run   # print what every step would do, change nothing
~/tx-ide/install             # on a terminal: a checklist of the shipped plugins, all ticked
tx ui attach                 # enter the IDE (lands on the home)
```

Additional programs depend on the plugins you choose — `install` warns about any program a selected
plugin needs that is missing from `PATH`:

| program | needed by |
|---|---|
| `nvim` | `ui`, `spawn` (`prefix+n`), `artifacts`, `tour`, `tutor` |
| `fzf` | `picker` (`prefix+t`), `chat` (`prefix+f`), `edit` (`prefix+e`) |
| `gh` (signed in) | `board` (`prefix+b`) |
| `python3` | `tutor` |
| `claude` | `engine-claude` (default engine) and `assistant` |
| `codex`, `cursor-agent`, `agy` | only if you use those engines |

> **Diff review & dotfiles:** opening a diff artifact runs `:DiffviewOpen`, which requires
> `diffview.nvim` (and the review comment mappings `Space a Q` / `Space a q`). Pass
> `--link-dotfiles` — or tick the checklist's last row — to link `~/.config/nvim`, `~/.tmux.conf`
> and `~/.config/tx-ide/tmux.conf` to this repo's `config/`, the maintainer's own editor, tmux
> setup and IDE keys (any existing files are backed up as `<path>.bak.<stamp>`). tx needs none of
> them; without it, your own dotfiles are left untouched.

> **Small tips:** on Ghostty, set `macos-option-as-alt = true` so `Option+1…9` selects panes; when
> using `engine-claude`, consider adding `.claude/` to your global gitignore (each Claude worktree
> receives an untracked `.claude/tx-plugin/`).

### Plugin presets & selection

Three presets ship:

- **`headless`** (`core` tier): what an agent needs without the IDE — the four engines,
  `artifacts`, `chat`, `kill`, `labels` and `setup`.
- **`ui`** (`core` + `ui` tiers): `headless` plus the tmux IDE, home, picker, spawn, edit,
  assistant, attention, graph, timeline, board, layouts, switch, keymap, nuke and home-themes.
- **`full`** (all three tiers, the default): `ui` plus `mockup`, `tour` and `tutor`.

```sh
./install                          # interactive checklist: 1/2/3 pick a preset, space toggles a row
./install --preset ui              # headless, ui, full, or a custom preset in ~/.config/tx-ide/presets/
./install --plugins mockup,tour    # exactly these plugins and what they require
./install --yes                    # non-interactive: full
./install --link-dotfiles          # also link ~/.config/nvim, ~/.tmux.conf and the IDE keys to config/
./install --upgrade                # after git pull: rebuild the recorded selection
```

Plugins outside your selection are neither built nor installed; their verbs are absent from `tx`.

### What lands where & upgrading

- **`~/.cargo/bin/{tx,txi}`**: the only two binaries added to `PATH`.
- **`~/.local/share/tx-ide/shipped/<id>/`**: selected plugins (manifest, release binary and
  resources), laid out by `tx update --bundles plugins --binaries target/release`. The selection
  lives in `shipped/.selection`.
- **Nothing under `~/.config/tx-ide`**: that directory is yours. tx's defaults come with the
  binary and the plugins, and what you put there is laid over them (see
  [Configuration](#configuration)).

`install` is idempotent and safe to re-run with a different `--preset` or `--plugins`. To upgrade:

```sh
cd ~/tx-ide && git pull && ./install --upgrade
```

`--upgrade` resolves your recorded preset again (so new plugins in `full` arrive), rebuilds, runs
any pending update steps (`<data>/update-version`), republishes roles, harness and plugin
resources, and reloads the IDE's tmux config — without linking a dotfile.
**Upgrading from before the config split.** An older install wrote every default into
`~/.config/tx-ide/config.yaml`, where they pin the values of their day; `tx update` says how many
of its values only repeat today's defaults, and `tx config --minimize` drops those, keeping a
backup of the file (`config.yaml.bak.<seconds>`, comments and all). A value the older install
wrote that is no longer the default stays, and `--minimize` lists each with today's default:
delete the line to follow tx, or keep it if it is your choice. One marked `breaks tx create`, as
the old `agent.roles: [COMMON, DEVELOPER]` is, names a role that no longer exists: delete that
line.

The IDE now defaults to `Ctrl+a`. If an earlier update added a prefix block to
`~/.config/tx-ide/tmux.conf`, you can remove that block and any matching `|` and `-` splits.
Keep your other overrides. For the old `Ctrl+b` prefix, see
[Your own tmux.conf](docs-site/guide/src/tmux-and-views.md#your-own-tmuxconf).

When developing locally, `tx update --bundles plugins --binaries target/debug --link` symlinks
shipped plugins directly to your checkout and debug build.

## First steps

Press `Ctrl+a` and release it before the next key. Your `~/.config/tx-ide/tmux.conf` can set
a different prefix.

```sh
tx ui attach
```

lands on the home screen and warms `tx-assistant` in the background.

- **Start an agent**: press `n` in the home (or `prefix+n` anywhere) for the new-agent form, or run
  `tx create NAME --cwd DIR --prompt TEXT`. The agent runs in its own git worktree of `DIR` at
  `HEAD`, using the `developer` definition by default.
- **Go in and out**: `Enter` on an agent nests its terminal into the home pane. prefix, prefix,
  `d` detaches the nested agent and returns to the home while the agent keeps working. prefix, `d`
  detaches your terminal; `tx ui attach` restores everything as you left it.
- **Talk**: type directly into the agent, run `tx send NAME -- TEXT` from anywhere, or press
  `prefix+/` to ask the assistant one line from any pane.
- **Review & monitor**: `prefix+A` opens an agent's artifacts (diffs, documents, tours); `prefix+g`
  opens the live graph, `prefix+T` the timeline, `prefix+b` the issue board, `prefix+t` the session
  picker, `prefix+Space` the next agent needing attention, and `prefix+?` the full prefix keyboard.
- **Finish & resume**: `x` then `y` in the home (or `tx stop NAME` / `prefix+X`) ends an agent.
  `Enter` on an ended agent (or `tx respawn NAME`) resumes it in the same worktree and
  conversation. `tx gc` deletes build outputs from agents ended more than a day ago.

## Keys

The default prefix is `Ctrl+a`. Press it twice to send it to the program or nested tmux session.
Press it once and then `A` for artifacts. The stock `%` and `"` splits remain available;
`prefix+M-1..M-7` (`select-layout`), `prefix+C-o` (`rotate-window`) and `prefix+$`
(`rename-session`) are unbound by default so stray prefixes cannot wreck layouts or desync tx
records. See [the tmux layer](docs-site/guide/src/tmux-and-views.md#keys) to move, drop or
re-bind keys.

| keys | does |
|---|---|
| `prefix+\|` | split side by side in the current pane’s directory (`ui`) |
| `prefix+-` | split top and bottom in the current pane’s directory (`ui`) |
| `prefix+m` | the home in a popup (`home`) |
| `prefix+t` | the process picker: `Enter` attach here, `f` focus, `a` attach to pane, `p` popup (`picker`) |
| `prefix+n` | new-agent form (`spawn`) |
| `prefix+f` | fork the agent in the active pane into a new worktree (`chat`) |
| `prefix+e` | edit the session's name, tags and group (`edit`) |
| `prefix+X` | stop the agent or close the view in the pane, after confirmation (`kill`) |
| `prefix+Q` | `tx nuke`: stop all agents, restart the server fresh, new assistant (`nuke`) |
| `prefix+/` | ask the assistant one line (`assistant`) |
| `prefix+g` | the live agent graph (`graph`) |
| `prefix+U` | each engine's usage limits (`usage`) |
| `prefix+T` | the activity timeline (`timeline`) |
| `prefix+b` | the GitHub issue board of the pane's checkout (`board`) |
| `prefix+A` | this agent's artifacts, parent and children; in a view, back to its agent (`artifacts`) |
| `prefix+Space` | jump to the next agent that needs you (`attention`) |
| `prefix+P` | switch plugins on and off (`switch`) |
| `prefix+?` | interactive keyboard of every prefix binding (`keymap`) |
| `prefix+s` | switch views or local tx instances in a tree (`ui`) |
| `prefix+S` | refresh pane labels, then `choose-tree` (`labels`) |
| `C-h` / `C-j` / `C-k` / `C-l` | move between nvim splits, panes and nested sessions (`ui`) |
| `C-u` / `C-d` | scroll an agent's conversation (`ui`) |
| `C-Tab` / `C-S-Tab`, `M-1..9` | next / previous window; pane 1-9 (`ui`) |
| prefix prefix `d` | leave a nested agent or view; it keeps running |

In the home: `j`/`k` move, `Enter` attaches (or resumes an ended agent), `→`/`←` unfold history,
`Tab` expands ended agents, `n` new agent, `x` stop, `r` resume/restart, `A` artifacts, `t`/`T`
timeline, `/` ask the assistant, `f` find, `L` tutor, `w` saved layouts (`n` inside `w` starts
`layout-author`), `b` next backdrop, `p` plugins, `?` key sheet, `q` closes the popup.

## Commands

| verb | does |
|---|---|
| `tx create NAME --cwd DIR --prompt T` | start an agent in its own worktree (`--agent`, `--engine`, `--model`, `--effort`, `--tag`, `--parent`, `--role`, `--skill`, `--mcp`, `--tool`, `--no-tool`, `--env`, `--engine-args`) |
| `tx fork SOURCE --prompt T` | branch SOURCE's conversation into a new agent and worktree at SOURCE's committed `HEAD` |
| `tx ls [--running\|--ended] [--json]` | list running or ended agents (`--parent`, `--tag`) |
| `tx send [--via NAME] TARGET -- TEXT` | deliver a message to an agent wrapped in a sender envelope |
| `tx stop TARGET`, `tx interrupt TARGET` | end an agent cleanly; abort its running turn |
| `tx respawn TARGET` | resume an ended agent in its same worktree and conversation |
| `tx show TARGET`, `tx where TARGET`, `tx attach TARGET` | agent record JSON; tmux socket/session/pane; attach terminal |
| `tx rename TARGET NEW`, `tx tag TARGET [TAG]…` | rename an agent; replace its tags |
| `tx gc [--older-than 1d] [--dry-run]` | remove configured build outputs from ended agents' worktrees |
| `tx config [--defaults \| --path \| --minimize]` | the settings in use: your `config.yaml` laid over tx's defaults, your values marked; `--defaults`: every default with its documentation; `--path`: your file; `--minimize`: drop from your file the values equal to tx's defaults, keeping a backup, and list the ones an older install wrote that differ from them |
| `tx --version` | the version and the git commit it was built from |
| `tx engines`, `tx plugins [--json]` | list enabled engines; list plugins and their status |
| `tx harness ls`, `tx harness check [--engine E \| --plugins]` | inspect and validate agent definitions, skills, MCP servers and installed plugins |
| `tx update [--bundles DIR --binaries DIR [--link]]` | install shipped plugins, run pending update steps, publish resources, reload server |

Plugins add `ui`, `home`, `pick`, `kill`, `nuke`, `whoami`, `chat`, `doctor`, `assistant`,
`artifact`, `group`, `tour`, `timeline`, `board`, `switch`, `keymap`, `attention`, `graph`,
`layout`, `mockup`, `setup` and `tutor`. Run `tx help` for every verb and flag; verbs starting with
`_` are internal, invoked by key bindings and hooks.

## Agent definitions & harness

An agent's system prompt combines its **roles** (shared prompt text: `COMMON` under every shipped
definition except `claude`, `TX-ASSISTANT` for the assistant) with its **agent definition**
(`name`, `description`, `tools`, `mcpServers`, `disallowedTools`, `skills`, `roles`, and body).

| definition | purpose |
|---|---|
| `developer` | default: writes code with the operator in conversation; short chat, reasoning in artifacts |
| `qa` | verifies a PR in a sandbox as a real user would; never edits the repository |
| `orchestrator` | plans and coordinates a multi-team swarm of implementers and QA; never writes code |
| `layout-author` | writes and validates one saved layout YAML from a description; started from `w` → `n` |
| `claude` | plain Claude Code: every built-in tool, no skills, no MCP servers, no custom prompt |

Pick a definition with `tx create NAME --agent qa …`, and add extras with `--skill`, `--mcp` and
`--tool`. Shipped definitions, the tx skills (`tx-sessions`, `tx-artifacts`, `tx-diff-review`,
`tx-code-tours`, `tx-mockup`, `tx-agents`) and `mcp.json` live in `tx-core/harness/` and each
owning plugin's `harness/` subtree, and publish to `<data>/harness/`. Your own overrides live in
`~/.config/tx-ide/harness/` (`agents/<name>.md`, `roles/<name>.md`, `skills/<name>/SKILL.md`,
`mcp.json`), winning by name. Validate with `tx harness check` (or standalone `tx-harness`).
`tx harness ls` and `tx harness check`.

## Configuration

tx's defaults come with the binary and the installed plugins; yours live in `~/.config/tx-ide`,
where tx never writes on its own. What you put there is laid over the defaults, so it survives
every update, and a default tx changes later still reaches you for every key you left alone. tx
writes there when you change settings, save a layout, apply a tune, link dotfiles or run an
update that moves older definitions or roles into the harness. See
[Files and directories](docs-site/guide/src/files.md#what-lives-where) for the full list.

| file | what it changes |
|---|---|
| `config.yaml` | settings: only the keys you change |
| `tmux.conf` | the IDE's tmux server: loaded last, so your prefix, bindings and options win |
| `nvim/tx.lua` | nvim views: run last, after your own nvim config and tx's runtime |
| `harness/`, `roles/` | your agents, skills, MCP servers and roles; one of the same name replaces a shipped one, and `roles/<ROLE>.local.md` adds to a role |
| `layouts/`, `themes/`, `presets/`, `plugins/` | saved pane layouts, themes, install presets and plugins of your own |

`tx config` prints the settings in use with your values marked, `tx config --defaults` every
default with its documentation, `tx config --path` your file (`tx help` and `--config FILE` name
it too). A fresh install has no `~/.config/tx-ide` yet, so make it before you write your first
file:

```sh
mkdir -p ~/.config/tx-ide
$EDITOR "$(tx config --path)"
```

Every key is optional:

```yaml
agent:                         # defaults for `tx create`; CLI flags override
  engine: claude               # claude | codex | cursor | antigravity
  roles: []                    # empty: the definition's own `roles`
  definition: developer        # default without --agent; null: roles alone
  model: opus                  # null: the engine's own default
  effort: 3                    # 1–5 (low..max) or the engine's word; null: engine default

worktree:
  build_outputs: [target]      # paths `tx gc` may delete in ended worktrees
  copy: [target]               # directories a new worktree starts with a copy of (macOS); [] for none;
                               # not .venv, which holds absolute paths

theme:
  name: terminal               # terminal | tokyo-night | a file in themes/
  glyphs: unicode              # unicode | ascii
  # colors:                    # optional per-role overrides (ANSI color name or #rrggbb)
  #   accent: magenta

plugins:                       # one entry per plugin (`tx plugins`); a missing entry is on
  engine-codex: { enabled: false }              # switches a plugin off
  assistant:
    settings: { effort: 3 }                     # laid over the plugin's own settings, key by key
```

A plugin's settings and their defaults are the `settings:` of its `plugin.yaml`; `tx config
--defaults` prints them for every installed plugin. Which shipped plugins an install takes is
`tx setup`'s to record (`<data>/shipped/.selection`), not this file's.

`model` applies only when the engine matches `agent.engine` (e.g., `--engine codex` falls back to
Codex's own default). `engine-claude`'s `claude_settings` are Claude Code `settings.json` keys
passed to every Claude launch: yours are laid over the ones tx ships, a key set to `null` is left
out, and your `hooks` run next to tx's.

### Theme

By default (`theme.name: terminal`), tx carries no hardcoded palette: every colour is drawn from
your terminal's foreground or 16-colour palette so it inherits your terminal theme (with automatic
dark/light detection on tmux 3.6). `tokyo-night` ships as a fixed 24-bit alternative, and custom
themes live in `~/.config/tx-ide/themes/<name>.yaml`. Run `tx update` to apply theme changes live
across tmux, fzf, ratatui screens and nvim forms; `NO_COLOR` strips all colour while keeping bold,
dim and reverse. See the [theme guide](docs-site/guide/src/theme.md).

## Where files live

Five XDG directories (on macOS too), scoped by application name (`tx-ide`, or `TX_APPNAME` for an
isolated parallel install). Each also accepts a flag (`--config-dir`, …) or environment variable
(`TX_CONFIG_DIR`, …), propagated into every agent session.

| directory | default | holds |
|---|---|---|
| config | `~/.config/tx-ide` | yours alone, never written by tx on its own (only by `tx switch`, a settings panel, `tx config --minimize`, `tx layout save`, `tx tune apply` and `install --link-dotfiles`, which you run, and once by the `tx update` of an older install): `config.yaml`, `tmux.conf`, `nvim/tx.lua`, `roles/`, `harness/`, `layouts/`, `themes/`, `presets/`, `plugins/` |
| data | `~/.local/share/tx-ide` | agent records & archived transcripts, `log.jsonl`, `worktrees/`, `plugins/`, `shipped/`, published resources, `tmux.conf` |
| state | `~/.local/state/tx-ide` | file locks, assembled agent prompts (`profiles/`) |
| cache | `~/.cache/tx-ide` | `plugins-index.json`, cached engine tool lists |
| run | `$XDG_RUNTIME_DIR/tx-ide`, else `$TMPDIR/tx-ide.$USER` | `tmux.sock`, tx's own tmux server |

## Architecture & development

```sh
cargo test --workspace                                  # needs tmux and git; uses private sockets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --features fuzz                  # includes property-based suites
cargo run -p tx-core -- help                            # run tx directly from the workspace
```

One Cargo workspace of 30 crates:

- **`tx-core`**: agent records, lifecycle, messaging, harness, plugin host & SDK, and the `tx` and
  `txi` binaries. Links no plugins; `tx` dispatches plugin verbs by `exec`ing each plugin's binary.
- **`tx-client`**: the shared tmux, views, theme, fzf and nvim layer used by IDE plugins.
- **`plugins/*`**: 27 standalone plugin bundles across `core`, `ui` and `extra` tiers (plus
  `plugins/home-backdrop` shared by `home` and `home-themes`), each with a `plugin.yaml` manifest,
  binary and resources.

The architecture, plugin authoring guide and rustdoc structure graph live under `docs-site/` (see
[docs-site/README.md](docs-site/README.md)). Branching, checks and release rules are in
[CONTRIBUTING.md](CONTRIBUTING.md).
