# Reconcile rewritten branches

**Status:** implemented  **Created:** 2026-11-22  **Author:** Luke Carrier

`Litterbox` pairs a sandbox with a Git branch. The branch is `litterbox/<name>`, a normal Git branch the user can check out and push. The workspace holds a copy of its content. Only a snapshot writes Git. It builds a tree from the workspace and commits it with the branch tip as parent (`vcs/git/scm.rs:722-821`).

Nothing compares the branch with the revision the sandbox last agreed on. A user who amends, squashes or force-pushes the branch is reverted by the next snapshot. The commit tree comes from the workspace, which predates the rewrite, so a file the user changed reverts as well (`scm.rs:758-790`).

The contract already names the operations. `Vcs` declares `identity`, `tip`, `set_tip`, `synced`, `set_synced`, `merge`, `conflicts`, `conflict_sides`, `resolve`, `abort`, `history` and `restore` (`vcs/mod.rs:101-137`). `GitVcs` implements `identity` and `tip`. The rest return `unsupported` (`scm.rs:558-614`). Rewritten branches need `synced` and `set_synced`, a tree identity for a revision and a tree identity for the workspace, and a snapshot that writes the sandbox branch without moving the shared branch.

The map `maps/2026-11-18-litterbox-vcs-history-sync` settles the design. T-007 records the axes, the classification and the plan table. T-008 records the three refs. T-004 proves that a three-way merge produces a usable tree.

This ADR keeps the two branches apart. The sandbox keeps its own branch at `refs/litterbox/workspaces/<name>`. It adopts a rewrite when it has no unsaved work. When it has unsaved work it leaves the shared branch at the user tip and reports the divergence. The user resolves the difference on the host. The sandbox adopts the result at its next operation.

The host merge needs a base Git cannot infer. After a rebase the merge base of the two tips lies below the revision the sandbox last saw. `refs/litterbox/synced/<name>` records the base both sides agreed on, and `git merge-tree --merge-base` takes it as an argument.

Staging writes to a linked worktree under the data directory and never to the user's checkout. A person runs the command. The MCP tool stages only and its availability is the harness's decision. Finishing is a command line action. The workflow is documented in FR-017.

Adoption reports the revision it drops. The bare store logs every ref update so the branch reflog keeps that revision for the reflog lifetime. No new ref is minted.


```mermaid
flowchart TD
    O["read the synced and branch and sandbox trees"] --> B{"tip equals synced"}
    B -- yes --> W{"workspace matches the sandbox branch"}
    W -- yes --> P["Proceed"]
    W -- no --> S["Snapshot"]
    B -- no --> T{"branch tree equals synced tree"}
    T -- yes --> H{"workspace matches the sandbox branch"}
    H -- yes --> AH["AdoptHistory"]
    H -- no --> AHS["AdoptHistory then Snapshot"]
    T -- no --> C{"workspace matches the sandbox branch"}
    C -- yes --> AC["AdoptContent"]
    C -- no --> BL["Block and report"]

```


## Problem

The branch is written only by the sandbox. A user who rewrites it is reverted by the next snapshot because that snapshot commits the old workspace content on top of the rewrite. Nothing records the revision both sides agreed on, so nothing separates a moved history from changed content. Nothing keeps the sandbox's own work when the branch moves. Nothing gives the user a conflict to resolve on the base the two sides share.

## Goals

- A rewrite is visible at the next operation before the tool runs.
- No snapshot commits a tree that undoes a rewrite.
- The sandbox's unsaved work survives a rewrite on either side.
- Divergence reaches the user with the base both sides agreed on.
- No tool is refused.
- Nothing writes the user's checkout without consent.

## Non-goals

- Conflict mechanics in the sandbox: markers, `resolve` and `abort`.
- Staging as a side effect of a sandbox operation.
- jj. `Native` conflicts belong to that backend.
- History retention and restore.
- Lifecycle: pause, resume, repair and delete.


## Functional Requirements

### FR-001: The source state

The orchestrator owns a state with three axes. `Base` is `Synced` or `HistoryMoved` or `ContentMoved`. `Workspace` is `Clean` or `Dirty`. `Merge` is `None` or `Pending` or `Conflicted`. `Base` and `Workspace` are computed at each operation. `Merge` is read from the record. For Git `Pending` means the branch moved while the sandbox had unsaved work. Git never writes `Conflicted`.

**Slug:** `source-state`

### FR-002: Tree identity

