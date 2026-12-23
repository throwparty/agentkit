# Evaluation setup for Tackle in Harbor

**Status:** implemented  **Created:** 2026-12-22  **Author:** Luke Carrier

Tackle is an ACP agent. It can be started over stdio and driven by any ACP client. Harbor has a built-in ACP agent; supports mounting host files into task containers; and ships SWE-bench Verified tasks whose verifier applies the official test patch and grades with `swebench==4.0.3` (`get_eval_tests_report` and `get_resolution_status`). The pieces for evaluating Tackle exist; the missing pieces are Nix packaging and a Harbor job configuration that runs Tackle inside task containers.

A local probe drove the built Tackle binary over ACP and confirmed initialize; session/new with cwd; model and actor config options; user-invokable prompt expansion; session updates and `stop_reason: end_turn`. Harbor 0.31.0's ACP runner imports `text_block` and `EnvVarAuthMethod` from its Python SDK while PyPI `agent-client-protocol` 1.2.0rc1 exposes neither; a compatible Harbor and SDK pair must be pinned. The first baseline model is `deepseek-v4.1-flash` via OpenCode Zen (`https://opencode.ai/zen/v1`; OpenAI chat completions).


## Problem

There is no repeatable way to run Tackle inside a Harbor task. Harbor is not in the Nix development environment; Tackle is not built for a task container; and no committed job configuration mounts the binary; config and credential helper or starts Harbor's ACP agent. Each SWE-bench evaluation would require manual container prep and ad hoc commands. The work is to package Harbor and a static Tackle with Nix; commit the config and job files; and reduce execution to `just` recipes. The task verifier and grading stay Harbor's; no custom runner or report is built.

## Goals

- Harbor is available from the Nix development environment at a pinned version.
- A static `agentkit-tackle` binary is built by Nix from the unchanged source.
- Committed config; credential helper and Harbor job configs run Tackle inside task containers through mounts.
- A SWE-bench job runs the official Harbor task verifier unchanged and leaves results in Harbor's artifacts.
- The operator interface is a few `just eval` recipes; no new code crate; CLI or script.
- Harbor and its Python ACP SDK are pinned; an incompatible pair fails before a task runs.

## Non-goals

- A custom evaluation runner; CLI; crate; Python script; report generator or result schema.
- Building an eval Docker image; publishing an ACP registry entry or adding a launcher process.
- SWE-bench dataset packaging; image cache; trial count policy; baseline and CI budget: separate ADR.
- A hosted service; authentication; quotas or web UI.
- An LLM judge; RL rollouts; prompt optimization or model training.
- Changing Tackle's config schema; ACP surface or release artifacts; or adding MCP capability benchmarks.


## Functional Requirements

### FR-001: Harbor in Nix

Harbor is added as a pinned flake input and packaged for the devshell with uv2nix or an equivalent locked Python environment; `harbor --version` resolves to the pinned version inside `nix develop`. The lock file records the revision and dependencies. No pip or ad hoc install is needed at run time.

**Slug:** `harbor-nix`

### FR-002: Static Tackle package

Nix builds a statically linked `agentkit-tackle` from the unchanged workspace source for Linux x86_64 and aarch64. `nix build` produces the binary as a Linux flake package; the evaluation recipes build it on demand; the default development shell does not include it. The binary runs in a task container without the host dynamic loader or glibc.

**Slug:** `static-tackle`

### FR-003: Tackle config and helper

`eval/tackle/config.toml` is committed: `credential_helper = "eval"`; `[endpoints.eval]` with `base_url = "https://opencode.ai/zen/v1"`; `wire_format = "openai-chat-completions"`; `auth = "helper"`; `models = ["deepseek-v4.1-flash"]`; `[defaults] model = "eval/deepseek-v4.1-flash"`; `[turns] max_model_requests = 100` so a task is not stopped at Tackle's default cap of 8. It stores no key. `eval/config.toml` carries `[credentials].env` naming a host environment variable (default `OPENCODE_API_KEY`) set in the operator's direnv configuration; the recipes require it and export `OPENCODE_API_KEY` for the container. `eval/tackle/agentkit-credential-eval` prints `{"access_token":"$OPENCODE_API_KEY"}` from the process environment and is executable. Changing the model or endpoint edits the config; changing the host environment variable name edits `eval/config.toml`; no credential file is read; no rebuild is needed beyond the mount.

