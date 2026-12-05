# jj as a Second VCS Backend

**Status:** implemented  **Created:** 2026-11-22  **Author:** Luke Carrier

Litterbox pairs a sandbox with a VCS branch. `adrs/2026-11-19-decouple-vcs-from-orchestration` put that pairing behind `vcs::Vcs` (`crates/agentkit-litterbox/src/vcs/mod.rs:32-211`) and named `vcs::jj` as the later second implementation (`vcs/mod.rs:5-6`). The module does not exist. `GitVcs` is the only implementation: it reports `ConflictModel::Blocking`, `op_log: false`, `BindingSupport::Copied` and `ExportSupport::None` (`vcs/git/scm.rs:447-455`), returns an empty mask (`:486-488`) and refuses `bound_root` (`:490-500`).

`adrs/2026-11-22-adopt-rewritten-branches` built the source-state plan and the host workflow on Git. The reconciler (`orchestrator/reconcile.rs:116-140`) reads `ensure_refs`, `synced`, `tip`, `sandbox_tip`, `tree` and `is_ancestor`, and executes `AdoptHistory`, `AdoptContent`, `Snapshot`, `Block` and `Proceed`. `GitVcs` implements `report`, `stage`, `finish` and `discard_stage` in `vcs/git/reconcile.rs`, where staging is a linked worktree plus `merge-tree --write-tree --merge-base=<synced>` (`:62-207`). Nothing in the contract names a Git type: `Revision` and `TreeId` are opaque.

`adrs/2026-11-21-hide-vcs-metadata-from-sandboxes` added the binding: `StoredSandbox.binding` with a legacy read of `Copied` (`metadata_store.rs:29-54`), `[vcs.<tool>]` as an untyped map in the local override (`config.rs:343-356`, `:483`), and `.git` and `.jj` masks in all three compute backends (`backends/bubblewrap/backend.rs:162`, `backends/docker/backend.rs:259`, `backends/seatbelt/policy.rs:232-245`). It deferred this ADR: the selector `[vcs] tool`, the `[vcs.jj]` section and the backend that makes either meaningful.

The map `maps/2026-11-18-litterbox-vcs-history-sync` settles the behaviour. T-001 proves jj hosts one workspace per sandbox; its `jj git export` step belongs to the non-colocated bridge the map assumes and disappears under the co-located clone described below. T-002 proves bubblewrap and Docker hide `.jj` under a bound workspace; T-018 proves Seatbelt denies it by rule. T-019 and T-021 settle what this ADR inherits: the sandbox never merges, it adopts when its workspace matches its own branch, it holds the shared branch when it does not, and a conflicted shared-branch revision is held rather than adopted. T-022 settles the model-facing report.

The store model here is simpler than the map's non-colocated bridge. `vcs/jj/<slug>` is a self-contained, co-located jj clone — jj's repository and its Git backend in one directory — symmetric with the git backend's `vcs/git/<slug>` (`vcs/git/path.rs:3-6`). A project uses one store or the other, never both, and jj's Git backend is internal to the clone. Because the clone is co-located, jj bookmarks and Git branches share the clone's object store. Litterbox publishes shared-branch updates with a Git ref update followed by `jj git import`; no `jj git export` runs. The user's checkout fetches from and pushes to the clone root directly. jj is remote-only: `snapshot-mode` is `[vcs.git]`'s alone (`domain/mod.rs:23-27` names it, default `Remote`), and jj has no direct mode.

The staging sequence is verified, not assumed. A probe against the installed jj 0.47.1 (`/tmp/opencode/jj-staging-probe`) shows `jj new <synced>` then `jj restore --from <tip>` builds each side as a child of `synced`, and `jj new <theirs'> <ours'>` forms a merge whose conflict set matches `git merge-tree --write-tree --merge-base=<synced>` (both report one path), whose markers name `synced` as the base, and which leaves the sandbox commit and the shared bookmark untouched with only scoped operations in the op log.

