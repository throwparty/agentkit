# Handover: `eval-harness-integration`

Map complete: all 18 tickets answered or abandoned. The map records the
decision and points at `adrs/2026-12-22-eval-harness-integration`.

Decision: **Harbor is the single runner**. Harbor's built-in ACP agent runs
`agentkit-tackle` directly in generated task images; there is no separate
launcher and no registry publication. First baseline model:
`deepseek-v4.1-flash` via OpenCode Zen (`https://opencode.ai/zen/v1`,
`openai-chat-completions`).

## ADR

`adrs/2026-12-22-eval-harness-integration/` is **implemented**:

- `spec.toon` / `spec.md`: status `implemented`; FR-001 to FR-007; NFR-001 to
  NFR-006; AC-001 to AC-007; EC-001 to EC-007.
- `plan.toon` / `plan.md`: Nix packages Harbor and a static `agentkit-tackle`;
  committed `eval/tackle` config and helper; `eval/harbor` job configs; two
  `just eval` recipes using `harbor run --mounts`.
- `tasks.toon` / `tasks.md`: T-001 to T-009 all `[x]`.
- `architecture.mmd`: data flow.

Implemented checks: Harbor 0.31.0 from `nix develop`; static binary runs in
`debian:bookworm-slim`; `just eval smoke` reward 1.0; `just eval swebench`
one calibration instance with official verifier; oracle run reward 1.0;
`just eval check`; 339 lib tests; ACP v1/v2 conformance `CONFORMANT`;
arch-lint clean. Documentation lives at
`docs/docs/dev/tackle/evaluation.mdx`.

The separate SWE-bench bring-up ADR remains the follow-on for the full
instance list, cache, budget and baseline.

## Next

1. `/adr.tasks eval-harness-integration`: break the plan into tasks.
2. T-001 first: resolve the Harbor 0.31.0 / ACP Python SDK mismatch
   (`text_block` and `EnvVarAuthMethod` missing from PyPI
   `agent-client-protocol` 1.2.0rc1) and pin the tested pair.
3. Separate ADR B: SWE-bench bring-up (dataset, image cache, 5-instance smoke,
   CI budget, baseline).

## Evidence

All ticket evidence is under `evidence/`; T-016 also records a local ACP probe
of the built Tackle binary (`initialize`, `session/new`, prompt expansion,
`stop_reason: end_turn`).
