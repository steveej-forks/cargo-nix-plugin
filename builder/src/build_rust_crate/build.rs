// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::path::Path;

use super::config::{BuildConfig, CrateExample, CrateMetadata, TerminalArtifacts, TestTarget};
use super::configure::{BuildScriptOutputs, build_env, detect_cargo_toml_info};
use super::rustc::RustcFlags;
use super::util::{echo_colored, remove_object_files, run_cmd, set_var};

/// Load build-script outputs, export CARGO_* / rustc-env, persist link flags,
/// compute rustc flags. Caller must already be in the crate root.
pub(super) fn setup_build(config: &BuildConfig) -> Result<RustcFlags, Box<dyn std::error::Error>> {
    let bso: BuildScriptOutputs = match fs::read_to_string("target/build-script-outputs.json") {
        Ok(s) => serde_json::from_str(&s)?,
        Err(_) => BuildScriptOutputs::default(),
    };

    // Export only the subset cargo's compilation.rs::fill_env sets on rustc
    // (CARGO_CFG_*/CARGO_FEATURE_*/CARGO_ENCODED_RUSTFLAGS are build-script-only).
    for (k, v) in build_env(config, "") {
        let pass = k == "CARGO"
            || k == "CARGO_CRATE_NAME"
            || k.starts_with("CARGO_PKG_")
            || k.starts_with("CARGO_MANIFEST_") && k != "CARGO_MANIFEST_LINKS";
        if pass {
            set_var(k, v);
        }
    }
    for (k, v) in &bso.envs {
        set_var(k, v);
    }

    if config.reusable_root_lib.is_empty() {
        persist_bso_link_flags(&bso, config)?;
    }
    Ok(RustcFlags::new(config, &bso))
}