Two facts shape the mechanism. jj 0.47.1 is already on `PATH` (via nix) and no jj crate appears in any `Cargo.toml`; `jj-lib` has no stable API (31 breaking releases, roughly 500 breaking changes in 11 versions, self-described experimental), so the backend shells out to the `jj` binary and pins a minimum version. And `[vcs] tool` is not a typed field: `ProjectFile.vcs` is a map, so the selector must either be typed or read from the map, and its absence is a hard error at `open`, not a Git fallback.


## Problem

Litterbox has one VCS backend. A workspace cannot select jj, no record says which tool owns a sandbox, and nothing creates a jj clone, a per-sandbox workspace, the shared branch, or a host staging workspace. The pieces jj needs already exist: opaque revisions, a `Blocking` conflict model, a held shared branch, a host staging workflow, records that carry a binding, and `.git` and `.jj` masks on every compute backend. The missing work is one selector, one record field, one refusal path and one backend.

## Goals

- A workspace selects jj in its untracked local override and creates a jj sandbox from it.
- A jj sandbox snapshots, adopts a rewritten history, adopts a rewritten tree when clean, and holds the shared branch when dirty.
- The sandbox's main workspace is never conflicted and stays buildable; the divergence is staged on the host for the user.
- A conflicted shared-branch revision is held rather than adopted, and the hold is reported to the model.
- Git-backed sandboxes behave as today; the Git backend is unchanged.

## Non-goals

- Agent-side conflict resolution (the map's T-023).
- Native conflicts in the main workspace and a `Conflicted` merge state.
- Placing jj's repository or `.jj` metadata inside the user's checkout; the clone lives in Litterbox's data directory.
- `Deferred` conflict emulation, git notes, or bookkeeping refs in the user's repository.
- History and undo beyond what the jj operation log already keeps.
- Any change to `GitVcs` or `vcs::git`, including the marker scan T-022 describes as Git's safety net.


## Functional Requirements

### FR-001: The tool selector

A workspace names its VCS with `[vcs] tool` in the untracked `.agentkit/litterbox/config.local.toml`; the value is `git` or `jj`. It selects the backend for commands that name no sandbox and defaults a name with no record; a command that names a recorded sandbox takes its tool from the record (FR-004). With no selector and no record, `open` fails before any backend is built, and the error names the file and both values. The committed `.agentkit/litterbox/config.toml` cannot set it: a `[vcs]` key there is ignored with a notice naming it, as `[vcs.<tool>]` sections already are (`config.rs:456-462`).

**Slug:** `tool-selector`

### FR-002: Typed sections

`[vcs.git]` keeps `snapshot-mode` and `binding`; `snapshot-mode` is Git's alone. `[vcs.jj]` is typed in `vcs::jj` with `deny_unknown_fields`, carries `binding`, and has no `snapshot-mode`; a mode for jj is refused. Both sections accept the optional `config` string defined by `adrs/2026-11-24-keep-and-restore-sandbox-history` FR-001. An unknown key, a non-table value or a value the tool does not accept is refused naming the section and the accepted values, as `vcs.git` already is (`vcs/git/config.rs:13-35`). The selected tool's section supplies its binding.

**Slug:** `vcs-sections`

### FR-003: The recorded tool

`StoredSandbox` gains `vcs: Option<String>` with a default and an accessor that reads an absent field as `git`, exactly as `binding` reads as `Copied` (`metadata_store.rs:29-54`). Create writes the selected tool. Repair preserves the recorded value rather than the configured one. Reading a record never rewrites it.

**Slug:** `recorded-tool`

### FR-004: The record selects its backend

The tool comes from the record whenever a command names a sandbox. The composition point reads `StoredSandbox.vcs` before it builds a backend and opens that tool, so one installation serves jj and Git records without reconfiguration. `[vcs] tool` selects the backend for commands that name no sandbox (`create`, `list`, `doctor`, `backends`, `pause --all`) and for a name with no record. A record whose `vcs` names no backend is refused, naming the record, the tool and the `[vcs.<tool>]` section that would configure it; an operation never serves a record with the other tool. A Git record also carries whether its branch lives in a bare clone, so `snapshot-mode` is read from the record rather than from `[vcs.git]`. `list` reports every current record and pairs branches with the configured tool's records.

**Slug:** `tool-mismatch`

### FR-005: The jj clone

`JjVcs` owns one clone per project at `vcs/jj/<slug>`: a self-contained, co-located jj repository cloned from the user's repository and Git-backed (jj's default storage). Its `.git` is the Git view Litterbox and the user's checkout exchange. jj creates a `default` workspace with the clone; Litterbox never uses it as a sandbox and never reports it. Each sandbox is `jj workspace add` at `vcs/jj/<slug>/workspaces/<name>`. The clone sits beside the git backend's `vcs/git/<slug>`; a project uses one or the other, never both.

