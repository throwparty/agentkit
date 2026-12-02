# Evaluate Rust UI frameworks for a desktop ACP client

**Status:** implemented  **Created:** 2026-11-30  **Author:** Luke Carrier

The consumer is a planned desktop ACP client. It is on the roadmap but not in this repository, so no source, issue or design note for it exists here. The application under evaluation is therefore a slice of that client: conversation list, transcript, composer and a settings screen. This ADR settles which Rust UI framework would draw that client's window.

Five candidates are evaluated by building the same in-memory messaging application in each. The observations below come from the crates.io and GitHub APIs and from each project's documentation, all on 2026-11-30.

Refract `refract` 0.1.11 was released on 2026-11-19 from a repository created on 2026-11-03. It has 6 stars and 208 downloads in 90 days. Its documentation says the native adapter has been exercised on macOS only, and its default `refract-ui` collection currently holds no components.

Rune, at `anomalyco/rune`, has 8,999 stars from a repository created on 2026-10-22. It is not published to crates.io. Adoption means a pinned `dev` revision plus a `[patch.crates-io]` block for winit, sctk-adwaita, parley_engine, wgpu-hal, naga and the accesskit crates. `rune-kit` supplies TextInput, TextArea, Switch, a sidebar, light and dark themes and headless PNG snapshots.

GPUI `gpui` 0.2.2 was released on 2025-10-22 and has 205,096 downloads in 30 days. It is Zed's framework. Zed publishes no widget library, so `gpui-component` 0.12.0, released 2026-11-30, supplies text input, switches and theming.

Xilem `xilem` 0.4.0 was released on 2025-10-29 and describes itself as alpha. It exposes `text_input`, `portal`, `button`, `prose` and `zstack`. It has no switch and no checkbox.

egui `egui` and `eframe` 0.37.0 were released on 2026-10-15 and have 4,728,075 downloads in 30 days. This is the mature baseline, included so the four experimental frameworks are measured against a known floor as well as against each other.

The host is NixOS on a Wayland session named `wayland-1`, with an Intel i915 GPU identified as `8086:7D41` and Mesa Vulkan ICDs including lavapipe. Rust 1.99.1 arrives through direnv. The POCs live beside this ADR, following NFR-009 of `adrs/2026-11-07-devshell-environment`. `Cargo.toml` excludes `adrs`, so they cannot join the workspace build.

Canonical layout, implemented identically by every POC: the conversation view with bubbles on, and the settings screen with both toggles.


![conversation](conversation.svg)


![settings](settings.svg)


```mermaid
flowchart TD
  F["Shared fixture and protocol<br/>FR-001..FR-007"] --> P["One project per framework<br/>poc/&lt;framework&gt;/ (FR-008)"]
  P --> B{"Builds from a clean target dir?"}
  B -->|no| X["Record error, versions tried, time spent<br/>FR-012"]
  B -->|yes| W{"Mapped window on this host's Wayland session?"}
  W -->|no| X
  W -->|yes| S{"Layered script passes twice<br/>AC-003"}
  S -->|no| X
  S -->|yes| M["Measure build time, LOC, crates, binary<br/>FR-011"]
  M --> R["evaluation.md matrix, recommendation, fallback<br/>FR-013"]
  X --> R

```


## Problem

There is no evidence-backed choice of UI framework for a desktop ACP client. The four nominated frameworks are pre-1.0 and three are effectively unreleased, so star counts, release cadence and download figures describe attention rather than whether a window opens on this host or whether a text field accepts Enter. Each candidate fails differently. Refract's native path is unvalidated on Linux and ships no components. Rune needs patched crates at a pinned revision. GPUI leaves every widget to a third party. Xilem is alpha and has no switch. Deciding from documentation trades a cheap experiment for an expensive migration. Deciding from star counts ignores the only question that matters: which framework can draw an ACP client conversation on this machine, and at what cost.

## Goals

