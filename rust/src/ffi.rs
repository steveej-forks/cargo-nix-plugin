// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! C FFI interface for calling from the C++ Nix plugin shim.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;

use crate::resolve::API_LEVEL;

/// Expose [`API_LEVEL`] to the C++ shim for `builtins.__cargoNixApiLevel`,
/// so lib/ can detect a skewed .so before calling the resolver.
#[no_mangle]
pub extern "C" fn cargo_nix_api_level() -> u32 {
    API_LEVEL
}

/// Resolve a cargo workspace. Input and output are JSON strings.
///
/// # Safety
/// `input_json` must be a valid null-terminated C string.
/// The returned strings must be freed with `free_string`.
#[no_mangle]
pub unsafe extern "C" fn resolve_cargo_workspace(
    input_json: *const c_char,
    out: *mut *mut c_char,
    err_out: *mut *mut c_char,
) -> i32 {
    let input_str = match unsafe { CStr::from_ptr(input_json) }.to_str() {
        Ok(s) => s,
        Err(e) => {
            let msg = CString::new(format!("Invalid UTF-8 in input: {e}")).unwrap();
            unsafe { *err_out = msg.into_raw() };
            return 1;
        }
    };

    match crate::input::resolve_json(input_str, crate::input::ResolverAccess::Plugin) {
        Ok(result) => {
            let json = serde_json::to_string(&result).unwrap();
            let cstr = CString::new(json).unwrap();
            unsafe { *out = cstr.into_raw() };
            0
        }
        Err(e) => {
            let msg = CString::new(e.to_string()).unwrap();
            unsafe { *err_out = msg.into_raw() };
            1
        }
    }
}

/// Free a string returned by `resolve_cargo_workspace`.
///
/// # Safety
/// The pointer must have been returned by `resolve_cargo_workspace`.
#[no_mangle]
pub unsafe extern "C" fn free_string(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_api_level_matches_constant() {
        assert_eq!(API_LEVEL, 5);
        assert_eq!(cargo_nix_api_level(), API_LEVEL);
    }

    fn linux_x86_64() -> crate::cfg_eval::TargetDescription {
        crate::cfg_eval::TargetDescription {
            name: "x86_64-unknown-linux-gnu".to_string(),
            os: "linux".to_string(),
            arch: "x86_64".to_string(),
            vendor: "unknown".to_string(),
            env: "gnu".to_string(),
            abi: "".to_string(),
            family: vec!["unix".to_string()],
            pointer_width: "64".to_string(),
            endian: "little".to_string(),
            unix: true,
            windows: false,
            extra_cfgs: vec![],
        }
    }

    /// Lockfile resolve: resolve this crate's workspace from Cargo.lock +
    /// registry index, without running cargo metadata or downloading crates.
    /// Requires that the registry index is cached (run `cargo update` first).
    /// Ignored in sandboxed builds where ~/.cargo is unavailable.
    #[test]
    #[ignore]
    fn lockfile_resolves_own_workspace() {
        let manifest_path = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");

        let input = serde_json::json!({
            "manifestPath": manifest_path,
            "target": linux_x86_64(),
            "hostTarget": linux_x86_64(),
        });

        let result =
            crate::input::resolve_json(&input.to_string(), crate::input::ResolverAccess::Plugin)
                .expect("lockfile resolution failed");

        // This crate itself should be a workspace member
        assert!(
            !result.workspace_members.is_empty(),
            "expected at least one workspace member"
        );
        assert!(
            result
                .workspace_members
                .contains_key("cargo-nix-plugin-core"),
            "expected cargo-nix-plugin-core in workspace members"
        );

        // Should have all lockfile crates
        assert!(
            result.crates.len() > 20,
            "expected >20 crates, got {}",
            result.crates.len()
        );

        // External crates should have features from the registry index
        let serde = result.crates.values().find(|c| c.crate_name == "serde");
        assert!(serde.is_some(), "serde not found in resolved crates");
        let serde = serde.unwrap();
        assert!(
            serde.features.contains_key("default"),
            "serde should have 'default' feature from index"
        );
        assert!(
            serde.sha256.is_some(),
            "serde should have sha256 from lockfile"
        );
        assert_eq!(serde.source, Some(crate::resolve::SourceInfo::CratesIo));

        // Workspace member should have edition from Cargo.toml
        let root_id = result
            .workspace_members
            .get("cargo-nix-plugin-core")
            .unwrap();
        let root_crate = &result.crates[root_id];
        assert_eq!(root_crate.edition, "2021");

        // External crates leave edition empty (auto-detected at build time)
        assert_eq!(
            serde.edition, "",
            "external crate edition should be empty for build-time detection"
        );

        // Feature resolution: serde should have "default" and "std" resolved
        assert!(
            serde
                .resolved_default_features
                .contains(&"default".to_string()),
            "serde should have resolved 'default' feature, got: {:?}",
            serde.resolved_default_features
        );

        // proc-macro2 should have "proc-macro" feature (needed by serde_derive)
        let pm2 = result
            .crates
            .values()
            .find(|c| c.crate_name == "proc-macro2");
        assert!(pm2.is_some(), "proc-macro2 not found");
        let pm2 = pm2.unwrap();
        assert!(
            pm2.resolved_default_features
                .contains(&"proc-macro".to_string()),
            "proc-macro2 should have 'proc-macro' feature, got: {:?}",
            pm2.resolved_default_features
        );
    }
}