**Slug:** `jj-clone`

### FR-006: Three revisions

Each sandbox addresses three revisions: the shared branch as the bookmark `litterbox/<name>`, the `theirs` side; the sandbox branch as the workspace's working-copy commit, the `ours` side; and the synced revision, a Git ref in the clone (`refs/litterbox/synced/<name>`), as what both sides last agreed on and the merge base. Moving the sandbox branch or the synced revision never moves the shared bookmark, and no operation merges in the sandbox.

**Slug:** `three-revisions`

### FR-007: The Git view

The clone's `.git` is the Git view Litterbox and the user's checkout exchange. To publish a shared revision, `advance`, `finish` and history restore first run `git update-ref` for `refs/heads/litterbox/<name>` with the expected old revision, then run `jj git import` so jj observes the new branch tip. Git refs are authoritative after a partial publish: opening the clone and `ensure_refs` repeat the import and verify every shared bookmark, and retrying an already landed ref update succeeds without moving it. No `jj git export` runs. Only the shared branch is a bookmark; `synced` is the Git ref `refs/litterbox/synced/<name>` and the sandbox branch is the working-copy commit, so no Litterbox bookkeeping appears in `refs/heads/*`. `state_path` returns the clone root `vcs/jj/<slug>`, and `expose` adds that root to the user's checkout as a remote, as the git backend exposes its bare store. A remote that already points at the other tool's store, which a tool switch leaves behind, is repointed and its refspecs replaced; any other URL is refused.

**Slug:** `git-view`

### FR-008: Prepare

`prepare` creates the clone when absent, clones the user's repository, creates the shared bookmark at the base revision, records the sandbox branch and `synced` at that revision, adds the workspace, and returns the base revision as `Prepared`. It refuses when a workspace of that name already exists and names the existing path. A failure in any step leaves no bookmark or workspace behind.

**Slug:** `prepare`

### FR-009: Snapshot

`snapshot` commits the staged tree on the sandbox branch and returns the revision. Under `Bound` the workspace is the sandbox itself, so jj snapshots it directly; under `Copied` the sandbox's copy is written into the workspace and jj snapshots that. An unchanged tree creates no commit. The shared bookmark moves only through `advance`. The commit is a compare-and-swap against the revision the plan read, abandoned and replanned under the same bounded retry the Git path uses (`orchestrator/reconcile.rs:88-99`). The sandbox workspace never gains a `.git`.

**Slug:** `snapshot`

### FR-010: Adoption and the hold

The plan stays the orchestrator's and is not duplicated: `orchestrator/source.rs` decides `AdoptHistory`, `AdoptContent`, `Snapshot`, `Block` and `Proceed` from the four trees. jj supplies the steps the plan names: `set_synced` records an adopted revision, `set_sandbox_tip` moves the sandbox branch, `advance` moves the shared bookmark (the branch), `observe` builds the tree a snapshot would commit without committing it, and `is_ancestor` answers the `Pending` exit. The conflict model is `Blocking`, as for Git, so the plan's `Merge`, `Resolve` and `Abort` steps are never selected.

