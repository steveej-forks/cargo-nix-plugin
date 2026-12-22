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

let
  edit =
    name: change:
    pkgs.runCommand "nodeps-${name}" { } ''
      cp -r ${sampleProject} "$out"
      chmod -R u+w "$out"
      ${change}
    '';
  brokenUnit = edit "broken-unit" ''
    substituteInPlace "$out/lib/src/lib.rs" \
      --replace-fail 'assert_eq!(super::greet()' 'assert_ne!(super::greet()'
  '';
  brokenIntegration = edit "broken-integration" ''
    substituteInPlace "$out/lib/tests/multi/helper.rs" --replace-fail 'x * 2' 'x * 3'
  '';
  changedBuild = edit "changed-build" ''
    substituteInPlace "$out/lib/build.rs" --replace-fail '"built"' '"changed"'
  '';
  missing = edit "missing" ''
    rm "$out/lib/tests/integration.rs"
  '';
  compileError =
    name: path:
    edit "broken-${name}" ''
      echo 'compile_error!("broken ${name} test");' >> "$out/lib/tests/${path}"
    '';
  changedGated = edit "changed-gated" ''
    substituteInPlace "$out/lib/tests/feature-gated.rs" \
      --replace-fail 'feature_gated_integration_test' 'edited_gated_integration_test'
  '';
  disabled = edit "disabled-integration" ''
    cat >> "$out/lib/Cargo.toml" <<'EOF'

    [[test]]
    name = "integration"
    path = "tests/integration.rs"
    test = false

    [[test]]
    name = "renamed"
    path = "./tests/aliased.rs"
    test = false
    EOF
    echo 'compile_error!("disabled integration compiled");' >> "$out/lib/tests/integration.rs"
    cp "$out/lib/tests/integration.rs" "$out/lib/tests/aliased.rs"
  '';
  disabledAlias =
    name: path:
    edit name ''
      cat >> "$out/lib/Cargo.toml" <<'EOF'

      [[test]]
      name = "renamed"
      path = "${path}"
      test = false
      EOF
    '';
  directAlias = disabledAlias "direct-alias" "./tests/integration.rs";
  parentAlias = disabledAlias "parent-alias" "tests/../tests/integration.rs";
  metadataFor =
    src:
    pkgs.runCommand "nodeps-metadata.json"
      {
        nativeBuildInputs = [
          pkgs.cargo
          pkgs.rustc
        ];
      }
      ''
        cargo metadata --locked --format-version 1 --manifest-path ${src}/Cargo.toml > "$out"
      '';