`Base` and `Workspace` come from four trees. `synced_tree` is the root tree of the synced revision. `branch_tree` is the root tree of the branch tip. `sandbox_tree` is the root tree of the sandbox branch tip. `workspace_tree` is the tree a snapshot would commit. `Base` is `Synced` when the branch tip is the synced revision. It is `HistoryMoved` when the tip differs and `branch_tree` equals `synced_tree`. It is `ContentMoved` otherwise. `Workspace` is `Clean` when `workspace_tree` equals `sandbox_tree` and `Dirty` otherwise. Comparing the workspace with the sandbox branch tells the sandbox whether the agent has unsaved work. Comparing it with `synced` would misread a branch the user already reconciled. Ancestry alone never decides.

**Slug:** `tree-identity`

### FR-003: Observing the workspace

`workspace_tree` is built from the sandbox's current content through the filter a snapshot applies. The observation writes no commit and moves no ref. It happens when the plan needs it and never on a timer. The pre-plan defers it when the branch has not moved and the action is not `Snapshot` and passes `Clean`. An empty workspace is the empty tree. A missing ref is initialised first (FR-012).

**Slug:** `observing-the-workspace`

### FR-004: The plan

One function takes the state and the action and the conflict model and returns ordered steps. It is the only code that reads the axes. With merge `None` and base `Synced` a clean workspace gives `Proceed` and a dirty one gives `Snapshot`. With base `HistoryMoved` a clean workspace gives `AdoptHistory` and a dirty one gives `AdoptHistory` then `Snapshot`. With base `ContentMoved` a clean workspace gives `AdoptContent` and a dirty one gives `Block`. With merge `Pending` a tool gives `Proceed` and a snapshot gives `Snapshot` on the sandbox branch. A repair gives `Materialise`. A backend whose conflicts live in commits can return `Merge` or `Resolve` or `Abort`. Git returns none of them. The function performs no I/O.

**Slug:** `the-plan`

### FR-005: Lazy planning

Every operation that touches the workspace plans before it acts inside the sandbox lock. A mutating tool call plans then runs the steps then runs the tool then observes the workspace then plans again for `Snapshot`. The state an operation reports is the state after the second plan. A read operation runs the same first plan so that an adoption is visible before the tool reads. No watcher runs and no timer runs. No command triggers a sync.

One guard covers the whole `before(Action::Tool)` to user exec to `after(snapshot)` critical section. The operation never releases and reacquires the guard between those phases. Delete, pause, resume and other mutators wait under the bounded acquisition policy from the lifecycle ADR. Lock waits and releases carry operation labels, and release logs carry hold duration, so a long `exec` hold and its waiting mutators are observable.

**Slug:** `lazy-planning`

### FR-006: No tool is refused

`Block` does not refuse a tool. The tool runs and its edits stay in the workspace. `Block` stops the branch advance and records `Pending`. The conflict model is `Blocking` for Git. There is no `Deferred` state and there are no notes.

**Slug:** `no-tool-refused`

### FR-007: Adopt history

When the branch moved without changing its tree the plan sets `synced` to the branch tip. The workspace and the sandbox branch are untouched. No commit is created. A squash or a rebase that leaves the tree identical lands here.

**Slug:** `adopt-history`

### FR-008: Adopt content

When the branch tree differs and the workspace is clean the plan replaces the workspace with the branch tree. It moves the sandbox branch and `synced` to the branch tip. The replacement covers the paths a snapshot records so ignored files the sandbox created stay. No VCS metadata is written. It reports the old sandbox tip when the new tip does not contain it. It does not mint a ref for the old tip.

**Slug:** `adopt-content`

### FR-009: Snapshot

A snapshot commits `workspace_tree` on the sandbox branch. When the branch is not held it also advances the branch and sets `synced` to the new commit. An unchanged tree creates no commit. The commit is a compare-and-swap against the tip the plan read. If the tip moved the step is abandoned and the operation plans again a bounded number of times.

**Slug:** `snapshot`

### FR-010: Divergence

When the branch moved and the workspace is dirty the plan blocks the advance. It records `Pending` with the branch tip and the sandbox tip and the synced revision. The branch stays at the user tip. The workspace stays as the agent left it. The result shows the user's diff and says the branch is held. The report names the paths that would conflict. Snapshots continue on the sandbox branch. Git does not merge. While `Pending` the plan tests whether the sandbox branch tip is an ancestor of the branch tip. When it is the user has merged the sandbox work so the plan clears `Pending` and classifies again.

**Slug:** `divergence`

### FR-011: The three refs

