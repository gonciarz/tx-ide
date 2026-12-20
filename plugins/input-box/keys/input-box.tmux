#!/usr/bin/env bash
# keys: open
# unhook: client-session-changed
# tx key plugin `input-box`: optionally hooks client-session-changed to open the in-session
# input-box window for inline local agents, binds toggle_key to switch between input-box and
# direct mode, and optionally binds prefix+<open> to open it on demand.
set -u

TX_BIN=$(tmux show-option -gv @tx-bin 2>/dev/null)
ARGUMENTS=$(tmux show-option -gv @tx-arguments 2>/dev/null)
[ -n "$ARGUMENTS" ] || exit 0
[ -n "$TX_BIN" ] || exit 0
TX="$TX_BIN $ARGUMENTS"

KEY=$(tmux show-option -gqv @tx-key-input-box-open)

PROGRAM_INFO=$($TX _input-box-program 2>/dev/null) || PROGRAM_INFO=""
IFS=$'\t' read -r PROGRAM AUTO_OPEN TOGGLE_KEY <<< "$PROGRAM_INFO"
[ -n "$PROGRAM" ] || PROGRAM=$TX_BIN

CONF=$(mktemp -t tx-input-box-keys.XXXXXX)
trap 'rm -f "$CONF"' EXIT

if [ "$AUTO_OPEN" = "1" ]; then
  cat >>"$CONF" <<EOF2
set-hook -g client-session-changed "run-shell -b \"$PROGRAM $ARGUMENTS _input-box-hook '#{socket_path}' '#{hook_client}'\""
EOF2
else
  cat >>"$CONF" <<'EOF2'
set-hook -gu client-session-changed
EOF2
fi

if [ -n "$TOGGLE_KEY" ]; then
  cat >>"$CONF" <<EOF2
bind -n '$TOGGLE_KEY' if -F '#{@tx-input-box-win}' {
  run-shell -b "$PROGRAM $ARGUMENTS _input-box-toggle '#{socket_path}' '#{session_id}'"
} {
  send-keys '$TOGGLE_KEY'
}
EOF2
fi

if [ -n "$KEY" ]; then
  cat >>"$CONF" <<EOF2
bind -N "Open input-box view" '$KEY' run-shell -b "$PROGRAM $ARGUMENTS input-box open --pane '#{pane_id}' --client '#{client_name}'"
EOF2
fi

tmux source-file "$CONF"
