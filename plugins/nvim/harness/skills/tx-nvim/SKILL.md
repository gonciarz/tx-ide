---
name: tx-nvim
description: Identify an existing tx Neovim process and its RPC socket, or start a requested editor process. Interpret questions from the editor.
---

# Neovim processes

Use `tx process ls` to match the operator's process name, working directory and tags. A
`<from-user session="…">` message names the process where the question was written. Use the
attached file and line context to answer it. The operator can queue questions with
`<leader>aQ` (or `q` in the shipped config) and review and send them with `<leader>aq` (or `<M-q>`).

For an operation the operator requested in an existing process, read its recorded socket.
Replace PROCESS with the exact process name.

```bash
socket=$(tmux -S "$TX_RUN_DIR/tmux.sock" show-options -qv -t '=PROCESS:' @tx-nvim-socket)
test -S "$socket" && nvim --server "$socket" --remote-expr 'expand("%:p")'
```

Only query a confirmed, nonempty socket. A process started with its own `--listen` may manage
its own socket. Avoid changing buffers, focus or files for a question about the code.

When the operator asks for a new editor, follow `tx-sessions` for naming, tags and parent.
Use `tx process open` with `--kind editor` and `-- nvim` followed by the file to edit.
For a stored artifact, use its own opening command to preserve its binding and history.