- Five applications implement one written protocol, so the same visible behaviour can be compared across frameworks.
- Every application that runs on this host is seen in a window and driven through selection, submission, bubbles and theme rather than checked at compile time.
- Each framework yields the same measurements: clean build time, application lines of code, crate count, release binary size, pinned versions and the workarounds it demanded.
- A framework that cannot reach the bar is recorded as failed with its evidence, not dropped from the comparison.
- The report recommends one framework for the client, names a fallback, and says what evidence would overturn the recommendation.
- The POCs stay beside the ADR and ship nowhere. The agentkit workspace, its devshell and its lint configuration stay unchanged.
- Every claim in the report traces to a command transcript, a file or a screenshot. Every judgement is labelled as one.

## Non-goals

- Building the client is out of scope: no ACP transport, JSON-RPC, session model, authentication or editor integration.
- Persistence of any kind: no database, file store, settings file or conversation history across runs.
- Networking: no accounts, presence, sync, attachments, uploads or remote avatars.
- Rich message rendering: no Markdown, syntax highlighting, images, reactions, threads, edits, deletes or read receipts.
- Accessibility conformance, internationalisation, localisation, or input-method correctness beyond typing ASCII into the composer.
- Web, mobile, Windows or macOS builds. Platform claims from a project are recorded as claims, never as results.
- Render or frame-time benchmarking, profiling, animation quality or high-refresh behaviour beyond time to first window.
- Packaging, installers, code signing, auto-update or distribution.
- Selecting a design system, component kit, icon set or theme token vocabulary for the client.
- A survey of every Rust UI crate. The five candidates are fixed by the brief plus one baseline.


## Functional Requirements

### FR-001: Shared fixture and protocol

Every application carries the same in-memory fixture, fixed by this spec and by `plan.md`, and implemented verbatim in each project. Four conversations in fixed order: Ada Lovelace, Grace Hopper, Alan Turing and Katherine Johnson. Each holds two to six seeded messages with fixed ISO 8601 timestamps between 09:00 and 09:21 and a fixed author rotation. The local participant is named You. No clock, random source or locale-dependent formatting influences the fixture. The seeded text is identical byte for byte in all five applications.

**Slug:** `shared-fixture`

### FR-002: Conversation selection

The sidebar lists all four conversations in fixture order with the participant name and the last message's preview text. Exactly one row is selected and visibly distinct. A click, or Enter on a focused row, selects it and swaps the main pane to that conversation. Selection survives opening and closing settings, and the transcript shown after returning belongs to the still-selected conversation.

**Slug:** `conversation-selection`

### FR-003: Conversation view

The main pane names the selected participant in a header and lists every message of that conversation in order, each with author, time and body. A conversation longer than the window scrolls, the newest message is reachable, and no body is truncated or ellipsised. Switching conversations replaces the whole transcript, leaving no message from the previous conversation visible.

**Slug:** `conversation-view`

### FR-004: New message submission

A composer holds a single-line text field and a Send button. Enter while the field is focused submits, and so does the button. Submitting appends the field's text to the selected conversation as You, stamped one minute after the conversation's last message, clears the field, and leaves every other conversation unchanged. A submission whose text is empty or whitespace only is refused: no message appears and the field keeps its content.

**Slug:** `new-message-submission`

### FR-005: Settings screen

A settings screen is reachable from the main window by a control visible without opening a menu, and closes back to the conversation. While it is open the selected conversation and any unsent composer text are preserved, and closing it restores both. The screen holds exactly two settings: message bubbles and theme mode.

**Slug:** `settings-surface`

### FR-006: Message bubbles toggle

Bubbles default to on. With bubbles on, each message renders as a filled block with a corner radius, aligned right for You and left for everyone else, and its fill differs from the pane background in both themes. With bubbles off, every message renders as a flat full-width row with an author line, no bubble fill and no alignment by author. Both modes show author, time and body for every message. Toggling re-renders the visible transcript at once without changing the selection, the draft or the set of messages.

**Slug:** `message-bubbles`

### FR-007: Theme mode toggle

Theme mode is an explicit light or dark setting, light by default, applied to the entire window on toggle, including the sidebar, header, transcript, composer and the settings screen itself. It does not follow the operating system preference. Both palettes keep message bodies, timestamps and conversation names legible against their backgrounds. Toggling in either direction loses no selection, draft or message.

**Slug:** `theme-mode`

### FR-008: One detached crate per framework

