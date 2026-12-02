#!/usr/bin/env bash
# Measure one POC crate: clean release build time, application lines of code,
# crate counts and binary size. Appends one row to measurements.tsv.
#
# usage: measure.sh <crate-dir> <framework>
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
crate=${1:?crate directory}
name=${2:?framework name}
crate=$(cd "$crate" && pwd)

rm -rf "$crate/target"
start=$(date +%s)
(
  cd "$crate"
  CARGO_INCREMENTAL=0 RUSTC_WRAPPER= cargo build --release
)
end=$(date +%s)
seconds=$((end - start))

# Application lines: the crate's own rs files, excluding target and generated code.
loc=$(find "$crate/src" -name '*.rs' -print0 | xargs -0 cat | wc -l)

direct=$( (cd "$crate" && cargo tree --depth 1 --prefix none --edges normal 2>/dev/null) | grep -vc -e '^[[:space:]]*$' )
if [ "$direct" -gt 0 ]; then direct=$((direct - 1)); fi
total=$( (cd "$crate" && cargo tree --prefix none 2>/dev/null) | sed 's/ (\*)$//' | grep -v -e '^[[:space:]]*$' | sort -u | wc -l)

bin=$(find "$crate/target/release" -maxdepth 1 -type f -executable ! -name '*.d' -printf '%s %p\n' | sort -rn | head -1 | cut -d' ' -f1)
versions=$( (cd "$crate" && grep -A1 '^name = ' Cargo.lock | grep -E '^(name|version)' | paste - - | sed 's/name = //; s/version = //; s/"//g; s/\t/ /') | tr '\n' ';')

if [ ! -f "$here/measurements.tsv" ]; then
  printf 'framework\tbuild_s\tloc\tdirect_crates\ttotal_crates\tbinary_bytes\n' >"$here/measurements.tsv"
fi
printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$name" "$seconds" "$loc" "$direct" "$total" "${bin:-0}" >>"$here/measurements.tsv"

{
  echo "framework: $name"
  echo "built: $crate"
  echo "build: ${seconds}s (clean, release, CARGO_INCREMENTAL=0, no sccache)"
  echo "loc: $loc"
  echo "direct crates: $direct"
  echo "total crates: $total"
  echo "binary bytes: ${bin:-0}"
  echo "versions:"
  echo "$versions" | tr ';' '\n' | sed '/^$/d'
} >"$crate/evidence/measurement.txt"

echo "measured $name: ${seconds}s, ${loc} loc, ${total} crates, ${bin:-0} bytes"
