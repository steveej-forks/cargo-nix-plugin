# Copyright 2026 Anthropic, PBC
# SPDX-License-Identifier: Apache-2.0

# End-to-end test for library, integration, and opt-in example harnesses.
{
  pkgs,
  plugin,
  pluginSrc,
  sampleProject,
  nix,
}:

pkgs.runCommand "cargo-nix-plugin-nextest-run-test"
  {
    nativeBuildInputs = [ nix ];
    requiredSystemFeatures = [ "recursive-nix" ];
  }
  ''
    export HOME=$(mktemp -d)

    cargoNixExpr='
      let
        pkgs = import ${pkgs.path} { system = "${pkgs.stdenv.hostPlatform.system}"; };
      in import ${pluginSrc}/lib {
        inherit pkgs;
        src = ${sampleProject};
      }
    '

    drv=$(nix-instantiate \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "($cargoNixExpr).workspaceMembers.nodeps-lib.nextestRun")
    report=$(nix-store --realize "$drv")

    # A manifest bug that drops a binary would still exit 0. Check
    # that the report in $out names every test binary.
    for id in "tests::unit" "nodeps-lib::integration" "nodeps-lib::multi" "nodeps-lib::example/explicit-test" "explicit_example_test"; do
      grep -q "$id" "$report" || { echo "FAIL: $id not in report"; exit 1; }
    done

    # An example can be the only executable that needs the normal library.
    exampleDrv=$(nix-instantiate \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr '(import ${pluginSrc}/lib { pkgs = import ${pkgs.path} { system = "${pkgs.stdenv.hostPlatform.system}"; }; src = ${./example-only-project}; }).workspaceMembers.nodeps-example-only.nextestRun')
    grep -E 'PASS .*nodeps-example-only::example/links-root example_links_its_root_library' "$(nix-store --realize "$exampleDrv")"

    if grep -q 'nodeps-lib::example/build-only' "$report"; then
      echo 'FAIL: an example without test = true is present in the report'
      exit 1
    fi
    if grep -q 'nodeps-lib::bin/helper' "$report"; then
      echo 'FAIL: a bin with test = false is present in the report'
      exit 1
    fi
    if grep -q 'nodeps-lib::feature-gated' "$report"; then
      echo 'FAIL: autodiscovery restored a test with unmet required-features'
      exit 1
    fi
    gatedDrv=$(nix-instantiate \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "((import ${pluginSrc}/lib { pkgs = import ${pkgs.path} { system = \"${pkgs.stdenv.hostPlatform.system}\"; }; src = ${sampleProject}; rootFeatures = [ \"nodeps-lib/gated-test\" ]; }).workspaceMembers.nodeps-lib.nextestRun)")
    grep -q 'feature_gated_integration_test' "$(nix-store --realize "$gatedDrv")"
    testsDrv=$(nix-instantiate \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "($cargoNixExpr).workspaceMembers.nodeps-lib.buildTests")
    test -x "$(nix-store --realize "$testsDrv")/bin/helper"
    echo "PASS: nextestRun ran all test binaries"

    # The builder records the host libdir, so nextest does not warn
    # that it failed to detect one.
    if grep -q "failed to detect the rustc libdir" "$report"; then
      echo "FAIL: libdir not recorded in binaries-metadata"
      exit 1
    fi

    # The metadata export evaluates on its own and with a memberDir
    # override.
    for expr in "($cargoNixExpr).nextestCargoMetadata" \
                "(($cargoNixExpr).mkNextestCargoMetadata { memberDir = _: \".\"; })"; do
      nix-store --realize "$(nix-instantiate \
        --option plugin-files "${plugin}/lib/nix/plugins" \
        --expr "$expr")" >/dev/null
    done
    echo "PASS: nextest cargo-metadata exports build"

    # A failing test must fail the derivation. pipefail makes
    # nextest's exit code survive the tee into $out.
    faildrv=$(nix-instantiate \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "($cargoNixExpr).workspaceMembers.nodeps-lib.nextestRun.overrideAttrs (_: { NEXTEST_TEST_MUST_FAIL = \"1\"; })")
    if nix-store --realize "$faildrv" 2>/dev/null; then
      echo "FAIL: derivation succeeded despite failing test"
      exit 1
    fi
    echo "PASS: failing test fails the derivation"
    touch $out
  ''
