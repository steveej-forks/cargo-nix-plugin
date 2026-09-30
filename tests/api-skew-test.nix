# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

{
  pkgs,
  plugin,
  nix,
  pluginSrc,
  sampleProject,
}:
pkgs.runCommand "cargo-nix-plugin-api-skew-test"
  {
    nativeBuildInputs = [ nix ];
  }
  ''
    export NIX_STORE_DIR=$TMPDIR/nix/store
    export NIX_STATE_DIR=$TMPDIR/nix/var
    export NIX_LOG_DIR=$TMPDIR/nix/log
    mkdir -p "$NIX_STORE_DIR" "$NIX_STATE_DIR" "$NIX_LOG_DIR"

    matching_expr='let
      pkgs = import ${pkgs.path} {};
      cargoNix = import ${pluginSrc}/lib {
        inherit pkgs;
        src = ${sampleProject};
      };
    in cargoNix.resolved.apiLevel == 5'
    nix-instantiate --eval --strict --read-write-mode \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "$matching_expr" > matching.out
    grep -Fx true matching.out

    context_expr='let
      pkgs = import ${pkgs.path} {};
      capture = args: args // {
        override = more: capture (args // more);
        overrideAttrs = update: capture (args // update args);
      };
      cargoNix = import ${pluginSrc}/lib {
        inherit pkgs;
        src = ${pluginSrc}/rust/tests/fixtures/context-workspace;
        rootPackages = [ "root" ];
        noDefaultFeatures = true;
        buildRustCrateForPkgs = _cratePkgs: _base: { isHost ? false }: args:
          capture (args // { inherit isHost; });
      };
      root = cargoNix.workspaceMembers.root.build;
      targetMiddle = builtins.head root.dependencies;
      hostMiddle = builtins.head root.buildDependencies;
      targetBuild = builtins.head targetMiddle.buildDependencies;
      hostBuild = builtins.head hostMiddle.buildDependencies;
    in
      targetMiddle.crateName == "middle"
      && targetMiddle.isHost == false
      && targetMiddle.features == [ "target-mode" ]
      && targetBuild.crateName == "target-build"
      && hostMiddle.crateName == "middle"
      && hostMiddle.isHost == true
      && hostMiddle.features == [ "host-mode" ]
      && hostBuild.crateName == "host-build"'
    nix-instantiate --eval --strict --read-write-mode \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "$context_expr" > context.out
    grep -Fx true context.out

    proc_macro_root_expr='let
      pkgs = import ${pkgs.path} {};
      capture = args: args // {
        override = more: capture (args // more);
        overrideAttrs = update: capture (args // update args);
      };
      cargoNix = import ${pluginSrc}/lib {
        inherit pkgs;
        src = ${pluginSrc}/rust/tests/fixtures/proc-macro-workspace;
        rootPackages = [ "macro" ];
        rootFeatures = [ "macro/with-marker" ];
        noDefaultFeatures = true;
        buildRustCrateForPkgs = _cratePkgs: _base: { isHost ? false }: args:
          capture (args // { inherit isHost; });
      };
      root = cargoNix.workspaceMembers.macro.build;
      marker = builtins.head root.dependencies;
      clippyRoot = cargoNix.clippy.workspaceMembers.macro.build;
    in
      root.crateName == "macro"
      && root.procMacro
      && root.isHost
      && root.features == [ "with-marker" ]
      && marker.crateName == "marker"
      && marker.isHost
      && clippyRoot.isHost
      && clippyRoot.features == [ "with-marker" ]'
    nix-instantiate --eval --strict --read-write-mode \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "$proc_macro_root_expr" > proc-macro-root.out
    grep -Fx true proc-macro-root.out

    grep -F 'crateInfo.hostBuildDependencies else crateInfo.buildDependencies' \
      ${pluginSrc}/lib/default.nix
    grep -F 'crateInfo.hostResolvedFeatures else crateInfo.resolvedDefaultFeatures' \
      ${pluginSrc}/lib/default.nix
    if grep -E 'host(BuildDependencies|ResolvedFeatures)[[:space:]]+or' \
      ${pluginSrc}/lib/default.nix
    then
      echo "host context fields must remain required" >&2
      exit 1
    fi

    cp -R ${pluginSrc} mismatched-source
    chmod -R u+w mismatched-source
    substituteInPlace mismatched-source/lib/default.nix \
      --replace-fail 'apiLevel = 5;' 'apiLevel = 6;'

    mismatched_expr='let
      pkgs = import ${pkgs.path} {};
      cargoNix = import ./mismatched-source/lib {
        inherit pkgs;
        src = ${sampleProject};
      };
    in cargoNix.resolved.apiLevel == 5'
    if nix-instantiate --eval --strict --read-write-mode \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "$mismatched_expr" > mismatched.out 2> mismatched.err
    then
      echo "mismatched wrapper and plugin API levels were accepted" >&2
      exit 1
    fi
    grep -F "cargo-nix-plugin: API level mismatch" mismatched.err

    touch "$out"
  ''
