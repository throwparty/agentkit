# Evaluate Rust UI frameworks for a desktop ACP client tasks

## Tasks

### T-001: [x] Devshell inputs and shared scripts

Add the graphics inputs to `nix/flake.nix` as devshell entries: wayland, wayland-protocols, libxkbcommon, vulkan-loader, mesa, pkg-config and grim, in `buildInputs` or `nativeBuildInputs` and nothing else. Then create `poc/run.sh`, `poc/measure.sh` and the README skeleton. Both scripts run inside the repository devshell, entered with `direnv` at the root, and no per-crate shell is introduced. `run.sh` takes a crate path, starts it on the Wayland session, waits for a mapped window and writes a screenshot into `poc/<framework>/evidence/`. `measure.sh` takes a crate path, deletes `target`, builds release with `CARGO_INCREMENTAL=0` and `RUSTC_WRAPPER` unset, and appends one row to `poc/measurements.tsv`.


| Field | Value |
|-------|-------|
| Success Criteria | `pkg-config --modversion wayland-client` and `pkg-config --modversion xkbcommon` succeed in the devshell after re-entering it. The `nix/flake.nix` diff adds inputs and changes nothing else. `run.sh` on a placeholder crate maps a window and writes a PNG. `measure.sh` on the same crate writes one row carrying build seconds, lines of code, crate counts and binary size. The README names the added inputs and lists the build and run command per framework, with the four untried frameworks marked as pending. |
| Complexity | 🟡 Medium |
| Effort | 3-5h |
| Depends On |  |
| References | provisioned-build-environment,isolation,real-window-verification,measurement-record,evidence-quality,reproducible-runs,no-hardware-vulkan,wayland-fallback,no-screenshot-tool |

### T-002: [x] egui application

Create `poc/egui` with `cargo new`, add an empty `[workspace]` table so the crate is detached from the workspace root, and add `eframe` 0.37.0. Implement the fixture and the six behaviours from `plan.md` in one `main.rs`: sidebar of four conversations, selected transcript, composer with Enter and Send, settings with two toggles, bubbles by author alignment, and light and dark visuals. Hold the fixture values in one module.


| Field | Value |
|-------|-------|
| Success Criteria | The project builds and runs. Every conversation selects and its transcript shows author, time and body. A submitted message appends as You and clears the field. Whitespace-only text is refused. Both toggles change the window at once and lose no state. The application is under 400 lines. |
| Complexity | 🟡 Medium |
| Effort | 6-8h |
| Depends On | T-001 |
| References | shared-fixture,conversation-selection,conversation-view,new-message-submission,settings-surface,message-bubbles,theme-mode,one-project-per-framework,deterministic-fixture,bounded-effort |

### T-003: [x] egui verification and measurement

Drive the egui window through the script twice with `poc/run.sh`. Capture four screenshots: bubbles on and off in light, and light and dark with bubbles on. Run `poc/measure.sh` and write `poc/egui/evidence/notes.md` recording what was clicked, what worked and what needed a workaround.


| Field | Value |
|-------|-------|
| Success Criteria | The script completes twice without a crash. Four PNGs exist under `poc/egui/evidence/`. One row is in `poc/measurements.tsv`. `cargo tree` shows no HTTP or TLS client. The notes name each screenshot's state. |
| Complexity | 🟢 Low |
| Effort | 2-3h |
| Depends On | T-002 |
| References | real-window-verification,measurement-record,honest-screenshots,nothing-phones-home,bubbles-visible,theme-visible,submission-correct,no-runtime-network,crash-under-script |

### T-004: [x] gpui probe

Create `poc/gpui/probe` with `gpui` 0.2.2 and `gpui-component` 0.12.0: one window, one text input, one button and one switch. Resolve the component crate against gpui 0.2.2 and record the versions that resolved. Build and run it in the repository devshell.


| Field | Value |
|-------|-------|
| Success Criteria | The probe builds from a clean target. A window maps on the Wayland session. Typed characters appear in the field, Enter fires the handler, the switch toggles, and a theme change applies at runtime. `poc/gpui/evidence/probe.txt` records the commands, the resolved versions and the observed result, or the exact error if it fails. |
| Complexity | 🔴 High |
| Effort | 4-6h |
| Depends On | T-001 |
| References | real-window-verification,no-substitution,no-switch-widget,provisioned-build-environment,newer-compiler |

### T-005: [x] gpui application

Grow the probe crate at `poc/gpui` implementing the fixture and the six behaviours. Use `gpui-component` for the composer, the switches and the theme. Draw bubbles as rounded containers with per-author fills, and keep the transcript in a scrollable column.


