# Agent-side conflict resolution

**Status:** implemented  **Created:** 2026-11-23  **Author:** Luke Carrier

A conflicted tree is not buildable. Litterbox holds the branch advance when the shared branch moves and hands the divergence to the user; the user resolves it in a host staging workspace (`adrs/2026-11-22-adopt-rewritten-branches`). An agent that must resolve a conflict itself has nowhere to do it: the main workspace is the only tree it has, and making that tree conflicted stops the edit, build, test loop it depends on.

The map `maps/2026-11-18-litterbox-vcs-history-sync` left this open as T-023, with T-024 testing which jj workflow agents understand. Both answered. The brief is `maps/2026-11-18-litterbox-vcs-history-sync/brief-agent-side-conflict-resolution.md`; the evidence is `evidence/T-023/` and `evidence/T-024.md` in the same map.

The two implemented ADRs exclude this work by name. `adrs/2026-11-22-adopt-rewritten-branches` lists conflict mechanics in the sandbox as a non-goal. `adrs/2026-11-22-litterbox-jj-support` lists agent-side conflict resolution as a non-goal. No other ADR covers the topic.

The probes behind this spec established the following. Git round-trips a tree of files with no metadata: `merge-tree --write-tree --merge-base` writes a marker tree, a directory with no `.git` can be edited by anything that edits files, and the host can commit the result with both tips as parents. `jj new <theirs> <ours>` gives a conflicted commit that is both the working copy and the sandbox branch. A conflicted tip taints its descendants, and `jj new <tip>` then `jj squash --use-destination-message` rewrites the commit that introduced the conflict clean. `jj resolve --list` exits 2 when the revision is clean and 1 on error. Resolving changes the commit id, so a stored id goes stale. Rebuilding the merge from its two parents reproduces the conflict and needs no saved state; `jj op restore` is repository-wide and would rewind every other sandbox in the shared clone.

Two runs of an agent against an identical conflicted fixture produced trees that passed every check Litterbox can run (the conflict query, a marker scan, bookmark consistency, ancestry) while one had deleted a whole side and the other had conflict-header text as file content. Only a diff against each side caught either. Character-level editing of markers failed twice. A three-way merge of the three versions resolved correctly.

Three decisions shape the design. Litterbox performs every host write on the resolution path and the agent writes no ref. `read` serves the three sides of a conflicted path. The check for resolution reports a per-side diff and refuses only what the VCS refuses.


```mermaid
stateDiagram-v2
    direction LR

    state "clean" as clean
    state "conflicted" as conflicted

    [*] --> clean: create or repair\nmaterialise the base or branch tip

    clean --> clean: snapshot\n(tree already equals the branch)
    clean --> clean: adopt history
    clean --> clean: adopt content\n(materialise the branch tip)
    clean --> conflicted: begin resolution\n(materialise the merge, or jj new theirs ours)
    clean --> conflicted: begin at an introducing commit\n(jj new the conflicted tip)

    conflicted --> conflicted: write, patch, bash\n(edits not yet in the VCS)
    conflicted --> conflicted: snapshot, VCS still reports conflicts
    conflicted --> clean: snapshot, VCS reports no conflicts
    conflicted --> clean: abandon\n(materialise the previous tree)

    clean --> [*]: delete

    note right of clean
        The shared branch may have moved. That is
        a branch state, not a tree state: the tree
        is clean and the branch advance is held.
    end note

    note right of conflicted
        The only sign of resolution is what the VCS
        reports for the revision /src holds. There
        is no separate mode flag.
    end note

```


## Problem

An agent cannot resolve a conflict in the sandbox because the only tree it has is the one it builds in, a conflicted working copy cannot build, and the sandbox holds no VCS metadata or tools with which to write the result.

## Goals

- An agent resolves a divergence and a conflicted shared-branch tip without leaving the sandbox.
- The main workspace stays buildable outside resolution.
- The agent sees which paths conflict, how much, and what each side changed.
- The agent's resolution reaches the branch without the agent touching host state.
- A wrong resolution can be abandoned and redone.
- A resolution that loses a side is visible before it is committed.

## Non-goals

- A second sandbox, a second tree, or an extra mount for resolution.
- Giving the sandbox VCS metadata or VCS binaries.
- History inspection by the agent, and a VCS MCP server.
- Blocking a commit on a semantic judgement of the resolution.
- Native conflicts in the main workspace outside resolution.
- Undo, history retention, and the lifecycle delta.
- Rewriting a commit the user owns. A shared-branch tip that already carries a conflict is reported and left alone; Litterbox resolves only the merge it creates.


## Functional Requirements

### FR-001: The resolution context

