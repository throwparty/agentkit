#!/usr/bin/env bash
# Drive a running POC through the protocol script with wtype and capture
# screenshots of each state.
#
# usage: verify.sh <evidence-dir> <sleep-after-launch> [x11]
set -euo pipefail

evidence=${1:?evidence directory}
sleep_first=${2:-6}
shift 2 || true

mkdir -p "$evidence"
sleep "$sleep_first"

shot() { grim "$evidence/$1.png"; echo "shot $1"; }
keys() { wtype "$@"; sleep 0.6; }

# Bubbles on, light.
shot window

# Flat rows.
keys -M ctrl -k b -m ctrl
shot flat
keys -M ctrl -k b -m ctrl

# Dark.
keys -M ctrl -k t -m ctrl
shot dark

# Settings open, in dark.
keys -M ctrl -k comma -m ctrl
shot settings
keys -k Escape
keys -M ctrl -k t -m ctrl

# Select each conversation and submit one message in each.
n=1
for i in 1 2 3 4; do
  keys -M ctrl -k "$i" -m ctrl
  keys "Test message $n"
  keys -k Return
  n=$((n + 1))
done
shot submitted