**Slug:** `tackle-config`

### FR-004: Harbor job with mounts

A committed Harbor job configuration uses the built-in `acp` agent with an inline local agent definition. Its command is the mounted static binary at `/opt/tackle/agentkit-tackle`; args are `stdio`; `--config-dir`; `/opt/tackle/config`; `--db-path`; `/tmp/tackle-sessions.db`. `permission_mode` is `allow`. The agent environment carries `OPENCODE_API_KEY: ${OPENCODE_API_KEY}` and `UV_CONSTRAINT: /opt/tackle/uv-constraints.txt`. `model_name` is omitted because the config fixes the model. Harbor mounts the Nix store binary; `eval/tackle/config.toml`; the helper; and `eval/harbor/uv-constraints.txt` into the task container read-only. No agent is published or downloaded.

**Slug:** `harbor-job`

### FR-005: SWE-bench job

A committed Harbor job configuration selects the SWE-bench Verified task source at a committed dataset version and a committed instance list in its `task_names`; uses the agent definition and mounts from FR-004; and runs with no extra context files. The task verifier; official test patch; and `swebench==4.0.3` grading remain untouched. `just eval swebench` invokes `harbor run` with that configuration. Harbor writes `result.json`; `agent/acp-events.jsonl`; `agent/acp-summary.json`; and the verifier reward.

**Slug:** `swebench-job`

### FR-006: Recipes

The operator interface is `just eval smoke`; `just eval swebench` and `just eval check`. `smoke` and `swebench` resolve the Nix-built binary path; read the configured credential environment variable from `eval/config.toml`; build the `--mounts` JSON for the binary; config; helper and constraints file; pass a unique timestamped Harbor job name so each run uses a fresh job directory and keeps earlier results; and invoke `harbor run` with the committed job config. `check` evaluates the flake and exercises the helper without Docker; Harbor or model calls. The recipes are shell only; no new binary; Python script; CLI or report tool is added.

**Slug:** `recipes`

### FR-007: Artifacts

Results stay in Harbor's job and trial artifacts. A trial's `result.json` carries reward; errors; trial token totals (null when the ACP version does not report them); cost when present; and timing; `agent/acp-events.jsonl` and `agent/acp-summary.json` carry the ACP exchange and latest usage. `usage_update.used` is input context, not cumulative trial tokens. No custom result schema or report is created; any baseline or summary is built only in the separate SWE-bench ADR.

**Slug:** `artifacts`

## Non-functional Requirements

### NFR-001: No Tackle product change

No file under `crates/agentkit-tackle/` changes. The existing workspace tests; `acp-tck` and architecture lint pass. The evaluation assets are Nix packages and `eval/` files; they are not a runtime dependency of Tackle and ship in no Tackle release.

**Slug:** `no-product-change`

### NFR-002: Secret handling