pub fn run(config: &mut BuildConfig) -> Result<(), Box<dyn std::error::Error>> {
    detect_cargo_toml_info(config);

    // Publish crate-metadata.json before rustc starts so a pipelining
    // scheduler that dispatches dependents on our rmeta (mid-build) can
    // construct `--extern` args. `install` overwrites with the scanned
    // `target/lib` artifact set. Under plain nix-build the early write is
    // unobservable (dependents only start after install).
    if !config.build_tests
        && config.terminal_artifacts == TerminalArtifacts::Install
        && config.reusable_root_lib.is_empty()
    {
        let lib_out = config
            .lib_path_output()
            .unwrap_or_else(|| config.out_path());
        CrateMetadata::provisional(config).write(lib_out)?;
    }

    let flags = setup_build(config)?;
    let crate_name = config.lib_name_normalized();
    let metadata = &config.metadata;

    let mut lib_extern: Vec<String> = Vec::new();

    let lib_src = resolve_lib_path(config);
    if !config.reusable_root_lib.is_empty() && lib_src.is_none() {
        return Err(format!(
            "reusable root lib was supplied for {}, but the package has no library target",
            config.crate_name
        )
        .into());
    }

    let bins = resolve_bins(config);
    let tests = if config.build_tests {
        resolve_tests(config)
    } else {
        Vec::new()
    };
    let examples = if config.build_examples {
        resolve_examples(config)?
    } else {
        Vec::new()
    };
    let example_tests = if config.build_tests {
        test_examples(config).collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let compiles_root_lib = !matches!(config.test_target, Some(TestTarget::Library))
        && compiles_root_lib(
            config.compile_root_lib,
            config.build_tests,
            config.terminal_artifacts,
            !bins.is_empty()
                || !tests.is_empty()
                || !examples.is_empty()
                || !example_tests.is_empty(),
        );

    if !config.reusable_root_lib.is_empty() {
        let root = CrateMetadata::load(&config.reusable_root_lib).ok_or_else(|| {
            format!(
                "reusable root lib {} has no crate-metadata.json",
                config.reusable_root_lib
            )
        })?;
        if root.lib_name != crate_name {
            return Err(format!(
                "reusable root lib mismatch for {}: expected library {crate_name}, got {}",
                config.crate_name, root.lib_name
            )
            .into());
        }
        if root_is_rust_linkable(&root) {
            let artifact = reusable_root_extern_artifact(&root).ok_or_else(|| {
                format!(
                    "reusable root lib {} has no Rust-linkable artifact",
                    config.reusable_root_lib
                )
            })?;
            lib_extern.extend_from_slice(&[
                "--extern".into(),
                format!("{crate_name}=target/deps/{artifact}"),
            ]);
        }
    } else if let Some(lib_src) = lib_src.as_ref().filter(|_| compiles_root_lib) {
        echo_colored(&format!("Building {lib_src} ({})", config.lib_name));
        let crate_types: Vec<&str> = config.crate_type.iter().map(|s| s.as_str()).collect();
        let mut extra = flags.meta.clone();
        extra.extend_from_slice(&flags.bso_lib);
        if config.crate_type.iter().any(|t| t == "cdylib") {
            extra.extend_from_slice(&flags.bso_cdylib);
        }
        // Rust `dylib` deps need `-C prefer-dynamic` or downstream links fail
        // on duplicate std. Cargo gates on `!is_primary_package`; in per-crate
        // derivations a dylib is always built as a dep, so always set it.
        if config.crate_type.iter().any(|t| t == "dylib") {
            extra.extend_from_slice(&["-C".into(), "prefer-dynamic".into()]);
        }

        run_cmd(
            &mut flags.cmd(
                &crate_name,
                lib_src,
                "target/lib",
                &crate_types,
                &extra,
                false,
                true,
                false,
            ),
            config.verbose,
        )?;

        // Own bins/tests link the lib only when Rust-linkable (matches
        // cargo Target::is_linkable(): lib|rlib|dylib|proc-macro).
        let linkable = config
            .crate_type
            .iter()
            .any(|t| matches!(t.as_str(), "lib" | "rlib" | "dylib" | "proc-macro"));
        if linkable {
            let lib_artifact = super::rustc::find_by_metadata("target/lib", metadata)
                .unwrap_or_else(|| format!("target/lib/lib{crate_name}-{metadata}.rlib"));
            lib_extern
                .extend_from_slice(&["--extern".into(), format!("{crate_name}={lib_artifact}")]);
        }
    }

    if config.build_tests
        && matches!(config.test_target, None | Some(TestTarget::Library))
        && let Some(lib_src) = &lib_src
    {
        echo_colored(&format!("Building test lib {}", config.lib_name));
        let crate_types: Vec<&str> = config.crate_type.iter().map(|s| s.as_str()).collect();
        let mut extra = flags.meta.clone();
        extra.extend_from_slice(&flags.bso_lib);
        if config.crate_type.iter().any(|t| t == "cdylib") {
            extra.extend_from_slice(&flags.bso_cdylib);
        }
        let mut cmd = flags.cmd(
            &crate_name,
            lib_src,
            "target/lib",
            &crate_types,
            &extra,
            true,
            true,
            config.terminal_artifacts == TerminalArtifacts::Metadata,
        );
        let tmp = fs::canonicalize({
            fs::create_dir_all("target/tmp")?;
            "target/tmp"
        })?;
        cmd.env("CARGO_TARGET_TMPDIR", tmp);
        run_cmd(&mut cmd, config.verbose)?;
    }

    if matches!(config.test_target, Some(TestTarget::Library)) {
        if lib_src.is_none() {
            return Err(format!("{} has no library test target", config.crate_name).into());
        }
        return remove_object_files("target");
    }

    let mut test_env: Vec<(String, String)> = Vec::new();
    if config.build_tests {
        let tmp = fs::canonicalize({
            fs::create_dir_all("target/tmp")?;
            "target/tmp"
        })?
        .to_string_lossy()
        .into_owned();
        test_env.push(("CARGO_TARGET_TMPDIR".into(), tmp));
        // Point CARGO_BIN_EXE_* at the installed $out/bin (sandbox path is
        // gone by the time tests run).
        let out = config
            .test_binaries
            .as_deref()
            .unwrap_or_else(|| config.out_path());
        for (name, _) in &bins {
            test_env.push((format!("CARGO_BIN_EXE_{name}"), format!("{out}/bin/{name}")));
        }
    }

    let bb = BinBuilder {
        config,
        flags: &flags,
        lib_extern: &lib_extern,
        test_env: &test_env,
    };

    if config.test_target.is_none() {
        for (name, path) in &bins {
            bb.build(name, path, BinKind::Bin)?;
        }
    } else if !bins.is_empty() && config.test_binaries.is_none() {
        return Err("missing production binaries for test target".into());
    }

    for (name, path) in &examples {
        bb.build(name, path, BinKind::Example)?;
    }

    if config.build_tests {
        // Also build each bin as a --test harness (under $out/tests/) so
        // #[test] fns in src/main.rs / src/bin/ run; cargo tests [[bin]]
        // targets by default. Real bins stay under $out/bin/.
        for (name, path) in bins.iter().filter(|(name, _)| bin_has_test(config, name)) {
            if config.test_target.as_ref().is_none_or(
                |target| matches!(target, TestTarget::Bin { name: selected } if selected == name),
            ) {
                bb.build(name, path, BinKind::Test { harness: true })?;
            }
        }
        for (name, path, harness) in &tests {
            bb.build(name, path, BinKind::Test { harness: *harness })?;
        }
        for example in example_tests {
            if config.test_target.as_ref().is_some_and(
                |target| !matches!(target, TestTarget::Example { name } if name == &example.name),
            ) {
                continue;
            }
            bb.build(
                &example.name,
                &example.path,
                BinKind::ExampleTest {
                    harness: !example.no_harness,
                },
            )?;
        }
    }

    remove_object_files("target")?;
    Ok(())
}

/// Whether a build without a reusable root library compiles the normal
/// library. An installed test build keeps only executables, and only its bins
/// integration tests, and examples link the normal library; the `--test` library
/// compiles from source either way.
fn compiles_root_lib(
    compile_root_lib: bool,
    build_tests: bool,
    terminal_artifacts: TerminalArtifacts,
    has_library_consumers: bool,
) -> bool {
    compile_root_lib
        || !build_tests
        || terminal_artifacts != TerminalArtifacts::Install
        || has_library_consumers
}

fn root_is_rust_linkable(root: &CrateMetadata) -> bool {
    root.proc_macro
        || root
            .crate_types
            .iter()
            .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "dylib" | "proc-macro"))
}

