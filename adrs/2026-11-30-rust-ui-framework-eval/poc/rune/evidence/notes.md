# Rune run notes

Built and run from the repository devshell, 2026-11-30.

## Pin

Revision `45e2375524e64ba4b45ea3f1800056c8a6774f91` of `anomalyco/rune`, with
the repository's `[patch.crates-io]` block copied verbatim into `Cargo.toml`.
The block resolves: `cargo fetch` completed, and every patched crate is served
from the same revision. No crate is published to crates.io.

## Commands

```
cd poc/rune && cargo build --release
cd poc/rune && cargo run --release          # window
cd poc/rune && cargo test                   # Runtime harness, pointer events
```

## Behaviours

The window renders the full protocol: four conversations with previews, a
header, bubbles aligned by author, a Settings button and a composer row.
`evidence/window.png` is that window.

Interaction is proven by the crate's own `Runtime` harness rather than by
`wtype`, because a headless runtime can click what `wtype` cannot: five tests
pass, including `clicking_a_conversation_selects_it` (pointer down/up on
`conv-2` selects Alan Turing) and `the_settings_switch_flips_bubbles` (click the
Settings button, then the `bubbles` switch, and the state flips). Submission and
whitespace refusal are tested directly against `submit`.

## Gaps

- The composer field renders without a visible border and its caret was not
  observed, so typed input into a live window is unverified. Submission is
  covered by the harness.
- Release builds drop Rune's agent tooling unless the `tooling` feature is on,
  so `--snap` is unavailable here; the window screenshot is the evidence.
- Theme switching and settings are covered by state and tests, not by a second
  screenshot.

## Evidence

`evidence/window.png`, `evidence/measurement.txt`, and the five tests in
`src/main.rs`.
