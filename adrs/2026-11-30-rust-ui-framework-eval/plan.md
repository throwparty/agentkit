# Evaluate Rust UI frameworks for a desktop ACP client

## Approach

Build the shared scripts on egui, then take the frameworks in descending order of how likely they are to work: egui, gpui, xilem, rune, refract last. Each application is a new crate, created with `cargo new` under `poc/<framework>/` and given an empty `[workspace]` table so it is detached from the repository workspace root and from every other POC. Nothing is written against a framework before a probe answers three questions on this host: does a window map, does a text field accept typed characters and submit on Enter, and can the theme change at runtime without losing state. A framework that fails the probe is recorded as failed under FR-012 and gets no further work. The probe transcript is its evidence.

This plan is also the protocol. It fixes the fixture, the six behaviours and the verification script, and those are frozen before the second application starts, so five applications cannot drift into five different applications. Each project's README points at this plan rather than restating it. The protocol is not a wire format: no application talks to another, and nothing here describes ACP traffic.

Every crate is built and run in the repository devshell, entered with `direnv` at the root. A graphics package the devshell lacks is added to `nix/flake.nix` as a devshell input and named in the README, so one shell serves all five crates. Measurements use `CARGO_INCREMENTAL=0`, `sccache` disabled, a deleted `target` directory and that one toolchain, because a cached or wrapped build makes the build-time column meaningless.

No spec requirement is marked assumption, but six claims the plan rests on are unverified and are settled by the probe rather than by argument: that `gpui` 0.2.2 builds outside Zed's workspace on Linux; that `gpui-component` 0.12.0 resolves against `gpui` 0.2.2; that a framework launched from the devshell reaches the compositor, given that `pkg-config --modversion wayland-client` failed there on 2026-11-30 and Wayland is loaded at runtime; that Rune's `dev` revision builds with its `[patch.crates-io]` block; that Xilem 0.4.0's `text_input` reports Enter and that its styling can change at runtime; that Refract 0.1.11 opens a native window on Linux. A seventh, that 400 lines is enough per application, is settled by the first application and reported as measured.

The probe is not a spike. It renders one window with a field, a button and a toggle, uses each framework's own quickstart, and is deleted afterwards or kept as `poc/<framework>/probe` when the framework has no better starting point. If a probe passes, the application follows its framework's idiomatic shape, because the protocol fixes behaviour and never structure. Where a framework lacks a widget the application needs, the widget is hand-built from that framework's elements and recorded as hand-built under FR-014, never borrowed from another crate's toolkit except `gpui-component`, which FR-014 names.

## Architecture

Five detached crates beside this ADR, sharing no code, plus two scripts and one report. Each is created with `cargo new` at `poc/<framework>/` and carries an empty `[workspace]` table, its own `Cargo.lock`, `evidence/` for screenshots and transcripts, and a line in the shared README. No crate depends on another, and none belongs to the repository workspace: `Cargo.toml` excludes `adrs` at the root, and the empty `[workspace]` table keeps that true even if a crate is copied out of the ADR. `poc/measure.sh` runs one crate and appends a row to `poc/measurements.tsv`: clean release build seconds, application lines of code, direct and transitive crate counts, binary size, and the pinned versions it read from `Cargo.lock`.

The protocol lives in this plan and has three parts. The fixture is four conversations in fixed order, Ada Lovelace, Grace Hopper, Alan Turing and Katherine Johnson. Each holds two to six seeded messages, with fixed ISO 8601 timestamps between 09:00 and 09:21 and a fixed author rotation. The local participant is You. No clock, random source or locale feeds the fixture. The behaviours are the six of FR-002 to FR-007, in the order the script drives them. The script selects each conversation in turn, submits one message in each, toggles bubbles off and on, toggles theme to dark and back to light, and opens and closes settings, twice. Any change to the fixture or the script applies to all five applications or to none.

Every build and run starts in the repository devshell. The graphics inputs it lacks, wayland, libxkbcommon, vulkan-loader and mesa among them, are added to `nix/flake.nix` under FR-009 and listed in the README, so every crate and every developer get the same shell. Runtime libraries still arrive from the host: Mesa supplies the Vulkan ICDs and the compositor supplies the Wayland socket. Each crate's `target` directory is deleted after its measurement row is written, so the ADR holds source, lockfile and evidence rather than gigabytes of build output.


