#!/usr/bin/env bash
# Launch a POC crate from the repository devshell, wait for its window and
# capture a screenshot.
#
# usage: run.sh <crate-dir> <out.png> [seconds] [extra args...]
set -euo pipefail

crate=${1:?crate directory}
out=${2:?output png}
seconds=${3:-8}
shift 3 || true

mkdir -p "$(dirname "$out")"
log="$(dirname "$out")/run.log"

(
  cd "$crate"
  exec cargo run --release -- "$@"
) >"$log" 2>&1 &
pid=$!

sleep "$seconds"
if ! kill -0 "$pid" 2>/dev/null; then
  echo "process exited before capture; see $log" >&2
  tail -20 "$log" >&2
  exit 1
fi

grim "$out"
echo "captured $out"
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
