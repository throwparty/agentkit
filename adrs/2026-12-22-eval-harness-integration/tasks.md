# Evaluation setup for Tackle in Harbor — tasks

## Tasks

### T-001: [x] Package Harbor in Nix

Add Harbor as a pinned flake input and build its Python environment with uv2nix or an equivalent locked scheme; expose `harbor` in the devshell and record the version. Resolve Harbor 0.31.0's ACP runner imports by selecting a compatible Harbor and SDK pair or pinning what its container bootstrap installs. Document the tested versions.


| Field | Value |
|-------|-------|
| Success Criteria | `nix develop` provides `harbor --version` at the pinned version; the flake lock records the Harbor revision; the selected Harbor's ACP runner imports resolve in a task container or a mismatch fails naming both versions; Harbor is not patched in place. |
| Complexity | 🔴 High |
| Effort | 0.5-1d |
| Depends On |  |
| References | harbor-nix,pinned-runner,harbor-from-nix,runner-mismatch |

### T-002: [x] Build static agentkit-tackle with Nix

Nix builds `agentkit-tackle` statically for Linux from the unchanged workspace source; expose it as a Linux flake package and build it on demand in the evaluation recipes. No source under `crates/agentkit-tackle/` changes.


| Field | Value |
|-------|-------|
| Success Criteria | `nix build` produces the binary; `file` reports it statically linked; `agentkit-tackle --version` runs; the binary starts in a minimal container with no host libraries; the default devshell does not include the static binary; git shows no Tackle source changes. |
| Complexity | 🟡 Medium |
| Effort | 0.5-1d |
| Depends On |  |
| References | static-tackle,reproducible-inputs,static-tackle-ac,static-build-failure |

### T-003: [x] Commit Tackle config and credential helper

Add `eval/tackle/config.toml` with `credential_helper = "eval"`; `[endpoints.eval]` for OpenCode Zen; `wire_format = "openai-chat-completions"`; `auth = "helper"`; `models = ["deepseek-v4.1-flash"]`; `[defaults] model = "eval/deepseek-v4.1-flash"`. and `[turns] max_model_requests = 100`. Add executable `eval/tackle/agentkit-credential-eval` printing `access_token` from the container's `OPENCODE_API_KEY` carrier, with the host environment variable named in `eval/config.toml`.


| Field | Value |
|-------|-------|
| Success Criteria | The config parses with the expected endpoint, model, and turn cap; the helper returns the environment key and logs nothing; no secret appears in either file; changing the config changes the model for the next run. |
| Complexity | 🟢 Low |
| Effort | 1-2h |
| Depends On |  |
| References | tackle-config,secret-handling,model-change,config-helper-mounts,missing-key |

### T-004: [x] Add Harbor job configs

Add `eval/harbor/smoke.yaml` and `eval/harbor/swebench.yaml` using Harbor's built-in `acp` agent with an inline local agent definition. Set the command to `/opt/tackle/agentkit-tackle`; args `stdio --config-dir /opt/tackle/config --db-path /tmp/tackle-sessions.db`; `permission_mode=allow`; env `OPENCODE_API_KEY: ${OPENCODE_API_KEY}` and `UV_CONSTRAINT`; omit `model_name`. The SWE-bench config selects the SWE-bench Verified task source at a pinned dataset version and committed instance list.


| Field | Value |
|-------|-------|
| Success Criteria | Both job configs parse; the agent definition names the mounted paths; no key or model name is literal; the SWE-bench config leaves the task verifier untouched and names the instance list; Harbor accepts the config. |
| Complexity | 🟢 Low |
| Effort | 1-2h |
| Depends On | T-003 |
| References | harbor-job,swebench-job,artifacts,harbor-smoke,mount-missing |

### T-005: [x] Add just recipes for smoke and swebench

