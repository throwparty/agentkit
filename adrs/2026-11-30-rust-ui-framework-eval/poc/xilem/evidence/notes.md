# Xilem run notes

Built and run from the repository devshell, 2026-12-02, after review.

## Commands

```
cd poc/xilem && cargo build --release
POC_SCENARIO=dark ./target/release/xilem-poc         # with DISPLAY=:9 below
cd poc && ./niri-shot.sh "Messaging (xilem)" xilem/evidence/dark.png
```

## Two runtime obstructions

1. **Blank text.** Masonry loads fontconfig at runtime. The binaries carried
   rpaths for Wayland, Vulkan and Mesa but not `fontconfig` or `freetype`, so
   the font stack failed and every glyph drew nothing while layout and colours
   still rendered. Adding both to the devshell's `RUSTFLAGS` rpath list fixed
   it; `src/bin/label.rs` is the isolation probe that proves it.
2. **Clipboard panic.** `masonry_winit` builds an `arboard` clipboard context
   with `unwrap()` at startup, and `arboard` uses X11 when `DISPLAY` is set.
   The host's XWayland on `:1` stopped accepting connections, so the process
   panicked with `XcbConnect(SetupFailed)` before a window appeared. Running
   against a fresh `Xvfb :9` (`DISPLAY=:9`, `WAYLAND_DISPLAY=wayland-1`) makes
   it start: windowing stays on Wayland, the clipboard context comes from Xvfb.

## Screenshots

`light.png`, `flat.png`, `dark.png` and `settings.png` are captured through
`poc/niri-shot.sh`, which focuses the window by title with `niri msg` and
captures it. Each shows the conversation row, header, transcript with
author-aligned rounded bubbles, and the composer; `settings.png` adds the panel
with both toggles and Close.

## Behaviours

- Selection, transcript, bubbles and theme are rendered at startup from the
  scenario seed. Xilem exposes no global key bindings, so they are not
  click-verified.
- Submission is unverified: `text_input` with `on_enter` compiles, but synthetic
  `wtype` characters were rejected even with the field focused, and the field
  paints without a visible caret.

## Layout

A vertical stack, not the sidebar in the wireframe: no side-by-side sizing
primitive worked with boxed views in 0.4.0. Recorded as a layout deviation.

## API notes

- `default-run = "xilem-poc"` in `Cargo.toml` keeps `cargo run` working now that
  `src/bin/label.rs` exists.
- `text_button(label, callback)` is the button; mixing view types in a `flex`
  requires `.boxed()` on every child.
- `portal(child)` takes one argument and has no `.flex()`.
- `corner_radius` exists on flex containers; `label` supports `.color()` and
  `.text_size()` but not `.padding()`.
