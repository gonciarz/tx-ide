# Tune: what shapes an agent

What an agent's engine sends to the model, and how the agent behaves because of it, is decided
by things the operator does not see from tx: which tools are offered, what tx and the engine add
on their own, the engine's own system prompt, side requests, thinking. The plugin `tune` shows
them, and lets named things be switched on and off. Every subcommand but the screen has `--json`,
so the tx-assistant can call it.

```text
tx tune probe <definition> [--engine KIND] [--model MODEL] [--effort EFFORT] [--json]
tx tune diagnose <agent> [--json]
tx tune ls <agent> | --definition <name> [--measure] [--json]
tx tune set <agent> | --definition <name> <toggle> on|off [--json]
tx tune apply | discard <agent> | --definition <name> [--json]
tx tune stats [--json | --status | --line <agent>]
tx tune models [--server URL]
tx tune ui <agent>
```

The first two measure and change nothing. They answer different questions. `probe` says what a kind of agent sends before it has done
anything; `diagnose` says what happened in a session that ran. A session can be slow for a
reason no prompt size shows — one step that thinks for nine minutes — so a question such as "why
is this agent slow" needs the second.

## probe

`tx tune probe developer` starts the engine exactly as `tx create --agent developer` would —
the same profile, tools, skills, model and effort, the engine's own command line — and lets it
work on a one-line task. Its model server is replaced by a stand-in on a loopback port that keeps
every request and answers with a stub, so no model runs and nothing is billed. It takes a few
seconds.

```text
developer · claude · claude-opus-5-5 · effort high · claude-cli/2.1.333 (external, cli)
4 requests: 2 main (2 steps), 1 side, 1 other

every step carries                    characters  share  ~tokens
tools (9)                                 20,498    54%   ~5,125
  AskUserQuestion                          5,196    14%   ~1,299
  Agent                                    4,673    12%   ~1,168
  …
tx profile (roles and definition)          5,971    16%   ~1,493
system message: # Environment              5,949    16%   ~1,487
engine system prompt (3 parts)             4,113    11%   ~1,028
user message: As you answer the user's…      598     2%     ~150
total                                     37,709   100%   ~9,427
step 2: everything before it unchanged; 178 characters added
sent with: max_tokens 128000 · thinking {"type":"adaptive",…} · stream true · betas 9

side requests
  2  claude-opus-5-5  You are naming a coding session…  3,417  ~854
```

**What the lines mean.** A request that carries the agent's task is a *main* request, one step
of its work; any other request to the model is a *side* request, something the engine asks on its
own (naming the session, for one). *Every step carries* is the first main request without the
task: the fixed cost of this kind of agent. A part is a tool's definition, a block of the system
prompt or a block of a message, labelled by its own first line. The profile tx composed is found
in the request verbatim and shown as tx's; the rest is the engine's.