```mermaid
flowchart LR
  PROTO["Fixture, behaviours and script<br/>held in plan.md"]
  PROBE["poc/probe<br/>window, text field, Enter, theme toggle"]

  PROTO --> EGUI["poc/egui<br/>detached crate, baseline"]
  PROTO --> GPUI["poc/gpui<br/>detached crate, gpui + gpui-component"]
  PROTO --> XILEM["poc/xilem<br/>detached crate"]
  PROTO --> RUNE["poc/rune<br/>detached crate, pinned dev rev + patches"]
  PROTO --> REFRACT["poc/refract<br/>detached crate"]

  PROBE --> EGUI
  PROBE --> GPUI
  PROBE --> XILEM
  PROBE --> RUNE
  PROBE --> REFRACT

  EGUI --> MEASURE["poc/measure.sh<br/>build time, LOC, crates, binary"]
  GPUI --> MEASURE
  XILEM --> MEASURE
  RUNE --> MEASURE
  REFRACT --> MEASURE

  EGUI --> EVIDENCE["poc/&lt;framework&gt;/evidence<br/>screenshots, transcripts"]
  GPUI --> EVIDENCE
  XILEM --> EVIDENCE
  RUNE --> EVIDENCE
  REFRACT --> EVIDENCE

  MEASURE --> REPORT["evaluation.md<br/>matrix, narrative, recommendation"]
  EVIDENCE --> REPORT

  SHELL["repository devshell<br/>direnv at the root, graphics inputs added"] --> MEASURE
  SHELL --> EVIDENCE

```

The report is one document, `evaluation.md`, written last and only from artefacts on disk: measurements from `poc/measurements.tsv`, screenshots from each `evidence/` directory, and prose judgement labelled as judgement. Its matrix has a row per framework and a column per measurement, and failures stay failures rather than blank cells.

## Technologies

| Technology | Role |
|------------|------|
| Rust 1.99.1 | One toolchain for all five crates, from the repository devshell. A framework that needs newer is recorded, not accommodated. |
| Cargo | `cargo new` per crate, a lockfile per crate, and the measurement metadata. Each crate resolves alone. |
| Nix devshell inputs | wayland, wayland-protocols, libxkbcommon, vulkan-loader, mesa, pkg-config and grim, added to `nix/flake.nix` where the shell lacks them. One shell for all five crates. |
| egui 0.37.0 with eframe 0.37.0 | The baseline. Proves the scripts, the window, the screenshot path and the measurement commands before an experimental framework is touched. |
| gpui 0.2.2 | Zed's framework, published to crates.io. No widget library ships with it. |
| gpui-component 0.12.0 | Third-party widgets for gpui: text input, switch and theme. The only toolkit crate FR-014 allows besides a framework's own. |
| xilem 0.4.0 | Linebender's reactive layer over Masonry. Alpha, with `text_input`, `portal`, `button` and `prose`. |
| Rune at a pinned dev revision | Unpublished framework with a `[patch.crates-io]` block for winit, sctk-adwaita, parley_engine, wgpu-hal, naga and the accesskit crates. `rune-kit` supplies the components and themes. |
| Refract 0.1.11 | The framework whose native adapter its own documentation says has only been exercised on macOS, and whose default component collection is empty. |
| cargo tree, cargo metadata, stat | The measurement instruments: crate counts, workspace detachment, binary size. |
| grim and the desktop portal | Screenshot capture under Wayland, used ad hoc when the portal tool is absent. |

## Components

### nix/flake.nix devshell inputs

The one change outside the ADR directory.

Add wayland, wayland-protocols, libxkbcommon, vulkan-loader, mesa, pkg-config and grim to the devshell's `buildInputs` or `nativeBuildInputs`, and nothing else: no new shell, no per-crate overlay, no changed workspace crate set. `pkg-config --modversion wayland-client` is the check that the inputs landed, since it failed in the devshell on 2026-11-30. The additions are listed in `poc/README.md` and in the flake diff quoted by the report. FR-009 and NFR-004.


### poc/run.sh

Launch and evidence capture.

Starts a crate from the repository devshell on the Wayland session, waits for a mapped window, captures a screenshot into `poc/<framework>/evidence/`, and leaves the process running so the script can be driven. Retries under `DISPLAY=:1` per EC-006 and with lavapipe per EC-005, recording which combination worked. FR-010.


### poc/measure.sh

One row per framework, from commands rather than estimates.

Deletes the crate's `target`, runs `cargo build --release` with `CARGO_INCREMENTAL=0` and `RUSTC_WRAPPER` unset, times it, counts application lines excluding `Cargo.lock` and generated files, reads direct and transitive crate counts from `cargo tree`, records binary size with `stat`, copies the versions and any patch block out of `Cargo.lock` and `Cargo.toml`, and appends the row to `poc/measurements.tsv`. FR-011.


