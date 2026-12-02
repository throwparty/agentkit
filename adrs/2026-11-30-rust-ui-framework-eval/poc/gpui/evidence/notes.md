# gpui run notes

Built and run from the repository devshell, 2026-11-30.

## Commands

```
cd poc/gpui && cargo build --release
cd poc/gpui && cargo run --release
cd poc && ./verify.sh gpui/evidence 2
```

## Build obstructions

Two changes were needed before the first successful build, both recorded here
because neither is in gpui's own documentation.

1. `gpui-component` 0.12.0 does not pair with `gpui` 0.2.2. It depends on
   `gpui-base 0.12.0`, a separate crate, so the widget library was dropped and
   the composer is built from gpui's key events.
2. `xattr` 0.2.2 and 0.2.3 reference `libc::ENOATTR`, which libc removed for
   Linux. Pinning libc fails because `rustix 1.1.6` requires libc 0.2.182 or
   newer. The POC vendors `xattr` 0.2.3 under `vendor/xattr` with `ENOATTR`
   aliased to `ENODATA` and patches it in `Cargo.toml`.

## Behaviours

The script passed: four conversations selected with ctrl+1..4, one message
submitted in each with typed text and Return, bubbles toggled with ctrl+b,
theme with ctrl+t, settings with ctrl+,. `evidence/submitted.png` shows
Katherine Johnson selected with `Test message 4` at 09:09 and every sidebar
preview updated.

Bubbles are divs with a fill and rounded corners; flat mode drops the fill and
left-aligns. In dark mode the outgoing bubble uses `#2c4c74` rather than the
pale light-mode blue, so body text keeps its contrast. The transcript has its
own `id` and `overflow_y_scroll`, so long conversations scroll. Theme is a pair of colour constants chosen from `self.dark` on
each render, so the whole window recolours on the next frame.

## Cost

The composer is the expensive part. gpui's key events carry `key_char`, so a
40-line handler covers printable characters, backspace, space and Return, but
there is no cursor, selection, clipboard, undo or IME. Zed's own input example
is about 600 lines of `EntityInputHandler`, `Element`, `ShapeLine` and focus
plumbing; a production text field would start there.

## Evidence

`evidence/window.png` (bubbles on, light), `flat.png`, `dark.png`,
`settings.png`, `submitted.png`, and `measurement.txt` from `measure.sh`.
