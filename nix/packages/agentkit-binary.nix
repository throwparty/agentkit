{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  dbus,
  openssl,
  pkgsStatic,
  cargo-zigbuild,
  zig,
  src,
  lockFile,
  crate,
  binary,
  extraBins ? [ ],
  static ? false,
  cargoLockOutputHashes ? { },
  description ? "AgentKit ${lib.removePrefix "agentkit-" binary} binary",
}:
let
  bins = [ binary ] ++ extraBins;
  pname = if static then "${binary}-static" else binary;
  slug = lib.removePrefix "agentkit-" binary;
  staticTarget =
    if stdenv.hostPlatform.isAarch64 then
      "aarch64-unknown-linux-musl"
    else
      "x86_64-unknown-linux-musl";
  staticLibs = [
    pkgsStatic.dbus
    pkgsStatic.openssl
  ];
  buildInputs = if static then staticLibs else [ dbus openssl ];
  nativeBuildInputs =
    [ pkg-config ]
    ++ lib.optionals static (
      [
        cargo-zigbuild
        zig
      ]
      ++ staticLibs
    );
  cargoBuildFlags = [ "-p" crate ] ++ lib.concatMap (bin: [ "--bin" bin ]) bins;
in
rustPlatform.buildRustPackage (
  {
    inherit
      pname
      src
      buildInputs
      nativeBuildInputs
      cargoBuildFlags
      ;
    version = "0.1.0";
    cargoLock = {
      lockFile = lockFile;
      outputHashes = cargoLockOutputHashes;
    };
    doCheck = false;
    meta = {
      inherit description;
      homepage = "https://agentkit.throw.party/docs/user/${slug}/";
      license = lib.licenses.asl20;
      mainProgram = binary;
    };
  }
  // lib.optionalAttrs static {
    env = {
      PKG_CONFIG_ALLOW_CROSS = "1";
      PKG_CONFIG_PATH = lib.concatStringsSep ":" [
        "${pkgsStatic.dbus.dev}/lib/pkgconfig"
        "${pkgsStatic.openssl.dev}/lib/pkgconfig"
      ];
    };
    buildPhase = ''
      runHook preBuild
      export HOME="$TMPDIR"
      export XDG_CACHE_HOME="$TMPDIR/.cache"
      export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-cache"
      cargo zigbuild --offline --release -j "$NIX_BUILD_CORES" \
        -p ${crate} ${lib.concatMapStringsSep " " (bin: "--bin ${bin}") bins} \
        --target ${staticTarget}
      runHook postBuild
    '';
    installPhase = ''
      runHook preInstall
      ${lib.concatMapStringsSep "\n" (
        bin: ''install -Dm755 "target/${staticTarget}/release/${bin}" "$out/bin/${bin}"''
      ) bins}
      runHook postInstall
    '';
    dontPatchELF = true;
  }
)