`GitVcs` keeps three refs. `refs/heads/litterbox/<name>` is the branch. `refs/litterbox/workspaces/<name>` is the sandbox branch and the `ours` side. `refs/litterbox/synced/<name>` is the revision both sides last agreed on. The refs live in the repository that holds the branch. Under `direct` that is the user's repository. Under `remote` it is the bare store and the exposed remote carries `refs/litterbox/workspaces/*` in its fetch refspec. The user can reach the sandbox branch without Litterbox. The bare store logs every ref update (`core.logAllRefUpdates=always`) so a dropped tip stays in the branch reflog for the reflog lifetime. Under `direct` the user's repository logs branches by default.

**Slug:** `three-refs`

### FR-012: Creation and removal

`prepare` creates all three refs at the base revision. A record whose refs predate this change is initialised on first use from the branch tip. No record is rewritten. `delete_branch` removes all three. A sandbox whose branch is gone is `NotFound`.

**Slug:** `creation-and-removal`

### FR-013: The recorded base

`synced` is the base of the host merge. Git's inferred merge base is not usable after a rewrite. A rebase replaces the commits the sandbox branch descends from so the merge base of the two tips lies below the revision both sides last saw. The host commands pass `synced` to the merge.

**Slug:** `recorded-base`

### FR-014: The report

A report names the sandbox and `synced` and the branch tip and the sandbox tip and the paths that would conflict. It names the branch reflog that holds the previous tips and the command that lists them. It computes the merge with `synced` as the base. It moves no ref and writes no file in a checkout. It names the staging worktree when one exists.

**Slug:** `report`

### FR-015: The staging worktree

A staging command creates a linked worktree under the data directory on a temporary branch at the branch tip. It merges the sandbox branch with `synced` as the base and stops before committing. The worktree holds marker files for the conflicted paths and index stages for each side and `MERGE_HEAD`. The command prints the worktree path and the conflicting paths. It refuses when a staging worktree already exists for the sandbox.

**Slug:** `staging-worktree`

### FR-016: Consent

No sandbox operation stages a worktree. The command runs only when a person invokes it. The MCP tool exposes the same staging and does nothing else. Whether an agent may call the tool is the harness's permission decision. Finishing has no MCP equivalent. No command writes the user's checkout.

**Slug:** `consent`

### FR-017: The workflow

Stage. Resolve in the worktree and commit. Finish checks that the worktree is clean and that the merge commit descends from the branch tip. When no worktree holds `litterbox/<name>` finish fast-forwards the branch to the merge commit then removes the worktree and deletes the temporary branch. When the user's checkout holds the branch finish prints `git merge --ff-only <commit>` and leaves the worktree and the branch in place. A later finish lands the cleanup. Abort removes the worktree and leaves the branch untouched. The record stays `Pending` until the branch contains the sandbox tip.

**Slug:** `workflow`

### FR-018: The backend writes

The orchestrator names no ref. The Git backend owns every ref write. The contract gains a tree identity for a revision and a tree identity for the sandbox branch and a tree identity for the workspace. It separates the sandbox branch from the branch advance. No Git type and no ref string crosses the contract.

**Slug:** `backend-writes`

## Non-functional Requirements

### NFR-001: Pure and total

The plan is a total function of its three arguments. It performs no I/O and takes no lock and reads no clock. A table test covers every combination.

**Slug:** `pure-and-total`

### NFR-002: No revert

No path commits the workspace tree on a tip the plan did not read. A tip that moves under an operation triggers a new plan and a bounded retry. When the retries run out the operation fails and names both tips. The branch is untouched.

**Slug:** `no-revert`

### NFR-003: Local

Reconciliation never uses the network. The bare store is local so a push is visible without a fetch. A plan execution observes the workspace at most once. A tool call observes once on the common path and twice when the branch moved. Each step writes once. No state is kept in memory between operations.

**Slug:** `local`

### NFR-004: No new dependency

`git2` stays in `vcs::git_common` and `vcs::git`. `arch-lint check` and `bash hack/arch-lint-negative.sh` pass unchanged.

**Slug:** `no-new-dependency`

### NFR-005: No hooks

Every Git command on the staging path runs with `core.hooksPath` pointing at an empty directory so no repository hook executes. The staging path writes only inside the worktree it created and inside the repository's worktree metadata.

**Slug:** `no-hooks`

## Acceptance Criteria

### AC-001: A squash adopts history

Rewrite `litterbox/<name>` with a squash that leaves the tree identical. The next operation sets `refs/litterbox/synced/<name>` to the new tip. No commit is created and the workspace bytes do not change.

**Slug:** `squash-adopts-history`

### AC-002: A content rewrite is adopted

