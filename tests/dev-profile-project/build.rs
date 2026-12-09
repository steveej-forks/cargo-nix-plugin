// SPDX-License-Identifier: Apache-2.0

fn main() {
    let opt = std::env::var("OPT_LEVEL").unwrap();
    let debug = std::env::var("DEBUG").unwrap();
    let profile = std::env::var("PROFILE").unwrap();
    let assertions = std::env::var_os("CARGO_CFG_DEBUG_ASSERTIONS").is_some();
    println!("cargo:rustc-env=BUILD_PROFILE={opt},{debug},{profile},{assertions}");
}
