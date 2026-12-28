# Plugins catalogue

Each plugin has a manifest under `<data>/shipped/`. Run `tx plugins` to see which ones are
active. The table groups them by task. Installation uses the tier column. The headless preset
includes core, the ui preset adds ui, and full adds extra. Commands starting with `_` are
internal helpers used by keys, hooks and popups.

| Task | Plugin | Tier | Program |
|---|---|---|---|
| Workspace | `ui` | ui | `tx-ui` |
|  | `home` | ui | `tx-home` |
|  | `home-themes` | ui | Hosted by `tx-home` |
|  | `layouts` | ui | `tx-layouts` |
|  | `labels` | core | `tx-labels` |
| Navigation | `picker` | ui | `tx-picker` |
| Agent management | `spawn` | ui | `tx-spawn` |
|  | `edit` | ui | `tx-edit` |
|  | `kill` | core | `tx-kill` |
|  | `nuke` | ui | `tx-nuke` |
|  | `chat` | core | `tx-chat` |
|  | `assistant` | ui | `tx-assistant` |
| Monitoring | `attention` | ui | `tx-attention` |
|  | `timeline` | ui | `tx-timeline` |
|  | `graph` | ui | `tx-graph` |
|  | `board` | ui | `tx-board` |
|  | `usage` | ui | `tx-usage` |
| Editing and review | `nvim` | ui | Resources only |
|  | `tour` | extra | `tx-tour` |
| Deliverables | `artifacts` | core | `tx-artifacts` |
|  | `mockup` | extra | `tx-mockup` |
| Engines and agent configuration | `engine-claude` | core | `tx-engine-claude` |
|  | `engine-codex` | core | `tx-engine-codex` |
|  | `engine-cursor` | core | `tx-engine-cursor` |
|  | `engine-antigravity` | core | `tx-engine-antigravity` |
|  | `engine-neywa` | extra | `tx-engine-neywa` |
|  | `harness-tx` | core | Resources only |
|  | `tune` | ui | `tx-tune` |
| Connections and setup | `remote` | ui | `tx-remote` |
|  | `setup` | core | `tx-setup` |
|  | `switch` | ui | `tx-switch` |
|  | `keymap` | ui | `tx-keymap` |
|  | `tutor` | extra | `tx-tutor` |

Session placement, pane navigation and screen switching live inside `ui`. The picker and
attention jump choose which session to show. Their switches remain independent.

### How agents learn about plugins

An active plugin can publish a short role fragment under `harness/roles/COMMON.d/` and
grant a skill from `harness/skills/`. The ui plugin explains session placement and uses the
existing tx-sessions skill. The nvim plugin grants tx-nvim, tour grants tx-code-tours, and
artifacts grants tx-artifacts and tx-diff-review. Run `tx harness show developer --resolved`
to inspect the prompt and grants. Definitions without COMMON and explicit role overrides
can omit these instructions. Running agents pick up prompt changes on their next launch.

The harness-tx plugin supplies the standard agent definitions and MCP configuration.
The remote plugin supplies SSH connections, proxy sessions and the tx-remote skill.

## Engines

Each engine is the program `tx-engine-<kind>` of its plugin. `tx` starts it when a command needs
the engine (a create, a fork, a respawn, a stop) and talks to it over the engine protocol; the
same program is the hook command of every agent it launches (`tx-engine-<kind> --tx-hook <Event>`),
so a hook is one process.

What an engine adds to the definitions is the engine's to say, not `tx`'s. The `# claude adds to
every agent's tools: …` line of `tx harness ls` and `tx harness check` is the manifest's `notes`, printed
without starting the program. The rest is asked of each active engine, over the protocol for a
bundle: the bundled-skill warning of `tx harness check` and `tx create --agent` (`warnings`); the
`<kind>: always present:` lines, the problems and the per-agent notes of `tx harness check --engine
<kind>` (`check`); and each engine's section of `tx harness ls tools`, with the `mcp <server>:`
sections of the first engine that can list MCP tools (`tools`; here Codex, through
`codex app-server`). A disabled engine prints nothing there, and `tx harness check --engine` refuses it.

**`engine-claude`** registers the Claude Code adapter. It launches a minimal session,
`claude --session-id <tx id> --strict-mcp-config --setting-sources "" --tools
Bash,Read,Edit,Write --append-system-prompt-file <profile path> --dangerously-skip-permissions …`
(or `--resume`, or `--resume … --fork-session` for a fork): the profile is appended to Claude
Code's own system prompt, and no setting source is read, so no user or project settings, CLAUDE.md,
auto-memory, MCP servers, claude.ai connectors, or synced or bundled skills reach the session.
Granted skills are delivered as a per-agent plugin named `tx` (`tx:<skill>`) under
`.claude/tx-plugin/`, passed with `--plugin-dir`. An agent created with `--agent` gets its
definition's `tools` instead of Bash, Read, Edit and Write. Claude adds `Skill` only when the
launch has granted skills and `ToolSearch` only when it has MCP servers (without stripping either
if the definition lists it); `tx harness ls` and `tx harness check` show what is added, and
nothing else is ever added. The definition's
`disallowedTools` go as `--disallowedTools`, and its MCP servers as inline `--mcp-config` JSON.
`tx harness check --engine claude` lists what every launch carries that no flag removes. The plugin's
own settings (`plugins.engine-claude.settings.claude_settings` in `config.yaml`) are Claude
settings passed in every launch's `--settings`: yours are laid over the defaults the plugin's
manifest ships (`tx config --defaults`), a key set to `null` is left out, your `hooks` run
before tx's for the same event and your `enabledPlugins` are kept; `hooks` or `enabledPlugins`
of the wrong shape are refused. tx sets `disableBundledSkills` and
`skipDangerousModePermissionPrompt` itself. `~/.claude/settings.json` is never read. Reference skills (`metadata.provided-by: claude-bundled|claude-synced`, frontmatter only) are
delivered without their text passing through tx. A synced skill is a link in the per-agent plugin
to `~/.claude/skills/synced/<account>/<name>/`. Bundled skills stay off (`disableBundledSkills`)
unless the agent lists one. Claude cannot turn them on one by one, so that turns the whole bundle
on, and `tx harness check` and `tx create` warn with the known names. The built-in `plugin-authoring`
plugin is off unless listed. Before each launch the plugin marks the worktree trusted in Claude's config file
(`$CLAUDE_CONFIG_DIR/.claude.json`, else `~/.claude.json`), so it never stops on the trust dialog. It wires Claude's hooks, through `--settings`, to its own program. It keeps
`conversation_id`, `transcript_path`, `model` and `effort` under `ext.claude`, archives each
transcript with its sidecar directory, and restores it for a resume when Claude has cleaned it up.