in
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
    helperDrv=$(nix-instantiate \
      --option plugin-files "${plugin}/lib/nix/plugins" \
      --expr "($cargoNixExpr).workspaceMembers.nodeps-lib.executableTargets.bins.helper")
    helper="$(nix-store --realize "$testsDrv")/bin/helper"
    test -x "$helper"
    test "$helper" -ef "$(nix-store --realize "$helperDrv")/bin/helper" || {
      echo 'FAIL: buildTests rebuilt the helper instead of reusing its executable target'
      exit 1
    }
    echo "PASS: nextestRun ran all test binaries"

    targets='
      let
        pkgs = import ${pkgs.path} { system = "${pkgs.stdenv.hostPlatform.system}"; };
        src = ${sampleProject};
        project = production: testSources: rootFeatures: (import ${pluginSrc}/lib {
          inherit pkgs src rootFeatures;
          localSrc = workspace_member: {
            inherit workspace_member testSources;
            src = production;
          };
        }).workspaceMembers;
        good = project src {} [];
        original = good.nodeps-lib;
        unit = (project src { library = ${brokenUnit}; } []).nodeps-lib;
        multi = (project src { integration.multi = ${brokenIntegration}; } []).nodeps-lib;
        changed = (project ${changedBuild} {} []).nodeps-lib;
        mixed = good.nodeps-mixed;
        enabled = (project src {} [ "nodeps-mixed/custom" ]).nodeps-mixed;
        splitProject = src: rootFeatures: metadata: import ${pluginSrc}/lib {
          inherit pkgs src rootFeatures metadata;
          cargoLock = builtins.readFile (src + "/Cargo.lock");
          localSrc = workspace_member: {
            inherit src workspace_member;
            testFiles = {
              root = src;
              production = pkgs.lib.fileset.difference src (src + "/lib/tests");
              library = src + "/lib/src";
              bin = src + "/lib/src";
            };
          };
        };
        base = splitProject src [] null;
        split = base.workspaceMembers.nodeps-lib;
        gated = source: (splitProject source [ "nodeps-lib/gated-test" ] null).workspaceMembers.nodeps-lib;
        before = (gated src).testTargets;
        after = (gated ${changedGated}).testTargets;
        checkEdited = source: let edited = splitProject source [] null; in
          assert split.build.drvPath == edited.workspaceMembers.nodeps-lib.build.drvPath;
          edited.clippy.workspaceMembers.nodeps-lib.checkTests;
        run = source: metadata: expected:
          let member = (splitProject source [] metadata).workspaceMembers.nodeps-lib; in
          assert (member.testTargets.integration ? integration) == expected;
          assert !(member.testTargets.integration ? renamed);
          assert !(member.testTargets.integration ? aliased);
          member.nextestRun;
        singleSrc = split.testTargets.integration.integration.src;
        multiSrc = split.testTargets.integration.multi.src;
      in
      assert builtins.pathExists (singleSrc + "/lib/tests/integration.rs");
      assert !(builtins.pathExists (singleSrc + "/lib/tests/multi/helper.rs"));
      assert builtins.pathExists (multiSrc + "/lib/tests/multi/helper.rs");
      assert !(builtins.pathExists (multiSrc + "/lib/tests/integration.rs"));
      assert !(builtins.pathExists (split.build.src + "/lib/tests"));
      assert original.build.drvPath == unit.build.drvPath;
      assert original.buildTests.drvPath != unit.buildTests.drvPath;
      assert original.testTargets.integration.multi.drvPath == unit.testTargets.integration.multi.drvPath;
      assert original.testTargets.library.drvPath == multi.testTargets.library.drvPath;
      assert original.testTargets.integration.integration.drvPath == multi.testTargets.integration.integration.drvPath;
      assert original.build.drvPath != changed.build.drvPath;
      assert original.testTargets.library.drvPath != changed.testTargets.library.drvPath;
      assert original.testTargets.integration.integration.drvPath != changed.testTargets.integration.integration.drvPath;
      {
        unit = unit.buildTests;
        split = split.buildTests;
        fullCheck = (import ${pluginSrc}/lib { inherit pkgs src; }).clippy.workspaceMembers.nodeps-lib.checkTests;
        splitCheck = base.clippy.workspaceMembers.nodeps-lib.checkTests;
        brokenSingle = checkEdited ${compileError "single" "integration.rs"};
        brokenMulti = checkEdited ${compileError "multi" "multi/helper.rs"};
        gated =
          assert before.library.drvPath == after.library.drvPath;
          assert before.integration.integration.drvPath == after.integration.integration.drvPath;
          assert before.integration.multi.drvPath == after.integration.multi.drvPath;
          assert before.integration.feature-gated.drvPath != after.integration.feature-gated.drvPath;
          (gated src).nextestRun;
        editedGated = (gated ${changedGated}).nextestRun;
        lockOn = run src null true;
        lockOff = run ${disabled} null false;
        metadataOn = run src (builtins.readFile ${metadataFor sampleProject}) true;
        metadataOff = run ${disabled} (builtins.readFile ${metadataFor disabled}) false;
        lockDirectOff = run ${directAlias} null false;
        metadataDirectOff = run ${directAlias} (builtins.readFile ${metadataFor directAlias}) false;
        lockParent = run ${parentAlias} null true;
        metadataParent = run ${parentAlias} (builtins.readFile ${metadataFor parentAlias}) true;
        multi = multi.buildTests;
        changed = changed.buildTests;
        missing = (project src { integration.integration = ${missing}; } []).nodeps-lib.buildTests;
        inherit (original) buildTests verifyTests;
        inherit (mixed) build nextestRun;
        helpers = mixed.buildTests;
        custom = enabled.buildTests;
        run = enabled.runTests;
      }'
    realize() {
      local drv
      drv=$(nix-instantiate --option plugin-files "${plugin}/lib/nix/plugins" --expr "$targets" -A "$1") || return
      nix-store --realize "$drv"
    }
    for target in Single Multi; do
      if realize "broken$target" > check.log 2>&1; then
        echo "FAIL: split checkTests skipped $target"
        exit 1
      fi
      grep -Fi "broken $target test" check.log || { cat check.log; exit 1; }
    done
    realize fullCheck
    realize splitCheck
    for target in lockOn lockOff metadataOn metadataOff lockDirectOff metadataDirectOff metadataParent lockParent gated; do
      echo "Checking $target"
      result=$(realize "$target")
      grep -E 'PASS .*tests::unit' "$result"
      grep -E 'PASS .*nodeps-lib::multi multi_file_test_uses_helper' "$result"
      grep -E 'PASS .*nodeps-lib::example/explicit-test explicit_example_test' "$result"
      if grep -F 'nodeps-lib::renamed ' "$result"; then exit 1; fi
      if [[ $target == *Off ]]; then
        if grep -F 'nodeps-lib::integration ' "$result"; then exit 1; fi
        grep -F ' 3 tests run: 3 passed, 0 skipped' "$result"
      else
        grep -E 'PASS .*nodeps-lib::integration integration_links_against_lib' "$result"
        grep -E 'PASS .*nodeps-lib::integration env_controlled_failure' "$result"
        if [[ $target == *Parent ]]; then
          grep -F ' 5 tests run: 5 passed, 0 skipped' "$result"
        fi
      fi
      if [[ $target == gated ]]; then
        grep -E 'PASS .*nodeps-lib::feature-gated feature_gated_integration_test' "$result"
      elif grep -F 'nodeps-lib::feature-gated ' "$result"; then
        exit 1
      fi
    done
    edited_gated=$(realize editedGated)
    grep -E 'PASS .*nodeps-lib::feature-gated edited_gated_integration_test' "$edited_gated"
    edited=$(realize unit)
    if "$edited"/tests/nodeps_lib-* --exact tests::unit > unit.log 2>&1; then
      echo "FAIL: private unit edit missed by buildTests"
      exit 1
    fi
    grep -F 'tests::unit ... FAILED' unit.log || { cat unit.log; exit 1; }
    echo "PASS: private unit edit reached buildTests without invalidating the integration harness"

    good=$(realize buildTests)
    split=$(realize split)
    "$split/tests/multi"
    "$split/tests/integration"
    multi=$(realize multi)
    changed=$(realize changed)
    test "$good/tests/multi" -ef "$edited/tests/multi"
    test "$good/tests/integration" -ef "$multi/tests/integration"
    if "$multi/tests/multi" > multi.log 2>&1; then exit 1; fi
    grep -F 'multi_file_test_uses_helper ... FAILED' multi.log
    if "$changed/tests/integration" > changed.log 2>&1; then exit 1; fi
    grep -F 'integration_links_against_lib ... FAILED' changed.log
    grep -F 'changed' changed.log
    "$good"/tests/nodeps_lib-* --exact tests::unit | grep -F 'tests::unit ... ok'
    "$good/tests/multi"
    "$good/tests/integration"
    if realize missing > missing.log 2>&1; then exit 1; fi
    grep -F 'missing test artifacts' missing.log || { cat missing.log; exit 1; }
    realize verifyTests
    echo 'PASS: isolated edits, generated inputs, corrected tests and missing target refusal'

    helpers=$(realize helpers)
    production=$(realize build | grep -v -- '-lib$')
    test "$helpers/bin/explicit" -ef "$production/bin/explicit"
    test "$helpers/bin/nodeps-mixed" -ef "$production/bin/nodeps-mixed"
    test ! -e "$helpers/tests/custom"
    mixed_report=$(realize nextestRun)
    for id in main_harness explicit_harness installed_helpers; do
      grep -F "$id" "$mixed_report"
    done
    custom=$(realize custom)
    test -x "$custom/tests/custom"
    test -s "$custom/nix-support/binaries-metadata.json"
    if grep -F 'nodeps-mixed::custom' "$custom/nix-support/binaries-metadata.json"; then exit 1; fi
    realize run
    echo 'PASS: bin harnesses, installed production helpers and feature-gated custom harness'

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
