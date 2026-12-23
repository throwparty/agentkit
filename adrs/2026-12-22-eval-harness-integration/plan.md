# Evaluation setup for Tackle in Harbor — plan

## Approach

Package the tooling with Nix and reduce the evaluation setup to Harbor configuration files and `just` recipes. Add Harbor as a pinned flake input and expose it in the devshell through a locked Python environment; add a Nix package that builds a static `agentkit-tackle` from the unchanged source. Commit `eval/tackle/config.toml` and its credential helper, and Harbor job configs whose inline local ACP agent runs the mounted static binary. Bind the binary, config and helper into task containers with Harbor's `--mounts`; no eval image build is needed and SWE-bench task images stay untouched. `just eval smoke` and `just eval swebench` resolve the Nix store binary path, build the mount list and call `harbor run`. Results stay in Harbor's artifacts. No code crate; CLI; script; report generator; launcher or registry publication is added.

## Architecture

The work is in two places: the Nix flake and `eval/`. No file under `crates/` changes.

- `nix/flake.nix` and lock: add Harbor as a pinned input; package Harbor with its locked Python dependencies (uv2nix like the existing acp-tck package); add `harbor` to the devshell. Record the Harbor revision and ACP SDK version. If Harbor 0.31.0 still expects `text_block` or `EnvVarAuthMethod` absent from the SDK its container bootstrap installs; select the compatible Harbor release or pin the SDK the runner uses; never patch in place silently.
- `nix/flake.nix` static package: build `agentkit-tackle` as a static Linux executable for the target architecture from the workspace source; expose it as a flake package and in the devshell. The workspace crates remain unchanged. The binary has no host glibc or dynamic-loader dependency.
- `eval/tackle/config.toml`: committed Tackle user config; `credential_helper = "eval"`; `[endpoints.eval]` with `base_url = "https://opencode.ai/zen/v1"`; `wire_format = "openai-chat-completions"`; `auth = "helper"`; `models = ["deepseek-v4.1-flash"]`; `[defaults] model = "eval/deepseek-v4.1-flash"`. No key. Editing this file changes the model or endpoint for the next run; no Nix rebuild.
- `eval/tackle/agentkit-credential-eval`: committed executable helper; prints `{"access_token":"$OPENCODE_API_KEY"}` from the process environment; no logging; no secret.
- `eval/harbor/smoke.yaml` and `eval/harbor/swebench.yaml`: Harbor job configs using the built-in `acp` agent with an inline local agent definition. `distribution.local.cmd` is `/opt/tackle/agentkit-tackle`; args are `stdio`; `--config-dir`; `/opt/tackle/config`; `--db-path`; `/tmp/tackle-sessions.db`; `permission_mode = "allow"`; `env = {"OPENCODE_API_KEY": "${OPENCODE_API_KEY}"}`; no `model_name`. The swebench config selects the SWE-bench Verified task source and committed instance list; its verifier is untouched. Nothing is published or downloaded.
- `justfile`: `eval smoke` and `eval swebench`. Each runs `nix build --no-link --print-out-paths` for the static binary; assembles the `--mounts` JSON binding the Nix store binary to `/opt/tackle/agentkit-tackle`; the committed config to `/opt/tackle/config/config.toml`; the helper to `/usr/local/bin/agentkit-credential-eval`; and `eval/harbor/uv-constraints.txt` to `/opt/tackle/uv-constraints.txt`; and invokes `harbor run -c <job> --mounts <json>` with `OPENCODE_API_KEY` from the environment. The recipes are shell only; there is no script file or binary.

Harbor integration: the built-in ACP agent supplies fs and terminal capabilities and its default `permission_mode=allow` answers permission requests. Harbor builds each task image from the selected dataset; mounts the three host files read-only; starts the mounted binary in the task container; runs the verifier; and writes `result.json`; `agent/acp-events.jsonl`; `agent/acp-summary.json`; reward; timing and usage under the job directory. Those artifacts are the result; no custom schema or report exists.

Pinned pair: the Nix lock pins Harbor and its Python environment. Harbor's ACP runner provisions its Python SDK inside the task container; the first task confirms the runner's imports resolve against the SDK it installs and fixes the Harbor pin if not. The evaluated library versions and the container SDK are documented; a mismatch fails before a task starts with both versions named.