**`engine-codex`** does the same for Codex: `codex [resume ID | fork ID]` with the profile as
`-c developer_instructions=…`, skills under `.agents/skills/`, hooks as `-c hooks.<Event>=…`
overrides. Every launch passes `--disable apps`, `-c mcp_servers.<name>.enabled=false` for each
server in your `config.toml`, and switches off the `codex_worktrees` server the TUI adds itself; an agent definition's servers arrive as `-c mcp_servers.<name>.…`
(a `${NAME}` secret as `env_vars`, `env_http_headers` or `bearer_token_env_var`, never expanded;
Codex silently drops an http server whose bearer variable is unset, and an unset `env_vars` entry),
its `mcp__<server>__<tool>` cuts as `disabled_tools`, and the built-in tools it leaves out as
switches (`--disable shell_tool`, `-c web_search="disabled"`, …). Codex has no baseline (skills are
files, not a tool); `tx harness check --engine codex` lists what cannot be separated or removed. Codex picks its own conversation id, so it arrives with the first `SessionStart`;
until then a resume or fork is refused. Without a `model` option Codex runs your configured
default.

**`engine-cursor`** runs the Cursor CLI: `cursor-agent [--new-session-id ID | --resume ID]
[--model M] --force --trust --approve-mcps --disable-auto-update`. The chat is named
after the tx agent id, so `conversation_id` and `transcript_path` are known before the process
starts. Cursor takes no per-run hooks or system prompt, so each launch writes them into the
worktree: tx's hooks as `.cursor/hooks.json` (a project file, because the TUI fires its turn hooks
only when one defines them), the profile as the always-applied rule `.cursor/rules/tx-profile.mdc`,
granted skills as links under `.cursor/skills/`, and the definition's MCP servers as a plugin under
`.cursor/tx-plugin/` passed with `--plugin-dir`. Cursor's effort is part of the model id
(`gpt-5.3-codex-high`), so the `effort` option is accepted and ignored. Ctrl-C interrupts a turn. A fork is refused: Cursor has none. `archive` keeps the
transcript and, once the agent ended, the chat's `store.db`; `restore` puts them back before a
resume. Cursor has no tool switches, and it also runs your `~/.cursor` servers and hooks and the
Claude Code hooks of `~/.claude/settings.json`; `tx harness check --engine cursor` lists them.

**`engine-antigravity`** runs the Antigravity CLI for Google's Gemini models (install it with
`curl -fsSL https://antigravity.google/cli/install.sh | bash`, then run `agy` once to sign in): `agy
[--conversation ID] [--model M] [--effort E] [--agent tx] --dangerously-skip-permissions
--settings '{"trustedWorkspaces":["<worktree>"]}' [-i PROMPT]` (agy 1.5.16). The worktree is
trusted per launch through `--settings`, and nothing is written to agy's settings. agy takes no
per-run hooks or system prompt, so each launch writes them into the worktree:
- the profile as the custom agent `.agents/agents/tx.md`. Its body replaces Antigravity's persona
  line. It lists agy's full default tool set, since a custom agent gets only what it names, and
  carries the definition's MCP servers.
- tx's hooks as the workspace plugin `.agents/plugins/tx/`, so a repository's own
  `.agents/hooks.json` is left alone.
- granted skills as copies in that plugin, where agy lists them as `tx:<name>`. agy skips a skill
  linked from outside the workspace.

agy names the conversation itself, and every hook payload carries its id. The first id is
recorded and kept. Hooks naming another conversation are ignored, because the agent's subagents
fire the same hooks; a conversation switched to inside the TUI is not followed either. agy fires
nothing until the first prompt, so a resume fires a synthetic `Ready` hook a second after
launch. Name a base
model (`gemini-4-neon`) and let `effort` pick its tier. agy also runs the Claude models, billed
per token through Antigravity, so set a Gemini model when `agent.model` names a Claude one. Escape interrupts a turn.

A fork copies the source's conversation database under the new agent's id using bundled SQLite,
as agy's own `/fork` does. `archive` keeps the transcript and, once the agent ended, a SQLite backup of the
conversation's `.db`. `restore` puts them back before a resume.

