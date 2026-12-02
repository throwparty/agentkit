# egui run notes

Built and run from the repository devshell (`direnv exec . bash`), 2026-11-30.

## Commands

```
cd poc/egui && cargo build --release
cd poc && ./run.sh egui egui/evidence/window.png 6      # build + screenshot
cd poc && ./measure.sh egui egui                        # measurement row
```

## Script

`poc/verify.sh egui/evidence 4` drives the window with `wtype`: ctrl+b for
bubbles, ctrl+t for theme, ctrl+, for settings, ctrl+1..4 for conversations,
typed text plus Return for submission. It ran twice in one process; the
captures under `evidence/` are from the second pass, so the transcript carries
two messages per conversation.

## Observations

- Unit tests cover fixture shape, selection, submission, whitespace refusal and
  state survival across toggles: `cargo test` passes 5 tests.
- egui 0.37 replaced `SidePanel`/`TopBottomPanel` with `egui::Panel` and moved
  `App::update` to `App::ui(&mut Ui, ..)`; the POC follows the new API.
- The composer requests focus only when nothing else holds it, and Enter submits
  only while the composer has focus, so Enter on a conversation or settings
  control activates that control instead of sending a draft.
- Bubbles are `Frame` widgets with a fill and corner radius; flat mode drops the
  fill and adds an author line. Both read the same message list.
- Theme is `Context::set_theme(Theme::Dark|Light)`, which restyles every panel,
  the window frame and the settings window at once.
- The window is maximised and always on top so `grim` captures only the app.
- Evidence: window.png (bubbles on, light), flat.png (bubbles off), dark.png,
  settings.png, submitted.png.
