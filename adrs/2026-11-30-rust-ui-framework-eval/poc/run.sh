#!/usr/bin/env bash
# Launch a POC crate from the repository devshell, wait for its window and
# capture a screenshot.
#
# The crate is built before launch, so the wait measures the window appearing,
# not compilation. The window is detected by comparing the screen before the
# launch with the screen after it, bounded by a timeout.
#
# usage: run.sh <crate-dir> <out.png> [timeout-seconds] [extra args...]
set -euo pipefail

crate=${1:?crate directory}
out=${2:?output png}
timeout_s=${3:-30}
shift 3 || true

mkdir -p "$(dirname "$out")"
log="$(dirname "$out")/run.log"

(
  cd "$crate"
  cargo build --release
) >>"$log" 2>&1

binary=$(cd "$crate" && cargo metadata --no-deps --format-version 1 \
  | ${JQ:-jq} -r '.packages[0].targets[] | select(.kind[] == "bin") | .name' \
  | head -1)

before=$(mktemp --suffix=.png)
after=$(mktemp --suffix=.png)
trap 'rm -f "$before" "$after"' EXIT

grim "$before" 2>/dev/null || true

(
  cd "$crate"
  exec "./target/release/$binary" "$@"
) >>"$log" 2>&1 &
pid=$!

mapped=false
deadline=$((SECONDS + timeout_s))
while [ "$SECONDS" -lt "$deadline" ]; do
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "process exited before a window appeared; see $log" >&2
    tail -20 "$log" >&2
    exit 1
  fi
  sleep 0.5
  grim "$after" 2>/dev/null || continue
  if ! cmp -s "$before" "$after"; then
    mapped=true
    break
  fi
done

if [ "$mapped" != true ]; then
  echo "no window within ${timeout_s}s; see $log" >&2
  kill "$pid" 2>/dev/null || true
  exit 1
fi

sleep 1
grim "$out"
echo "captured $out"
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true
