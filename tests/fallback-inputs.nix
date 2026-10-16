{ pkgs }:
let
  fixtures = import ./fallback-lockfile.nix { inherit pkgs; };
  resolver = pkgs.callPackage ../nix/cargo-nix-resolve.nix { };
  partialCache = pkgs.runCommand "cargo-nix-partial-registry" { } ''
    mkdir -p "$out"
    cp -r ${fixtures.cargoHome}/. "$out/"
    chmod -R u+w "$out"
    rm "$out"/registry/index/*/.cache/se/rd/serde
  '';
  externalManifest = pkgs.runCommand "cargo-nix-external-manifest" { } ''
    mkdir -p "$out"
    cp ${../rust/tests/fixtures/sample-project-features/Cargo.lock} "$out/Cargo.lock"
    cp ${
      pkgs.writeText "Cargo.toml" (
        pkgs.lib.replaceStrings [ "path = \"gated-dep-marker\"" ] [ "path = \"/host-path-not-in-store\"" ] (
          builtins.readFile ../rust/tests/fixtures/sample-project-features/Cargo.toml
        )
      )
    } "$out/Cargo.toml"
  '';
  input = {
    manifestPath = "${./sample-project}/Cargo.toml";
    inherit (fixtures) cargoHome;
    inherit (builtins) storeDir;
  };
  cases = {
    complete = {
      request = input;
      expectedError = null;
    };
    missing = {
      request = builtins.removeAttrs input [ "cargoHome" ];
      expectedError = "requires explicit storeDir and cargoHome";
    };
    empty = {
      request = input // {
        cargoHome = fixtures.emptyCache;
      };
      expectedError = "missing offline registry input";
    };
    partial = {
      request = input // {
        cargoHome = partialCache;
      };
      expectedError = "missing offline registry input";
    };
    external-root = {
      request = input // {
        manifestPath = "/host-path-not-in-store/Cargo.toml";
      };
      expectedError = "outside storeDir";
    };
    external-path = {
      request = input // {
        manifestPath = "${externalManifest}/Cargo.toml";
      };
      expectedError = "outside storeDir";
    };
    mirror-missing = {
      request = input // {
        cratesIoIndex = "sparse+https://mirror.example/index/";
      };
      expectedError = "mirror.example";
    };
    metadata = {
      request = {
        metadata = builtins.readFile ./sample-project/metadata.json;
        cargoLock = builtins.readFile ./sample-project/Cargo.lock;
      };
      expectedError = null;
    };
  };
in
resolver.overrideAttrs {
  pname = "cargo-nix-fallback-inputs-test";
  CARGO_NIX_STORE_CASES = pkgs.writeText "cargo-nix-store-cases.json" (
    builtins.toJSON {
      ambientCargoHome = fixtures.cargoHome;
      inherit cases;
    }
  );
  cargoTestFlags = [
    "--test"
    "resolver-input"
    "--"
    "--ignored"
  ];
}
