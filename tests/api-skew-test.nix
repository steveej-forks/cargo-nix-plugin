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
