# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

{
  pkgs,
  plugin,
  pluginSrc,
  testProject,
  nix,
}:

pkgs.runCommand "cargo-nix-plugin-executable-targets-test"
  {
    nativeBuildInputs = [
      nix
      pkgs.jq
    ];
    requiredSystemFeatures = [ "recursive-nix" ];
  }
  ''
    export HOME=$(mktemp -d)

    cargoNixExpr='
      let
        pkgs = import ${pkgs.path} { system = "${pkgs.stdenv.hostPlatform.system}"; };
      in import ${pluginSrc}/lib {
        inherit pkgs;
        src = ${testProject};
        metadata = builtins.readFile "${testProject}/metadata.json";
        cargoLock = builtins.readFile "${testProject}/Cargo.lock";
      }
    '

    lockfileCargoNixExpr='
      let
        pkgs = import ${pkgs.path} { system = "${pkgs.stdenv.hostPlatform.system}"; };
      in import ${pluginSrc}/lib {
        inherit pkgs;
        src = ${testProject};
        rootFeatures = [ "executable-app/example-feature" ];
      }
    '

    instantiate() {
      nix-instantiate \
        --option plugin-files "${plugin}/lib/nix/plugins" \
        --expr "$1"
    }

    bins=$(nix-instantiate --eval --strict \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "builtins.attrNames ($cargoNixExpr).workspaceMembers.executable-app.executableTargets.bins")
    examples=$(nix-instantiate --eval --strict \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "builtins.attrNames ($cargoNixExpr).workspaceMembers.executable-app.executableTargets.examples")
    [[ "$bins" == '[ "first-bin" "second-bin" ]' ]]
    [[ "$examples" == '[ "dev-example" ]' ]]

    targetInventoryExpr='c: let package = builtins.getAttr c.resolved.workspaceMembers.executable-app c.resolved.crates; in { bins = package.crateBin; examples = package.crateExample; }'
    metadataTargetInventory=$(nix-instantiate --eval --strict --json \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "($targetInventoryExpr) ($cargoNixExpr)")
    lockfileTargetInventory=$(nix-instantiate --eval --strict --json --read-write-mode \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "($targetInventoryExpr) ($lockfileCargoNixExpr)")
    [[ "$lockfileTargetInventory" == "$metadataTargetInventory" ]]

    first_drv=$(instantiate "($cargoNixExpr).workspaceMembers.executable-app.executableTargets.bins.first-bin")
    second_drv=$(instantiate "($cargoNixExpr).workspaceMembers.executable-app.executableTargets.bins.second-bin")
    example_drv=$(instantiate "($cargoNixExpr).workspaceMembers.executable-app.executableTargets.examples.dev-example")
    [[ "$first_drv" != "$second_drv" && "$first_drv" != "$example_drv" && "$second_drv" != "$example_drv" ]]

    first_out=$(nix-store --realize "$first_drv")
    second_out=$(nix-store --realize "$second_drv")
    example_out=$(nix-store --realize "$example_drv")

    [[ "$($first_out/bin/first-bin)" == "first-bin" ]]
    [[ ! -e "$first_out/bin/second-bin" && ! -e "$first_out/bin/dev-example" ]]
    [[ "$($second_out/bin/second-bin)" == "second-bin" ]]
    [[ ! -e "$second_out/bin/first-bin" && ! -e "$second_out/bin/dev-example" ]]
    [[ "$($example_out/bin/dev-example)" == "app-library:dev-dependency" ]]
    [[ ! -e "$example_out/bin/first-bin" && ! -e "$example_out/bin/second-bin" ]]

    app_lib_drv=$(instantiate "let c = ($cargoNixExpr); in builtins.getAttr c.resolved.workspaceMembers.executable-app c.builtCrates.cratesLibOnly")
    support_lib_drv=$(instantiate "let c = ($cargoNixExpr); in builtins.getAttr c.resolved.workspaceMembers.example-support c.builtCrates.cratesLibOnly")
    app_lib=$(nix-store --realize "$app_lib_drv" | grep -- '-lib$')
    support_lib=$(nix-store --realize "$support_lib_drv" | grep -- '-lib$')
    nix-store --query --references "$first_out" | grep -Fx "$app_lib"
    if nix-store --query --references "$first_out" | grep -Fx "$support_lib"; then
      echo "binary target unexpectedly retained the example dev-dependency" >&2
      exit 1
    fi
    nix-store --query --references "$example_out" | grep -Fx "$app_lib"
    nix-store --query --references "$example_out" | grep -Fx "$support_lib"

    touch "$out"
  ''
