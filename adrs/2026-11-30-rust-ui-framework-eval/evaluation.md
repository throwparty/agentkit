# Rust UI framework evaluation

Five detached crates implement the protocol in `plan.md` as far as each
framework allowed, measured on one host on 2026-11-30. Commands, screenshots
and build logs sit beside each crate under `poc/<framework>/evidence/`.

## Recommendation

**egui 0.37.0 for the desktop ACP client.** It was the only candidate that
delivered the whole protocol through a driven script, built in 157 seconds from
a clean target, and needed 405 lines to do it without a patch, a git pin or a
vendored crate.

**Fallback: gpui 0.2.2**, if the client later needs Zed-grade performance and
the team accepts a vendored `xattr` and a hand-written text field. It also
delivered the whole protocol, at the cost of 521 crates, 478 lines and 232
seconds.

**Watch: Rune.** The best developer experience of the five, held back by being
unpublished, pinned to a git revision with eight patched crates, and a 47 MB
binary.

The recommendation reverses if Xilem gains keyboard-driven submission and a
layout that fits a sidebar, or if Rune publishes versioned releases with its
patches upstreamed.

## Method

Each crate is its own Cargo project at `poc/<framework>/`, created with
`cargo new` and carrying an empty `[workspace]` table, so none belongs to the
agentkit workspace. All builds and runs happen in the repository devshell,
which gained the graphics inputs recorded in `poc/README.md`.

Measurements come from `poc/measure.sh`: `target` deleted, `cargo build
--release` with `CARGO_INCREMENTAL=0` and no `sccache`, then lines of
application source, transitive crate count from `cargo tree`, and the release
binary. Build seconds ran sequentially but under some CPU contention from the
author's other work, so treat them as upper bounds within about ten seconds.

Interaction evidence differs by framework because the tools differ: `wtype`
drives egui and gpui through global key bindings, Rune's own `Runtime` harness
clicks its views in tests, and Xilem and Refract expose neither, so their states
are reached with a `POC_SCENARIO` seed. Screenshots of Xilem and Refract are
taken through `poc/niri-shot.sh`, which focuses the window by title with
`niri msg` and captures it full-screen.

Screenshots are local artefacts: `poc/run.sh` and `poc/niri-shot.sh` regenerate
them into `poc/<framework>/evidence/`, which `.gitignore` excludes, so the
repository carries the measurement logs, notes and commands rather than images.
Reproduce a frame by running the crate and capturing it with the commands in
`poc/README.md`.

The matrix separates a rendered state from a verified interaction. A row marked
"rendered" means a screenshot shows the result; "script" means the verification
script drove it; "harness" means a unit test exercised it; "unverified" means
neither.

## Matrix

| | egui | gpui | xilem | Rune | Refract |
|---|---|---|---|---|---|
| clean build | 157 s | 232 s | 149 s | 253 s | 126 s |
| application lines | 405 | 478 | 327 | 394 | 356 |
| transitive crates | 281 | 521 | 258 | 299 | 216 |
| release binary | 28.99 MB | 25.16 MB | 25.88 MB | 47.48 MB | 22.98 MB |
| window | yes | yes | yes | yes | yes |
| text rendered | yes | yes | yes | yes | yes |
| states rendered | 4 of 4 | 4 of 4 | 4 of 4 | 1 of 4 | 4 of 4 |
| conversation selection | script | script | rendered | harness | rendered |
| transcript | script | script | rendered | harness | rendered |
| submission | script | script | unverified | harness | unverified |
| bubbles | script | script | rendered | harness | rendered |
| theme | script | script | rendered | rendered | rendered |
| settings | script | script | rendered | harness | rendered |
| two-pass script | pass | pass | not run | harness only | not run |
| licence | MIT/Apache-2.0 | Apache-2.0 | Apache-2.0 | MIT | MIT |

## Per framework

### egui

The baseline earns its place. `eframe` gives a window, a text field with Enter
handling, a scroll area and a theme switch out of the box; the whole protocol
fits in 367 lines. `Context::set_theme` recolours every panel and the settings
window at once.

Two API changes from earlier releases cost time: `App::update` is now
`App::ui(&mut Ui, ..)`, and `SidePanel`/`TopBottomPanel` are `egui::Panel`.
The composer takes focus only when nothing else holds it, and Enter submits only
while it has focus, so Enter on a control activates the control instead of
sending a draft.

Evidence: five screenshots, two scripted passes, five unit tests, clippy clean.

### gpui

It works, and it is the most expensive of the working candidates in every
dimension except binary size. Two obstructions stood between the crate and its
first frame:

- `gpui-component` 0.12.0 targets `gpui-base 0.12.0`, not `gpui 0.2.2`, so the
  widget library could not be used and the composer is a 40-line handler over
  `key_char`.
- `xattr` 0.2.x fails to compile against libc 0.2.182, which `rustix 1.1.6`
  forces. The POC vendors `xattr` with `ENOATTR` aliased to `ENODATA`.

