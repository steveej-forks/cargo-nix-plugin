{
  pkgs,
  comparePlugin ? false,
}:
let
  inherit (pkgs) lib;
  absent = builtins.removeAttrs builtins [
    "resolveCargoWorkspace"
    "cargoNixApiLevel"
  ];
  fallbackLib = builtins.scopedImport { builtins = absent; } ../lib;
  pluginLib = import ../lib;
  inherit
    (import ./offline-build-test.nix {
      inherit pkgs;
      inherit (pkgs) nix;
      plugin = null;
      pluginSrc = ../.;
      sampleProject = ./sample-project;
    })
    cargoHome
    ;
  emptyCache = pkgs.runCommand "cargo-nix-empty-registry" { } ''mkdir -p "$out"'';
  mirrorCache = pkgs.runCommand "cargo-nix-mirror-registry" { } ''
    mkdir -p "$out"
    cp -r ${cargoHome}/. "$out/"
    chmod -R u+w "$out"
    mv "$out"/registry/index/index.crates.io-1949cf8c6b5b557f \
      "$out"/registry/index/mirror.example-703b4cedab815fb0
  '';
  gitSources = {
    "file:///fake-git-repo#0000000000000000000000000000000000000000" = "${./fake-git-repo}";
  };
  crossPkgs = import pkgs.path {
    localSystem = pkgs.stdenv.buildPlatform.system;
    crossSystem = if pkgs.stdenv.hostPlatform.isAarch64 then "x86_64-linux" else "aarch64-linux";
  };
  fixtures = {
    registry = {
      src = ./sample-project;
      inherit cargoHome;
    };
    selected-root = {
      src = ./sample-project;
      inherit cargoHome;
      rootPackages = [ "sample-lib" ];
      rootFeatures = [ "all-features-probe" ];
    };
    mirror = {
      src = ./sample-project;
      cargoHome = mirrorCache;
      cratesIoIndex = "sparse+https://mirror.example/index/";
      clippyAllFeatures = true;
    };
    all-features = {
      src = ./sample-project;
      inherit cargoHome;
      clippyAllFeatures = true;
    };
    features = {
      src = ../rust/tests/fixtures/sample-project-features;
      cargoHome = emptyCache;
      rootFeatures = [ "gated-dep" ];
      noDefaultFeatures = true;
    };
    path = {
      src = ../rust/tests/fixtures/sample-path-dep;
      cargoHome = emptyCache;
    };
    git = {
      src = ./git-consumer;
      cargoHome = emptyCache;
      inherit gitSources;
    };
    cross = {
      pkgs = crossPkgs;
      src = ./sample-project;
      inherit cargoHome;
      procMacroCrates = [ "serde_derive" ];
    };
    overrides = {
      src = ./sample-project;
      inherit cargoHome;
      crateOverrides.sample-lib = attrs: {
        extraRustcOpts = (attrs.extraRustcOpts or [ ]) ++ [ "--cfg=fallback_fixture" ];
      };
    };
  };
  evaluate =
    args:
    let
      input = {
        inherit pkgs;
      }
      // args;
      fallback = fallbackLib (input // { fallbackMode = "cargo-nix-fallback"; });
      reference = pluginLib input;
      derivations = result: {
        workspace = lib.mapAttrs (
          _: member: builtins.unsafeDiscardStringContext member.build.drvPath
        ) result.workspaceMembers;
        clippy = lib.mapAttrs (
          _: member: builtins.unsafeDiscardStringContext member.build.drvPath
        ) result.clippy.workspaceMembers;
      };
      result = {
        graph = fallback.resolved;
        drvs = derivations fallback;
      };
    in
    assert fallback.selectedResolverApiLevel == fallback.apiLevel;
    assert fallback.resolverApiLevel == 0;
    assert !(builtins.hasContext (builtins.toJSON result));
    assert comparePlugin -> result.graph == reference.resolved;
    assert comparePlugin -> result.drvs == derivations reference;
    result;
in
{
  inherit cargoHome emptyCache;
  cases = lib.mapAttrs (_: evaluate) fixtures;
}