```mermaid
flowchart LR
    flake["nix/flake.nix + lock<br/>harbor package + static agentkit-tackle"]
    devshell["nix develop<br/>harbor on PATH"]
    assets["eval/tackle<br/>config.toml + credential helper"]
    jobs["eval/harbor<br/>smoke.yaml + swebench.yaml"]
    just["just eval smoke / swebench<br/>static path + --mounts JSON"]
    harbor["harbor run"]
    task["task container<br/>/opt/tackle/agentkit-tackle<br/>config + helper mounts"]
    model["OpenCode Zen<br/>deepseek-v4.1-flash"]
    results["Harbor artifacts<br/>result.json<br/>acp-events.jsonl<br/>acp-summary.json<br/>reward"]

    flake --> devshell --> harbor
    flake --> just
    assets --> just
    jobs --> just
    just --> harbor --> task
    task --> model
    task --> results

```

## Technologies

| Technology | Role |
|------------|------|
| Nix | Flake input and package for Harbor; locked Python environment; static `agentkit-tackle` package |
| Harbor | Pinned external runner; built-in ACP agent; mounts; SWE-bench tasks; trial artifacts |
| Docker | Harbor task containers for smoke and SWE-bench |
| just | `just eval smoke`; `just eval swebench`; resolves Nix binary path; assembles mounts; invokes Harbor |
| OpenCode Zen | Model provider at `https://opencode.ai/zen/v1`; model `deepseek-v4.1-flash` |
| SWE-bench | Official task verifier and `swebench==4.0.3` grading inside Harbor tasks |

## Components

### nix-harbor

Expose pinned Harbor in the devshell

Flake input and lock; uv2nix or equivalent locked environment; `harbor` on PATH in `nix develop`; version and SDK recorded; incompatibility fails closed.


### nix-tackle

Build static Tackle

Nix package builds `agentkit-tackle` statically from the unchanged workspace; flake output and devshell path; no host glibc dependency.


### tackle-assets

Config and credential helper

`eval/tackle/config.toml`: endpoint eval; Zen URL; chat completions; auth helper; model deepseek-v4.1-flash; defaults; no secret. `agentkit-credential-eval`: prints access_token from `OPENCODE_API_KEY`; no logging.


### harbor-configs

Job configs with inline local ACP agent

`eval/harbor/smoke.yaml` and `swebench.yaml`: built-in `acp`; `distribution.local.cmd` `/opt/tackle/agentkit-tackle`; stdio; config dir; db path; permission allow; `OPENCODE_API_KEY` env reference; no `model_name`; SWE-bench verifier untouched.


### just-recipes

Operator interface

`just eval smoke`; `just eval swebench`: `nix build` static path; mount JSON for binary; config and helper; `harbor run -c`; env key; no scripts or report.


### docs

Operating notes and pin record

Harbor/SDK versions; flake input; static target; mounted paths; `OPENCODE_API_KEY`; recipe commands; config model change; failure modes; SWE-bench dataset; cache and baseline in separate ADR.


## Data Flow

`nix develop` provides `harbor`. `just eval smoke` runs `nix build --no-link --print-out-paths` for the static `agentkit-tackle`; builds the `--mounts` JSON for that store path; `eval/tackle/config.toml`; and `eval/tackle/agentkit-credential-eval`; and invokes `harbor run -c eval/harbor/smoke.yaml --mounts <json>`. Harbor starts the task container; bind-mounts the binary at `/opt/tackle/agentkit-tackle`; config at `/opt/tackle/config/config.toml`; helper at `/usr/local/bin/agentkit-credential-eval`; starts the built-in ACP agent with the inline local definition; and runs the mounted binary with `stdio --config-dir /opt/tackle/config --db-path /tmp/tackle-sessions.db`. Tackle calls OpenCode Zen using `OPENCODE_API_KEY` through the helper; Harbor writes `result.json`; `agent/acp-events.jsonl`; and `agent/acp-summary.json`. `just eval swebench` does the same with `eval/harbor/swebench.yaml` over the SWE-bench Verified task source and committed instance list; the official task verifier writes reward; Harbor writes the same artifacts. Operators read Harbor's results and viewer; no custom report step exists.


## Deployment

Changes are confined to the Nix flake files; `eval/tackle`; `eval/harbor`; the `justfile`; and documentation. No crate; binary; release artifact; image Dockerfile; launcher or registry publication is added; no Tackle product change. The Nix lock carries Harbor; its Python dependencies and the static Tackle build; the eval files carry config and job definitions. Operators need Nix; Docker; and `OPENCODE_API_KEY` in the environment; `just eval` recipes resolve the Nix binary path and mount list. PR checks evaluate the flake and validate config and job files without Harbor or model calls. Live smoke and SWE-bench runs are manual or nightly. Documentation under `docs/docs/dev/tackle/` covers flake inputs; static package; mounted paths; Harbor job configs; the pinned Harbor and SDK versions; `OPENCODE_API_KEY`; `just eval` commands and artifact locations. SWE-bench dataset selection; image cache; trial count; baseline and CI budget remain the separate SWE-bench ADR.