Some things cannot be kept out of an Antigravity agent. An agent's own MCP servers come only
together with your global `~/.gemini/config` servers, so those load too, along with your global
hooks, skills and rules and `~/.agents/skills`. agy expands no `${VAR}`: a stdio server's `env`
may pass a variable only under its own name, and a header naming one is refused. `tx harness
check --engine antigravity` lists all of this.

**`engine-neywa`** runs Claude Code against a local model server (Nativ, or `mlx_vlm server`)
that speaks the Anthropic Messages API: the launch is `engine-claude`'s, with the environment
that keeps every request on the server (`settings.base_url`) and its prefix cache warm, and a
status line under the prompt that names the engine, the model and the server's figures
([Tune](tune.md#stats)). `prepare` checks the server and loads the agent's model. Beside the
engine it has a verb for the server itself:

- `tx neywa models | load <model> | unload [--server URL]`: what the server holds, by hand; the
  `tune` plugin's menu is the screen over these ([Tune](tune.md#models)).
- `tx neywa setup` makes this Mac ready for speech, in one step. It installs what is missing
  (`ffmpeg` and `uv` with Homebrew; the model server, `mlx-vlm`, with uv, in an environment of
  its own), downloads the speech model (0.6 GB), has the server transcribe a second of silence,
  and says which line turns the keys on. It shows each command that installs something as it
  runs it. Run again, it does what is left.
- `tx neywa transcribe <audio file>` prints what the server's speech model hears in a file
  (`POST /v1/audio/transcriptions`). The model is `settings.speech_model`: Cohere Transcribe 2
  Nano (`mlx-community/cohere-transcribe-2.0-nano-8bit`) unless you name another; `null` asks
  the speech model the server holds. `settings.speech_language` names the language (`en`,
  `pl`); without it the model's own default holds, which for Cohere Transcribe is English.
- **The speech model.** Cohere Transcribe 2 has open weights (Apache 2.0) and runs on the
  model server like the text model; no audio leaves the machine and no API key is needed. A
  server holds one speech model, so this one takes the place of another in use there;
  `speech_model: null` keeps to the one it holds. Nano (0.45B parameters,
  about 0.8 GB in memory) transcribes six seconds of speech in under 0.2 s on an M2. It is
  weaker on very short utterances in languages other than English;
  `mlx-community/cohere-transcribe-2.0-8bit` is the 2B model, a 2.6 GB download.
- **The server starts when speech needs it.** When nothing answers at `settings.base_url` and
  that is an address on this Mac, the first press of a talk key, or `transcribe`, starts the
  server there, for this Mac alone. It is up by the time you have spoken, and stays, with the
  model in memory: `speech-server-8080`, by its port, in `tx process ls`, ended with `tx process
  close speech-server-8080`. Nothing starts at login. Where Nativ is installed it is the server, and yours
  to open (or `auto_start: true`); so is a server on another machine.
- **Push to talk.** It has no keys until you give it some, then run `tx update`:

  ```yaml
  plugins:
    engine-neywa:
      settings:
        keys: { talk: v, talk_assistant: V, talk_cancel: C-v }
  ```

  With these, prefix+v starts recording the microphone, and what you say is typed into the
  pane the key was pressed in while you say it; prefix+v again stops, and the text waits at the
  prompt to be read, mended and sent. That is any agent's prompt, whatever its
  engine. Started with prefix+V instead, the text is asked of the tx-assistant, which is how tx
  itself is steered by voice ("spawn a developer on tx-ide", "stop the reviewer"). prefix+C-v
  drops the recording and takes back what was typed. The key that starts says where the text goes; either one ends it.

  While the microphone is open, a bar stands in place of the status line of the terminal the key
  was pressed in, and follows it to another view:

  ```text
   ● REC 0:07  ▁▂▅▇▆▃▁▁▄▇▅▂  typed here · prefix+v ends it · prefix+C-v drops it
  ```

  The meter shows how loud you are heard. After three seconds of no sound at all it asks whether
  the microphone is muted or not allowed: macOS hands a program it does not trust silence. The
  bar says `◌ opening the microphone` until what you say is heard, about a second, and
  `… transcribing` after the last press. What went wrong is a message on the same line. One of
  tx's own screens (the home, the timeline) takes letters for keys, so there prefix+v refuses.

  **While you speak.** The server is asked about twice a second for what was said so far, and
  the pane follows: a word heard differently once more is known is taken back and typed anew.
  At the end the recording is transcribed once more, whole, and that is what stands. The pane
  stays yours: before each change it is checked that the cursor stands right behind what was
  typed. If you have edited the line, moved the cursor, sent it or closed the pane, nothing more
  is changed, and the whole text is in tmux's paste buffer at the end (prefix+]). A recording
  that cannot be finished is kept, and the message names its file. Editors and pagers, where a
  letter is a command, are not talked to. A program that hides the
  cursor gets the text once, at the end. For the
  tx-assistant nothing is shown before the end.

  **A streaming speech model.** With `settings.live_speech_model` the microphone goes to the
  server as it is recorded instead (a WebSocket session on
  `/v1/audio/transcriptions/realtime`), and each piece of text is typed as the server sends it.
  It needs a model that transcribes while it is fed, such as
  `mlx-community/nemotron-3.5-asr-streaming-0.6b`: the server refuses the others, Cohere
  Transcribe among them (`Model does not support live-input STT`), and the press says so. The
  server holds one speech model beside the text model, so the agents' model stays in memory,
  while another speech model in use (Nativ's own dictation) is swapped with this one on demand.
  An utterance is two minutes at most, the server's limit. Nothing is written to disk.

  The recorder is `ffmpeg`, on `settings.microphone`: `:default`, or
  `:<index>` from `ffmpeg -f avfoundation -list_devices true -i ""`. It records the machine tx
  runs on, so this is for sitting at that machine, not for a terminal attached from elsewhere.
  macOS asks once for microphone access for the terminal app the IDE's tmux server was started
  from. A recording is kept in memory, is a file in the run directory
  while the server transcribes it, and is dropped if nobody ends it in ten minutes;
  nothing listens before the key is pressed, and an agent only ever gets text. If the
  transcription fails the file stays, until the next recording: the message names it, for
  `tx neywa transcribe`.

  `● REC` comes about a second after
  the key: what the recorder gives first is held back while its pace is taken, and is heard
  all the same. ffmpeg now and then takes a microphone's samples for another format than they
  are in and hands on twice the bytes, of noise (seen with a USB headset, about one opening
  in five); a recorder out of pace is opened again, up to four times, and what was said
  before it kept pace is then lost.

## The IDE

**`chat`**: `chat ls <agent>` prints the agent's current conversation; `doctor --fix-hooks`
removes the global hooks older tx versions installed; prefix+f forks the agent in the active pane
through `_fork-pane` (a popup asks for the name). Its library holds the transcript readers the
timeline and the home use. Tier `core`; its verbs run as the program `tx-chat`
(`plugins/chat/plugin.yaml`).

**`ui`** (`plugins/ui`, package `tx-ui`): its updater (run by `tx update`), `ui attach` and
`ui view attach | ls | open | close` (also `tx view`). Core provides `tx process` independently. Tier `ui` (it needs `tmux`). Its program is `tx-ui`
(`plugins/ui/plugin.yaml`): its verbs run as that program and `tx update` runs its updater as
`tx-ui --tx-update`.
The updater composes the server config, `<data>/tmux.conf`: it runs the key fragments
`tx update` published under `<data>/keys` (`ui`'s first, the others by name), names the `tx`
binary (`@tx-bin`, and `TX_BIN` in the server's environment, which a plugin program started from
a key runs tx with), and reloads a running server, unbinding what a fragment that is gone had
declared. It writes no resources: `tx update` publishes them itself, the `ui`'s like
every plugin's. It publishes the theme and status line, the navigation keys (`C-h`/`C-j`/`C-k`/`C-l` across nested sessions,
`C-u`/`C-d` to scroll an agent's conversation), screen switching and the attach-to table.
Prefix+s opens the [view and instance tree](tmux-and-views.md#switching-views-and-local-instances).
The key overrides remain under `plugins.ui.settings.keys`.
When the plugin is disabled, or leaves the shipped plugins, `tx update` retires it: the same
program, told `TX_PLUGIN_RETIRE=1`, writes core's default `tmux.conf` back, takes out of a running
server every key, option and hook recorded in `<data>/keys/.installed`, and removes the record
(see [The tmux layer and views](tmux-and-views.md#tx-update-composing-the-configuration)).
`ui attach` hands the `home` view's pane to the `home` plugin through its verb `_home-install`,
which from `tx-ui` runs the program `tx-home`.

**`labels`**: `whoami` prints the session the terminal runs in. prefix+S refreshes labels and opens
tmux's session tree. Its fragment draws the pane-border label: the nested session's name and tags,
with a green bar while the agent works and the age since its last activity while idle, behind a
`▲` when it is idle on you (an approval, a question, a plan to accept).
Tier `core`; its program is `tx-labels` (`plugins/labels/plugin.yaml`). The
fragment asks `_label-program` once, when the server's configuration loads, and has tmux run that
program for the border label directly, not through `tx`.

**`kill`**: `kill <name>` stops a local or remote agent (keeping its record so `tx respawn` still
works) or closes a managed process by name, enforcing the shared guard policy that protects
attachable views (`home`, `layout`, `tutor`) and `tx-assistant` (local or remote). Given the local
proxy of a remote agent, it stops the agent on its host and closes the proxy. Prefix+X checks the
same guards, confirms with Ctrl-Y in a compact popup (so pasted text cannot stop a session), and
runs `tx kill` in the background; an error stays in the pane until you press `q`.
Tier `core`; its program is `tx-kill`.

**`nuke`**: `nuke` starts the IDE again from scratch: every running agent is stopped through
core (its record ends, its worktree and conversation stay, so `tx respawn` can bring it back),
tx's own tmux server is killed with every view in it, a new tx-assistant is created, and the
terminal is attached to the home view of the fresh server, which loads the current tmux config
and plugin keys. prefix+Q does the same after a confirmation. Inside the IDE the work runs outside
the server it kills: the terminal client is detached with `detach-client -E` and runs the
internal `_nuke-run` in its place. `--dry-run` prints what would be stopped and closed.
`install --upgrade` offers it when `tx update` says running agents need a respawn.
Tier `ui` (it requires `ui`); its program is `tx-nuke`.

**`picker`**: `pick` is the fzf process picker on prefix+t. It lists running agents and other programs,
newest activity first, with vim-style normal and search modes, a roles panel on TAB and Ctrl-T to
tag. `d` arms a kill of the highlighted row and Ctrl-Y confirms it through the same shared guarded
stop path as prefix+X and the timeline (refusing guarded sessions such as `tx-assistant`, keeping
agent records for `tx respawn`, and stopping local or remote agents alike): pasted text reaches the
picker as key presses, and ordinary text holds no Ctrl-Y. Enter attaches the pick where the picker was opened
(nested into the launching view's pane, else the terminal switched to it). As on a timeline lane, f
focuses the pane already showing it, a
picks a pane to attach it into, p opens it in a full-screen popup, m writes it a message, M
dictates one, and @ opens a message box to `tx-assistant` carrying the highlighted session as
`<from-user session="<selected>">` (alt-f, alt-a, alt-p, alt-m, alt-M and alt-@ while searching; `/` stays search). M needs Handy or a command in
`plugins.ui.settings.voice`; press it again to finish and send. A custom command
cannot be cancelled, so a transcript that arrives after the drawer has closed can reach the picker
as key presses, as can any other text pasted there.
Tier `ui` (it requires `ui` and needs `fzf`); its program is `tx-picker`. The picker's own verbs that fzf runs as children (the reload once a
second, the Esc handler, the roles) run `tx-picker` directly, one process each, not through `tx`;
`kill` and `_edit-tag` start with `tx`.

**`edit`**: prefix+e opens a modal form for the session's name, tags and group (`ext.edit`).
Tier `ui` (it requires `ui` and needs `fzf`); its program is `tx-edit`.

**`spawn`**: prefix+n opens the new-agent form (an embedded nvim form): name, tags, project
(defaulting to the pane's directory), prompt, engine, model, effort and role, COMMON always
included. `_new-agent` then creates the agent; the outcome lands on the status line.
Tier `ui` (it requires `ui` and needs `nvim`); its program is `tx-spawn`. The form's engine list is every active engine.

**`assistant`**: `assistant warm` starts the `tx-assistant` agent (Claude, `opus`, effort
`medium`, roles COMMON and TX-ASSISTANT, tag `tx-system`) unless it is running, respawning a
stopped one in place under a lock. It runs in a worktree of its own small repository under
`<data>/plugins/assistant/home`. `assistant ask` delivers one line to it (`--session` sets `<from-user session="…">`); prefix+/, and `@` in the timeline and picker, use it (see
[Messaging](messaging.md)).
Tier `ui`; it runs as the program `tx-assistant` (`plugins/assistant/plugin.yaml`), which
starts the assistant through the Claude engine's program (`engine-claude`).

**`mockup`**: `mockup start --project DIR | show | wait | stop`. An agent writes a JSON screen
description; a ratatui viewer renders it in a per-agent `mockup-<agent>` process, and `show`
switches the operator there and back. Used while brainstorming, through the `tx-mockup` skill.
Its verbs run as the program `tx-mockup` (`plugins/mockup/plugin.yaml`).
No key.

**`tutor`**: `tutor start [LANG]` scaffolds a practice project from a lesson pack and opens a
`tutor-<lang>` view (lesson, cheat sheet, two shells); `check`, `next`, `prev`, `goto N`,
`status`, `hint` and `reset` move through the lessons. The home's `L` starts it. No key.
Tier `extra`; it ships as a bundle (`plugins/tutor/plugin.yaml`) and runs as the program
`tx-tutor`, which carries the lesson packs itself: they are materialised under
`<data>/plugins/tutor/packs` and published as no resource.

**`artifacts`**: `artifact create | modify | ls | show | diff | open | path | archive | close | …`
keeps durable, versioned deliverables under `<data>/plugins/artifacts/`. A `document` opens in an
editor process using `plugins.artifacts.settings.editor`. A `diff` opens in Diffview, rebuilding
a temporary checkout if necessary. Without the nvim runtime or Diffview, or when using
another editor, it opens the saved patch as text. An `html` page (`artifact create page.html --kind
html`) opens in the browser on its working copy's `file://` URL, through `$TX_OPEN` when set, else
`open` on macOS and `xdg-open` elsewhere; it has no view, so in prefix+A Enter, a and p all open the
browser. Any other kind is opened by the plugin whose verb is named after it, as `<kind> open <id>`:
a `tour` by `tour`, run as that plugin's program where it is a bundle. `group` reads or sets a
session's effort group. prefix+A lists the artifacts an agent touched, plus its parent and
children, in a popup that fits the pane it was pressed in (a pane too small for it gets the popup
over the terminal). A row's key (`1`…`9`, `M-a`…) moves the cursor to it; then
Enter opens its editor, and as on a timeline lane f focuses the pane already showing it, a picks a pane to attach it into (attach-to, starting on that pane)
and p opens it in a full-screen popup titled with its tags and owner. Tier `core`. Its verbs run as the program `tx-artifacts` (`plugins/artifacts/plugin.yaml`).

**`nvim`** supplies the Neovim runtime for editor processes and harness previews. It has no
binary. Use `<leader>aQ` to queue a question and `<leader>aq` to review and send it (the shipped Neovim config also binds `q` and `<M-q>`).
The runtime includes focus and return helpers for the operator’s own diffview.nvim
installation. Turning off tour leaves these features available. Changes affect new editors.

**`tour`**: `tour create <stops.lua> --title T` registers a code tour as an artifact of kind
`tour`; `tour open <id>` starts a `tour` process, nvim in the worktree walking the stops as
diagnostics and a quickfix list; `artifact open` and prefix+A run it for a tour. No key. Tier
`extra`. Its verb runs as the program `tx-tour` (`plugins/tour/plugin.yaml`).
It supplies `tx-tour.lua` and requires artifacts, ui and nvim. `tx harness check --plugins tour`
reports missing dependencies. Switching off nvim leaves tour selected and can prevent
rendering. Use `:TourClear` to clear the current walkthrough. The older JSON loader,
`:TourApply` and its `<leader>aT` toggle have been retired.

**`timeline`**: `timeline` draws swimlanes of session activity from the transcripts' turn
markers; `timeline health` prints, per agent record, what the timeline can read for it; prefix+T opens a resident timeline view in a popup
(q detaches, it stays warm). On a lane, f focuses the pane showing its
agent (when no pane shows it, the timeline stays open and says so), Enter goes to the linked
`timeline-peek` pane (or says there is none), a picks a pane to attach the agent into (h/j/k/l, arrows, a pane number or a click, under a gold border, starting
on the pane prefix+T was pressed in; Enter attaches, Esc cancels), p opens it in a full-screen
popup, `@` opens the bottom message box to `tx-assistant` carrying the selected lane's session as `<from-user session="<selected>">` (live or ended; `/` stays search), and d arms a stop of the highlighted live agent (Ctrl-Y confirms through the same shared
guarded stop path as the picker and prefix+X; guarded sessions such as `tx-assistant`, ended lanes,
and pasted text never stop an agent). The number left of each row is how many presses of j or k reach it, so 5j or 3k goes straight there; a count stops at
the first or last row, and Esc clears it. j/k also stop on the group headers; there J/K move the whole group down or up, and the order is
kept per `--key`. On a session, J/K past the first or last place in its group move it and the
sessions nested under it to the group above or below: its group tag changes, and so does a
group override (prefix+e, `tx group`) that would keep it where it was. A session that stays behind but takes its group
from a moved session's prefix+e override follows it on screen, with its own tags unchanged. Nested sessions older than the loaded history stay behind, and of a lane
made of several records only the one that names its group changes. Remote sessions and the `tx-system` group stay put. The keys work the same in the popup, in `tx timeline`, and in the resident `tx-timeline`
session attached into a pane. The peek follows the timeline you last used a key or the mouse in; on a group header it stays on the last session. In peek, m writes a message to the session shown and M dictates one, using the same drawer and voice setting as the timeline; otherwise peek stays view-only.
`C` opens its settings panel: the window, whether inactive live agents outside the window hide
(`hide_inactive`), whether lanes whose agents have all ended
hide (`hide_ended`), engine and attached icons, and whether message arrows draw; it opens over the bottom of
the screen, the timeline above it. j/k move, space
changes a value, h/l step a choice, d restores the default, e opens
`config.yaml` in `$VISUAL`/`$EDITOR`, Enter or Esc closes. A change made there is saved at once to
`plugins.timeline.settings` in `config.yaml` (only that key is rewritten; comments and the rest
of the file stay as they are), and a hand edit of that block is picked up while it runs. When
the file can't be written (a read-only config), the panel shows the error and the YAML to add by
hand, and the value stays as it was. `--last`
changes only the running timeline; the panel marks it "this run: …".
Tier `ui`. Its verbs run as the program `tx-timeline` (`plugins/timeline/plugin.yaml`).

**`tune`**: `tune probe <definition>` starts the engine as tx would for that agent definition,
against a stand-in endpoint that records the requests and answers with a stub, and prints what is
sent, part by part: no model, no cost. `tune diagnose <agent>` reads a real agent's session: how
large its prompts grew, how much came from cache, how long steps took, how much was thinking,
whether a step ended with nothing done. Both are read-only and take `--json`; see
[Tune](tune.md). No key. Tier `ui`. Its verb runs as the program `tx-tune`
(`plugins/tune/plugin.yaml`).

**`board`**: `board` draws the GitHub issue board of the checkout you are in, through `gh`. The
repository is `--repo OWNER/NAME`, else the checkout's `git config tx.board.repository` (for a
checkout whose issues live in another repository), else its GitHub `origin`, else
`plugins.board.settings.repository`. The columns: Backlog (open,
unassigned), In progress (assigned, or with a tx agent on it), Done (closed, the 20 most recent),
and the body of the selected issue below. Labels wear their GitHub colours. A card shows the
agents tagged `issue-<n>` and their state, and whether an open pull request closes the issue
(ready or draft).

`--query Q` (`/` in the board) shows what GitHub's issue search finds for `Q`
instead: `is:open label:bug -linked:pr`, up to 200 issues. The query goes to GitHub as it is. Where
GitHub would silently ignore part of it or find nothing (`lable:bug`, `-no:assignee`, `@today`,
`label:area:*`), the footer says so. `--by FIELD` (`b` and `B` step through the fields) makes one
column per value of a field: `author`, `assignee`, `pr`, `agent`, `milestone`, `label`, `created`,
`updated`, `closed`, or a group of labels. A label's group is the `[area]` its description starts
with, else the `area` of a name like `area:core`. An issue with two values is in both columns, one
with none in the last; columns without issues are not drawn, so a query also decides which columns
there are (`is:open` leaves out Done). Columns that do not fit scroll sideways with h and l. Esc
clears the query, then the field: the plain board. `board fields` (`F`) lists every field a query
and `--by` can name, with an example and the counts, those no issue uses in grey.

`:` opens a command line: `query is:open label:bug`, `by area`, both joined by `|`, `plain`,
`fields`, `refresh`, `help`, `quit`. It completes commands, fields, GitHub's qualifiers, labels and
people (Tab, Shift-Tab), and up and down recall earlier lines; `/` is `:query` with the current query
to edit. `board send NAME COMMAND` runs such a line in the board open in the session NAME, from
outside: how an agent changes a board you are looking at. The plugin also
gives the `tx-assistant` the skill `tx-board`, so it can open a board for a request like "show me the
open bugs by area"; with the plugin off, the assistant does not have it.

`L` opens the issue's labels, the repository's list ticked where the issue has
them: space ticks, Enter applies. `s` starts a `developer` agent on the issue in that checkout,
tagged and prompted with it; Enter opens the agent working on it, f, a and p show it as the timeline shows a
lane, and `A` opens its artifacts; `o` opens the issue in the browser, `c` comments and `n` files an issue (`gh` opens your
editor in the view), `x` closes or reopens, `m` assigns you or unassigns you, `r` fetches now
(every 60 s otherwise), `?` lists the keys. prefix+b opens the resident board of the pane's checkout in a popup (q detaches, it
stays warm; one resident per repository). `--snapshot` prints one frame as text. Tier `ui` (it
requires `ui` and needs `gh` and `git`). `gh` must be signed in (`gh auth login`); without
`gh`, or signed out, the board says so where the columns would be, with the command that fixes
it, and `r` retries. Its verbs run as the program `tx-board`
(`plugins/board/plugin.yaml`).

**`switch`**: `switch <id> on|off` sets `plugins.<id>.enabled` in `config.yaml`, keeping the
file's comments and layout, then runs `tx update`, which publishes or retires the plugin.
`switch` alone lists the plugins: space flips one, Enter applies, q cancels. prefix+P opens it
in a popup. When `config.yaml` can't be written (a read-only config), both print the error and
the lines to add by hand, and the popup stays open until Enter. Tier `ui` (it requires `ui`); its program is `tx-switch`.

**`keymap`**: prefix+? draws a keyboard of the prefix shortcuts in a popup, at the picker's size
and place. A key is blue when a tx plugin binds it (the owners come from `<data>/keys/.installed`),
grey when tmux or the user's own tmux.conf does, and dark when it is free; in the base mode a dot
says the shifted key is bound too. Pressing a key, or clicking it, shows how to press it after
the prefix, its description (the bind's `-N` note, else its command) and its owner. Tab switches
the mode (base, shift, control, option), Shift-Tab the keyboard (mac, windows), which renames the
modifiers and the keystrokes; Esc closes it. A plugin describes its keys by binding them with
`bind -N "<what it does>"`. Tier `ui` (it requires `ui`); its program is `tx-keymap`.

**`attention`**: the agents that need you. An agent is marked when it stops on you (an approval,
a question, a plan to accept), and when it finishes a turn it worked on and you started it: it has
no parent, or its parent is the assistant. A worker another agent started is marked only when it
waits. An agent you are looking at (the session your terminal is on, and from there the session
nested in each active pane) is not announced, and its finished turn is not marked; its question
is, until it is answered. The mark is the option `@tx-attention` on the
agent's own tmux session, set by the plugin's event sink on `state-changed` and gone when the
agent works again; a finished one also goes when its pane takes the focus. In every view the
marked agents stand at the left of the status line, `▲` for waiting and `○` for finished, and a
new mark shows `<name> needs you` or `<name> finished` on the status line for a few seconds.
prefix+Space (`attention next <client>`) goes to the first marked agent, waiting ones first, then
the oldest: the pane that shows it, else a popup. `attention` (or `attention ls`, `--json` for a
program) lists the marks, dropping one whose agent no longer needs you; `attention clear` takes
them all back. Settings: `finished` (`own`, the default; `all`; `none`), `message` (the
status-line message, default on), `desktop` (`waiting`, the default: a desktop notification for
a waiting agent; `all`; `none`), `sound` (the terminal bell, default off) and `command`. The
desktop notification is the terminal's own, the escape sequence OSC 9 written to the terminal
client, so it needs no helper and works over ssh; it is sent to iTerm2, Ghostty and WezTerm.
For any other terminal, or a phone, set `command`: it is run by `sh` instead, with one JSON line
on standard input, `{"id":…,"name":…,"need":"waiting"|"finished","text":…}`. Tier `ui` (it
requires `ui`); its program is `tx-attention`.

**`graph`**: `graph` draws the agents as a graph: columns by lineage depth, dashed edges for
lineage, and solid edges for the messages agents (and you, the node "you") sent each other in the
window (`--last`, default 1h), brighter the busier, with the count on the edge. Running agents,
agents active in the window and the ancestors that connect them are shown; `--tag` and `--group`
narrow it, and `g` cycles the group. It is live: each new message travels its edge as a pulse.
From 130 columns a sidebar shows the selected agent. Keys act through `tx`: `s` sends a line as
you, `F` forks, `x` stops (after `y`), `r` respawns an ended agent, `A` opens its artifacts, `f`
focuses the pane showing it, Enter opens it (that pane, else here); `?` lists them. prefix+g opens a resident graph in a popup (q detaches, it
stays warm). `--snapshot` prints one frame as text. Tier `ui`. It ships as a bundle
(`plugins/graph/plugin.yaml`): its verbs run as the program `tx-graph`.

**`usage`**: `usage` shows each engine's usage limits: per window (5h, weekly, per model or
model group) how much is used and when it resets. claude reads Claude Code's OAuth token from the
keychain and asks `api.anthropic.com/api/oauth/usage` (at most every 5 minutes: the endpoint
refuses more); codex asks `codex app-server` (`account/rateLimits/read`); antigravity runs `agy
usage --json` (its Gemini group only); cursor is shown as not used. An engine not installed or not signed in is "not
used". Readings are cached under the plugin's data directory, so the screen draws at once and
asks each stale engine (older than a minute) in parallel; `r` asks again, q quits. `--json`
prints the readings. prefix+U opens it in a popup. Tier `ui` (it requires `ui`); its program is
`tx-usage`.

**`home`**: `home` opens the session manager in a popup; prefix+m is its key, and it is the floor
of the `home` view. See [Startup and the home](home.md).
Tier `ui` (it requires `ui` and needs `git`); it ships as a bundle (`plugins/home/plugin.yaml`)
and runs as the program `tx-home`, which also hosts `home-themes`.

**`home-themes`**: the animated backdrops of the home, chosen by `settings.theme` (default
`koi`); `b` in the home cycles them, and the choice is kept in `<data>/plugins/home-themes/theme`.
Tier `ui` (it requires `home`). Its bundle is a manifest alone
(`plugins/home-themes/plugin.yaml`): it has no program of its own. The home's program `tx-home`
hosts it and registers it when it is installed and enabled; without it the home is plain. No
verb, no key.

**`layouts`** (tier `ui`; program `tx-layouts`):
`layout ls | open NAME | save NAME | path NAME | check NAME` opens a saved pane layout, one YAML file per
layout under `<config>/layouts/` (see [Files and directories](files.md)), as one view. `ls` lists
the names, and `path NAME` prints the file to edit, existing or not. `check NAME` reads and
validates the file as `open` does, with the same errors, but starts no tmux and no agent: it
prints `NAME ok: N panes` and exits 0, or prints the error and exits 1. It does not check that
the `agent:` definitions exist (`tx harness ls agents` lists them). `open NAME [--cwd DIR]
[--agent A] [--tag T]… [--detach]` reads the file's `panes:`, one record per pane in build order:

```yaml
panes:
  - agent: developer          # pane 0: the window itself
  - agent: qa
    model: claude-sonnet-5-5
    effort: 2
    prompt: Review every commit the developer makes.
    split: right
    of: 0
    size: 50%
  - command: nvim .
    split: below
    of: 1
    size: 40%
  - split: below              # nothing chosen: a shell
    of: 0
    size: 30%
```

A pane holds one of `agent: <definition>` (a new agent, as `tx create --agent` starts it),
`attach: <agent>` (an existing agent, a shell when it is not running) or `command: <words>`, and
nothing means a shell. `prompt`, `model`, `effort`, `engine`, `tags` and `name` are valid only next
to `agent:`. An unset model or effort takes the `agent:` block of `config.yaml`, as `tx create`
does (the model only when the engine is the file's), and otherwise the engine's default. An unset
prompt is "Introduce yourself, then wait for instructions." Tags are `--tag`, else the tags of the
`--agent` agent, else `agent`; the view gets the same tags. Every pane after the first has `split`
(`right` or `below`), `of` (the index of an earlier pane) and `size` (`N%` of the pane it splits,
or a whole number of cells). An unknown key, an agent key on another pane, or an `of` that is not
an earlier pane is an error naming the file.

`open` starts the agents first, with `--agent` shown in the first `agent:` pane in place of a new
one. It then opens the view `<layout>-<project>` and splits each later pane off its `of`, with
commands and shells in the first shown agent's worktree. A failure closes the view and stops the
agents it started. Opening the same layout for the same `--cwd` again shows the view already built.
Inside tx's server it switches your terminal to the view; with `--detach` it only prints the
`… is ready:` line; from a terminal outside it attaches. No key.

`save NAME [--view V] [--force]` goes the other way: it writes the current window of a view you
arranged by hand to `<config>/layouts/NAME.yaml` and prints `<view> saved to <path>`. V defaults
to the session you run it in, inside tx's server, and must be a view. An existing file is refused
unless `--force`. A nested agent becomes `agent: <its definition>` (never `attach:`, so the layout
works in any project); a nested session that runs no agent definition is saved as a shell, with a
`tx layout: pane … saved as a shell` warning on stderr. A command becomes `command: <program
name>`, a shell `{}`, and each pane's `split`,
`of` and `size` (always `N%`) come from the panes' rectangles, so the layout keeps its proportions
on any terminal size. No model or effort is written; add them by hand.

**`setup`**: `setup --bundles DIR [--preset NAME | --plugins a,b,c | --upgrade] [--list]` chooses
which of the shipped plugins an install takes: by preset (`headless`, `ui`, `full`, or one of
yours in `<config>/presets/`), by id, or on a terminal from a checklist. It records the result in
`<data>/shipped/.selection`, which `tx update --bundles` lays out (see
[Files and directories](files.md)); it never writes `config.yaml`. It is the program `tx-setup`
(`plugins/setup/plugin.yaml`): `tx` itself carries none of its checklist, and it opens no core. No key.

## Retired ids

`config.yaml` entries for these are skipped, so an old file keeps loading:

- **`hooks`**: agent state moved into core and the engine adapters (`txi hook`).
- **`history`**: the transcript mirror; core archives conversations through the engines.
- **`menu`**: renamed `home`; an old `menu` entry configures nothing.
