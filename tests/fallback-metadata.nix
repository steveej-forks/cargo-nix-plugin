{ pkgs }:
let
  absent = builtins.removeAttrs builtins [
    "resolveCargoWorkspace"
    "cargoNixApiLevel"
  ];
  cargoNix = (builtins.scopedImport { builtins = absent; } ../lib) {
    inherit pkgs;
    fallbackMode = "cargo-nix-fallback";
    metadata = builtins.readFile ./sample-project/metadata.json;
    cargoLock = builtins.readFile ./sample-project/Cargo.lock;
    src = ./sample-project;
  };
in
assert cargoNix.selectedResolverApiLevel == cargoNix.apiLevel;
assert cargoNix.resolverApiLevel == 0;
assert builtins.length (builtins.attrNames cargoNix.resolved.workspaceMembers) > 0;
assert !(builtins.hasContext (builtins.toJSON cargoNix.resolved));
cargoNix.resolved
