#!/usr/bin/env bash
set -euo pipefail

ROOT=$(git rev-parse --show-toplevel)
cd "$ROOT"
OUT=adrs/2026-11-22-litterbox-jj-support/evidence/T-013
mkdir -p "$OUT"

cargo test -p agentkit-litterbox compose::tests::jj_orchestrator_snapshots_restores_and_adopts_history -- --exact --nocapture > "$OUT/jj-lifecycle.txt" 2>&1
cargo test -p agentkit-litterbox orchestrator::service::seam_tests::a_divergence_records_pending_and_holds_the_branch -- --exact --nocapture >> "$OUT/jj-lifecycle.txt" 2>&1
cargo test -p agentkit-litterbox orchestrator::service::seam_tests::a_conflicted_shared_tip_refuses_before_the_workspace_is_touched -- --exact --nocapture >> "$OUT/jj-lifecycle.txt" 2>&1
cargo test -p agentkit-litterbox vcs::jj::tests::staging_matches_merge_tree_and_discards -- --exact --nocapture >> "$OUT/jj-lifecycle.txt" 2>&1

cargo test -p agentkit-litterbox vcs::git::scm::tests::snapshot_commits_into_the_repository_that_holds_the_branch -- --exact --nocapture > "$OUT/git-direct.txt" 2>&1
cargo test -p agentkit-litterbox vcs::git::store::tests::remote_mode_operations_use_bare_clone_not_host -- --exact --nocapture > "$OUT/git-remote.txt" 2>&1

cargo test -p agentkit-litterbox > "$OUT/verification.txt" 2>&1
cargo clippy -p agentkit-litterbox --all-targets -- -D warnings >> "$OUT/verification.txt" 2>&1
arch-lint check >> "$OUT/verification.txt" 2>&1
bash hack/arch-lint-negative.sh >> "$OUT/verification.txt" 2>&1