| Field | Value |
|-------|-------|
| Success Criteria | The application matches the protocol: four conversations, selection, transcript with author, time and body, Enter and Send submission, whitespace refused, bubbles on and off, light and dark across every region. No state is lost on a toggle. It is under 400 lines. |
| Complexity | 🔴 High |
| Effort | 8-12h |
| Depends On | T-004 |
| References | shared-fixture,conversation-selection,conversation-view,new-message-submission,settings-surface,message-bubbles,theme-mode,no-substitution |

### T-006: [x] gpui verification and measurement

Run the script twice against the gpui window and capture the same four screenshots. Run `poc/measure.sh`, write `poc/gpui/evidence/notes.md`, and record every workaround with the error or documentation that forced it.


| Field | Value |
|-------|-------|
| Success Criteria | The script completes twice. Four PNGs exist. One measurement row exists. The notes list each workaround, including any component crate version pin, and name the step if any behaviour is partial. |
| Complexity | 🟢 Low |
| Effort | 2-3h |
| Depends On | T-005 |
| References | real-window-verification,measurement-record,honest-screenshots,bubbles-visible,theme-visible,submission-correct |

### T-007: [x] xilem probe

Create `poc/xilem/probe` with `xilem` 0.4.0: a `text_input`, a `button` and a `portal`. Build and run it in the repository devshell. Record whether `text_input` reports Enter, and whether the view's colours can change on rebuild.


| Field | Value |
|-------|-------|
| Success Criteria | A window maps. Typed characters appear in the field and the typed text reaches the application state. Enter either submits or the limitation is recorded. A rebuild with different colours recolours the window. The result lands in `poc/xilem/evidence/probe.txt`. |
| Complexity | 🔴 High |
| Effort | 4-6h |
| Depends On | T-001 |
| References | real-window-verification,no-switch-widget,provisioned-build-environment,enter-cannot-submit |

### T-008: [x] xilem application

Build `poc/xilem` from the probe: `flex` for the two panes, `portal` for the transcript, `text_input` for the composer, `button` for Send and for both toggles because Xilem has no switch. Apply the theme by choosing the colour values passed to the view on rebuild.


| Field | Value |
|-------|-------|
| Success Criteria | The six behaviours hold. Both toggles work as buttons and change the window at once. Bubbles align by author and turn into flat rows. Selection and draft survive a settings visit. It is under 400 lines. |
| Complexity | 🔴 High |
| Effort | 8-12h |
| Depends On | T-007 |
| References | shared-fixture,conversation-selection,conversation-view,new-message-submission,settings-surface,message-bubbles,theme-mode,no-switch-widget |

### T-009: [x] xilem verification and measurement

Run the script twice, capture the four screenshots, record the measurement row and write `poc/xilem/evidence/notes.md`. Note anything the framework forced, including a rebuild that loses state.


| Field | Value |
|-------|-------|
| Success Criteria | The script completes twice. Four PNGs exist. One measurement row exists. Any state lost on theme or bubble toggling is named in the notes and in the task result. |
| Complexity | 🟢 Low |
| Effort | 2-3h |
| Depends On | T-008 |
| References | real-window-verification,measurement-record,honest-screenshots,theme-runtime,bubbles-visible |

### T-010: [x] Rune pin and probe

Choose a `dev` revision of `anomalyco/rune`, copy its `[patch.crates-io]` block verbatim into `poc/rune/Cargo.toml`, and record the revision and commit hash. Build a minimal Rune window with a text input, a button and a switch, then run it in the repository devshell. If the revision fails to build, try the preceding one and record both attempts.


| Field | Value |
|-------|-------|
| Success Criteria | `poc/rune/Cargo.toml` carries the full patch block at one revision. The probe builds and maps a window. Typing, Enter, the switch and a runtime theme change are all observed or recorded as missing. `poc/rune/evidence/probe.txt` names the revision, the commit hash and the result. |
| Complexity | 🔴 High |
| Effort | 6-8h |
| Depends On | T-001 |
| References | git-dependency,supply-chain-caution,provenance-and-licence,real-window-verification,newer-compiler |

### T-011: [x] Rune application

Build `poc/rune` with `rune-kit` for TextInput, Switch, the sidebar and the light and dark kits. Implement the fixture and the six behaviours. Keep the headless snapshot path working for evidence.


| Field | Value |
|-------|-------|
| Success Criteria | The six behaviours hold with kit components. Bubbles and theme change at once. Selection and draft survive settings. A headless `--snap` render produces a PNG of the same screen. It is under 400 lines. |
| Complexity | 🔴 High |
| Effort | 8-12h |
| Depends On | T-010 |
| References | shared-fixture,conversation-selection,conversation-view,new-message-submission,settings-surface,message-bubbles,theme-mode,no-substitution |

