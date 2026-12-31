{
  lib,
  pkgs,
  python,
  pyproject-build-systems,
  pyproject-nix,
  uv2nix,
  workspaceRoot,
  pname,
  dependencies ? null,
}:
let
  workspace = uv2nix.lib.workspace.loadWorkspace {
    workspaceRoot = toString workspaceRoot;
  };
  selectedDependencies =
    if dependencies == null then workspace.deps.default else dependencies;
  pythonSet =
    (pkgs.callPackage pyproject-nix.build.packages {
      python = python;
    }).overrideScope
      (
        lib.composeManyExtensions [
          pyproject-build-systems.overlays.default
          (workspace.mkPyprojectOverlay { sourcePreference = "wheel"; })
        ]
      );
in
pythonSet.mkVirtualEnv pname selectedDependencies
