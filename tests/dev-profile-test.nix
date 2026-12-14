# SPDX-License-Identifier: Apache-2.0

{
  pkgs,
  plugin,
  pluginSrc,
  nix,
  testProject,
}:

pkgs.runCommand "cargo-nix-dev-profile-test"
  {
    nativeBuildInputs = [
      nix
      pkgs.cargo
      pkgs.rustc
      pkgs.stdenv.cc
    ];
    requiredSystemFeatures = [ "recursive-nix" ];
  }
  ''
    nix-instantiate --eval --strict --expr '
      let
        pkgs = import ${pkgs.path} { system = "${pkgs.stdenv.hostPlatform.system}"; };
        manifest = builtins.fromTOML (builtins.readFile ${testProject}/Cargo.toml);
        resolve = delta: import ${pluginSrc}/lib/cargo-dev-profile.nix {
          inherit (pkgs) lib;
          name = "fast-dev";
          manifest = pkgs.lib.recursiveUpdate manifest { profile.fast-dev = delta; };
        } { package = "profile-root"; isWorkspaceMember = true; isBuildDependency = false; };
      in
      assert resolve { incremental = true; } == resolve { incremental = false; };
      assert !(builtins.tryEval (builtins.deepSeq (resolve { strip = "symbols"; }) true)).success;
      true
    ' | grep -x true

    export HOME=$(mktemp -d)
    export CARGO_TARGET_DIR="$TMPDIR/native-target"
    cargo test --locked --profile fast-dev --manifest-path ${testProject}/Cargo.toml
    metadata=$(mktemp)
    cargo metadata --locked --format-version 1 --manifest-path ${testProject}/Cargo.toml > "$metadata"
    drv=$(nix-instantiate --option plugin-files "${plugin}/lib/nix/plugins" \
      --argstr cargoMetadata "$(< "$metadata")" --expr "{ cargoMetadata }:
      let pkgs = import ${pkgs.path} { system = \"${pkgs.stdenv.hostPlatform.system}\"; };
      in (import ${pluginSrc}/lib {
        inherit pkgs;
        src = ${testProject};
        cargoLock = builtins.readFile (${testProject} + \"/Cargo.lock\");
        metadata = cargoMetadata;
        cargoProfile = \"fast-dev\";
        rootPackages = [ \"profile-root\" ];
        testRoots = true;
      }).workspaceMembers.profile-root.nextestRun")
    report=$(nix-store --realize "$drv")
    grep -F development_profile_matches_cargo "$report"
    touch "$out"
  ''