Beginning resolution materialises the conflicted revision into `/src` in place of the sandbox branch tree. For Git and for jj under `Copied`, Litterbox first persists the complete resolution with phase `publishing`, then uploads the recorded conflict revision, then changes the phase to `resolving`. For jj under `Bound` it creates a merge commit with `jj new` and the shared and sandbox revisions as parents. No second tree, second sandbox, or extra mount is created. Paths the snapshot filter ignores stay in place. A begin that finds no conflict abandons the backend merge without uploading or rewriting a copied workspace.

**Slug:** `resolution-context`

### FR-002: Beginning is a tool

`sandbox-reconcile` gains an action. `begin` fails when the shared branch tip already carries a conflict, because that commit belongs to the user and Litterbox resolves only the merge it creates. Otherwise it snapshots the workspace, materialises the merge, and reports the revision it started from. When a `publishing` record is already present, `begin` retries the recorded conflict upload and phase update without snapshotting or recreating the merge. This retry also runs when the previous upload landed before its error was reported. It fails when a `resolving` resolution is already open for the sandbox and names the revision of the open one. Publication and phase-update failures retain the `publishing` record and name retrying `begin` or abandoning as the remedies.

**Slug:** `begin-resolution`

### FR-003: The conflict report

`sandbox-status` reports each conflicted path with the number of conflict regions and the number of sides. It reports no region text. jj answers from `jj resolve --list` for the sides plus a count of conflict regions in the materialised tree. Git answers from a count over the tree a snapshot would commit.

**Slug:** `conflict-report`

### FR-004: The three sides

`read` accepts an optional side for a path under resolution: `base`, `ours` or `theirs`. The backend answers from the recorded conflict revision. A side the revision does not carry fails with an error naming the absent side, while an empty file returns empty content. This gives the agent the three versions a three-way merge needs without a second tree. When an open legacy record lacks `conflict` or `theirs`, the read refuses instead of substituting the live working-copy tip; FR-015 names the recovery.

**Slug:** `conflict-sides`

### FR-005: State on every mutation

Every MCP tool that mutates a sandbox appends the workspace block. While a resolution is open the block gains a `resolution` object naming the revision the conflict came from, the conflicted paths and their counts, and the next step. The block is derived from the operation's post-plan state and writes nothing.

**Slug:** `state-reporting`

### FR-006: Finishing

`sandbox-reconcile` with `finish` asks the backend whether the working copy still reports conflicts. When it does, the call fails and names the paths. After validating that the record contains both `conflict` and `theirs`, and after finding the working copy clean, Litterbox persists phase `finishing` and that exact resolved revision before any ref write. For a divergence, on either backend, it advances the shared branch to the recorded revision with a compare-and-swap against the tip the plan read, ensures the sandbox tip names that revision, sets `synced` to it, and clears the resolution record. The revision descends from both tips, so no second commit is minted. The agent writes no ref. A retry reads the `finishing` record and uses its resolved revision even if the mutable working copy has moved. It skips advance only when the shared tip already equals the resolved revision, and always performs the remaining idempotent steps. A post-write failure names retrying `finish`; a genuine compare-and-swap race names `abandon` followed by a fresh `begin`. `finish` refuses a `publishing` record and directs the caller to retry `begin` or use a recovery exit.

**Slug:** `finish-resolution`

### FR-007: The per-side report

Before the write, `finish` reports how the resolved tree differs from each side: the paths the sandbox side held and the resolution dropped, and the paths the shared branch held and the resolution dropped. The report does not block the write. It exists because a resolution can remove every marker and still lose a side.

**Slug:** `resolution-report`

### FR-008: Abandoning

`sandbox-reconcile` with `abandon` rebuilds the merge from its recorded parents and materialises it again, or restores the sandbox branch tree when no merge was needed. It runs no repository-wide operation and no operation log restore. It refuses a legacy record that lacks `conflict` or `theirs` before resetting the working copy or writing a ref. Its remedy is explicit restore with both discard flags followed by a fresh `begin`, not an abandon-and-rebegin loop.

**Slug:** `abandon-resolution`

### FR-009: The Git conflict check

`GitVcs` answers `conflicts` by scanning the tree a snapshot would commit for lines that begin with one of the three conflict markers. A tree carrying markers is conflicted and a clean tree is not. An absent revision is an error.

**Slug:** `git-conflict-scan`

### FR-010: jj under Bound

Under `Bound` the resolution revision is created with `jj new` and never by editing an existing revision, because the working-copy revision is the sandbox branch. Snapshots during resolution commit to that revision and do not move the shared branch.

**Slug:** `bound-resolution`

### FR-011: Tracking the introducing revision

While the agent edits, resolution tracks the revision it began from by position, through the ref it came from or the parent chain. It does not keep using the original conflict commit id, because resolving rewrites that revision and the old id keeps reporting a conflict. Once the working copy is clean, `finish` stores the new resolved commit id in the `finishing` record so every retry uses the same clean revision.