Each application is a crate created with `cargo new` at `adrs/2026-11-30-rust-ui-framework-eval/poc/<framework>/`, carrying its own `Cargo.toml`, `Cargo.lock` and an empty `[workspace]` table. The empty table detaches it from the repository workspace root and from every other POC. No crate, module or source file is shared between POCs. Each is written the way that framework's own documentation would have it written. No file under `crates/`, `nix/` or the workspace `Cargo.toml` changes.

**Slug:** `one-project-per-framework`

### FR-009: Repository devshell as the build environment

Every POC builds and runs inside the repository devshell, entered with `direnv` from the repository root. A graphics package the devshell lacks is added to `nix/flake.nix` as a devshell input, with the package names listed in `poc/README.md` and the addition kept to `buildInputs` or `nativeInputs`. No per-POC shell, overlay or separately installed package is introduced, and the workspace crate set is unchanged. `poc/README.md` gives one command per framework that builds the crate and one that runs it, both executed in the devshell and given verbatim. A framework that needs a newer compiler is recorded under EC-007 before any toolchain change. Builds are measured from a deleted `target` directory, so no framework inherits another's cache.

**Slug:** `provisioned-build-environment`

### FR-010: Real-window verification

Each application is launched on this host's Wayland session and must map a window. The verification script then runs: select each of the four conversations in turn, submit one message in each, toggle bubbles off and back on, toggle theme to dark and back to light, open and close settings. The script runs twice in the same process, and screenshots are captured with the window visible. A framework whose window appears but whose text input, toggling or submission misbehaves is recorded as partial, with the failing step named.

**Slug:** `real-window-verification`

### FR-011: Measurement record

For each framework the run records clean `cargo build --release` wall time, application lines of code excluding `Cargo.lock`, generated bindings and vendored crates, direct and transitive crate counts from `cargo tree`, release binary size, exact versions and git revisions including any `[patch.crates-io]` block, and a list of every workaround applied with the documentation or error that forced it. Numbers are recorded as measured, not estimated. Timings name the machine.

**Slug:** `measurement-record`

### FR-012: Failure is evidence

A framework that cannot build, cannot map a window, or cannot complete the script after a documented attempt is reported as failed or partial, with the exact error, the versions and revisions tried, and the time spent. The remaining applications continue. A failed framework is never replaced by a browser build, a webview, an embedded web renderer or another framework's widgets. It is never quietly omitted from the report.

**Slug:** `failure-is-evidence`

### FR-013: Comparison report

`evaluation.md` beside this spec contains a per-framework narrative covering what was easy, what was missing and what the framework forced; a matrix with one row per framework covering build, window, script completion, lines of code, crates, binary size, workarounds, licence and maintenance signals; a ranked recommendation for the client with a named fallback; and, per candidate, the evidence that would change the ranking. It records, for each framework, whether it could host the conversation list, transcript, composer and settings screen an ACP client needs.

**Slug:** `comparison-report`

### FR-014: No substitution

The candidates are fixed: Refract 0.1.11, Rune at a recorded `dev` revision, GPUI 0.2.2 with `gpui-component` 0.12.0 where a widget library is used, Xilem 0.4.0, and egui with eframe 0.37.0. A widget a framework lacks is hand-built from that framework's own elements and recorded as hand-built. The missing widget is reported in the narrative rather than hidden.

**Slug:** `no-substitution`

### FR-015: Provenance and licence record

The report lists each framework's licence, the licence of every transitive crate that is not permissively licensed, the URL and commit hash of every git dependency, and every vendored or patched crate with its upstream URL and revision. A supply-chain concern found during the run, whether an unpublished dependency, a patched upstream or an unmaintained crate in the tree, is stated as a risk against the framework rather than as a footnote.

**Slug:** `provenance-and-licence`

### FR-016: Platform claims separated from results

Each framework's own claims about supported platforms, stability and intended use are recorded once, attributed, and never presented as measured behaviour. The report distinguishes three states throughout: verified on this host, claimed by the project, and unverified.

**Slug:** `platform-claims`

## Non-functional Requirements

### NFR-001: Deterministic fixture

Two runs of the same application show the same conversations and the same seeded messages. Nothing reads the wall clock, a random source, an environment variable or the locale to build the fixture or its timestamps.

**Slug:** `deterministic-fixture`