Add `just eval smoke` and `just eval swebench`. Each runs `nix build --no-link --print-out-paths` for the static binary; constructs the `--mounts` JSON binding the binary to `/opt/tackle/agentkit-tackle`; the config to `/opt/tackle/config/config.toml`; the helper to `/usr/local/bin/agentkit-credential-eval`; and `eval/harbor/uv-constraints.txt` to `/opt/tackle/uv-constraints.txt`; passes a unique timestamped Harbor job name so each run uses a fresh directory and keeps earlier results; then calls `harbor run -c <job> --mounts <json>` with `OPENCODE_API_KEY` resolved from the host environment variable named in `eval/config.toml`.


| Field | Value |
|-------|-------|
| Success Criteria | `just --list` shows both recipes; no new script or binary exists; a dry-run shows the four read-only mounts and the Nix store binary path; each run receives a unique job name and earlier results are retained; the key is only in the environment; the recipes do not duplicate the flake or SDK pins. |
| Complexity | 🟡 Medium |
| Effort | 2-4h |
| Depends On | T-001,T-002,T-003,T-004 |
| References | recipes,secret-handling,error-clarity,harbor-smoke,no-added-code |

### T-006: [x] Run live Harbor smoke

Run `just eval smoke` against a small Harbor task; inspect the mounted paths; confirm Harbor starts its ACP agent and Tackle completes a session; inspect `agent/acp-events.jsonl` and `agent/acp-summary.json`; record the result.


| Field | Value |
|-------|-------|
| Success Criteria | The trial completes; the binary exists at `/opt/tackle/agentkit-tackle`; config and helper are readable; `acp-events.jsonl` and `acp-summary.json` exist; `result.json` carries reward and timing; no secret appears in artifacts. |
| Complexity | 🟡 Medium |
| Effort | 2-4h |
| Depends On | T-005 |
| References | harbor-smoke,artifacts,config-helper-mounts,mount-missing,network-failure,missing-key |

### T-007: [x] Run SWE-bench smoke

Commit a small SWE-bench Verified instance list and run `just eval swebench` through Harbor's SWE-bench Verified tasks. Verify the task verifier applies the official test patch and grades with `swebench==4.0.3`; a known patch resolves or errors are recorded; save the calibration result for the separate SWE-bench ADR.


| Field | Value |
|-------|-------|
| Success Criteria | The committed subset runs trial by trial; rewards and errors are present in Harbor's `result.json` plus ACP artifacts; the official task verifier and grading are unmodified; the calibration record names the instance list and date. |
| Complexity | 🔴 High |
| Effort | 0.5-1d |
| Depends On | T-005 |
| References | swebench-job,swebench-task,swebench-failure,artifacts,error-clarity,network-failure |

### T-008: [x] Add PR-safe checks and docs

Add static checks that evaluate the flake and exercise the credential helper without Harbor or model calls. Write the docs page under `docs/docs/dev/tackle/` covering flake inputs; static package; mounted paths; job configs; pinned Harbor and SDK versions; `eval/config.toml` credential variable; recipes and artifacts.


| Field | Value |
|-------|-------|
| Success Criteria | The checks pass without Docker; Harbor or network and gate no live run; the docs name every file; path; command; version and credential variable; existing workspace tests and `acp-tck` pass. |
| Complexity | 🟡 Medium |
| Effort | 2-4h |
| Depends On | T-001,T-002,T-003,T-004 |
| References | pr-safe-checks,no-added-code,no-product-change,reproducible-inputs,pinned-errors,error-clarity |

### T-009: [x] Acceptance review

Run AC-001 through AC-007; run the workspace tests; `acp-tck` and architecture lint; verify git status only contains the intended Nix; eval and documentation files; record the results.


| Field | Value |
|-------|-------|
| Success Criteria | Every acceptance criterion passes or has a named gap; no file under `crates/agentkit-tackle/src` changed; no crate; script; CLI or launcher was added; workspace tests; `acp-tck` and architecture lint pass; the review records exact commands and outputs. |
| Complexity | 🟢 Low |
| Effort | 1-2h |
| Depends On | T-006,T-007,T-008 |
| References | harbor-from-nix,static-tackle-ac,harbor-smoke,swebench-task,config-helper-mounts,no-added-code,pinned-errors,no-product-change |