### T-012: [x] Rune verification and measurement

Run the script twice against the window, capture the four screenshots, run `poc/measure.sh`, and keep the headless PNG beside the window captures as supplementary evidence.


| Field | Value |
|-------|-------|
| Success Criteria | The script completes twice. Four window PNGs and one headless PNG exist. One measurement row exists. The notes separate window evidence from headless evidence. |
| Complexity | 🟢 Low |
| Effort | 3-4h |
| Depends On | T-011 |
| References | real-window-verification,measurement-record,honest-screenshots,bubbles-visible,theme-visible |

### T-013: [x] Refract probe

Install the Refract CLI with `cargo install refract --features cli`, scaffold a project with `refract new`, and run `refract dev --platform desktop` from the repository devshell. Record whether a native window appears and whether a field accepts Enter.


| Field | Value |
|-------|-------|
| Success Criteria | Either a window maps and typing and Enter work, or `poc/refract/evidence/probe.txt` carries the exact error, the command, the Rust and crate versions and the time spent. No browser build is accepted in place of a window. |
| Complexity | 🔴 High |
| Effort | 4-6h |
| Depends On | T-001 |
| References | no-native-linux,no-text-field,provisioned-build-environment,real-window-verification,enter-cannot-submit |

### T-014: [x] Refract application

If the probe passes, build `poc/refract` with `refract` 0.1.11 and `refract-native`, taking the composer from its `field` element because `refract-ui` holds no components. If the probe failed, record the failure instead and leave the framework marked failed.


| Field | Value |
|-------|-------|
| Success Criteria | With a passing probe the six behaviours hold and the application is under 400 lines. With a failing probe the task result names the blocking error, the submission path that could not be built, and what a later retry would need. |
| Complexity | 🔴 High |
| Effort | 8-12h |
| Depends On | T-013 |
| References | shared-fixture,conversation-selection,conversation-view,new-message-submission,settings-surface,message-bubbles,theme-mode,no-text-field,no-native-linux |

### T-015: [x] Refract verification and measurement

For a passing probe, run the script twice, capture the screenshots and record the measurement row. For a failing probe, record the absence in the same places so the matrix has no blank cell.


| Field | Value |
|-------|-------|
| Success Criteria | Either four PNGs and one measurement row exist, or `poc/refract/evidence/notes.md` and the measurement row record the failure with the error text. The matrix row for Refract is populated either way. |
| Complexity | 🟡 Medium |
| Effort | 2-4h |
| Depends On | T-014 |
| References | real-window-verification,measurement-record,honest-screenshots,failure-is-evidence |

### T-016: [x] Isolation and cleanup gates

Confirm each crate resolves alone, remove every `target` directory after its measurement row is written, and check that nothing outside the ADR directory and `nix/flake.nix` changed.


| Field | Value |
|-------|-------|
| Success Criteria | `cargo metadata` inside each of the five projects lists only that project. `git status --porcelain` lists only paths under `adrs/2026-11-30-rust-ui-framework-eval/` plus `nix/flake.nix`. Workspace `cargo check` and `arch-lint` results are unchanged. The `nix/flake.nix` diff adds devshell inputs and nothing else. `poc/measurements.tsv` still holds five rows after the target directories are deleted. |
| Complexity | 🟢 Low |
| Effort | 1-2h |
| Depends On | T-003,T-006,T-009,T-012,T-015 |
| References | isolation,workspace-leak,line-budget,reproducible-runs,one-project-per-framework,repository-untouched |

### T-017: [x] Comparison report

Write `evaluation.md` from the measurement rows and the five evidence directories: a per-framework narrative, the matrix, the licence and provenance record, the platform claims separated from results, a ranked recommendation with a fallback, and the evidence that would reverse it.


| Field | Value |
|-------|-------|
| Success Criteria | Every matrix cell carries a measured value or a recorded failure. The recommendation names one framework and one fallback, with the gap that most threatens it. Each failure row cites its probe transcript. The licence and revision of every dependency that is not permissively licensed is listed. No claim appears without a file or command behind it. |
| Complexity | 🔴 High |
| Effort | 1-1.5d |
| Depends On | T-016 |
| References | comparison-report,provenance-and-licence,platform-claims,failure-is-evidence,evidence-quality,supply-chain-caution,report-decides,measurements-complete,five-projects-build,five-windows,script-passes-twice,observations |

