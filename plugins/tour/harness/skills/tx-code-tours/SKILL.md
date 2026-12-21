---
name: tx-code-tours
description: Use when the user asks for a tour or walkthrough of code. Investigate the code, then annotate nvim with session-local vim.diagnostic notes and ordered quickfix navigation — as a tour artifact the user opens, or applied into an operator's live nvim. Never offer a tour unprompted.
---

# Code tours with nvim diagnostics

Show reasoning on the code using the shipped `tx-tour` runtime (`lua/tx-tour.lua`, which tx
puts on the runtimepath of every nvim view). Do not inline the runtime or use the
JSON/`:TourApply` workflow.

## Build the tour

Investigate first. Order stops pedagogically—entry point, dispatch, edge cases, callers/tests—not by filename. Explain why each location matters rather than restating its code.

Write a Lua data file under a scratch directory. Use absolute paths, 1-based lines, labels of about five words prefixed `N/M`, plain-text bodies, and severity `WARN`, `INFO`, or `HINT`:

```lua
return {
  {
    file = "/absolute/path/to/source.ts",
    line = 42,
    label = "1/3 entry point",
    message = [[This boundary chooses the route tree.

Its result controls every downstream match.]],
    severity = "INFO",
  },
}
```

## Deliver the tour as an artifact

The usual way: a tour artifact the user opens whenever they want, in a bound nvim view:

```bash
tx tour create /tmp/code-tour/stops.lua --title "<topic> tour" --cwd <worktree>   # prints the id
```

`tx tour create` checks that the file loads and returns a list. Tell the operator the tour title so
they can open it via `prefix+A` (or `A` in any list); only run `tx artifact open <id>` if they
explicitly ask you to open it. Opening starts nvim in the worktree at stop 1. To revise the tour,
edit `current.lua` under `tx artifact path <id>` in place and run `tx artifact modify <id>`; there
is no `tour modify`.

## Or apply it into a running nvim

When the operator already has an nvim view open, apply the tour there over RPC instead. If none
exists, read the `tx-sessions` skill and open one through `tx process open`. Never create or
mutate views with raw tmux.

Find the view with `tx process ls`. Read the socket that tx recorded for that editor,
replacing VIEW with the exact view name.

```bash
socket_path=$(tmux -S "$TX_RUN_DIR/tmux.sock" show-options -qv -t '=VIEW:' @tx-nvim-socket)
```

Confirm the socket belongs to the target editor. If the view specified its own `--listen`,
use that socket instead. Check that the editor has the tour runtime before applying stops.

Run the bundled helper with the socket and stop-data file:

```bash
python3 <skill-directory>/scripts/apply_tour.py "$socket_path" /tmp/code-tour/stops.lua
```

## Navigating

Either way it opens at stop 1. Tell the operator: `]n` / `[n` navigate, `<leader>cn` opens the note. `<leader>cN` restarts, `<leader>cl` lists stops, and `:TourClear` clears the tour.

Keep all effects session-local. Never write repository files through RPC or globally reconfigure LSP diagnostics. Tours disappear on nvim restart.
