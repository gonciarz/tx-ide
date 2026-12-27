# The tmux layer and views

tx runs every agent and every view on a tmux server of its own. This page covers that server, how
its configuration is composed from plugins, what a view is, and how sessions nest inside each
other.

## tx's own server

The server listens on `<run>/tmux.sock` (the run directory is created mode 0700) and loads
`<data>/tmux.conf`. Every tmux call core or a plugin makes carries both `-S <socket>` and
`-f <conf>`, so your default tmux server and `~/.tmux.conf` are never touched. Targets are exact
(`=name`), user-controlled arguments come after `--`, and anything ending in `;` is escaped so
tmux cannot read it as a second command. The server exits when its last session ends.

Because the socket is not the default one, plain `tmux ls` will not show tx's sessions. For raw,
read-only inspection, ask tx where something lives:

```sh
tx where worker-1     # socket <TAB> session target <TAB> pane target
IFS=$'\t' read -r socket session pane < <(tx where worker-1)
tmux -S "$socket" capture-pane -p -t "$pane"
```

The shipped roles allow raw tmux for inspection, moving between panes and scrolling only. Anything
that creates, ends or changes an agent or a view goes through `tx`, or the records go stale.

## `tx update`: composing the configuration

Core writes a two-line default `<data>/tmux.conf` the first time it opens (`exit-empty`, the
history limit) and never looks at it again. The IDE's configuration is put there by `tx update`,
in two steps.

**`tx update` publishes the resources.** After the core's update steps it writes, under the data
directory, core's roles and harness and every active plugin's resources (`bin/` and `keys/`
executable, `conf/`, `roles/`, `harness/` and the nvim runtime plain). Files under those
directories that no active plugin provides are deleted, so the installed tree always matches the
enabled plugins and `tx` needs nothing from the source tree at run time. This step is `tx`'s own:
an install without the `ui` plugin has its roles and harness all the same.

**The `ui` plugin composes the server config.** `ui` (`plugins/ui`) has an updater, which
`tx update` runs after the publish: as the program `tx-ui --tx-update` where the plugin is
installed as a bundle, inside `tx` where it is not. It writes `<data>/tmux.conf` from the key
fragments it finds under `<data>/keys`. In order, that file:

1. sets three server options, `@tx-bin` (the `tx` binary, never a plugin's program), `@tx-data`
   and `@tx-arguments` (the flags every `tx` a key runs must carry), puts `TX_BIN` in the
   server's environment (what a plugin program started from a key or a pane runs `tx` with), and
   sets one `@tx-key-<plugin>-<action>` option per entry of every fragment's plugin's key table
   (see [Keys](#keys));
2. sources `conf/tmux.conf` and the theme for the prefix, mouse, vi copy mode, status line,
   history, clipboard and indexing;
3. runs `keys/ui.tmux` (prefix passthrough, splits, navigation, paging and window cycling) and every
   other `keys/<id>.tmux`, by name; each binds the keys its options hold;
4. sources your own `<config>/tmux.conf` (`~/.config/tx-ide/tmux.conf`) if it exists
   (`source-file -q`).

tmux runs each fragment to its end before it reads the next line, so your file comes last and
wins, on server start and on every `tx update`.
Each fragment is run through the interpreter its first line names (`#!/usr/bin/env bash` gives
`run-shell "/usr/bin/env bash <data>/keys/ui.tmux"`), never executed as a file: on macOS the first
direct run of a freshly written executable is assessed by the system one file at a time, so the
twelve fragments of a first server start after `tx update` cost seconds; through an interpreter
they cost milliseconds. A fragment without a `#!` first line is run as a file.

Because paths are spliced into tmux config lines, the updater refuses a binary, data or config
path containing whitespace, quotes, `$`, `#`, `;`, a backslash or a backtick. It also refuses,
naming both settings and before it writes anything, one key set for two actions in one table
(`prefix+p is set for both plugins.picker.settings.keys.open and …`); `c-t` and `C-t` count as
the same key. With one directory as both config and data, `tx update` refuses before it publishes
anything when your own `tmux.conf` or `nvim/tx.lua` is there, since that is where tx writes and
prunes its own files.

**Reconciliation.** Each key fragment declares, in comments near its top, the actions it binds in
the prefix table (`# keys: open`) and in the root table (`# root-keys: …`), and any global options
or hooks it sets (`# unset: …`, `# unhook: …`). The updater looks each action up in the plugin's
key table and records the tmux keys in `<data>/keys/.installed` (the `keymap` plugin reads the
prefix keys there to tell tx's keys from tmux's). On a running server it compares the previous
record with the new one, unbinds every key that is no longer bound (a key you moved, a key you set
to `null`, every key of a now disabled plugin) and gives each one tmux's own binding back when
tmux has one, clears options and removes hooks of a disabled plugin, writes the new record,
re-sources the configuration and prints `reloaded`. tmux's own bindings are read from a server
started for the question with no config, which ends once it has answered. An error in
your own `tmux.conf` stops the reload with tmux's own message, file and line; what came before it
is applied and recorded. A server set up before `.installed` existed, or before it recorded the
root-table keys, gets a hint to restart.

**Retiring.** When `ui` itself is disabled, or leaves the shipped plugins, nothing composes the
config any more, so `tx update` has the plugin take it back: it runs the same program with
`TX_PLUGIN_RETIRE=1`. If `<data>/keys/.installed` exists, the retire writes core's default
`tmux.conf` back, unbinds, unsets and unhooks in a running server everything the record lists
(whichever plugin's fragment declared it), gives the keys tmux's own bindings back, unsets what
the composed config itself had set
(`@tx-bin`, `@tx-data`, `@tx-arguments`, every `@tx-key-…` option, and `TX_BIN` in the server's
environment), loads the new config, removes the record, and prints `ui: tmux.conf reset to the
core default`. With a server running it adds `ui: restart the server to drop the rest of the
IDE's look`: the theme, the status line, `User0..8` and the `tx-attach-to` table were set without
being declared, and stay until the server restarts. Without the record the retire does and prints nothing, so the next
`tx update` is silent. A server that lived through a retire is a plain core server again:
enabling `ui` and updating composes the config anew and prints `reloaded`, without the hint to
restart.

## Views

A **view** is a distinct tmux session that owns a layout of windows and panes. For
example, `home-top` and `home-bottom` are two views. A **process** runs an agent,
shell, editor or another program. Showing a process in a view leaves the view's identity
intact. Use **prefix+s** to switch views and **prefix+t** to pick a process.

### Views belong to the IDE

Run `tx ui view` for help. `tx view` is a short form of the same plugin command.

```sh
tx ui view open review       # create a view in the background
tx ui view ls                # one layout name per line
tx ui view attach review     # use that layout in this terminal
tx ui view close review
```

`attach` also creates a missing view. Without a name it uses the IDE's default view.
`tx ui attach` remains available. A saved layout opened by `tx layout open` is a view too.
The tutor owns a four-pane layout. Attaching to either preserves its panes.
Closing a view detaches the processes it was displaying.
Commands running directly in the view's own panes end with those panes.

### Processes belong to core

The built-in `tx process` command works with the IDE disabled. Use `tx process ls` to see
running local agents and managed programs. Each line contains six tab-separated fields
in order — name, kind, parent agent, working directory, comma-separated tags and binding.
A running agent has kind `llm`. `tx ls` still lists just agents.

```sh
tx process open build --kind shell --cwd /path/to/project -- npm run watch
tx process open notes --kind editor -- nvim notes.md
tx process ls
tx process close build
```

Use `tx create` and `tx stop` for agents. Give a program `--parent AGENT` to tie its lifetime
to that agent. Listing processes cleans up orphaned programs. Programs can also take
`--tag TAG` more than once and `--bound VALUE` for a related resource.

### Updating scripts

Replace `tx ui view open NAME --kind shell` and its editor or diff equivalents with
`tx process open NAME --kind KIND`. Use `tx process close NAME` for those programs.
Scripts that previously read the mixed `tx ui view ls` table should read `tx process ls`
for programs and `tx ui view ls` for layouts. The latter prints only names. The older
`tx ui view ls --attachable` still prints the six-column table for layouts.

The existing tmux options keep older sessions readable. `@tx-id` identifies an agent.
For other tx sessions, the historical `@tx-view` marker covers both views and processes.
The `@tx-view-kind` field identifies layouts as `home`, `layout` or `tutor`. Session names and the
program currently running in a pane play no part in this distinction.

## Nested attaches

Views host other sessions. A **nested attach** runs `TMUX= tmux -S <socket> attach -t <target>`
inside a view's pane, so the agent's terminal appears inside the view with the view's status bar
and border around it. The picker's Enter, the home screen's Enter and the artifacts menu all work
this way. Pane-navigation keys (`C-h`/`C-j`/`C-k`/`C-l`) bubble out of nested sessions, and the
pane border shows the nested session's name and tags.

`tx ui attach [VIEW]` from a bare terminal attaches to the home view VIEW, creating it when it
is missing; without a name it takes `plugins.ui.settings.default_view` (`home`). Each terminal
on its own home view is a screen of its own: `tx ui attach home` on one, `tx ui attach
home-right` on another. On macOS, C-h and C-l carry on past a screen's outer edge to the
terminal window on that side (across iTerm2, Terminal.app, Ghostty, WezTerm, kitty, and mixed
terminals), and the status bar numbers the screens left to right (`▣ 1/2`). Jumping between
multiple windows of the same terminal app uses macOS Accessibility permission (prompted once
on the first hop). Under Wayland no program may raise another's window, so the hop asks the
desktop to focus the screen on that side, with the desktop's own command; a server started
from the desktop's session knows which desktop that is (one reached over ssh does not hop):

| Desktop | Told by | Left (right alike) |
|---|---|---|
| sway | `SWAYSOCK` | `swaymsg focus output left` |
| Hyprland | `HYPRLAND_INSTANCE_SIGNATURE` | `hyprctl dispatch focusmonitor l` |
| niri | `NIRI_SOCKET` | `niri msg action focus-monitor-left` |
| KDE Plasma | `XDG_CURRENT_DESKTOP` | KWin's shortcut "Switch to Screen to the Left", over D-Bus (`gdbus`) |

GNOME has no such command, nor a shortcut for it, so there a hop past the edge does nothing
until the operator gives it one, as on any other desktop: a shell line per direction in
`plugins.ui.settings.screen_hop` (`{left: "…", right: "…"}`; on GNOME, what an extension of
one's own choice offers). Set, they replace the built-in hop on macOS and the desktop's
command under Wayland alike, and a failing one is said on the status line.
Inside another tmux whose socket is not tx's it nests and warns that the
outer prefix wins (press it twice). Inside tx's own server it switches the current client
instead.

## Showing a session: focus, attach-to, popup

The ui navigation module owns the session commands, the attach-to table and the screen
backends. The attach and detach hooks run `tx _refresh-screen-tags`. At an outer pane edge,
tmux-nav calls `tx _focus-adjacent-screen`. Older tmux bindings can continue to call
`_show`, `_attach-into`, `_screen tag` and `_screen hop` during an upgrade.

A plugin that lets the operator pick a session shows it through tx-client, either with
`Ui::show_session(client, show, session, pane)` in-process or with
`tx _show-session <client> focus|open|attach-to|popup <session> [<pane>]`. Every list of agents does, with
the same keys: f focuses, a attaches to, p pops up, in the picker (prefix+t), the timeline
(prefix+T), the board (prefix+b) and prefix+A; the graph (prefix+g) has f. The home does not have
these keys yet. Enter is each list's main action: open in the board, the graph and prefix+A, the
linked `timeline-peek` pane in the timeline, and in the picker always an attach where the picker
was opened (`Ui::open_session`, the second half of open). prefix+A titles its popup with
`Ui::show_popup`.

- **focus** moves the terminal to the pane already showing the session. When no pane it can
  reach shows it, nothing moves and the reason is shown. A list in a popup asks
  `Ui::check_focus` first, so it can stay open and say so.
- **open** focuses the session, and when that finds no pane, nest-attaches it into `pane` if that
  is a shell of a view built to host nested attaches (the home base, the tutor), else switches the
  terminal to it.
- **attach-to** lets the operator pick the pane. The `tx-attach-to` key table (in `keys/ui.tmux`)
  takes over the terminal's keys with the window's active border turned gold. h/j/k/l, the
  arrows, a pane number or a click select a pane, starting on `pane`. Enter attaches the session
  there (`tx _attach-to-pane`, which never replaces an agent's own pane), and Esc or q cancel.
- **popup** nest-attaches the session in a popup covering the whole terminal.

`client` may be a nested client: the terminal it is shown on is the one that moves. All of them are
safe to call from inside the caller's own popup. The popup is opened from a background
`run-shell` that first closes the caller's popup, because a client shows one popup at a time and
tmux silently drops a popup asked for while another is up.

## Switching views and local instances

Press **prefix+s** to see running tx servers and their views. The current server opens
expanded at the top, with `*` on the current view. Other servers start
collapsed. The switcher never reads pane contents. **prefix+S** opens tmux’s full labelled
tree, including agents, windows and panes.

Use the arrows to move and **Enter** to switch, or press a row’s digit to choose it immediately.
**Tab** jumps to the next instance. Press **+** to see its views and **-** to collapse it.
**Ctrl+s** searches names across the whole tree, including collapsed views. Enter finishes
the search and a second Enter switches. Use **n** and **N** to repeat the search and **q**
or **Esc** to leave.

To visit a test build, select its instance and press Enter to go to its most recently attached
view. A server with no views remains listed with no selectable destination. The switcher never
falls back to a process session. To return to a specific view, use the test build’s switcher
and expand the original instance. Check the footer before switching. It shows the
destination’s prefix and the key to open its tree. On servers marked **(no switcher)**,
detach with their **prefix+d** to return. For example, `C-b d` means press Ctrl+b,
release both keys, then press d. The terminal attaches directly to each
server. Other clients stay attached where they were.

Instances use Unix sockets. The switcher asks `lsof` for this user's tmux sockets and checks
each server for the IDE options installed by `tx update`. This includes different application
names, run directories and explicit `--socket` overrides. Without `lsof`, local views still
work. See [Files and directories](files.md#resolution) for isolating test builds.

## Keys

The IDE prefix is `C-a` (Ctrl+a). Release Ctrl before pressing the next key. For example,
`Ctrl+a` then `A` opens artifacts. Press `Ctrl+a` twice to send the prefix to the program in
the pane. In a nested session, follow that with `d` to detach the inner client.

Both new splits start in the active pane's working directory. The stock `%` and `"` splits
still work. The `-` split takes the place of tmux's `delete-buffer`. Set `split_below` to
`null` to restore it. The optional `h/j/k/l` resize bindings in `config/tx-ide/tmux.conf`
replace `l` for last-window only if you install them.

| keys | does | setting |
|---|---|---|
| prefix+C-a | send the active prefix to the pane | `ui` · `send_prefix` |
| prefix+\| | split side by side, opening a pane on the right | `ui` · `split_right` |
| prefix+- | split top and bottom, opening a pane below | `ui` · `split_below` |
| prefix+m | the home screen in a popup | `home` · `open` |
| prefix+t | the process picker; Enter attaches here, f focuses, a attaches to, p pops up | `picker` · `open` |
| prefix+n | new agent: the form, then the agent | `spawn` · `new_agent` |
| prefix+e | edit the session's name, tags and group | `edit` · `edit` |
| prefix+X | `tx kill` the process in the pane, after a confirmation | `kill` · `kill` |
| prefix+f | fork the agent in the pane into a new worktree | `chat` · `fork` |
| prefix+s | switch views and local tx instances | `ui` · `views` |
| prefix+S | refresh labels, then tmux's session tree | `labels` · `sessions` |
| prefix+A | the artifacts an agent touched; in an artifact's view, back to the agent | `artifacts` · `menu` |
| prefix+T | the resident timeline in a popup | `timeline` · `open` |
| prefix+g | the resident agent graph in a popup | `graph` · `open` |
| prefix+U | each engine's usage limits in a popup | `usage` · `open` |
| prefix+u | the tune screen for the agent in the pane | `tune` · `open` |
| prefix+Q | `tx nuke`: stop every agent, restart the server, a new assistant, after a confirmation | `nuke` · `nuke` |
| prefix+b | the resident GitHub issue board of the pane's checkout in a popup | `board` · `open` |
| prefix+P | the plugins, to switch on and off, in a popup | `switch` · `open` |
| prefix+Space | the next agent that needs you: its pane, else a popup | `attention` · `next` |
| prefix+? | a keyboard of the prefix keys: tx's, tmux's and free ones | `keymap` · `open` |
| prefix+/ | one line to the assistant, with the focus envelope | `assistant` · `ask` |
| C-h C-j C-k C-l | move between nvim splits and panes, out of nested sessions too; the prefix and then the key sends the key itself | `ui` · `pane_left`, `pane_down`, `pane_up`, `pane_right` |
| C-u C-d | [scroll an agent's conversation](#scrolling-an-agents-conversation) (elsewhere the key itself) | `ui` · `scroll_up`, `scroll_down` |
| C-Tab C-S-Tab | next / previous window | `ui` · `window_next`, `window_previous` |
| M-1 … M-9 | select pane 1-9 | `ui` · `select_pane` (`M-`: modifiers only, the digit is added) |

### Scrolling an agent's conversation

`C-u` / `C-d` work in the pane of any tx agent, local or remote, also when a view shows it:

- **Inline** (the engine draws on the terminal's own screen): tmux scrolls its history by half a
  page in copy mode, and scrolling down to the end leaves it. The keys never reach the engine, so
  `C-d` cannot quit it.
- **Fullscreen** (alternate screen or mouse reporting): the engine gets `PageUp` / `PageDown`.
  Claude Code moves half a page, Codex and Antigravity a page. Antigravity has its own half-page
  keys, `Shift+Up` / `Shift+Down`.

The keys for a local model server have no default: `engine-neywa` · `talk`, `talk_assistant` and
`talk_cancel` ([push to talk](plugins.md#engines)), and `tune` · `models`
([the model menu](tune.md#models)).

Several of these replace what tmux binds there by default (`/` describe a key, `f` find window,
`m` mark pane, `s` session tree, `t` clock, `n` next window, `Space` next layout, `?` list keys).
`conf/tmux.conf` also unbinds tmux's `prefix+M-1` through `prefix+M-7` (`select-layout` presets,
which collide with `M-1`…`M-9` pane selection after a stray prefix), `prefix+C-o` (`rotate-window`)
and `prefix+$` (`rename-session`, which renames the tmux session behind tx's back and desyncs
records; use `prefix+e` or `tx rename` instead). Those keys show as free in `prefix+?` and can be
re-bound in [your own `tmux.conf`](#your-own-tmuxconf).
The last four rows work without the prefix, so a shell or agent in a pane never receives them.
`tx config` lists every key with its current value (`tx config --defaults` with a comment on each),
and prefix+? shows the live bindings. In that popup, look for `-` in the base layer, press Tab
for `|` in the Shift layer and Tab again for `C-a` in the Control layer. The home screen's `?`
lists the keys as they were when the home started.

### Moving or dropping a key

In `~/.config/tx-ide/config.yaml` (`tx config --path`), write only what you change, then run
`tx update`:

```yaml
plugins:
  picker: { settings: { keys: { open: p } } }    # the picker moves to prefix+p
  spawn:  { settings: { keys: { new_agent: null } } }   # prefix+n is tmux's next-window again
  ui:
    settings:
      keys:
        pane_right: null          # C-l clears the screen in your shell again
        select_pane: C-M-         # C-M-1 … C-M-9 instead of M-1 … M-9
```

A key is `t`, `C-t`, `M-Left`, `F5`, `C-S-Tab` and the like: modifiers (`C-`, `M-`, `S-`) and one
character or a tmux key name; quote YAML punctuation keys such as `"?"`, `"#"` or `"*"`. An
unknown action, or a value that is not a key, puts that one plugin in error (`tx plugins` and
`tx config` name the setting) and every other `tx` command still runs. Only `tx update` stops: it
names the plugin, the file and the setting, exits 1 and publishes nothing, so the keys that are
installed stay as they are until you fix the file. `tx update` on a running server unbinds the
old key at once, and what tmux itself binds on that key comes back with it: no restart is needed.

### Your own tmux.conf

The IDE sources `~/.config/tx-ide/tmux.conf` last, so your settings and bindings win.
`tx update` leaves this file alone. If a past update wrote a `C-a` block there, you can
remove the block and any duplicate split bindings. `install --link-dotfiles` links this file
to the repository's `config/tx-ide/tmux.conf`.

To use tmux's original prefix and send it by pressing it twice, put these lines in your file
and run `tx update`.

```tmux
set -g prefix C-b
unbind C-a
bind C-b send-prefix
```

Keys tx re-sends (the prefix before a nav key, the artifacts key into a nested session) use
whatever prefix is set when you press them, so changing the prefix here needs nothing else. To
restore any of the stock bindings tx unbinds by default (`M-1`…`M-7`, `C-o`, `$`), bind them back
here and run `tx update`:

```tmux
bind -T prefix M-1 select-layout even-horizontal
bind -T prefix C-o rotate-window
```

A line you delete from the file stays in effect until the server restarts.
