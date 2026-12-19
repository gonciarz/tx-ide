---
name: tx-nvim
description: Identify an existing tx Neovim view and its RPC socket, or start a requested editor view. Interpret questions from the editor.
---

# Neovim views

Use `tx ui view ls` to match the operator's view name, working directory and tags. A
`<from-user session="…">` message names the view where the question was written. Use the
attached file and line context to answer it. The operator can queue questions with
`<leader>aQ` and review and send them with `<leader>aq`.

For an operation the operator requested in an existing view, read its recorded socket.
Replace VIEW with the exact view name.

```bash
socket=$(tmux -S "$TX_RUN_DIR/tmux.sock" show-options -qv -t '=VIEW:' @tx-nvim-socket)
test -S "$socket" && nvim --server "$socket" --remote-expr 'expand("%:p")'
```

Only query a confirmed, nonempty socket. A view started with its own `--listen` may manage
its own socket. Avoid changing buffers, focus or files for a question about the code.

When the operator asks for a new editor, follow `tx-sessions` for naming, tags and parent.
Use `tx ui view open` with `--kind editor` and `-- nvim` followed by the file to edit.
For a stored artifact, use its own opening command to preserve its binding and history.
