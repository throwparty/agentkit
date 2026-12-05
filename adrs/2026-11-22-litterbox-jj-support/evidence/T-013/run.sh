#!/usr/bin/env bash
set -euo pipefail

ROOT=$(git rev-parse --show-toplevel)
cd "$ROOT"
OUT=adrs/2026-11-22-litterbox-jj-support/evidence/T-013
mkdir -p "$OUT"
TMP="$OUT/.filtered-test.tmp"
trap 'rm -f "$TMP"' EXIT

run_test() {
    local destination=$1
    local name=$2
    if ! cargo test -p agentkit-litterbox --lib "$name" -- --exact --nocapture > "$TMP" 2>&1; then
        cat "$TMP" >> "$destination"
        return 1
    fi
    cat "$TMP" >> "$destination"
    if [[ $(grep -c '^test result:' "$TMP" || true) -ne 1 ]] || ! grep -Eq '^test result: ok\. 1 passed; 0 failed; [0-9]+ ignored; 0 measured; [0-9]+ filtered out;' "$TMP"; then
        printf 'filtered smoke test did not run exactly once: %s\n' "$name" >> "$destination"
        return 1
    fi
}

: > "$OUT/jj-lifecycle.txt"
run_test "$OUT/jj-lifecycle.txt" compose::tests::jj_orchestrator_snapshots_restores_and_adopts_history
run_test "$OUT/jj-lifecycle.txt" orchestrator::service::seam_tests::a_divergence_records_pending_and_holds_the_branch
run_test "$OUT/jj-lifecycle.txt" orchestrator::service::seam_tests::a_conflicted_shared_tip_refuses_before_the_workspace_is_touched
run_test "$OUT/jj-lifecycle.txt" vcs::jj::tests::staging_matches_merge_tree_and_discards

: > "$OUT/git-direct.txt"
run_test "$OUT/git-direct.txt" vcs::git::scm::tests::snapshot_commits_into_the_repository_that_holds_the_branch
: > "$OUT/git-remote.txt"
run_test "$OUT/git-remote.txt" vcs::git::store::tests::remote_mode_operations_use_bare_clone_not_host

{
    cargo test -p agentkit-litterbox
    cargo clippy -p agentkit-litterbox --all-targets -- -D warnings
    arch-lint check
    bash hack/arch-lint-negative.sh
} > "$OUT/verification.txt" 2>&1
