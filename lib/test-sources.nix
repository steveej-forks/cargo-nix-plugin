# SPDX-License-Identifier: Apache-2.0

{
  lib,
  crateInfo,
  local,
}:
let
  inherit (lib) fileset;
  inherit (local.testFiles) root production;
  member =
    if (local.workspace_member or ".") == "." then root else root + "/${local.workspace_member}";
  source =
    files:
    fileset.toSource {
      inherit root;
      fileset = fileset.unions files;
    };
  shared = [
    production
    (local.testFiles.shared or (fileset.unions [ ]))
  ];
  harness =
    kind:
    if local.testFiles ? ${kind} then source (shared ++ [ local.testFiles.${kind} ]) else local.src;
  integration =
    target:
    let
      stem = "tests/${target.name}";
      directory = member + "/${stem}";
    in
    if target.path == "${stem}.rs" then
      source (
        shared
        ++ [
          (member + "/${target.path}")
          (fileset.maybeMissing directory)
        ]
      )
    else if target.path == "${stem}/main.rs" then
      source (shared ++ [ directory ])
    else
      local.src;
in
local
// {
  src = source [ production ];
  testSources = {
    suite = local.src;
    library = harness "library";
    bin = lib.genAttrs (map (target: target.name) crateInfo.crateBin) (_: harness "bin");
    integration = builtins.listToAttrs (
      map (target: lib.nameValuePair target.name (integration target)) crateInfo.testTargets
    );
  };
}
