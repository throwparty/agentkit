# Handover: `eval-harness-integration`

Map complete: all 18 tickets answered or abandoned. The map records the
decision and points at `adrs/2026-12-22-eval-harness-integration`.

Decision: **Harbor is the single runner**. Harbor's built-in ACP agent runs
`agentkit-tackle` directly in generated task images; there is no separate
launcher and no registry publication. First baseline model:
`deepseek-v4.1-flash` via OpenCode Zen (`https://opencode.ai/zen/v1`,
`openai-chat-completions`).

## ADR

`adrs/2026-12-22-eval-harness-integration/` is at the **tasks** stage:

- `spec.toon` / `spec.md`: FR-001 to FR-007; NFR-001 to NFR-006; AC-001 to
  AC-007; EC-001 to EC-007. Scope is running Tackle in Harbor and grading
  SWE-bench with the official verifier.
- `plan.toon` / `plan.md`: Nix packages Harbor and a static `agentkit-tackle`;
  committed `eval/tackle` config and helper; `eval/harbor` job configs; two
  `just eval` recipes using `harbor run --mounts`. No eval image; crate; CLI;
  scripts; report tool; launcher or registry publication.
- `tasks.toon` / `tasks.md`: T-001 to T-009.
- `architecture.mmd`: data flow.

All four validate and render through `adr.build.sh`. Next is implementation,
starting with T-001 (Harbor Nix package and SDK pin).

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