**Slug:** `adoption-and-hold`

### FR-011: A conflicted shared-branch revision

When the shared-branch revision carries conflicts the sandbox adopts nothing. On every operation that reads source state the reconciler asks `Vcs::conflicts` for the shared branch (`vcs/mod.rs:119`). A non-empty answer holds the sandbox at `synced` and its own branch, leaves the shared bookmark where it is, and reports the hold; tools still run and snapshots continue on the sandbox branch. `Error::Unsupported` means the backend has no conflict check and is read as no conflict; any other error fails the operation. jj answers from `jj resolve --list -r <rev>` or the `conflict` commit template (T-022). The hold is derived per operation and writes no record.

**Slug:** `conflicted-tip-fallback`

### FR-012: The workspace block

Every MCP tool that operates on one sandbox appends a `workspace` block to its result, as `success_with_recovery` appends the recovery block (`mcp.rs:631-641`). The block carries `state` (`clean`, `diverged` or `resolving`), `reason`, `synced`, `branch`, `sandbox`, `conflicts` and `next`. A held conflicted tip reports `diverged`, reason `shared branch is conflicted`, the synced revision, the shared-branch tip, the conflicted paths and the next step the user takes. A divergence the record holds (`Merge::Pending`) reports `diverged` with its own reason. The block writes nothing and is derived from the operation's post-plan state.

**Slug:** `workspace-block`

### FR-013: Report and stage

`report` names the divergence and the paths that would conflict without writing a ref or a file in any checkout. `stage` creates a jj workspace at `vcs/jj/<slug>/reconcile/<name>` and builds the conflict there: `jj new <synced>` then `jj restore --from <branch-tip>` forms the `theirs` side, `jj new <synced>` then `jj restore --from <sandbox>` forms the `ours` side, and `jj new <theirs'> <ours'>` forms the merge. The merge's common ancestor is `synced`, its conflict set matches `git merge-tree --write-tree --merge-base=<synced>`, and neither the sandbox commit nor the shared bookmark moves. It refuses when a staging workspace already exists for the sandbox and names the existing path.

**Slug:** `staging`

### FR-014: Finish and discard

`finish` refuses while the staging workspace holds uncommitted or unresolved paths, requires the staged revision to descend from the shared-branch tip, and moves the shared bookmark to it when no checkout holds the branch. When the user's checkout holds it, `finish` returns `Finished::Deferred` with the command the user runs. `discard_stage` removes the staging workspace and the duplicated commits and leaves the shared bookmark, the sandbox branch and `synced` where they were. No abort is a repository-wide `jj op restore`.

**Slug:** `finish-and-discard`

### FR-015: Masking and binding

`masked_paths` returns `.jj`. Under `Copied` the workspace is an archive of a tree and therefore holds no `.jj`. Under `Bound` the workspace is the sandbox's jj workspace, non-colocated so it holds `.jj` and no `.git`; the compute backend masks `.jj` with a tmpfs on bubblewrap, an empty volume on Docker and a deny rule on Seatbelt (`backends/bubblewrap/backend.rs:162`, `backends/docker/backend.rs:259`, `backends/seatbelt/policy.rs:232-245`). `JjVcs` reports `BindingSupport::Both`; a compute backend that cannot mask still refuses `Bound` at validation, before a sandbox exists.

**Slug:** `masking`

### FR-016: Capabilities

`JjVcs` reports `ConflictModel::Blocking`, `op_log: true`, `BindingSupport::Both` and `ExportSupport::GitExport` (`vcs/capabilities.rs`). Only the orchestrator reads them, so reporting them adds no surface.

**Slug:** `capabilities`

### FR-017: Removal

`delete_branch` removes the sandbox workspace, the shared bookmark (the branch), and the `synced` ref. `prune` removes workspaces whose bookmark is gone and releases the clone once no `litterbox/*` bookmark remains, so deleting the last sandbox through `Bound` or the Git view is what triggers it (`orchestrator/service.rs:576-582`). `sandboxes` reports the sandbox names the clone exposes and never `default`. The branch remains the authoritative record of which sandboxes exist.

