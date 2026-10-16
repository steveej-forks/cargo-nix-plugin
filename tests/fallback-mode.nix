{ pkgs }:
let
  absent = builtins.removeAttrs builtins [
    "resolveCargoWorkspace"
    "cargoNixApiLevel"
  ];
  result = {
    inherit (import ../lib { inherit pkgs; }) apiLevel;
    root = null;
    workspaceRoot = "fixture";
    workspaceMembers = { };
    crates = { };
  };
  compatible = absent // {
    cargoNixApiLevel = result.apiLevel;
    resolveCargoWorkspace = _: result;
  };
  resolve =
    evaluator: args:
    ((builtins.scopedImport { builtins = evaluator; } ../lib) (
      {
        inherit pkgs;
        metadata = "unused by the recording builtin";
        cargoLock = "unused";
      }
      // args
    )).resolved;
  succeeds = value: (builtins.tryEval (builtins.deepSeq value true)).success;
  modes = [
    "off"
    "cargo-nix-fallback"
  ];
  invalidModes = [
    "future"
    ""
    null
    1
    [ ]
    { }
  ];
  assertions = {
    absent-default-off = !succeeds (resolve absent { });
    compatible-builtin-preferred = builtins.all (
      fallbackMode: resolve compatible { inherit fallbackMode; } == result
    ) modes;
    invalid-mode-before-dispatch =
      builtins.all
        (
          evaluator:
          builtins.all (fallbackMode: !succeeds (resolve evaluator { inherit fallbackMode; })) invalidModes
        )
        [
          absent
          compatible
        ];
    mismatch-does-not-fallback =
      builtins.all
        (
          cargoNixApiLevel:
          builtins.all (
            fallbackMode:
            !succeeds (resolve (compatible // { inherit cargoNixApiLevel; }) { inherit fallbackMode; })
          ) modes
        )
        [
          0
          (result.apiLevel - 1)
          (result.apiLevel + 1)
        ];
    builtin-error-does-not-fallback = builtins.all (
      fallbackMode:
      !succeeds (
        resolve (
          compatible
          // {
            resolveCargoWorkspace = _: throw "resolver fixture failure";
          }
        ) { inherit fallbackMode; }
      )
    ) modes;
  };
in
assert builtins.all (ok: ok) (builtins.attrValues assertions);
assertions