**Slug:** `introducing-commit`

### FR-012: No host writes from MCP

`sandbox-reconcile` stops staging a host worktree. Host staging stays with the operator `reconcile` command. The agent writes only inside the sandbox, and every host write on the resolution path is Litterbox's own.

**Slug:** `no-host-writes`

### FR-013: Snapshots during resolution

Tools that change `/src` still snapshot during the `resolving` phase. The snapshot commits to the revision under resolution rather than to the shared branch, so the agent's edits are the resolution. Ordinary exec and snapshot operations refuse the `publishing` phase so they cannot observe or commit a partially published workspace. Abandon, guarded delete, and explicit restore remain recovery exits.

**Slug:** `snapshot-during-resolution`

### FR-014: The open resolution

An open resolution is recorded on the sandbox with its phase, the `synced` revision it began from, the sandbox branch tip it replaced, the conflict revision, and the shared tip used for the final compare-and-swap. The phase is `publishing` until copied-workspace publication succeeds, `resolving` while the agent edits, and `finishing` while the final refs and record are updated. The `finishing` record also stores the clean resolved revision before advance. A legacy record with no phase reads as `resolving` without rewriting the record. The record survives a restart, is cleared by `finish` and `abandon`, and is removed when the sandbox is deleted. While the phase is `resolving`, the revision under resolution is read from the working copy on every operation and is never stored, because resolving rewrites it; the recorded sandbox tip is a parent of that revision and resolving never rewrites it.

**Slug:** `open-resolution`

### FR-015: Legacy records without compare-and-swap facts

Loading a record that predates `conflict` or `theirs` leaves the file unchanged and does not invent a migration. An absent phase still reads as `resolving`. `finish`, `abandon`, and conflict-side reads refuse such a record before any write rather than using a live shared tip or saved sandbox tip. The error names the missing fields and directs the caller to run `litterbox restore <name> <step> --discard-resolution --discard-work`, then begin again. Explicit restore does not require those facts: it replaces the refs, clears the legacy resolution, and permits a fresh begin that records complete CAS facts. Empty side fields and genuinely empty side content are distinct; the former is an incomplete record and the latter is valid content.

**Slug:** `legacy-resolution-cas-facts`

## Non-functional Requirements

### NFR-001: No new dependency

`git2` stays inside `vcs::git` and `vcs::git_common`. `arch-lint check` and `hack/arch-lint-negative.sh` pass unchanged, and `vcs::jj` still names no Git module.

**Slug:** `no-new-dependency`

### NFR-002: Local and lazy

The resolution path uses no network and no watcher. Conflict state is read when an operation plans, not on a timer.

**Slug:** `local-and-lazy`

### NFR-003: Bounded reports

The conflict report is bounded by the number of conflicted paths. It never carries file content, and the per-side report carries paths, not diffs.

**Slug:** `bounded-reports`

### NFR-004: No lost writes

The final branch move is a compare-and-swap against the recorded shared tip. A `finishing` record makes advance, sandbox-tip and synced updates, and record clearing resumable without advancing the branch twice. A failure after any write says to retry `finish`. A genuine compare-and-swap race leaves the record intact and names `abandon` before a fresh `begin`; it never recommends a second `begin` while the old resolution is still open. No finish path substitutes a live shared tip for a missing recorded `theirs`, because doing so would make the compare-and-swap succeed against a revision the resolution never saw.

**Slug:** `no-lost-writes`

### NFR-005: The gates

`cargo test -p agentkit-litterbox`, `cargo clippy -p agentkit-litterbox --all-targets -- -D warnings`, `arch-lint check` and `bash hack/arch-lint-negative.sh` pass.

**Slug:** `gates`

## Acceptance Criteria

### AC-001: A Git divergence resolved in the sandbox

Rewrite the branch so it diverges from a dirty sandbox. Call `sandbox-reconcile` with `begin`. `/src` carries markers, `sandbox-status` lists the path with its counts, and `read` returns the three sides. Resolve and call `finish`. The branch holds a merge commit whose parents are the old tips, the tree has no markers, and the next operation adopts.

**Slug:** `git-divergence-resolved`

### AC-002: A jj divergence resolved in the sandbox

The same sequence on a jj sandbox. The resolution revision is the working copy, `finish` moves the bookmark, `conflicts()` is empty, and the sandbox's own commit survives.

**Slug:** `jj-divergence-resolved`

### AC-003: A broken shared-branch tip is reported, not resolved

Point the shared bookmark at a commit that already carries a conflict. `begin` fails, the message says Litterbox resolves only the merge it creates and names the fix to make in the checkout, no resolution record is written, and the sandbox keeps holding at `synced`. Fix the tip in the checkout and push it; the next operation adopts the clean tip.

**Slug:** `tip-reported`