fn reusable_root_extern_artifact(root: &CrateMetadata) -> Option<&str> {
    if !root_is_rust_linkable(root) {
        return None;
    }
    root.artifacts
        .iter()
        .find(|artifact| artifact.ends_with(".rlib"))
        .map(String::as_str)
        .or_else(|| {
            let has_dynamic_rust_abi = root.proc_macro
                || root
                    .crate_types
                    .iter()
                    .any(|kind| matches!(kind.as_str(), "dylib" | "proc-macro"));
            if has_dynamic_rust_abi {
                root.artifacts
                    .iter()
                    .find(|artifact| {
                        artifact.ends_with(".so")
                            || artifact.ends_with(".dylib")
                            || artifact.ends_with(".dll")
                    })
                    .map(String::as_str)
            } else {
                None
            }
        })
}

/// Append build-script link search/lib flags to target/link and
/// target/link.final, mirroring what the bash setup_link_paths did.
fn persist_bso_link_flags(
    bso: &BuildScriptOutputs,
    config: &BuildConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    if bso.link_search.is_empty() && bso.link_libs.is_empty() {
        return Ok(());
    }

    let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
    let lib_out = config
        .lib_path_output()
        .unwrap_or_else(|| config.out_path());

    let mut link_append = String::new();
    let mut link_final_append = String::new();

    for search in &bso.link_search {
        link_append.push_str(&format!("-L {search}\n"));
        // Remap build sandbox paths to installed output paths
        let remapped = search.replace(&format!("{cwd}/target/build"), &format!("{lib_out}/lib"));
        link_final_append.push_str(&format!("-L {remapped}\n"));
    }
    for lib in &bso.link_libs {
        link_append.push_str(&format!("-l {lib}\n"));
    }

    use std::io::Write;
    if !link_append.is_empty() {
        let mut f = fs::OpenOptions::new().append(true).open("target/link")?;
        f.write_all(link_append.as_bytes())?;
    }
    if !link_final_append.is_empty() {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open("target/link.final")?;
        f.write_all(link_final_append.as_bytes())?;
    }

    // Regenerate target/link_ (space-separated)
    let link_content = fs::read_to_string("target/link")?;
    fs::write(
        "target/link_",
        link_content.lines().collect::<Vec<_>>().join(" "),
    )?;

    Ok(())
}

#[derive(Clone, Copy)]
enum BinKind {
    Bin,
    Example,
    Test { harness: bool },
    ExampleTest { harness: bool },
}

struct BinBuilder<'a> {
    config: &'a BuildConfig,
    flags: &'a RustcFlags,
    lib_extern: &'a [String],
    test_env: &'a [(String, String)],
}