**Slug:** `removal`

### FR-018: The boundary

`vcs::jj` imports `vcs` and `vcs::git_common` and never `vcs::git`; `vcs::git` and `vcs::git_common` never import `vcs::jj`. `arch-lint.toml` gains the `litterbox-vcs-jj` scope, adds it to the deny lists that already name the Git scopes and to the `litterbox-vcs` deny list, adds it to the `litterbox-compose` allow list, and adds the `[[independent]]` rule over `litterbox-vcs-git` and `litterbox-vcs-jj` (`arch-lint.toml:442-465`). `hack/arch-lint-negative.sh` gains a case for each direction. These are the rules `adrs/2026-11-19-decouple-vcs-from-orchestration` FR-007 and FR-008 reserved for the first jj file.

**Slug:** `boundaries`

## Non-functional Requirements

### NFR-001: Backends stay apart

No file under `vcs/jj` names `vcs::git` or a Git type, and no file under `vcs/git` or `vcs/git_common` names jj. `vcs::git_common` stays Git-specific and imports neither backend. `arch-lint check` passes and `bash hack/arch-lint-negative.sh` fails on each new case for the reason the case expects.

**Slug:** `backends-apart`

### NFR-002: Git is unchanged

With `[vcs] tool = 'git'`, every operation behaves as it does today: the Git suite passes unchanged, the Git smoke passes under both `snapshot-mode` values, and no Git ref, file, message or error changes. A record with no `vcs` is a Git record and keeps working. `GitVcs` gains no code. The only Git-visible change is the new required selector at `open`.

**Slug:** `git-unchanged`

### NFR-003: One clone, one writer

Snapshot, bookmark moves and staging serialise on a lock over the clone, because every workspace shares one jj repository. No abort or restore is a repository-wide command.

**Slug:** `clone-serialisation`

### NFR-004: Local and lazy

The backend uses no network: the clone is local. Source state is read when an operation plans, never by a watcher or a timer. A read on a sandbox whose branch has not moved costs a tip read and a conflict check, not a workspace materialisation.

**Slug:** `local-and-lazy`

### NFR-005: The gates

`cargo test -p agentkit-litterbox`, `cargo clippy -p agentkit-litterbox --all-targets -- -D warnings`, `arch-lint check` and `bash hack/arch-lint-negative.sh` pass. The smoke runs the jj selector end to end and the Git selector under both `snapshot-mode` values.

**Slug:** `gates`

## Acceptance Criteria

### AC-001: A jj sandbox through the workflow

With `[vcs] tool = 'jj'`: create a sandbox; run a tool; snapshot; rewrite the shared bookmark with a tree-identical rewrite and see adoption with no new commit; rewrite its content while the workspace is clean and see the new content; edit the sandbox and rewrite the content and see the hold with the bookmark unchanged and a `diverged` block; stage; resolve in the staging workspace and commit; finish; see the bookmark moved and the next operation adopt; stage again, discard, and see the bookmark untouched.

**Slug:** `jj-workflow`

### AC-002: The main workspace stays buildable

Across AC-001, after every step `conflicts` on the sandbox branch is empty, the sandbox workspace holds no conflict markers, and a command in the sandbox succeeds.

**Slug:** `main-workspace-buildable`

### AC-003: A conflicted tip is held

Point the shared bookmark at a conflicted revision. The next operation adopts nothing, the sandbox stays on `synced`, a tool still runs, and the workspace block reports `diverged` with reason `shared branch is conflicted` and the conflicted paths.

**Slug:** `conflicted-tip-held`

### AC-004: The branch is the surface

After a snapshot the clone's `.git` has `refs/heads/litterbox/<name>` at the sandbox's revision and no Litterbox bookkeeping branch under `refs/heads/*`. `litterbox remote add` followed by a fetch in the user's checkout reaches the bookmark.