With those, the script passes: four selections, four submissions, bubbles,
theme, settings. The transcript scrolls under its own `id` with
`overflow_y_scroll`, and the dark theme uses a dark outgoing-bubble fill so body
text keeps its contrast. Zed's own text input example is roughly 600 lines of
`EntityInputHandler` and element plumbing, so any composer that needs a caret,
selection or IME starts there rather than here.

### xilem

The first build drew a window with correct layout and colours but no text: every
label, button caption and message body was an empty box. The cause was not
Masonry's shaping. Masonry loads fontconfig at runtime, and the binary carried
rpaths for Wayland, the Vulkan loader and Mesa but not for `fontconfig` or
`freetype`, so the font stack failed and drew nothing. Adding both to the
devshell's `RUSTFLAGS` rpath list fixed it; `poc/xilem/src/bin/label.rs` is the
isolation probe that proves it.

With text, the application reaches every visible state: conversation row,
header, transcript with author-aligned bubbles, settings panel, composer.
Four screenshots cover light, flat, dark and settings.

Two gaps remain. The layout is a vertical stack rather than the sidebar, because
no side-by-side sizing primitive worked with boxed views in 0.4.0. And typed
submission is unverified: Xilem has no global key bindings, and after Tab moved
focus to the `text_input` the field showed its focus ring but rejected `wtype`'s
synthetic characters.

### Refract

An application, not a probe. Its native window maps on this host, which
contradicts the framework's documentation that the adapter has only been
exercised on macOS. The POC renders four conversations with previews, a header
with the active participant, the transcript with author-aligned bubbles, a
settings panel with both toggles, and a Send button. Four screenshots cover the
states.

The gap is the composer. `field(draft).label("Message")` does not draw in the
native adapter at any width tried, so text cannot be entered and submission is
unverified. The handler exists and compiles; the widget does not render.

Two API constraints cost most of the time: children must be added before
modifiers, since `.gap()` and `.padding()` return a `Modified` with no
`.child()`, and `scroll_view` is a free function rather than a method. Theme is
not a framework concept; the POC chooses colours from its own flag.

### Rune

The most complete ergonomics story: a pinned `dev` revision resolves with its
`[patch.crates-io]` block, the core crate ships `text_input`, `ScrollSpec` and
theme tokens, and the `Runtime` harness clicks views in tests. Five tests pass,
including pointer-driven conversation selection and the settings switch.

The costs are structural. Nothing is published, so adoption means a git pin plus
eight patched crates at one revision; the binary is 47 MB; a clean build is 253
seconds. Release builds also drop the headless `--snap` tooling unless the
`tooling` feature is enabled, so the window screenshot is the evidence.

Gap: the composer's field draws without a border and its caret was not observed,
so typing into a live window is unverified; submission is covered by the
harness.

## Lint and tests

| framework | clippy `-D warnings` | tests |
|---|---|---|
| egui | clean | 5 pass |
| gpui | clean | 2 pass |
| xilem | clean | 2 pass |
| Rune | not run | 5 pass |
| Refract | clean | 0 |

Lint ran on the four crates that build quickly. Rune's tree was not linted;
its five tests pass against the `Runtime` harness.

## Provenance and licence

| framework | version | source | licence |
|---|---|---|---|
| egui / eframe | 0.37.0 | crates.io | MIT or Apache-2.0 |
| gpui | 0.2.2 | crates.io | Apache-2.0 |
| xilem | 0.4.0 | crates.io | Apache-2.0 |
| Rune | 45e23755 | git, `anomalyco/rune` | MIT |
| Refract | 0.1.11 | crates.io | MIT |

Patched or vendored by a POC:

- `xattr` 0.2.3, vendored at `poc/gpui/vendor/xattr`, one constant changed for
  libc 0.2.182 compatibility.
- Rune's `[patch.crates-io]` block pins winit, sctk-adwaita, parley_engine,
  wgpu-hal, naga and three accesskit crates to the Rune revision.

No dependency in any tree is non-permissive. Full crate lists are in each
`evidence/measurement.txt`.

## Platform claims against results

| claim | source | result |
|---|---|---|
| Refract native exercised on macOS only | `refract.rs` docs | falsified: window maps on this Linux host |
| `refract-ui` holds no components | `refract.rs` docs | confirmed: hand-built view only || Rune requires a pinned revision and patches | Rune README | confirmed: resolved at one revision |
| `gpui-component` pairs with gpui | implied by crates.io listing | falsified: it targets `gpui-base 0.12` |
| Xilem is alpha with a limited widget set | `xilem` docs | confirmed: no switch, no checkbox |

## Failures carried, not dropped

- Xilem: typed submission unverified, layout is a stack rather than a sidebar,
  and its startup needs a working X11 display for the clipboard context.
- Refract: the `field` widget does not render, so submission is unverified.
- gpui: builds only with a vendored patch, and its composer is a key handler
  with no caret, selection, clipboard or IME.
- Rune: live typing unverified; submission covered by the harness.
- No framework failed to map a window on this host.
