{
  pkgs,
  system,
  throwparty,
  rustToolchain,
  archLint,
  acpTck,
  harborEnv,
}:
let
  inherit (pkgs.lib) getExe getExe';
  inherit (throwparty.devShells.${system}) commonTools githubActions nodejs_24;
  inherit (throwparty.lib) mergeShells mkToolVersions;
  inherit (pkgs)
    bats
    cargo-auditable
    cargo-binstall
    cargo-deny
    cargo-zigbuild
    cosign
    dbus
    goreleaser
    jujutsu
    mold
    nixfmt
    openssl
    otel-desktop-viewer
    pkg-config
    prettier
    python3
    rustup
    sccache
    shellcheck
    syft
    toml-sort
    yq-go
    zig
    ;
  mingwBinutils = pkgs.pkgsCross.mingwW64.buildPackages.binutils;
  # mdformat with the frontmatter plugin: without it mdformat
  # rewrites `---` YAML frontmatter into a heading, corrupting
  # definition files (personas, actors, prompts).
  mdformat = pkgs.mdformat.withPlugins (ps: [ ps.mdformat-frontmatter ]);
  rustup-wrapped = pkgs.writeShellScriptBin "rustup" "
    case \"\${1}_\${2}_\" in
      target_add_|target_install_) exit 0 ;;
      *) exec ${pkgs.rustup}/bin/rustup \"\$@\" ;;
    esac
  ";
  rustToolVersions = mkToolVersions {
    inherit pkgs;
    name = "default";
    commands = ''
      ${getExe mdformat} --version
      ${getExe nixfmt} --version
      ${getExe openssl} version
      ${getExe otel-desktop-viewer} --version
      ${getExe python3} --version
      ${getExe' rustToolchain "cargo"} --version
      printf "goreleaser %s\n" "$(${getExe goreleaser} --version | grep GitVersion | awk '{print $2}')"
      printf "pkg-config %s\n" "$(${getExe pkg-config} --version | head -n 1)"
      ${getExe' rustToolchain "rustc"} --version
      ${getExe bats} --version
      printf "cargo-binstall %s\n" "$(${getExe cargo-binstall} --version 2>/dev/null || true)"
      printf "cargo-zigbuild %s\n" "$(${getExe cargo-zigbuild} --version 2>/dev/null || true)"
      ${getExe cosign} --version
      printf "prettier %s\n" "$(${getExe prettier} --version)"
      ${getExe syft} --version
      printf "shellcheck %s\n" "$(${getExe shellcheck} --version | grep '^version:' | awk '{print $2}')"
      printf "toml-sort %s\n" "$(${getExe toml-sort} --version)"
      printf "yq %s\n" "$(${getExe yq-go} --version 2>/dev/null || true)"
      ${getExe zig} version
    '';
  };
  rustShell = pkgs.mkShell {
    nativeBuildInputs = [
      acpTck
      archLint
      bats
      cargo-auditable
      cargo-binstall
      cargo-deny
      cargo-zigbuild
      cosign
      goreleaser
      jujutsu
      mdformat
      mingwBinutils
      mold
      nixfmt
      otel-desktop-viewer
      pkg-config
      prettier
      python3
      rustToolchain
      rustup-wrapped
      sccache
      shellcheck
      syft
      toml-sort
      yq-go
      zig
    ]
    # Harbor is evaluation-only Linux tooling; its Python environment pulls
    # litellm, whose current release has no macOS wheels.
    ++ pkgs.lib.optionals pkgs.stdenv.isLinux [ harborEnv ]
    ++ pkgs.lib.optionals pkgs.stdenv.isLinux [ pkgs.bubblewrap ];
    buildInputs = [
      dbus
      openssl
    ]
    # GUI evaluation inputs (adrs/2026-11-30-rust-ui-framework-eval).
    # They are Linux-only: their packages are marked unsupported on
    # Darwin, and a shell that names them fails to evaluate there.
    ++ pkgs.lib.optionals pkgs.stdenv.isLinux (
      with pkgs;
      [
        wayland
        wayland-protocols
        libxkbcommon
        vulkan-loader
        mesa
        fontconfig
        libxcb
        xorg.libX11
        xorg.libXcursor
        xorg.libXi
        xorg.libXrandr
        grim
        wtype
      ]
    );
    shellHook =
      let
        # Embed Nix library paths in RPATH of cargo-built binaries so
        # they can find Nix-provided shared libs (e.g. libdbus-1.so.3
        # for agentkit-credential-keychain) at runtime without setting
        # LD_LIBRARY_PATH globally (which breaks system binaries like git).
        rpathFlags = pkgs.lib.concatMapStringsSep " " (p: "-C link-arg=-Wl,-rpath,${p}") (
          pkgs.lib.splitString ":" (
            pkgs.lib.makeLibraryPath (
              [
                dbus
                openssl
              ]
              # GUI evaluation: winit and wgpu load these at runtime.
              ++ pkgs.lib.optionals pkgs.stdenv.isLinux [
                pkgs.libxkbcommon
                pkgs.wayland
                pkgs.vulkan-loader
                pkgs.mesa
                pkgs.fontconfig
                pkgs.freetype
              ]
            )
          )
        );
      in
      ''
        cat ${rustToolVersions}
        export RUSTUP_HOME="$PWD/.rustup"
        export CARGO_HOME="$PWD/.cargo"
        export RUSTFLAGS="${rpathFlags}''${RUSTFLAGS:+ $RUSTFLAGS}"
        mkdir -p "$RUSTUP_HOME" "$CARGO_HOME"
        rustup toolchain link nix "$(dirname "$(readlink -f "$(type -P rustc)")")/.."
        rustup default nix
        export PATH="$CARGO_HOME/bin:$PATH"
      '';
  };
in
mergeShells [
  commonTools
  githubActions
  nodejs_24
  rustShell
]
