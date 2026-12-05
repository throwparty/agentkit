#!/usr/bin/env bash
# Proves the Litterbox module boundary is load-bearing.
#
# Injects imports the contract, the CLI, the MCP server and the registry must
# never make, expects `arch-lint check` to fail for each, and restores the tree
# on every exit path.
set -euo pipefail

CURRENT_FILE=""
CURRENT_BACKUP=""

restore() {
  if [[ -n "$CURRENT_BACKUP" && -n "$CURRENT_FILE" ]]; then
    cp "$CURRENT_BACKUP" "$CURRENT_FILE"
    rm -f "$CURRENT_BACKUP"
  fi
}

trap restore EXIT INT TERM

check_clean() {
  if ! arch-lint check >/dev/null 2>&1; then
    echo "arch-lint fails on a clean tree; fix that first" >&2
    exit 1
  fi
}

plant() {
  local file="$1" line="$2" label="$3" rule="$4"
  local backup output
  backup="$(mktemp)"
  cp "$file" "$backup"
  CURRENT_FILE="$file"
  CURRENT_BACKUP="$backup"
  printf '\n%s\n' "$line" >>"$file"

  if output="$(arch-lint check 2>&1)"; then
    cp "$backup" "$file"
    rm -f "$backup"
    CURRENT_BACKUP=""
    echo "arch-lint accepted a $label import" >&2
    exit 1
  fi

  cp "$backup" "$file"
  rm -f "$backup"
  CURRENT_BACKUP=""

  if ! printf '%s' "$output" | grep -q "$rule"; then
    echo "arch-lint failed for an unexpected reason; wanted $rule:" >&2
    printf '%s\n' "$output" >&2
    exit 1
  fi

  echo "arch-lint rejected the planted $label import ($rule)"
}

check_clean

plant "crates/agentkit-litterbox/src/sandbox/mod.rs" \
  "use crate::backends::docker::BACKEND as _;" \
  "contract-to-backend" \
  "litterbox-contract"

plant "crates/agentkit-litterbox/src/cli.rs" \
  "use crate::backends::docker::BACKEND as _;" \
  "cli-to-backend" \
  "litterbox-cli"

plant "crates/agentkit-litterbox/src/cli.rs" \
  "use crate::vcs::git::GitVcs as _;" \
  "cli-to-git" \
  "litterbox-cli"

plant "crates/agentkit-litterbox/src/cli.rs" \
  "use crate::provision::resolve as _;" \
  "cli-to-provision" \
  "litterbox-cli"

plant "crates/agentkit-litterbox/src/mcp.rs" \
  "use crate::provision::resolve as _;" \
  "mcp-to-provision" \
  "litterbox-mcp"

plant "crates/agentkit-litterbox/src/mcp/error.rs" \
  "use crate::backends::docker::BACKEND as _;" \
  "mcp-error-to-backend" \
  "litterbox-mcp"

plant "crates/agentkit-litterbox/src/config.rs" \
  "use crate::backends::docker::BACKEND as _;" \
  "config-to-backend" \
  "litterbox-config"

plant "crates/agentkit-litterbox/src/config.rs" \
  "use crate::provision::resolve as _;" \
  "config-to-provision" \
  "litterbox-config"

plant "crates/agentkit-litterbox/src/sandbox/mod.rs" \
  "use crate::provision::resolve as _;" \
  "contract-to-provision" \
  "litterbox-contract"

plant "crates/agentkit-litterbox/src/backends/registry.rs" \
  "use crate::orchestrator::Sandboxes as _;" \
  "registry-to-orchestrator" \
  "litterbox-registry"

plant "crates/agentkit-litterbox/src/backends/registry.rs" \
  "use crate::provision::resolve as _;" \
  "registry-to-provision" \
  "litterbox-registry"

plant "crates/agentkit-litterbox/src/orchestrator/service/mod.rs" \
  "use crate::backends::docker::BACKEND as _;" \
  "orchestrator-to-backend" \
  "litterbox-orchestrator"

plant "crates/agentkit-litterbox/src/orchestrator/service/mod.rs" \
  "use crate::vcs::git::GitVcs as _;" \
  "orchestrator-to-git" \
  "litterbox-orchestrator"

plant "crates/agentkit-litterbox/src/orchestrator/service/mod.rs" \
  "use crate::vcs::git_common::IgnoreFiles as _;" \
  "orchestrator-to-git-common" \
  "litterbox-orchestrator"

plant "crates/agentkit-litterbox/src/vcs/git_common/mod.rs" \
  "use crate::vcs::git::GitVcs as _;" \
  "git-common-to-git" \
  "litterbox-vcs-git-common"

plant "crates/agentkit-litterbox/src/mcp.rs" \
  "use crate::vcs::git::GitVcs as _;" \
  "mcp-to-git" \
  "litterbox-mcp"

plant "crates/agentkit-litterbox/src/mcp.rs" \
  "use crate::vcs::git_common::IgnoreFiles as _;" \
  "mcp-to-git-common" \
  "litterbox-mcp"

plant "crates/agentkit-litterbox/src/vcs/git/mod.rs" \
  "use crate::vcs::jj::JjVcs as _;" \
  "git-to-jj" \
  "litterbox-vcs-git"

plant "crates/agentkit-litterbox/src/vcs/jj/mod.rs" \
  "use crate::vcs::git::GitVcs as _;" \
  "jj-to-git" \
  "litterbox-vcs-jj"

plant "crates/agentkit-litterbox/src/backends/docker/backend.rs" \
  "use crate::vcs::git::GitVcs as _;" \
  "backend-to-git" \
  "litterbox-backend-docker"

