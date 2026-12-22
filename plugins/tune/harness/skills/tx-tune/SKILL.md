---
name: tx-tune
description: Use when the operator asks what shapes an agent, why an agent is heavy, slow or failing, or to toggle capabilities or run a tuning experiment.
---

# tx tune workflow

Use `tx tune` verbs (with `--json` when inspecting) to see what shapes an agent, diagnose a real
session, and propose toggle changes:

- `tx tune ls <agent> | --definition <name> [--measure] [--json]` — current engine, model, effort,
  tools, and each toggle's value, source (`agent`, `definition`, `default`), pending change, and
  measured cost (`--measure` probes the baseline and each toggle flipped; takes a few seconds each).
- `tx tune probe <definition> [--engine K] [--model M] [--effort E] [--json]` — offline breakdown
  of what the engine sends every step (no model, no cost).
- `tx tune diagnose <agent> [--json]` — real session figures from the agent's transcript: prompt
  growth, cache share and full misses, median/longest step time, output and thinking figures,
  thinking-only ends, compactions, and for a local server (`neywa`) its loaded model, tool
  parser and prefix cache (server-wide figures, not this agent's).
- `tx tune stats [--json]` — the model servers the running agents are on, live: state, model,
  decode and prefill tokens/s and memory of the last request, the share of prompt tokens that
  came from the prefix cache in the last requests, and any agent whose model is not the one
  loaded. One read-only request per server; no model runs.
- `tx neywa models [--json]` — what the local model server serves and holds, and the running
  agents on each model. `tx neywa load <model>` swaps the server's text model (it answers when
  the model is in memory; agents on the old one load theirs back at their next turn);
  `tx neywa unload` drops every model the server holds, speech models included. Ask the operator
  before either. `tx tune models` is the operator's menu over these; it needs a terminal.
- `tx tune set <agent> | --definition <name> <toggle> on|off` — records a pending change marked
  with your name (`✦` in the screen). Never modifies anything live.
- `tx tune apply <agent>` — writes pending changes to that agent's record (takes effect at the next
  launch; never respawns). `tx tune apply --definition <name>` is refused for agents — definitions
  are shared and only the operator applies them.
- `tx tune discard <agent> | --definition <name>` — drops pending changes.

## The loop

1. **Inspect first.** Run `tx tune ls <agent> --json` and, for "why is this agent slow / failing",
   `tx tune diagnose <agent> --json`. For cost comparisons, run `tx tune ls <agent> --measure` or
   `tx tune probe <definition>`. Never invent token savings — report only measured numbers or say
   "not measured".
2. **Explain clearly.** State what is actually causing the weight or slowness (prompt size vs
   cache misses vs long thinking steps) and what goes wrong when a toggle is switched off.
3. **Propose with `set`.** When invoked from `tx tune ui` (via `/`), leave every proposed change
   pending with `tx tune set` and tell the operator to accept (`s` or `R`) or discard (`x`) in the
   screen — do **not** run `tx tune apply`. Outside the screen (`prefix+/`), you may run `tx tune
   set` + `tx tune apply <agent>` only when the operator explicitly asked to change that named
   agent; otherwise propose pending changes and ask.

## Experiments without touching the original

When the operator agrees to test a lighter setup before changing a live agent:

1. `tx fork <agent> --prompt "<the same task>" --name <agent>-exp` (a fork needs a prompt; it
   keeps the agent's toggles), then `tx tune set` and `tx tune apply` on the fork, and `tx stop`
   then `tx respawn` it (a respawn needs an ended agent); or pass `--no-tool` / `--env` to a
   fresh `tx create` to test from the first turn.
2. When the fork has done the task, run `tx tune diagnose` on both and compare prompt size,
   cache share, step times and signals.

## Limits

- **On your own:** `ls`, `probe`, `diagnose`, explain, propose (`set`), and `apply` on a single
  named agent when the operator explicitly asked for that change outside the screen.
- **Only after the operator agrees:** `tx respawn`, `tx fork` for an experiment, removing a
  capability or lowering effort when the operator only asked a question, or touching a definition.
- **Never:** apply a definition change (the verb refuses it), edit the engine's own global settings
  (`~/.claude.json`, etc.), or send test prompts to a live model server.