The API key exists only in the host environment variable named by `eval/config.toml` `[credentials].env` (set in the operator's direnv configuration) and is passed to Harbor as `${OPENCODE_API_KEY}`. It is not in Nix; `config.toml`; the helper; the job config or the repository. Mounts are read-only. Harbor artifacts and logs must not contain the key.

**Slug:** `secret-handling`

### NFR-003: Reproducible inputs

The Nix flake lock pins Harbor and its Python dependencies; the repository commit pins the Tackle binary; the config; credential helper and eval configuration are committed files. The same lock and commit produce the same binary and config. The static binary has no host glibc dependency.

**Slug:** `reproducible-inputs`

### NFR-004: Pinned runner pair

Harbor is pinned by the flake input and lock; Harbor 0.31.0's runner expects `text_block` and `EnvVarAuthMethod` which PyPI `agent-client-protocol` 1.2.0rc1 lacks; `eval/harbor/uv-constraints.txt` pins `agent-client-protocol==0.12.1` for the container bootstrap. The just recipes do not duplicate or recheck these pins; Harbor is never patched in place.

**Slug:** `pinned-runner`

### NFR-005: PR-safe checks

Static checks cover the flake package evaluation and credential helper without live model calls or Harbor; a cold Nix store may fetch locked flake inputs. The live smoke and SWE-bench runs are manual or nightly and do not gate PRs.

**Slug:** `pr-safe-checks`

### NFR-006: Error clarity

A failed run names the missing variable; mount; binary; config; SDK symbol; model or Harbor version that caused it. Harbor's trial `result.json` and logs carry the failure; the evaluation configuration adds no hidden fallback.

**Slug:** `error-clarity`

## Acceptance Criteria

### AC-001: Harbor from Nix

`nix develop` provides `harbor --version` at the pinned version; the flake lock records the Harbor revision; the devshell evaluates; no pip install is required for a run.

**Slug:** `harbor-from-nix`

### AC-002: Static Tackle from Nix

`nix build` produces `agentkit-tackle` for Linux x86_64; `file` reports a statically linked executable; `agentkit-tackle --version` runs; and the binary starts inside a task container without host libraries.

**Slug:** `static-tackle-ac`

### AC-003: Harbor smoke

`just eval smoke` runs a small Harbor task with Tackle via the mounts; the ACP session completes; `agent/acp-events.jsonl` and `agent/acp-summary.json` exist; and the trial `result.json` carries reward and timing.

**Slug:** `harbor-smoke`

### AC-004: SWE-bench task

`just eval swebench` runs a small committed SWE-bench Verified subset; the task verifier applies the official test patch and grades with `swebench==4.0.3`; and a known patch resolves or the trial records a clear error.

**Slug:** `swebench-task`

### AC-005: Config and helper with mounts

The mounted config parses; the helper returns the configured credential variable; the agent runs `/opt/tackle/agentkit-tackle stdio` with the mounted config and a turn cap above Tackle's default; changing `config.toml` changes the model without rebuilding Nix; changing `eval/config.toml` changes the host environment variable name; no credential file is read; no secret is written to artifacts.

**Slug:** `config-helper-mounts`

### AC-006: No added code

`git status` shows only Nix files; `eval/tackle` config and helper; `eval/config.toml`; `eval/harbor` job files and constraints; the `justfile`; and documentation. No new crate; script; CLI; image Dockerfile or launcher is added; existing workspace tests and `acp-tck` pass.

**Slug:** `no-added-code`

### AC-007: Pinned pair and errors

The Harbor and SDK versions are documented and pinned by the flake lock and `eval/harbor/uv-constraints.txt`; the configured environment variable being unset fails before Harbor with a clear error and no key in logs.

**Slug:** `pinned-errors`

## Edge Cases

### EC-001: Missing API key

With the configured host environment variable unset the recipe fails before Harbor; the helper returns no token; Tackle's model call fails with a clear authentication error; the trial records the error; no key is fabricated; no log contains a key.

**Slug:** `missing-key`
### EC-002: Model or endpoint change

Changing the model or endpoint edits `eval/tackle/config.toml`; the next run mounts the edited file; no Nix rebuild is required; Harbor's `model_name` remains omitted and no silent fallback to another model occurs.

**Slug:** `model-change`
### EC-003: Harbor or SDK mismatch

A mismatched Harbor or an SDK missing `text_block` or `EnvVarAuthMethod` fails during Harbor or container setup; the evaluation setup never patches Harbor in place.

**Slug:** `runner-mismatch`
### EC-004: Static build failure

If the static cross-build for a target fails; the Nix build exits non-zero with the compiler error; no dynamic binary is substituted into the mount. The target is fixed in its Nix package before a run.

**Slug:** `static-build-failure`
### EC-005: Mount not visible in the container

If the binary; config or helper is missing from its mount path; the agent start or config load fails with the missing path; the recipe does not fall back to a host path.

**Slug:** `mount-missing`
### EC-006: No network to the model provider

If the task container cannot reach `https://opencode.ai/zen/v1`; Tackle's request fails and Harbor records the error. No fallback endpoint or key is used.

**Slug:** `network-failure`
### EC-007: Long or failed SWE-bench task

A task that times out; misses an image or fails to apply the test patch is recorded with its error and does not stop the other trials; Harbor distinguishes infrastructure failure from unresolved. A verifier failure is recorded by Harbor with its reward or error.

**Slug:** `swebench-failure`

