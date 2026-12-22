#!/usr/bin/env bash
# keys: talk talk_assistant talk_cancel
# tx key plugin `engine-neywa`: push to talk, transcribed by the model server (`tx neywa talk`).
# Run by `run-shell` from the server's tmux.conf, which `tx update` writes.
#
# None of its keys is bound until the settings name one. With `v`, `V` and `C-v`:
#
#   prefix+v     (`keys.talk`) start recording; again: stop, and what was heard is typed into
#                the pane the key was pressed in, where it waits to be sent. With a live speech
#                model (`live_speech_model`) it is typed while it is said.
#   prefix+V     (`keys.talk_assistant`) the same, and what was heard is asked of the tx-assistant
#   prefix+C-v   (`keys.talk_cancel`) stop and throw the recording away
#
# The key that starts a recording says where the text goes; either one ends it. The microphone
# is the one of the machine this tmux server runs on. The `tx neywa talk` that starts a
# recording stays for as long as it records, which is why these run in the background.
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
# empty when the user unbound it.
TALK=$(tmux show-option -gqv @tx-key-engine-neywa-talk)
ASSISTANT=$(tmux show-option -gqv @tx-key-engine-neywa-talk_assistant)
CANCEL=$(tmux show-option -gqv @tx-key-engine-neywa-talk_cancel)

CONF=$(mktemp -t tx-neywa-keys.XXXXXX)
trap 'rm -f "$CONF"' EXIT

if [ -n "$TALK" ]; then
  cat >>"$CONF" <<EOF2
bind -N "Talk: what you say is typed into this pane" '$TALK' run-shell -b "$TX neywa talk '#{pane_id}' '#{client_name}' >/dev/null 2>&1 || true"
EOF2
fi
if [ -n "$ASSISTANT" ]; then
  cat >>"$CONF" <<EOF2
bind -N "Talk to the tx-assistant" '$ASSISTANT' run-shell -b "$TX neywa talk --assistant '#{client_name}' >/dev/null 2>&1 || true"
EOF2
fi
if [ -n "$CANCEL" ]; then
  cat >>"$CONF" <<EOF2
bind -N "Talk: drop the recording" '$CANCEL' run-shell -b "$TX neywa talk --cancel '#{client_name}' >/dev/null 2>&1 || true"
EOF2
fi

[ -s "$CONF" ] || exit 0
tmux source-file "$CONF"
