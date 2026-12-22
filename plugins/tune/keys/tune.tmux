#!/usr/bin/env bash
# keys: open models
# unset: @tx-model-stats @tx-model-servers
# tx key plugin `tune`. Run by `run-shell` from the server's tmux.conf, which `tx update` writes.
#
#   prefix+u          (`keys.open`) the tune screen (`tx tune ui`) in a popup for the agent in the
#                     active pane (nested session first)
#   `keys.models`     (unbound until the settings name a key) the menu of the model server's
#                     models (`tx tune models`) in a popup: load one, unload them all
#   @tx-model-stats   how the model servers of the running agents are doing (`tx tune stats
#                     --status`), shown by the ui plugin's status-right
#
# `#{E:@tx-model-stats}` expands the option on every redraw, and tmux runs the `#()` in it at
# most once per `status-interval`. The ui plugin's status-right expands it only while
# `@tx-model-servers` is set, which `tx tune stats` does: set by an agent's own status line
# (`--line`) and by asking by hand, unset by `--status` once no running agent is on a server.
# An IDE with no local model runs nothing for the segment.
#
# Composes a tmux.conf fragment and source-file's it, so tmux's own parser handles the quoting.
# The user's own <config>/tmux.conf is sourced after every fragment, so anything it re-binds wins.
set -u

TX_BIN=$(tmux show-option -gv @tx-bin 2>/dev/null)
ARGUMENTS=$(tmux show-option -gv @tx-arguments 2>/dev/null)
[ -n "$ARGUMENTS" ] || exit 0
[ -n "$TX_BIN" ] || exit 0
TX="$TX_BIN $ARGUMENTS"

# A key is one of the plugin's `keys` settings, which `tx update` writes into these options;
# empty when the user unbound it. The status segment does not depend on a key.
KEY=$(tmux show-option -gqv @tx-key-tune-open)
MODELS_KEY=$(tmux show-option -gqv @tx-key-tune-models)

CONF=$(mktemp -t tx-tune-keys.XXXXXX)
trap 'rm -f "$CONF"' EXIT

cat >>"$CONF" <<EOF2
set -g @tx-model-stats "#($TX tune stats --status 2>/dev/null)"
EOF2

if [ -n "$KEY" ]; then
  cat >>"$CONF" <<EOF2
bind -N "Tune this agent" '$KEY' run-shell -b "$TX tune ui --open '#{pane_id}' '#{client_name}' >/dev/null 2>&1 || true"
EOF2
fi

if [ -n "$MODELS_KEY" ]; then
  cat >>"$CONF" <<EOF2
bind -N "Models of the model server" '$MODELS_KEY' run-shell -b "$TX tune models --open '#{client_name}' >/dev/null 2>&1 || true"
EOF2
fi

tmux source-file "$CONF"