### NFR-002: No runtime network

No application contains an HTTP client, TLS stack, telemetry or update check. This is checked by inspecting `cargo tree` for such crates and, where the host permits it, by running the script with networking unavailable.

**Slug:** `no-runtime-network`

### NFR-003: Bounded effort per POC

Each application stays within 400 lines of application source, excluding `Cargo.lock`, generated bindings and vendored crates. A framework that needs more stops there. The report records the feature that remained incomplete and the lines already spent, rather than growing the POC silently.

**Slug:** `bounded-effort`

### NFR-004: Isolation from the repository

No file outside `adrs/2026-11-30-rust-ui-framework-eval/` changes except `nix/flake.nix`, and there only to add devshell inputs FR-009 requires. The agentkit workspace still builds and lints unchanged. After measurement each POC's `target` directory is deleted so the ADR stays small, while `Cargo.lock` and evidence are kept.

**Slug:** `isolation`

### NFR-005: Reproducible runs

The README command reproduces a build on this host, and every version, revision and environment variable the build depends on is pinned or written down. A reader with the same host can rebuild and re-run without asking what was meant.

**Slug:** `reproducible-runs`

### NFR-006: Evidence quality

Every number in the report cites the command or file that produced it. Build timings state how many jobs ran and what cache state the build started from. Subjective statements carry an explicit label. Estimates are never presented as measurements.

**Slug:** `evidence-quality`

### NFR-007: Honest screenshots

Screenshots show the running application, never a mockup, a design file or a browser page standing in for a native window. A partially working feature is illustrated with its failure visible.

**Slug:** `honest-screenshots`

### NFR-008: Observations are not requirements

Input-method behaviour, accessibility-tree presence, startup latency, font rendering and window decoration are recorded as observations per framework. None decides the outcome on its own, and none is presented as a requirement the client must meet.

**Slug:** `observations`

### NFR-009: Supply-chain caution

Git dependencies use their canonical remote and a fixed revision, never a branch. Refract and Rune are both 2026 projects with few or no published consumers, and the report treats that as risk unless the run provides contrary evidence.

**Slug:** `supply-chain-caution`

## Acceptance Criteria

### AC-001: Five projects build

`cargo build --release` exits 0 from a deleted `target` directory in all five POC directories, with the transcript recorded, or the failure is recorded under FR-012 and the row is marked failed.

**Slug:** `five-projects-build`

### AC-002: Five windows appear

Each application maps a window on this host's Wayland session and yields a screenshot showing the sidebar with four named conversations, a header and a transcript.

**Slug:** `five-windows`

### AC-003: The script passes twice

For each running application, the verification script completes twice without a crash: four conversation selections, four submissions, bubbles off and on, theme dark and light, settings opened and closed. The second pass starts from the transcript the first pass left.

**Slug:** `script-passes-twice`

### AC-004: Bubbles toggle is visible

A light-theme screenshot pair per application shows filled aligned blocks with bubbles on and flat full-width rows with bubbles off, with the same messages, authors and times in both and the complete transcript still visible.

**Slug:** `bubbles-visible`

### AC-005: Theme toggle is visible

A bubbles-on screenshot pair per application shows light and dark with every region recoloured, including the sidebar, header, transcript, composer and settings screen, and body text and timestamps readable in both.

**Slug:** `theme-visible`

### AC-006: Submission is correct

After one submission the transcript ends with the new message from You, the composer is empty, the other three conversations hold the same message counts as before, and a whitespace-only submission changes nothing.

**Slug:** `submission-correct`

### AC-007: Measurements are complete

The matrix has five rows, and every column carries a measured value or an explicit failure. No cell is blank, estimated or copied from another framework.

**Slug:** `measurements-complete`

### AC-008: The report decides

`evaluation.md` names one recommended framework, one fallback, the conditions that would reverse the recommendation, and the concrete gap, whether widget, platform or maintenance, that most threatens the recommendation.

**Slug:** `report-decides`

### AC-009: The repository is otherwise untouched

`git status --porcelain` lists only paths under `adrs/2026-11-30-rust-ui-framework-eval/` and `nix/flake.nix`. The `nix/flake.nix` diff contains additions of devshell inputs and nothing else. The workspace `cargo check` and `arch-lint` results are unchanged.

