#!/usr/bin/env bash
# keys: sessions
# unset: pane-border-format
# unhook: after-new-window
# tx key plugin `labels`: lists sessions with their names and tags (choose-tree), and
# each pane border carries the nested session's label. Run by `run-shell` from the server's
# tmux.conf, which `tx update` writes. The border's look (style, lines, indicators) is the
# `ui` plugin's; this fragment owns only the format and the hook that turns borders on in views.
#
# Composes a tmux.conf fragment and source-file's it, so tmux's own parser handles multi-command
# binds correctly. The user's own <config>/tmux.conf is sourced after every
# fragment, so anything it re-binds wins.
set -u

TX_BIN=$(tmux show-option -gv @tx-bin 2>/dev/null)
ARGUMENTS=$(tmux show-option -gv @tx-arguments 2>/dev/null)
[ -n "$ARGUMENTS" ] || exit 0
[ -n "$TX_BIN" ] || exit 0
TX="$TX_BIN $ARGUMENTS"

# The key is the plugin's `keys.sessions` setting, which `tx update` writes into this option;
# empty when the user unbound it. The border format and the hook below do not depend on the key.
KEY=$(tmux show-option -gqv @tx-key-labels-sessions)

CONF=$(mktemp -t tx-labels-keys.XXXXXX)
trap 'rm -f "$CONF"' EXIT

# tmux caches a #() job by its command text and re-runs it at most once a second, so a label
# change waits for the next second. `@tx-label-rev` is part of the command: tx bumps it after
# an edit (Ui::refresh_labels), which makes a new job that runs on the next redraw.
# A new window in a VIEW gets window-top pane borders (so nested panes carry a labelled border).
# A view is marked by the @tx-view session option, so the hook reads it directly with `if-shell
# -F` (non-empty/non-zero = true).
# The pane's number leads, in the accent on the active pane; `default` in a border format is the
# border's own style, so the header keeps the theme's fill behind every span.
# The label runs the program that answers `_label-program`, once resolved here: as a bundle that
# is `tx-labels`, which tmux then starts directly (the label does not pass through `tx`);
# compiled into `tx`, or when the verb fails, it is `tx` itself.
LABEL=$($TX _label-program 2>/dev/null) || LABEL=""
[ -n "$LABEL" ] || LABEL=$TX_BIN

cat >>"$CONF" <<EOF2
set -g pane-border-format " #[#{?pane_active,#{@tx-accent-style},#{@tx-muted-style}}]#P#[default] #($LABEL #{@tx-arguments} _pane-label #D #{@tx-label-rev}) "
set-hook -g after-new-window "if-shell -F '#{&&:#{@tx-view},#{!=:#{@tx-view-kind},remote}}' 'setw pane-border-status top'"
EOF2

if [ -n "$KEY" ]; then
  cat >>"$CONF" <<EOF2
bind -N "Switch session" '$KEY' {
  run-shell "$TX _relabel"
  choose-tree -Zs -F '#{?session_format,#{?@tx-name,#{@tx-name}  ,}#{session_windows}w#{?session_attached, (attached),},#{?window_format,#{window_index}: #{window_name},#{pane_current_command}}}'
}
EOF2
fi

tmux source-file "$CONF"