impl BinBuilder<'_> {
    fn build(
        &self,
        name: &str,
        path: &str,
        kind: BinKind,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let test = matches!(kind, BinKind::Test { .. } | BinKind::ExampleTest { .. });
        let example = matches!(kind, BinKind::Example);
        echo_colored(&format!(
            "Building {}{name}",
            if test {
                "test "
            } else if example {
                "example "
            } else {
                ""
            }
        ));
        let out_dir = if matches!(kind, BinKind::ExampleTest { .. }) {
            "target/test-examples"
        } else if test {
            "target/tests"
        } else if example {
            "target/examples"
        } else {
            "target/bin"
        };
        fs::create_dir_all(out_dir)?;

        // Route build-script link-args by target kind (rustc-link-arg-bins/-bin=NAME
        // vs rustc-link-arg-tests; the universal one is folded into both).
        let mut extra = match kind {
            BinKind::Bin => {
                let mut v = self.flags.bso_bins.clone();
                if let Some(per) = self.flags.bso_bin.get(name) {
                    v.extend_from_slice(per);
                }
                v
            }
            BinKind::Test { .. } => self.flags.bso_tests.clone(),
            BinKind::Example | BinKind::ExampleTest { .. } => self.flags.bso_examples.clone(),
        };
        extra.extend_from_slice(self.lib_extern);
        let crate_name_ = name.replace('-', "_");
        let harness = !matches!(
            kind,
            BinKind::Test { harness: false } | BinKind::ExampleTest { harness: false }
        );
        let mut cmd = self.flags.cmd(
            &crate_name_,
            path,
            out_dir,
            &["bin"],
            &extra,
            test,
            harness,
            self.config.terminal_artifacts == TerminalArtifacts::Metadata,
        );
        cmd.env("CARGO_BIN_NAME", name);
        if test {
            for (k, v) in self.test_env {
                cmd.env(k, v);
            }
        }
        run_cmd(&mut cmd, self.config.verbose)?;

        // Rename binary if dash vs underscore mismatch
        if crate_name_ != name {
            let wasm = format!("{out_dir}/{crate_name_}.wasm");
            let bin = format!("{out_dir}/{crate_name_}");
            if Path::new(&wasm).exists() {
                fs::rename(&wasm, format!("{out_dir}/{name}.wasm"))?;
            } else if Path::new(&bin).exists() {
                fs::rename(&bin, format!("{out_dir}/{name}"))?;
            }
        }
        Ok(())
    }
}

pub(super) fn resolve_lib_path(config: &BuildConfig) -> Option<String> {
    if !config.lib_path.is_empty() && Path::new(&config.lib_path).exists() {
        Some(config.lib_path.clone())
    } else if config.autolib && Path::new("src/lib.rs").exists() {
        Some("src/lib.rs".into())
    } else {
        None
    }
}

pub(super) fn resolve_bins(config: &BuildConfig) -> Vec<(String, String)> {
    let mut bins = Vec::new();

    if !config.crate_bin.is_empty() {
        for bin in &config.crate_bin {
            let name = bin
                .name
                .clone()
                .unwrap_or_else(|| config.crate_name.clone());

            // Skip binaries missing required features
            if !bin.required_features.is_empty()
                && !bin
                    .required_features
                    .iter()
                    .all(|f| config.crate_features_raw.contains(f))
            {
                eprintln!(
                    "Binary {name} not compiled: missing required features {:?}",
                    bin.required_features
                );
                continue;
            }

            if let Some(ref path) = bin.path {
                bins.push((name, path.clone()));
            } else if let Some(path) = search_bin_path(&name, &config.lib_path, &config.lib_name) {
                bins.push((name, path));
            } else {
                eprintln!(
                    "\x1b[0;1;31mERROR: failed to find file for binary target: {name}\x1b[0m"
                );
                std::process::exit(1);
            }
        }
    } else if !config.has_crate_bin && config.autobins {
        // No [[bin]] and no Nix crateBin: pure inference.
        bins.extend(super::configure::inferred_bins(&config.crate_name));
    }
    bins
}

pub(super) fn bin_has_test(config: &BuildConfig, name: &str) -> bool {
    !config
        .crate_bin
        .iter()
        .any(|bin| bin.no_test && bin.name.as_deref().unwrap_or(&config.crate_name) == name)
}

pub(super) fn test_examples(config: &BuildConfig) -> impl Iterator<Item = &CrateExample> {
    config.crate_example.iter().filter(|example| {
        example.test
            && example
                .required_features
                .iter()
                .all(|feature| config.crate_features_raw.contains(feature))
    })
}

pub(super) fn resolve_examples(
    config: &BuildConfig,
) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
    let mut examples = Vec::new();
    for example in &config.crate_example {
        let missing: Vec<&str> = example
            .required_features
            .iter()
            .filter(|feature| !config.crate_features_raw.contains(feature))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "Example {} requires inactive features: {}",
                example.name,
                missing.join(", ")
            )
            .into());
        }
        if !Path::new(&example.path).is_file() {
            return Err(format!(
                "failed to find file for example target {}: {}",
                example.name, example.path
            )
            .into());
        }
        examples.push((example.name.clone(), example.path.clone()));
    }
    Ok(examples)
}

