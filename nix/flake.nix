{
  description = "throwparty/agentkit";
  inputs = {
    # acp-tck is a plain source tree, not a flake; uv2nix resolves its
    # committed uv.lock into a hermetic Python environment.
    acp-tck = {
      url = "github:agentclientprotocol/acp-tck";
      flake = false;
    };
    # Harbor is a plain source tree, not a flake; uv2nix resolves its
    # committed uv.lock into a hermetic Python environment.
    harbor = {
      url = "github:harbor-framework/harbor/v0.31.0";
      flake = false;
    };
    flake-utils.url = "github:numtide/flake-utils";
    naersk = {
      url = "github:nix-community/naersk";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    nixpkgs.url = "github:NixOS/nixpkgs/release-26.05";
    pyproject-build-systems = {
      url = "github:pyproject-nix/build-system-pkgs";
      inputs.pyproject-nix.follows = "pyproject-nix";
      inputs.uv2nix.follows = "uv2nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    pyproject-nix = {
      url = "github:pyproject-nix/pyproject.nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    throwparty = {
      url = "git+ssh://git@github.com/throwparty/nix";
      inputs = {
        flake-utils.follows = "flake-utils";
        nixpkgs.follows = "nixpkgs";
      };
    };
    uv2nix = {
      url = "github:pyproject-nix/uv2nix";
      inputs.pyproject-nix.follows = "pyproject-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };
  outputs =
    {
      acp-tck,
      flake-utils,
      harbor,
      naersk,
      nixpkgs,
      pyproject-build-systems,
      pyproject-nix,
      rust-overlay,
      self,
      throwparty,
      uv2nix,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [
            (import rust-overlay)
            throwparty.overlays.default
          ];
        };
        inherit (pkgs) lib;
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          targets = [
            "wasm32-wasip1"
            "x86_64-apple-darwin"
            "x86_64-pc-windows-gnu"
            "aarch64-unknown-linux-gnu"
            "aarch64-apple-darwin"
            "x86_64-unknown-linux-musl"
            "aarch64-unknown-linux-musl"
          ];
        };
        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };
        naersk' = pkgs.callPackage naersk {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };
        archLint = pkgs.callPackage ./packages/arch-lint.nix {
          naersk = naersk';
        };
        acpTck = pkgs.callPackage ./packages/python-env.nix {
          inherit pkgs pyproject-build-systems pyproject-nix uv2nix;
          python = pkgs.python314;
          pname = "acp-tck-env";
          workspaceRoot = acp-tck;
        };
        harborEnv = pkgs.callPackage ./packages/python-env.nix {
          inherit pkgs pyproject-build-systems pyproject-nix uv2nix;
          python = pkgs.python314;
          pname = "harbor-env";
          workspaceRoot = harbor;
          dependencies = {
            harbor = [ ];
          };
        };
        agentkitSource = lib.fileset.toSource {
          root = ../.;
          fileset = lib.fileset.unions [
            ../Cargo.toml
            ../Cargo.lock
            ../crates
          ];
        };
        cargoLockOutputHashes = {
          "sqlx-0.9.0" = "sha256-Q+EgBC5g/YcZ89bUBbB7acMjQIpHWawfm4oqKOOM+pg=";
        };
        mkAgentkit = args: pkgs.callPackage ./packages/agentkit-binary.nix (
          {
            src = agentkitSource;
            lockFile = ../Cargo.lock;
            inherit rustPlatform cargoLockOutputHashes;
          }
          // args
        );
        agentkitPackages =
          {
            agentkit-lens = mkAgentkit {
              crate = "agentkit-lens";
              binary = "agentkit-lens";
              description = "MCP server for web search and URL fetching";
            };
            agentkit-litterbox = mkAgentkit {
              crate = "agentkit-litterbox";
              binary = "agentkit-litterbox";
              description = "MCP server for sandboxed agent development";
              extraBins = lib.optionals pkgs.stdenv.isDarwin [ "litterbox-seatbelt-helper" ];
            };
            agentkit-switchboard = mkAgentkit {
              crate = "agentkit-switchboard";
              binary = "agentkit-switchboard";
              description = "Local model gateway and credential broker";
            };
            agentkit-tackle = mkAgentkit {
              crate = "agentkit-tackle";
              binary = "agentkit-tackle";
              description = "Agent Client Protocol coding agent";
            };
          }
          // lib.optionalAttrs pkgs.stdenv.isLinux {
            agentkit-lens-static = mkAgentkit {
              crate = "agentkit-lens";
              binary = "agentkit-lens";
              description = "Statically linked MCP server for web search and URL fetching";
              static = true;
            };
            agentkit-litterbox-static = mkAgentkit {
              crate = "agentkit-litterbox";
              binary = "agentkit-litterbox";
              description = "Statically linked MCP server for sandboxed agent development";
              static = true;
            };
            agentkit-switchboard-static = mkAgentkit {
              crate = "agentkit-switchboard";
              binary = "agentkit-switchboard";
              description = "Statically linked local model gateway and credential broker";
              static = true;
            };
            agentkit-tackle-static = mkAgentkit {
              crate = "agentkit-tackle";
              binary = "agentkit-tackle";
              description = "Tackle statically linked for Harbor evaluation containers";
              static = true;
            };
          };
      in
      {
        devShells.default = pkgs.callPackage ./devshell.nix {
          inherit
            pkgs
            system
            throwparty
            rustToolchain
            archLint
            acpTck
            harborEnv
            ;
        };
        packages = agentkitPackages;
        checks = {
          inherit (agentkitPackages)
            agentkit-lens
            agentkit-litterbox
            agentkit-switchboard
            agentkit-tackle
            ;
        };
      }
    )
    // {
      overlays.default = final: prev: {
        inherit (self.packages.${final.system})
          agentkit-lens
          agentkit-litterbox
          agentkit-switchboard
          agentkit-tackle
          ;
      }
      // nixpkgs.lib.optionalAttrs final.stdenv.isLinux {
        inherit (self.packages.${final.system})
          agentkit-lens-static
          agentkit-litterbox-static
          agentkit-switchboard-static
          agentkit-tackle-static
          ;
      };
    };
}
