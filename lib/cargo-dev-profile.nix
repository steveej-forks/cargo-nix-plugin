# SPDX-License-Identifier: Apache-2.0

{
  lib,
  manifest,
  name,
}:
let
  profiles = manifest.profile or { };
  fail = location: message: throw "Cargo profile ${location}: ${message}";
  supported = [
    "opt-level"
    "debug"
    "codegen-units"
    "debug-assertions"
    "overflow-checks"
    "incremental"
  ];
  checked =
    location: keys: settings:
    let
      unknown = lib.subtractLists keys (builtins.attrNames settings);
    in
    if unknown == [ ] then
      settings
    else
      fail location "unsupported settings: ${lib.concatStringsSep ", " unknown}";
  packageSettings =
    location: settings:
    lib.mapAttrs (
      selector: value:
      if selector == "*" || builtins.match "[a-zA-Z0-9_-]+" selector != null then
        checked "${location}.package.${selector}" (lib.remove "incremental" supported) value
      else
        fail location "unsupported package selector ${selector}"
    ) settings;
  collect =
    seen: current:
    let
      raw =
        if current == "dev" then profiles.dev or { } else profiles.${current} or (fail current "not found");
      settings = checked current (
        supported
        ++ [
          "inherits"
          "panic"
          "lto"
          "package"
          "build-override"
        ]
      ) raw;
      parent = settings.inherits or null;
      layer = (removeAttrs settings [ "inherits" ]) // {
        package = packageSettings current (settings.package or { });
        build-override = checked "${current}.build-override" (lib.remove "incremental" supported) (
          settings.build-override or { }
        );
      };
    in
    if lib.elem current seen then
      fail current "inheritance cycle"
    else if current == "dev" && parent == null then
      layer
    else if current == "dev" || !builtins.isString parent then
      fail current "expected inheritance from dev"
    else
      lib.recursiveUpdate (collect (seen ++ [ current ]) parent) layer;
  profile = collect [ ] name;
  # Cargo's dev defaults apply before optimization levels are overridden for dependencies.
  defaults = {
    opt-level = 0;
    debug = 2;
    codegen-units = null;
    debug-assertions = true;
    overflow-checks = true;
  };
  base =
    defaults
    // removeAttrs profile [
      "package"
      "build-override"
      "lto"
      "panic"
      "incremental"
    ];
  compile =
    settings:
    let
      opt = settings.opt-level;
      inherit (settings) debug;
      cgu = settings.codegen-units;
    in
    if
      !(lib.elem opt [
        0
        1
        2
        3
        "s"
        "z"
      ])
    then
      fail name "unsupported opt-level"
    else if
      !(lib.elem debug [
        0
        1
        2
        false
        true
      ])
    then
      fail name "unsupported debug level"
    else if cgu != null && (!builtins.isInt cgu || cgu < 1 || cgu > 4294967295) then
      fail name "invalid codegen-units"
    else if !builtins.isBool settings.debug-assertions || !builtins.isBool settings.overflow-checks then
      fail name "debug-assertions and overflow-checks must be booleans"
    else
      {
        optLevel = toString opt;
        debugInfo =
          if debug == false then
            0
          else if debug == true then
            2
          else
            debug;
        codegenUnits = cgu;
        debugAssertions = settings.debug-assertions;
        overflowChecks = settings.overflow-checks;
      };
in
# The sandbox never persists a Cargo incremental cache. Validate its TOML type,
# but do not put the value in any compiler profile or pass -C incremental.
assert lib.assertMsg (builtins.isBool (
  profile.incremental or true
)) "Cargo profile ${name}: incremental must be boolean";
assert lib.assertMsg (
  (profile.lto or false) == false
) "Cargo profile ${name}: only lto = false is supported";
assert lib.assertMsg (
  (profile.panic or "unwind") == "unwind"
) "Cargo profile ${name}: only panic = unwind is supported";
# Force validation even for overrides of packages absent from this build graph.
assert builtins.deepSeq (lib.mapAttrs (
  _: settings: compile (base // settings)
) profile.package) true;
{
  package,
  isWorkspaceMember,
  isBuildDependency,
}:
let
  override =
    lib.optionalAttrs (!isWorkspaceMember) (profile.package."*" or { })
    // (profile.package.${package} or { });
  host =
    base
    // {
      opt-level = 0;
      debug = 0;
      codegen-units = null;
    }
    // profile.build-override
    // override;
in
{
  target = compile (if isBuildDependency then host else base // override);
  buildScript = compile host;
}