/// Merge explicit `[[test]]` with autotests-inferred targets, dedupe by
/// name/path, filter on required-features, carry `harness` through.
pub(super) fn resolve_tests(config: &BuildConfig) -> Vec<(String, String, bool)> {
    let selected = match &config.test_target {
        None | Some(TestTarget::Suite { .. }) => None,
        Some(TestTarget::Integration { name }) => Some(name),
        Some(TestTarget::Library | TestTarget::Bin { .. } | TestTarget::Example { .. }) => {
            return Vec::new();
        }
    };
    let mut tests: Vec<(String, String, bool)> = Vec::new();
    for t in &config.crate_tests {
        if t.no_test || selected.is_some_and(|name| name != &t.name) {
            continue;
        }
        if !t.required_features.is_empty()
            && !t
                .required_features
                .iter()
                .all(|f| config.crate_features_raw.contains(f))
        {
            eprintln!(
                "Test {name} not compiled: missing required features {:?}",
                t.required_features,
                name = t.name
            );
            continue;
        }
        let Some(path) = t.path.clone().or_else(|| {
            [
                format!("tests/{n}.rs", n = t.name),
                format!("tests/{n}/main.rs", n = t.name),
            ]
            .into_iter()
            .find(|p| Path::new(p).exists())
        }) else {
            eprintln!(
                "\x1b[0;1;31mERROR: failed to find file for test target: {}\x1b[0m",
                t.name
            );
            std::process::exit(1);
        };
        tests.push((t.name.clone(), path, t.harness));
    }
    if config.autotests {
        for (name, path) in inferred_tests() {
            let taken = config.crate_tests.iter().any(|t| {
                t.name == name
                    || t.path.as_deref().is_some_and(|declared| {
                        let declared = Path::new(declared);
                        declared.strip_prefix(".").unwrap_or(declared) == Path::new(&path)
                    })
            });
            if !taken && selected.is_none_or(|target| target == &name) {
                tests.push((name, path, true));
            }
        }
    }
    tests
}

/// Cargo's autotests inference: tests/*.rs → stem, tests/*/main.rs → dirname.
/// Dotfiles skipped.
fn inferred_tests() -> Vec<(String, String)> {
    let mut tests = Vec::new();
    let Ok(entries) = fs::read_dir("tests") else {
        return tests;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let fname = entry.file_name();
        if fname.to_string_lossy().starts_with('.') {
            continue;
        }
        if p.extension().is_some_and(|e| e == "rs") && (p.is_file() || p.is_symlink()) {
            let name = p.file_stem().unwrap().to_string_lossy().to_string();
            tests.push((name, p.to_string_lossy().into_owned()));
        } else if p.is_dir() && p.join("main.rs").exists() {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            tests.push((name, p.join("main.rs").to_string_lossy().into_owned()));
        }
    }
    tests
}

fn search_bin_path(bin_name: &str, lib_path: &str, lib_name: &str) -> Option<String> {
    let bin_name_ = bin_name.replace('-', "_");
    let has_lib = (!lib_path.is_empty() && Path::new(lib_path).exists())
        || Path::new("src/lib.rs").exists()
        || Path::new(&format!("src/{lib_name}.rs")).exists();

    let mut candidates = Vec::new();
    if !has_lib {
        candidates.push(format!("src/{bin_name}.rs"));
        candidates.push(format!("src/{bin_name_}.rs"));
    }
    candidates.extend([
        format!("src/bin/{bin_name}.rs"),
        format!("src/bin/{bin_name}/main.rs"),
        format!("src/bin/{bin_name_}.rs"),
        format!("src/bin/{bin_name_}/main.rs"),
        "src/bin/main.rs".into(),
        "src/main.rs".into(),
    ]);
    candidates.into_iter().find(|c| Path::new(c).exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_build_that_links_the_normal_library_nowhere_skips_it_when_allowed() {
        let compiles = compiles_root_lib(false, true, TerminalArtifacts::Install, false);
        assert!(!compiles);
    }

    #[test]
    fn every_other_build_compiles_the_normal_library() {
        use TerminalArtifacts::{Discard, Install, Metadata};
        for (allowed, build_tests, mode, linked) in [
            (true, true, Install, false),
            (false, true, Install, true),
            (false, false, Install, false),
            (false, true, Metadata, false),
            (false, true, Discard, false),
        ] {
            assert!(
                compiles_root_lib(allowed, build_tests, mode, linked),
                "{allowed} {build_tests} {mode:?} {linked}"
            );
        }
    }
}
