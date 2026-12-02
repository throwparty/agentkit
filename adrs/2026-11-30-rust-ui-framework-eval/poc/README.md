# POC crates

Five detached crates, one per framework. Each is created at `poc/<framework>/`
with `cargo new` and carries an empty `[workspace]` table, so none joins the
agentkit workspace at the repository root.

The fixture, the six behaviours and the verification script are fixed in
`../plan.md`, not restated here.

## Working directory

Every command below runs inside the repository devshell and from a stated
directory. The repository root is where `direnv` is entered:

```
cd adrs/2026-11-30-rust-ui-framework-eval/poc     # the crate directory below
```

Paths in this README are relative to `adrs/2026-11-30-rust-ui-framework-eval/`
unless they start with the repository root.

## Devshell inputs

`nix/flake.nix` supplies the graphics packages the devshell lacked:

- build inputs: `wayland`, `wayland-protocols`, `libxkbcommon`, `vulkan-loader`,
  `mesa`, `fontconfig`, `libxcb`, `xorg.libX11`, `xorg.libXcursor`,
  `xorg.libXi`, `xorg.libXrandr`, `grim`, `wtype`
- runtime rpaths: `libxkbcommon`, `wayland`, `vulkan-loader`, `mesa`,
  `fontconfig` and `freetype` are added to `RUSTFLAGS`, because winit, wgpu and
  Masonry load them at runtime.

Check them with:

```
pkg-config --modversion wayland-client xkbcommon
```

`wtype` drives the keyboard in `verify.sh`; `grim` captures the screen. The
PNGs those tools write stay local: `adrs/**/poc/*/evidence/*.png` is ignored, so
a checkout carries the logs and notes but not the images. Regenerate them with
the commands above.

## Commands

Run from `adrs/2026-11-30-rust-ui-framework-eval/poc` inside
`direnv exec . bash`.

| crate | build | run |
|---|---|---|
| egui | `cd egui && cargo build --release` | `./run.sh egui egui/evidence/window.png` |
| gpui | `cd gpui && cargo build --release` | `./run.sh gpui gpui/evidence/window.png` |
| xilem | `cd xilem && cargo build --release` | `./run.sh xilem xilem/evidence/window.png` |
| rune | `cd rune && cargo build --release` | `./run.sh rune rune/evidence/window.png` |
| refract | `cd refract && cargo build --release` | `./run.sh refract refract/evidence/window.png` |

`run.sh` builds first, then waits up to 30 seconds for the screen to change
before capturing, so a slow compile cannot produce a desktop screenshot.

Measurement: `./measure.sh <crate> <framework>` appends one row to
`measurements.tsv` and writes `evidence/measurement.txt`.

Scripted verification: `./verify.sh <crate>/evidence <seconds>` drives a running
window with `wtype` and captures each state. It expects the window to be
running already; start it with `cargo run --release` in the crate directory.

Window capture under the niri compositor: `./niri-shot.sh "<window title>"
<crate>/evidence/<state>.png` focuses the window by title with `niri msg` and
screenshots it. Xilem's window needs a working X11 display for its clipboard
context, so its captures run with `DISPLAY=:9` against a local `Xvfb` while
windowing stays on Wayland.

## Pins

- egui and eframe 0.37.0
- gpui 0.2.2, with `xattr` vendored under `gpui/vendor/xattr`
- xilem 0.4.0
- Rune at git revision `45e2375524e64ba4b45ea3f1800056c8a6774f91` with the
  repository's `[patch.crates-io]` block
- Refract 0.1.11