### poc/probe

The gate before any app.

One crate per framework from its own quickstart: a window, an editable text field, a button, a toggle. Records whether the window maps, whether typing and Enter work, and whether a runtime theme change is possible. Result goes to `poc/<framework>/evidence/probe.txt`. A failure here is the framework's result under FR-012.


### poc/egui

The baseline application.

`cargo new` at `poc/egui` with an empty `[workspace]` table and `eframe` 0.37.0: `SidePanel` for conversations, `CentralPanel` for transcript, `TextEdit` for the composer, `Visuals::light` and `Visuals::dark` for theme, a checkbox for bubbles. Written first so the scripts and screenshot path are debugged against a framework expected to work. FR-002 to FR-008.


### poc/gpui

GPUI application.

`gpui` 0.2.2 with `gpui-component` 0.12.0 for text input, switch and theme. Transcript as a scrollable column, bubbles as rounded containers with padding and differing fills, theme switched through the component theme rather than by rebuilding entities. FR-002 to FR-008.


### poc/xilem

Xilem application.

`xilem` 0.4.0: `flex` for the two panes, `portal` for the scrolling transcript, `text_input` for the composer, `button` for Send and for the two toggles because no switch exists. Theme by choosing the colour values passed to the view on each rebuild. FR-002 to FR-008, EC-002.


### poc/rune

Rune application.

A pinned `dev` revision with the README's `[patch.crates-io]` block copied verbatim into `Cargo.toml`, plus `rune-kit` for TextInput, Switch, the sidebar and the light and dark kits. Its headless `--snap` gives a supplementary PNG even if the compositor path fails. FR-002 to FR-008, EC-001.


### poc/refract

Refract application.

`refract` 0.1.11 and `refract-native` for the desktop adapter, with the composer built from its `field` element because the default component collection is empty. The CLI, installed with `cargo install refract --features cli`, scaffolds the crate and runs `refract dev --platform desktop`. Expected to fail on this host and recorded either way. FR-002 to FR-008, EC-003 and EC-004.


### evaluation.md

The decision document.

Per-framework narrative: what was easy, what was missing, what the framework forced. Matrix: build seconds, lines of code, crates, binary size, window, script, workarounds, licence, and maintenance signals from the 2026-11-30 data in the spec's context. Ranked recommendation, fallback, the evidence that would overturn it, and a per-candidate statement of what an ACP client would still need that the POC did not exercise. FR-013 to FR-016.


### poc/README.md

How to rebuild everything.

One build command and one run command per crate, the versions each pins, and a pointer to this plan for the fixture, the behaviours and the script. Written as the commands were actually run, not tidied afterwards. NFR-005.


## Data Flow

Once: the fixture and script in this plan are fixed; the probe is built per framework and its verdict recorded; the commands that build, launch, screenshot and measure are settled on egui. Then per framework, independently: build from a clean target in the repository devshell, launch on the compositor, capture the window, drive the script twice, capturing screenshots at the bubbles and theme states, and record the measurement row. Finally the report is written from `measurements.tsv` and the five evidence directories, with the spec's requirement slugs cited for each behaviour claimed and a failure row for any framework that did not reach the script.

Nothing flows between crates at runtime. The only shared artefacts are this plan, the two scripts and the report. Each crate reads nothing from another's directory and no source file is reused.


## Deployment

Eight commits on a new branch. The devshell inputs first, as additions to `nix/flake.nix` alone. Then the two scripts, `poc/run.sh` and `poc/measure.sh`, with the README skeleton. Then one commit per framework in the order they are attempted, egui, gpui, xilem, rune, refract, each carrying that crate, its lockfile, its probe and its evidence, so a framework that fails lands as a record rather than as a hole. Then `evaluation.md`. Nothing here is released. The crates are not workspace members, are not built by CI and are not packaged. `adrs/` stays excluded in `Cargo.toml`.

Gates before the report is written: `cargo metadata` in each crate lists that crate alone; `git status --porcelain` lists only paths under the ADR directory plus `nix/flake.nix`; the flake diff adds devshell inputs and changes nothing else; the workspace's `cargo check` and `arch-lint` results are unchanged; every `target` directory is deleted and `poc/measurements.tsv` still holds the rows. If a framework's window cannot be captured, its row is recorded as failed with the probe transcript rather than dropped.

