# Refract run notes

Built and run from the repository devshell, 2026-12-02, after review.

## Build

`refract` 0.1.11 and `refract-native` 0.1.11. The first build failed in
`yeslogic-fontconfig-sys` because the devshell had no fontconfig; adding
`pkgs.fontconfig` fixed it. The POC is a single `View` implementation in
`src/main.rs`, no CLI scaffolding.

## Result: application, one gap

The native window maps on this host, which contradicts the framework's
documentation that the adapter has only been exercised on macOS.

`evidence/light.png` shows the application: a conversation column of four
entries with previews, a header with the selected participant and a Settings
control, the transcript with rounded bubbles aligned right for You and left for
everyone else, and a Send button. `flat.png`, `dark.png` and `settings.png`
cover the other states; the settings panel carries both toggles and Close.

Dark mode uses a dark outgoing-bubble fill (`#2c4c74`) so the light body text
stays readable, rather than the pale blue used in light mode.

## Gap

`field(draft).label("Message")` does not draw in the native adapter. The
composer is missing from every capture, so no text can be entered and
submission is unverified. The button and its handler exist and compile; the
widget they depend on does not render.

## API notes

- Children must be added to a stack before modifiers: `.gap()`, `.padding()`,
  `.radius()` and `.background()` return a `Modified` that has no `.child()`.
  `.key()` and `.on_press()` come last.
- `scroll_view(content)` is a free function taking the content, not a method.
- Alignment is a `spacer()` as the first or last child of an `h_stack`.
- State is a typed binding from `cx.state(name, init)`; handlers update it with
  `binding.update(cx.runtime(), ..)`. Reading a binding inside a handler uses
  `Binding::get(&runtime)`, since `Runtime::read` is not public.
- Theme is not a framework concept; the POC picks colours from its own flag.

## Capture

`poc/niri-shot.sh` focuses the window by title with `niri msg` and captures it
full-screen, so the frame contains only the application.

## Evidence

`evidence/light.png`, `flat.png`, `dark.png`, `settings.png`, `window.png`,
`probe.txt` and `measurement.txt`.