**Slug:** `repository-untouched`

### AC-010: Nothing phones home

`cargo tree` for each application contains no HTTP or TLS client, and where networking can be removed the script completes with it removed.

**Slug:** `nothing-phones-home`

## Edge Cases

### EC-001: A framework needs a git dependency

Rune is adopted as its README prescribes: a pinned `dev` revision plus a `[patch.crates-io]` block naming winit, sctk-adwaita, parley_engine, wgpu-hal, naga and the accesskit crates at that same revision. The block is recorded verbatim. If the chosen revision fails to build, the preceding revision is tried once and both attempts are recorded with their errors.

**Slug:** `git-dependency`
### EC-002: A framework has no switch widget

Xilem 0.4.0 exports no switch or checkbox, and GPUI's own crate exports no widgets at all. The toggle is built from the framework's remaining elements, whether two buttons, a styled label or a `gpui-component` Switch, and the report records which. FR-005 is met without pretending the widget existed.

**Slug:** `no-switch-widget`
### EC-003: A framework has no text field

Refract's default `refract-ui` collection contains no components, so the composer is built from its `field` element or a hand-rolled editable view. If Enter cannot be bound to submission, the composer records a Send-only path and FR-004 is marked partial.

**Slug:** `no-text-field`
### EC-004: No native Linux path

Refract's documentation says its native adapter has only been exercised on macOS. It is attempted natively. If no window appears, the error is recorded and the framework is marked failed for this host. A browser build is supplementary evidence and never substitutes for the window.

**Slug:** `no-native-linux`
### EC-005: No hardware Vulkan

A framework that fails with the default Vulkan driver is retried with lavapipe forced through `VK_DRIVER_FILES=/run/opengl-driver/share/vulkan/icd.d/lvp_icd.x86_64.json`. The variable is recorded. A framework that only works this way is described as needing software rendering.

**Slug:** `no-hardware-vulkan`
### EC-006: Wayland will not carry the window

If window mapping or keyboard input fails under Wayland, the run is repeated with `DISPLAY=:1` under XWayland. The session that worked is recorded. Needing XWayland is a note rather than a failure, and needing a session the host lacks is a failure.

**Slug:** `wayland-fallback`
### EC-007: The build needs a newer compiler

The repository pins Rust 1.99.1 through Nix. A crate that requires newer is recorded with its requirement first. If the bump is unavoidable, the toolchain input in `nix/flake.nix` is raised, the new version is recorded against every crate measured, and the workspace `cargo check` and `arch-lint` must still pass; the five crates are never measured across two toolchains without saying so.

**Slug:** `newer-compiler`
### EC-008: Enter cannot submit

A framework that cannot map Enter in its text field to submission is driven through the Send button only. FR-004 is marked partial, the limitation is reported against the framework, and the rest of the script still runs.

**Slug:** `enter-cannot-submit`
### EC-009: Theme cannot change at runtime

A framework that cannot restyle live rebuilds the view or window on toggle. The approach is recorded, along with anything the rebuild loses: selection, draft or scroll. FR-007 is marked partial if state is lost.

**Slug:** `theme-runtime`
### EC-010: The application crashes under the script

A crash fails AC-003. The backtrace, the step that triggered it and the elapsed time are recorded. The application is restarted once to confirm the crash is reproducible, and the framework's row carries the failure.

**Slug:** `crash-under-script`
### EC-011: No screenshot tool

Capture through the desktop portal, or through grim when it is already installed. If neither is available, the observation is recorded as manual and eyewitness evidence, and AC-002 is marked weaker rather than passed.

**Slug:** `no-screenshot-tool`
### EC-012: A POC exceeds its line budget

At 400 lines the POC stops. The report records which requirement is incomplete, what the remaining work was, and whether the framework's own examples suggest it was possible at all. The budget is not raised to make the feature pass.

**Slug:** `line-budget`
### EC-013: The POC joins the workspace

Each project carries its own `[workspace]` table, and `cargo metadata` in each directory is checked to confirm it resolves alone. A POC that inherits the agentkit workspace is corrected before measurement, because its build time and crate count would otherwise include the whole repository.

**Slug:** `workspace-leak`