plant "crates/agentkit-litterbox/src/backends/docker/backend.rs" \
  "use crate::provision::resolve as _;" \
  "backend-to-provision" \
  "litterbox-backend-docker"

plant "crates/agentkit-litterbox/src/provision/resolve.rs" \
  "use crate::orchestrator::Sandboxes as _;" \
  "provision-to-orchestrator" \
  "litterbox-provision"

plant "crates/agentkit-litterbox/src/cli.rs" \
  "use crate::provision::prepare as _;" \
  "cli-to-prepare" \
  "litterbox-cli"

plant "crates/agentkit-litterbox/src/backends/docker/backend.rs" \
  "use crate::provision::kind as _;" \
  "backend-to-kinds" \
  "litterbox-backend-docker"

plant "crates/agentkit-litterbox/src/config.rs" \
  "use crate::provision::prepare as _;" \
  "config-to-prepare" \
  "litterbox-config"

plant "crates/agentkit-litterbox/src/provision/kind/mod.rs" \
  "use crate::orchestrator::Sandboxes as _;" \
  "kinds-to-orchestrator" \
  "litterbox-kinds"

plant "crates/agentkit-litterbox/src/provision/prepare/mod.rs" \
  "use crate::orchestrator::Sandboxes as _;" \
  "prepare-to-orchestrator" \
  "litterbox-prepare"

# The Nix development-shell layer and the compute providers are independent in
# both directions: a prepared devShell crosses to a backend as contributions,
# never as an import, and a backend never learns that Nix exists.

plant "crates/agentkit-litterbox/src/provision/prepare/mod.rs" \
  "use crate::backends::bubblewrap::BACKEND as _;" \
  "prepare-to-bubblewrap" \
  "Independent scopes litterbox-prepare and litterbox-backend-bubblewrap"

plant "crates/agentkit-litterbox/src/provision/kind/mod.rs" \
  "use crate::backends::bubblewrap::BACKEND as _;" \
  "kinds-to-bubblewrap" \
  "Scope \`litterbox-kinds\` may only depend on"

plant "crates/agentkit-litterbox/src/backends/bubblewrap/backend.rs" \
  "use crate::provision::prepare as _;" \
  "bubblewrap-to-prepare" \
  "Scope \`litterbox-backend-bubblewrap\` may only depend on"

plant "crates/agentkit-litterbox/src/backends/bubblewrap/backend.rs" \
  "use crate::provision::kind as _;" \
  "bubblewrap-to-kinds" \
  "must not depend on each other"


plant "crates/agentkit-litterbox/src/backends/seatbelt/mod.rs" \
  "use crate::orchestrator::Service as _;" \
  "seatbelt-to-orchestrator" \
  "litterbox-backend-seatbelt"

plant "crates/agentkit-litterbox/src/bin/litterbox-seatbelt-helper/main.rs" \
  "use crate::sandbox::contract::Backend as _;" \
  "helper-to-contract" \
  "litterbox-backend-seatbelt-helper"

# The service facade is the only surface of the service module, and its
# concerns are layered: operations may use shared helpers and the facade, the
# shared helpers may use the facade, and no concern may name another.

plant "crates/agentkit-litterbox/src/cli.rs" \
  "use crate::orchestrator::service::create as _;" \
  "cli-to-service-concern" \
  "litterbox-cli"

plant "crates/agentkit-litterbox/src/mcp.rs" \
  "use crate::orchestrator::service::refs as _;" \
  "mcp-to-service-concern" \
  "litterbox-mcp"

plant "crates/agentkit-litterbox/src/compose.rs" \
  "use crate::orchestrator::service::delete as _;" \
  "compose-to-service-concern" \
  "litterbox-compose"

plant "crates/agentkit-litterbox/src/orchestrator/service/tool.rs" \
  "use crate::orchestrator::service::delete as _;" \
  "service-operation-to-operation" \
  "Independent scopes"

plant "crates/agentkit-litterbox/src/orchestrator/service/refs.rs" \
  "use crate::orchestrator::service::create as _;" \
  "service-shared-to-operation" \
  "service-layers"

# The jj facade is the only jj surface, and its concerns share ops without
# importing one another.

plant "crates/agentkit-litterbox/src/compose.rs" \
  "use crate::vcs::jj::refs as _;" \
  "compose-to-jj-concern" \
  "litterbox-compose"

plant "crates/agentkit-litterbox/src/vcs/jj/tree.rs" \
  "use crate::vcs::jj::refs as _;" \
  "jj-concern-to-concern" \
  "Independent scopes"

plant "crates/agentkit-litterbox/src/vcs/jj/ops.rs" \
  "use crate::vcs::jj::refs as _;" \
  "jj-ops-to-concern" \
  "litterbox-jj-ops"

# The MCP facade is the only surface, leaf concerns stay leaves, and each
# layer names only the modules it needs.

plant "crates/agentkit-litterbox/src/cli.rs" \
  "use crate::mcp::tools as _;" \
  "cli-to-mcp-concern" \
  "litterbox-cli"

plant "crates/agentkit-litterbox/src/mcp/server.rs" \
  "use crate::mcp::args as _;" \
  "mcp-server-to-args" \
  "litterbox-mcp-server"

plant "crates/agentkit-litterbox/src/mcp/sandbox_tools.rs" \
  "use crate::mcp::payload as _;" \
  "mcp-sandbox-tools-to-payload" \
  "litterbox-mcp-sandbox-tools"

plant "crates/agentkit-litterbox/src/mcp/args.rs" \
  "use crate::mcp::payload as _;" \
  "mcp-args-to-payload" \
  "Independent scopes"
