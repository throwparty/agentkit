# T-013: jj and Git smoke runs

Run `bash adrs/2026-11-22-litterbox-jj-support/evidence/T-013/run.sh` from any directory. The script resolves the checkout root and writes these transcripts beside this file:

- `jj-lifecycle.txt`: create, snapshot, no-op snapshot, rewritten-history adoption, restore, stage, resolve, finish and discard through `Sandboxes` with a real `JjVcs`; dirty divergence hold and conflicted-tip hold through the orchestrator.
- `git-direct.txt`: a snapshot lands in the repository that owns the branch under direct mode.
- `git-remote.txt`: remote-mode operations use the bare clone instead of the host checkout.
- `verification.txt`: the full Litterbox test suite, Clippy with warnings denied, `arch-lint check`, and `hack/arch-lint-negative.sh`.

The lifecycle test also exercises `finish` through the real jj backend and a second stage discarded without changing the branch. These are test-backed smoke runs, not claims from unexecuted documentation.
