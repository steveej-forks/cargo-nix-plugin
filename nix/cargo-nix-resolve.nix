{ lib, rustPlatform }:

rustPlatform.buildRustPackage {
  pname = "cargo-nix-resolve";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ../rust;
    fileset = lib.fileset.unions [
      ../rust/Cargo.toml
      ../rust/Cargo.lock
      ../rust/src
      ../rust/tests
    ];
  };
  cargoLock.lockFile = ../rust/Cargo.lock;
  cargoBuildFlags = [
    "--bin"
    "cargo-nix-resolve"
  ];
  cargoTestFlags = [
    "--lib"
    "--test"
    "resolver-input"
  ];

  meta.description = "Resolve Cargo workspaces as versioned JSON without a Nix plugin";
  meta.mainProgram = "cargo-nix-resolve";
}