**Slug:** `branch-surface`

### AC-005: Masking under both bindings

A `Copied` jj sandbox holds no `.jj` anywhere in its workspace. A `Bound` jj sandbox sees `.jj` as an empty entry on bubblewrap and Docker and an inaccessible one on Seatbelt, and no read or write under it succeeds.

**Slug:** `masking-both-bindings`

### AC-006: The boundary holds

`arch-lint check` passes with the new scope and rules, `bash hack/arch-lint-negative.sh` fails on each new case, and no file in `vcs/jj` names a Git module while no file in `vcs/git` or `vcs/git_common` names jj.

**Slug:** `boundary-holds`

### AC-007: Legacy and refusals

A record written before this change operates as a Git sandbox without being rewritten. A workspace with no `[vcs] tool` still serves commands that name a recorded sandbox and fails at `open` for commands that name none, naming the file and both values. A record whose `vcs` names no backend is refused naming the tool, and `list` reports every record.

**Slug:** `legacy-and-refusals`

### AC-008: Git behaves as before

The Git suite and the Git smoke pass unchanged under both `snapshot-mode` values with `[vcs] tool = 'git'`.

**Slug:** `git-behaves`

## Edge Cases

### EC-001: A legacy record

A record with no `vcs` reads as `git` and is never rewritten. Its `binding` and `merge` fields keep their existing meaning.

**Slug:** `legacy-record`
### EC-002: A missing prerequisite

When the jj the backend needs is absent or below the pinned minimum, the operation fails with an error naming the prerequisite, and create leaves no clone, bookmark or workspace behind.

**Slug:** `missing-prerequisite`
### EC-003: A copied jj sandbox

Under `Copied` the sandbox directory is not a jj workspace and holds no `.jj`. A snapshot of it still lands a commit on the sandbox branch by writing the copy into the workspace, and the sandbox never gains `.jj` or `.git`.

**Slug:** `copied-is-not-a-workspace`
### EC-004: A duplicate workspace

`prepare` for a name whose workspace already exists refuses and names the path. It does not reuse, move or overwrite it.

**Slug:** `duplicate-workspace`
### EC-005: Conflicted and dirty at once

A conflicted shared-branch revision while the sandbox has unsaved work is the conflicted-tip hold, not the divergence hold: nothing is adopted, no staging is suggested, tools run and snapshots continue on the sandbox branch.

**Slug:** `conflict-while-dirty`
### EC-006: A push races a snapshot

Because the bookmark is the branch, a user's push and a snapshot race on the same ref. The compare-and-swap and bounded retry in FR-009 resolve it: a lost race is abandoned and replanned, and no operation proceeds against a tip the plan did not read.

**Slug:** `push-races-snapshot`
### EC-007: A second stage

A second `stage` for the same sandbox refuses and names the existing workspace path.

**Slug:** `second-stage`
### EC-008: A dirty staging workspace

`finish` refuses while the staging workspace holds uncommitted or unresolved paths and leaves the workspace and the bookmark alone.

**Slug:** `dirty-staging`
### EC-009: A workspace removed outside Litterbox

A record whose workspace directory is gone is `Missing` and repairs by re-adding the workspace at the shared-branch tip; the bookmark and `synced` are not moved.

**Slug:** `workspace-gone`
### EC-010: A bookmark removed outside Litterbox

A sandbox whose bookmark is gone is `NotFound`. The operation fails and mints no bookmark or workspace.

**Slug:** `bookmark-gone`
### EC-011: The default workspace

`sandboxes` never reports `default`, `prune` never removes it, and work a user leaves in it is ignored by every Litterbox operation.

**Slug:** `default-workspace`
### EC-012: A staging workspace outlives its sandbox

Deleting a sandbox removes its staging workspace and its duplicated commits; a staging workspace whose directory is gone is pruned before the next stage, as the Git path prunes a stale worktree (`vcs/git/reconcile.rs:304-312`).

**Slug:** `stale-staging`