**Two steps.** The stub answers the task with a call of a harmless tool (`Read` on a file of the
probe's own, else `Bash` running `true`), so the engine sends a second request. The report says
whether everything of the first step is still there unchanged, which is what a prompt cache
needs, and names the parts that are not.

**Tokens are an estimate.** Characters are counted and exact. Nothing counts tokens offline, so
`~tokens` is the characters divided by 4.0 and marked as an estimate in the text and in the JSON
(`tokens_estimate`, `tokens_estimate_method`). The local Qwen3.6 server counted this request at
about 4.0 characters per token; Claude's own tokenizer counts more tokens for the same text. For
what a real session measured, use `diagnose`.

**What it leaves alone, and what it therefore does not see.** The probed agent is never stored,
runs in a temporary git repository, gets no hooks, and runs on a fresh engine configuration with
a dummy credential: nothing is read from or written to the operator's own, and no real server is
contacted. Only `PATH`, `HOME` and the like are taken from the caller's environment. The cost of
that isolation: whatever the operator's account or engine settings add to a real agent is not in
the figures.

**Engines.** `probe` stands in for the protocol Claude Code speaks, so it works for the engines
that run it: `claude`, and `neywa` (which needs `--model`, or its `default_model` setting; its
model server does not have to be up). For another engine it says `no stand-in for engine <kind> yet` and exits 1. When the
engine does not get through its turn (it asks to log in, it is not installed), the error shows
what its screen last said.

`--json` prints one object: `definition`, `engine`, `model`, `effort`, `client`,
`tokens_estimate_method`, `fixed`, and `requests[]`, each with its `kind`, `step`, `model`,
`settings`, sizes, `changed`, `added_characters` and `parts[]` (`where`, `group`, `label`,
`owner`, `characters`, `tokens_estimate`); then `other_requests[]` and `notes[]`.

## diagnose

`tx tune diagnose <agent> [--json]` reads a running or ended agent's session transcript (live, or
tx's archive when the live file is gone or its engine plugin is disabled) and reports what
happened in the session:

- **Prompt and cache:** first, largest and last prompt tokens (`input + cache_creation +
  cache_read`), tokens served from cache and their share, cache creation tokens, uncached tokens,
  and full cache misses after step 1.
- **Steps and thinking:** total, median and longest wall-clock step time (from each `api-request`
  to the message's final block, with the longest step's output tokens and thinking time), total
  output tokens, and thinking tokens, thinking time and thinking text length — each shown only
  when the transcript recorded it, never fabricated or zeroed.
- **Signals:** `full_cache_miss`, `thinking_only_end` (a step whose only content was thinking and
  that ended the turn with nothing done, noting whether `<tool_call>` appeared inside thinking),
  and `compaction`.
- **Local server:** when engine data names a `base_url` (as `neywa` does), a read-only
  `GET /health` (1 s timeout) reads `loaded_model`, `effective_context_limit` and
  `loaded_tool_parser`: a loaded model with no tool parser is said, since its tool calls then
  arrive as plain text. The context limit is applied to peak utilization only when the server
  currently holds the session's model; the section is omitted quietly when the server is
  unreachable.
- **Prefix cache:** from the same server, where it has them: whether the cache is on
  (`/health`), how many checkpoints of a prompt it keeps (`/v1/settings`), and the share of
  prompt tokens it found with what it holds in memory against its cap (`/v1/cache/stats`). These
  are the server's figures over every client since the model was loaded, not this agent's: the
  agent's own share is `from cache` above. Values only; `tx harness check --engine neywa` says
  which are too low. In `--json` they are `server.loaded_tool_parser` and `server.apc`
  (`enabled`, `token_hit_rate`, `checkpoint_entries`, `memory_max_bytes`, `resident_bytes`).

Claude-based transcripts (`claude`, `neywa`) are read in step 1; other engines exit 0 with
`summary: null` and a note stating there is no reader for that engine yet.

## stats

`tx tune stats` says how the model servers of the running agents are doing right now. An agent
whose engine data names a `base_url` (the `neywa` engine's) runs on a local model server; each
such server is a block, however many agents are on it:

```text
http://127.0.0.1:8095  ready  lmstudio-community/Qwen4-35B-A3B-MLX-6bit
agents        coder, helper
decode        49 tok/s
prefill       1,067 tok/s
cache         99% of prompt tokens, in the last requests
memory        52.1 GB at the last request's peak
last request  12s ago · prompt 5,060 of 1,048,576 tokens
other model   helper wants mlx-community/Qwen3.6-27B-8bit: each of its turns makes the server load it
```

- **Where it comes from.** One `GET <base_url>/metrics` per server (Nativ and `mlx_vlm server`
  both answer it): the server's last completed request, what it holds, and its counters. No
  model runs for it, and tx times nothing itself. The speeds and the memory are the last
  request's, and are left out when that request was another model's.
- **cache** is the share of prompt tokens that came from the server's prefix cache in the
  requests completed between two samples: what the cache's `matched_tokens` gained over what
  `prompt_tokens_total` gained. The server's own `token_hit_rate` is not used: it reads 100% for
  a model cached by checkpoints whatever happens. There is no share until a request has
  completed between two samples, and none is taken while a request is in flight.
- **The state** is `ready`, `loading` (with the percent, when the server gives one),
  `load failed`, `no model loaded`, or `down` when the server does not answer within a second.
  A server that requires a bearer token reads as `down`: none is sent.
- **other model** names a running agent whose model is not the one the server holds.
- **Asked once.** A sample is kept in the run directory for two seconds, so two readers at the
  same moment make one request. Nothing older is kept: there is no history.

`--json` prints a list of servers: `base_url`, `agents`, `other_model`, `health`, `model`,
`load_percent`, `decode_tok_s`, `prefill_tok_s`, `last_prompt_tokens`, `peak_memory_gb`,
`last_request_at`, `context_limit`, `in_flight`, `cache_share`, `sampled_at`.

**In the status line.** `--status` prints the servers as one segment, which the `ui` plugin's
status line shows left of the system resources while the `tune` plugin is on:

```text
Qwen4-35B-A3B-MLX-6bit · 49 tok/s · cache 99% · 52 GB
```

A server that is not ready, and an agent on another model (`helper wants Qwen3.6-27B-8bit`),
are in the signal colour. With no running agent on a model server the segment is empty. tmux
runs its job once per `status-interval` (3 s) whatever the number of terminals, so a server in
use is asked once every 3 s, and not at all otherwise.

The status line runs that job only while the tmux option `@tx-model-servers` is set, so that
an IDE with no local model runs nothing for the segment. A `neywa` agent sets it by its own
status line (below), within seconds of starting, and `tx tune stats` by hand does; once no
running agent is on a server, `--status` unsets it. An agent of another engine that you
pointed at a model server yourself shows in the segment from the first `tx tune stats`.

Only a home view draws tmux's status line (`tx ui attach`); an agent's session and every other
view have none, and neither has a terminal that shows an agent some other way. So the segment
is not what tells you, inside an agent, that it runs on a local model. This is:

**In the agent's pane.** `--line <agent>` prints one agent's server as plain text, the engine's
kind first:

```text
neywa · Qwen4-35B-A3B-MLX-6bit · 49 tok/s · cache 99% · 52 GB
neywa · Qwen3.6-27B-8bit is not loaded · the server holds Qwen4-35B-A3B-MLX-6bit
neywa · loading Qwen4-35B-A3B-MLX-6bit 42%
neywa · model server down
```

The `neywa` engine gives every agent it launches a Claude Code status line that runs it
(`statusLine` in the launch's `--settings`, which Claude Code reads with every other source of
settings off), so the line stands under the prompt of the agent itself, in any terminal. Claude
Code runs it after each message and every 5 s. The figures are the server's last request, which
on a shared server may be another agent's. An agent that is on no model server prints nothing,
and with the `tune` plugin off there is no line.

## models

`tx tune models` is a menu over what a local model server
holds: the models it serves, the ones in memory marked, and the running agents on each. It opens
in a popup with the key you give it (`plugins.tune.settings.keys.models: M`, for prefix+M); it
has none by default.

```text
http://127.0.0.1:8095
 ● ibm-granite/granite-speech-5.0-470m-turboctc  loaded · audio_stt
 ● lmstudio-community/Qwen4-35B-A3B-MLX-6bit     loaded · local-developer
   mlx-community/Qwen3.5-4B-MLX-4bit
   mlx-community/Qwen3.6-27B-8bit

enter load · u unload all · r read again · q quit
```

- **enter** loads the selected model as the server's text model, in place of the one it holds.
  The load runs beside the menu, whose first line shows how far the server is; leaving the menu
  does not stop it. When running agents are on the model in memory the menu says who and asks
  first: their next turn loads theirs back.
- **u** unloads, after a `y`. The server cannot drop one model: it drops everything it holds,
  the speech models too.
- A server lists its speech models beside the text models and says which is which only of the
  ones in memory. Loading one that is not a text model is refused by the server, and the menu
  shows what it said.

The server is the `neywa` engine's `base_url` setting; `--server URL` names another. The menu
is a screen over the engine's own commands, which do the same without one and are what a script
or the tx-assistant uses:

```text
tx neywa models [--server URL] [--json]
tx neywa load <model> [--server URL]
tx neywa unload [--server URL]
```

`load` takes a model id or a name the engine's `models` setting gives one, and goes to the
server the `endpoints` setting gives that model. It answers when the model is in memory.

## Toggles

A toggle is a named switch over one thing an agent gets. The catalogue is short on purpose: a
toggle is in it only when `probe` shows what it changes.

| Toggle | On: the agent has | Off is | When off |
|---|---|---|---|
| `subagents` | subagents of its own | `Agent` disallowed | it cannot delegate |
| `ask-user` | structured questions to the operator | `AskUserQuestion` disallowed | it asks in plain chat |
| `web` | web search and fetch | `WebFetch`, `WebSearch` disallowed | it cannot look anything up |
| `git-context` | the git status snapshot and commit instructions | `CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS=1` | it runs git itself to see the state |
| `thinking` | thinking before it answers or calls a tool | `CLAUDE_CODE_DISABLE_THINKING=1` | every step is answered at once: quicker, and weaker where a step takes working out |
| `attribution-header` | Claude Code's billing line, the first part of the system prompt | `CLAUDE_CODE_ATTRIBUTION_HEADER=0` | requests go without it: for a model server other than Anthropic's, whose prefix cache the line breaks |

The three tool toggles are listed for every engine, since tx names tools the same for all of
them. The other three are Claude Code variables, listed for the engines that run it: `claude`
and `neywa`. `neywa` switches the billing line off in every launch itself, and an engine's launch
is laid over an agent's own environment, so `attribution-header` is not listed for it.

`thinking` costs no characters: what it changes is the request's `thinking` setting, which
`probe` shows per request.

There are two scopes. **A definition** is shared by every agent of it: off there is its own
`disallowedTools` or `env`. **An agent** adds to its definition: off there is what `tx create
--no-tool` and `--env` would have given it. So a toggle's value and where it comes from (`agent`,
`definition`, or `default` when nothing switched it off) are read from those two places; tune
keeps no state of its own about them. An agent can switch off what its definition has on, and
back on; what the definition has off is changed in the definition.

```text
$ tx tune ls --definition developer --measure
developer · definition · claude · claude-opus-5-5 · effort high
tools: Agent, AskUserQuestion, Bash, Edit, Read, WebFetch, WebSearch, Write
every step carries 37,956 characters (~9,489 tokens, an estimate)

toggle       value  from              costs  pending
subagents    on     default  7,378 (~1,845)
ask-user     on     default  5,196 (~1,299)
web          on     default    1,941 (~485)
git-context  on     default    2,029 (~507)
```

`--measure` runs `probe` once as things are and once per toggle switched the other way (a few
seconds each) and shows what having each toggle on adds to every step. Without it the column
says `not measured`: no cost is shipped or remembered, since it depends on the engine's version.

**A change is pending until it is applied.** `tx tune set <agent> subagents off` only records
the change, with who asked: the agent in whose session the command ran, else `operator`. `tx tune
apply` writes the pending changes — an agent's to its record, a definition's to the operator's
copy of the file under `<config>/harness/agents/` — and `tx tune discard` drops them. Nothing
here restarts an agent: an applied change takes effect at its next launch (`tx stop` then
`tx respawn`, which keeps the conversation; or `R` in the screen).
An agent may record a change to a definition, but `apply` refuses it there: a definition is
shared, so that is the operator's to accept.

## The screen

`tx tune ui <agent>` — or `prefix+u` on any agent pane — opens an interactive screen showing the
agent's toggles, their source (`agent`, `definition` or `default`), pending changes (`*` yours,
`✦` proposed by `tx-assistant`), and measured costs.

- `j`/`k` (or arrows) move selection; `space` stages a toggle flip as pending (flipping back to
  the saved value clears it).
- `Tab` switches between this agent and its shared definition (highlighted in yellow).
- `m` measures the baseline and each toggle's cost with `probe`; `d` loads the `diagnose` summary
  of this session into the detail pane.
- `s` applies pending changes (they take effect at the agent's next launch); `R` applies and
  respawns the agent, stopping an idle one first (refused unless the agent is `idle` or `ended`); `x` discards pending changes;
  `Esc` or `q` closes the screen.
- `/` sends a one-line question to `tx-assistant` with the screen's context. The assistant's
  answer is read from its live transcript into the bottom pane, and any toggles it changes with
  `tx tune set` appear live as pending (`✦`) for you to accept or discard.

The shipped `tx-tune` skill teaches `tx-assistant` the same verbs outside the screen (`prefix+/`),
including probing variants and running fork experiments without touching the original agent.