### AC-004: A lost side is reported

Produce a resolution that keeps only one side and call `finish`. The conflict query reports no conflicts, the write proceeds, and the per-side report names the paths that differ from the other side.

**Slug:** `lost-side-reported`

### AC-005: Abandon restores

Begin resolution, edit `/src`, then abandon. `/src` holds the sandbox branch tree again, no conflict is open, and the shared branch has not moved.

**Slug:** `abandon-restores`

### AC-006: The main workspace builds outside resolution

Across every case, a command in the sandbox succeeds whenever no resolution is open and the conflict report is empty.

**Slug:** `main-workspace-buildable`

### AC-007: MCP writes nothing on the host

Call every MCP tool involved in resolution and confirm no file, ref or directory outside the sandbox and Litterbox's own data directory changed. In particular, no staging worktree is created.

**Slug:** `mcp-host-isolation`

### AC-008: The gates pass

`cargo test -p agentkit-litterbox`, `cargo clippy`, `arch-lint check` and `hack/arch-lint-negative.sh` pass.

**Slug:** `gates-pass`

### AC-009: Finish resumes after every write

Inject a failure before and after advance, sandbox-tip update, synced update, and record clearing. Reload the resolution record and reconstruct the resolver before each retry. Every case converges with the shared branch, sandbox branch, and `synced` at the recorded resolved revision and no open record. Advance lands at most once, including when an error arrives after the ref moved and when the mutable working copy points somewhere else on retry.

**Slug:** `finish-resumable`

### AC-010: A legacy resolution has a safe escape

Load a record whose `conflict` and `theirs` fields are absent. Loading does not rewrite it. `finish`, `abandon`, and each conflict-side read refuse before any ref or record write and name explicit restore with both discard flags. An empty side file still reads as empty content when the record is complete. Restore with `--discard-resolution --discard-work` clears the legacy record, and a fresh `begin` then writes a complete record. No refusal recommends abandoning the same record that abandon just refused.

**Slug:** `legacy-resolution-restore-escape`

## Edge Cases

### EC-001: Beginning with no conflict

Calling `begin` when the sandbox branch and the shared branch agree, or when they disagree without a merge conflict, fails and reports the state instead of materialising a tree. The backend merge is abandoned, and a copied workspace is not uploaded or rewritten.

**Slug:** `begin-without-conflict`
### EC-002: The branch moves during resolution

A `finish` compare-and-swap against a branch tip the plan did not read fails without writing the resolution and names `abandon` followed by a fresh `begin`. The resolution in `/src` survives. A failure after a ref write instead leaves a `finishing` record for retry; the retry uses the recorded resolved revision and completes only the steps still needed.

**Slug:** `branch-moves-during-resolution`
### EC-003: The agent stops mid-resolution

A resolution left open across operations keeps reporting conflicted. During `resolving`, snapshots continue on the revision under resolution, and the shared branch stays where it was. During `publishing`, ordinary exec and snapshot operations refuse until `begin` retries publication or a recovery exit clears the record.

**Slug:** `stalled-resolution`
### EC-004: Deleting during resolution

Deleting a sandbox with an open resolution removes the branch and the workspace. No host directory is left behind and no resolution state outlives the sandbox.

**Slug:** `delete-during-resolution`
### EC-005: Git has no index in the source tree

The source tree holds files only. The per-side report and the conflict check read the tree, never an index, and `finish` builds an index on the host from the resolved files.

**Slug:** `git-no-index`
### EC-006: A copied jj sandbox

Under `Copied` the sandbox holds no `.jj`. Resolution writes the conflicted tree into the sandbox and `finish` reads it back, and the sandbox gains no metadata.

**Slug:** `copied-resolution`
### EC-007: A stale revision id

An operation that held the original conflict commit id from before a resolution resolves the current working revision by ref or parent chain. It must not report the stale conflict revision as the current resolution. The clean revision stored by `finishing` is the exception: it is captured after resolution and remains the retry target.

**Slug:** `stale-revision`
### EC-008: A conflict with no base

An add on both sides has no base. `read` reports the base as absent for that path, and the per-side report treats it as an addition rather than a change.

**Slug:** `no-base-side`
### EC-009: A second begin

A second `begin` for a sandbox with a `resolving` resolution fails and names the revision of the open one. It does not overwrite the working copy. A `publishing` record instead makes `begin` retry only the recorded publication and phase update.

**Slug:** `second-begin`

### EC-010: A legacy record lacks durable sides

A record with no `conflict` or `theirs` remains readable and unchanged on disk, but finish, abandon, and side reads refuse its unsafe fallbacks. Explicit restore with both discard flags is the escape. It clears the old resolution without consulting the missing fields, after which a fresh begin records the current conflict and shared tips.

**Slug:** `legacy-missing-sides`