Rewrite the branch with a different tree while the workspace is clean. The next operation's tool sees the rewritten content. The sandbox branch and `synced` equal the branch tip.

**Slug:** `content-rewrite-adopted`

### AC-003: Divergence holds the branch

Change a file in the sandbox and rewrite the branch so the trees differ. The branch stays at the user tip. The record says `Pending`. The result shows the user's diff. The report names the conflicting paths. The tool still runs.

**Slug:** `divergence-holds`

### AC-004: The report uses the recorded base

Rebase the branch so its merge base with the sandbox tip lies below `synced`. The reported conflict list matches a merge with `synced` as the base and not a merge with Git's inferred base.

**Slug:** `report-base`

### AC-005: No tool is refused

A tool call runs in every state including `Pending` and reports its own result. The only thing that stops is the branch advance.

**Slug:** `no-refusal`

### AC-006: Both localities

The three refs exist in the user's repository under `direct` and in the bare store under `remote`. A force-push is adopted at the next operation in both modes.

**Slug:** `both-localities`

### AC-007: Staging leaves the checkout alone

Stage a diverged sandbox. The user's checkout is unchanged. The worktree holds markers and index stages and `MERGE_HEAD`. The command prints the worktree path and the conflicting paths.

**Slug:** `staging-isolated`

### AC-008: Finish lands the merge

Resolve in the worktree and commit. Finish fast-forwards `litterbox/<name>` to the merge commit and removes the worktree. The next operation adopts because the sandbox tip is an ancestor of the branch.

**Slug:** `finish-lands`

### AC-009: Abort leaves the branch

Remove the worktree without finishing. The branch stays at the user tip. The record stays `Pending`.

**Slug:** `abort-leaves`

### AC-010: The gates pass

`cargo test -p agentkit-litterbox`; `cargo clippy -p agentkit-litterbox --all-targets -- -D warnings`; `arch-lint check`; and `bash hack/arch-lint-negative.sh` pass.

**Slug:** `gates-pass`

### AC-011: Exec keeps one guard through its snapshot

A gated backend exec proves that delete and pause cannot interleave with user work. A contender with an expired acquisition deadline returns `Error::Locked` while exec is gated. A waiting mutator starts only after the post-command snapshot, never between user exec and that snapshot. Lock events identify the `exec` operation, its hold duration and the waiting mutator.

**Slug:** `exec-critical-section`

## Edge Cases

### EC-001: A legacy record

A record written before this change has no `synced` and no sandbox ref. Both are initialised to the branch tip on first use. A sandbox that was rewritten before the refs existed is not recovered. The initialisation is logged.

**Slug:** `legacy-record`
### EC-002: A branch that is gone

A sandbox whose branch was deleted is `NotFound`. The operation fails and creates no ref.

**Slug:** `branch-gone`
### EC-003: An empty workspace

An empty workspace is the empty tree. It is clean only when the sandbox branch is empty.

**Slug:** `empty-workspace`
### EC-004: Repeated rewrites

Two rewrites between operations are observed as one. Only the latest tip is compared.

**Slug:** `repeated-rewrites`
### EC-005: Ignored files survive

Adoption replaces only the paths a snapshot records. Build outputs and `.env` files the sandbox created stay.

**Slug:** `ignored-files-survive`
### EC-006: A dirty checkout does not block staging

Staging works while the user's checkout is dirty because it writes only to its own worktree.

**Slug:** `dirty-checkout`
### EC-007: A remote without the refspec

When the exposed remote has no fetch refspec for `refs/litterbox/workspaces/*` the report names the missing refspec. It does not show an empty diff.

**Slug:** `missing-refspec`
### EC-008: A snapshot after the host merge

When the sandbox snapshots after the user merged `Pending` stays because the new sandbox tip is not an ancestor of the branch. The user merges the new tip before the sandbox adopts.

**Slug:** `snapshot-after-merge`
### EC-009: A second stage

A second staging command for the same sandbox refuses and names the existing worktree path.

**Slug:** `second-stage`
### EC-010: A dirty worktree at finish

Finish refuses when the worktree has uncommitted changes or unresolved paths. It leaves the worktree and the branch alone.

**Slug:** `dirty-worktree`
### EC-011: A stale worktree

A worktree whose directory is gone is pruned before the next stage.

**Slug:** `stale-worktree`
### EC-012: A dropped tip stays in the reflog

After adoption drops a sandbox tip the reflog of the branch in the store lists it and the report names the branch reflog. No new ref exists for it.

**Slug:** `reflog-keeps`

