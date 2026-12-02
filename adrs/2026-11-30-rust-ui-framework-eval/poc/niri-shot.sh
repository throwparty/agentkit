#!/usr/bin/env bash
# Capture a POC window on niri: focus it by title, make it fullscreen for a
# clean frame, screenshot, then leave it as it was.
#
# usage: niri-shot.sh <title-substring> <out.png>
set -euo pipefail

title=${1:?window title substring}
out=${2:?output png}

id=$(niri msg windows 2>/dev/null \
  | awk -v t="$title" '
      /^Window ID / { id = $3; sub(":", "", id) }
      /^  Title: / { if (index($0, t)) { print id; exit } }
    ')

if [ -z "${id:-}" ]; then
  echo "no window matching '$title'" >&2
  exit 1
fi

niri msg action focus-window --id "$id" >/dev/null
niri msg action set-window-fullscreen >/dev/null
sleep 1
grim "$out"
niri msg action unset-window-fullscreen >/dev/null
echo "captured $out (window $id)"
