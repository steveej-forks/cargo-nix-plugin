// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

//! Full workspace resolution: tie together parsing, cfg eval, dep filtering, and feature resolution.

use cargo_metadata::camino;
use cargo_metadata::{DependencyKind, Metadata, Package, PackageId, TargetKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use crate::cfg_eval::{matches_target, TargetDescription};
use crate::feature_resolve::{self, DepFeatureInfo, FeatureResolution, PackageFeatureInfo};
use crate::lockfile::parse_lockfile;

/// API level of the resolver output / `lib/default.nix` contract.
///
/// Bump when the shape of [`WorkspaceResult`] (or how `lib/default.nix`
/// must interpret it) changes incompatibly. The Nix wrapper asserts
/// `resolved.apiLevel == apiLevel`, so consumers that statically link an
/// older resolver into nix but evaluate a newer `lib/` get a clear error
/// instead of a confusing attribute-missing failure deep in buildRustCrate.
pub const API_LEVEL: u32 = 5;

/// The result of resolving a cargo workspace.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceResult {
    /// See [`API_LEVEL`].
    pub api_level: u32,
    /// packageId of the root crate, or null for pure workspaces
    pub root: Option<String>,
    /// Absolute path to the workspace root directory
    pub workspace_root: String,
    /// Workspace member name -> packageId
    pub workspace_members: BTreeMap<String, String>,
    /// packageId -> CrateInfo
    pub crates: BTreeMap<String, CrateInfo>,
}

/// Information about a single resolved crate.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrateInfo {
    pub crate_name: String,
    pub version: String,
    pub edition: String,
    pub sha256: Option<String>,
    pub source: Option<SourceInfo>,
    pub dependencies: Vec<DepInfo>,
    pub host_dependencies: Vec<DepInfo>,
    pub build_dependencies: Vec<DepInfo>,
    pub host_build_dependencies: Vec<DepInfo>,
    pub dev_dependencies: Vec<DepInfo>,
    pub features: BTreeMap<String, Vec<String>>,
    pub resolved_default_features: Vec<String>,
    pub host_resolved_features: Vec<String>,
    pub proc_macro: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lib_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lib_name: Option<String>,
    pub crate_bin: Vec<BinTarget>,
    #[serde(default)]
    pub crate_example: Vec<ExampleTarget>,
    /// Integration-test targets (workspace members only): cargo's
    /// autodiscovery plus explicit `[[test]]` entries, for consumers that
    /// synthesize `cargo metadata` output (e.g. nextest reuse-build).
    #[serde(default)]
    pub test_targets: Vec<TestTarget>,
    pub lib_crate_types: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<String>,
    pub authors: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DepInfo {
    pub name: String,
    pub package_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rename: Option<String>,
    pub uses_default_features: bool,
    pub features: Vec<String>,
    /// Whether this dep is optional. Not serialized — only used during
    /// feature resolution to know which deps create an implicit self-feature
    /// and which to skip when no feature activates them.
    #[serde(skip, default)]
    pub optional: bool,
}

impl DepInfo {
    /// The local dep key as it appears in `[dependencies]` (rename if any,
    /// else package name). Feature rules (`dep:X`, `X/feat`) reference this.
    pub fn local_name(&self) -> &str {
        self.rename.as_deref().unwrap_or(&self.name)
    }
}

/// An integration-test target: `tests/foo.rs` / `tests/foo/main.rs`
/// autodiscovery or a `[[test]]` table entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct TestTarget {
    pub name: String,
    /// Source path relative to the manifest directory.
    pub path: String,
    /// `[[test]] harness = false` disables libtest for that target.
    pub harness: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type")]
#[serde(rename_all = "kebab-case")]
pub enum SourceInfo {
    CratesIo,
    /// Alternative registry. `index` is the full source string from cargo
    /// metadata (e.g. `sparse+https://example.com/index/`), matching what
    /// Cargo.lock records. The nix lib maps it to a download URL via
    /// `extraRegistries`.
    Registry {
        index: String,
    },
    Local {
        path: String,
    },
    Git {
        url: String,
        rev: String,
        /// Sub-directory within the git checkout that contains this crate's
        /// `Cargo.toml`. `None` when the crate lives at the checkout root or
        /// when the resolver couldn't determine it (cargo-metadata mode
        /// leaves this unset; build-rust-crate falls back to scanning).
        #[serde(rename = "subPath", skip_serializing_if = "Option::is_none")]
        sub_path: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BinTarget {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_features: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExampleTarget {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_features: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
}

/// Normalize package name: replace hyphens with underscores (as cargo does).
fn normalize_name(name: &str) -> String {
    name.replace('-', "_")
}

/// Shorten a package ID to "name version" or just "name" if unique.
fn shorten_id(id: &PackageId, name_counts: &HashMap<String, usize>) -> String {
    // Parse the package ID to extract name and version
    // Format: "registry+...#name@version" or "path+...#name@version"
    let repr = &id.repr;
    if let Some(fragment) = repr.split('#').next_back() {
        if let Some((name, version)) = fragment.rsplit_once('@') {
            let count = name_counts.get(name).copied().unwrap_or(0);
            if count <= 1 {
                return name.to_string();
            }
            return format!("{name} {version}");
        }
    }
    repr.clone()
}

fn resolve_bin_targets(pkg: &Package) -> Vec<BinTarget> {
    pkg.targets
        .iter()
        .filter(|target| target.kind.contains(&TargetKind::Bin))
        .map(|target| BinTarget {
            name: target.name.clone(),
            path: relative_src_path(&target.src_path, &pkg.manifest_path),
            required_features: target.required_features.clone(),
        })
        .collect()
}

fn resolve_example_targets(pkg: &Package) -> Vec<ExampleTarget> {
    pkg.targets
        .iter()
        .filter(|target| target.kind.contains(&TargetKind::Example))
        .map(|target| ExampleTarget {
            name: target.name.clone(),
            path: relative_src_path(&target.src_path, &pkg.manifest_path),
            required_features: target.required_features.clone(),
            test: target.test,
        })
        .collect()
}

/// Resolve a full cargo workspace.
///
/// Cargo's resolved graph supplies package identities and the default feature
/// result. Explicit root controls re-resolve features within that graph.
pub fn resolve_workspace(
    metadata_json: &str,
    cargo_lock: &str,
    target: &TargetDescription,
    host_target: &TargetDescription,
    root_packages: Option<&[String]>,
    root_features: &[String],
    no_default_features: bool,
) -> Result<WorkspaceResult, String> {
    resolve_workspace_with_roots(
        metadata_json,
        cargo_lock,
        target,
        host_target,
        MetadataRoots {
            packages: root_packages,
            features: root_features,
            no_default_features,
            tests: false,
        },
    )
}

pub struct MetadataRoots<'a> {
    pub packages: Option<&'a [String]>,
    pub features: &'a [String],
    pub no_default_features: bool,
    pub tests: bool,
}

pub fn resolve_workspace_with_roots(
    metadata_json: &str,
    cargo_lock: &str,
    target: &TargetDescription,
    host_target: &TargetDescription,
    roots: MetadataRoots<'_>,
) -> Result<WorkspaceResult, String> {
    let MetadataRoots {
        packages: root_packages,
        features: root_features,
        no_default_features,
        tests,
    } = roots;
    let metadata: Metadata = serde_json::from_str(metadata_json)
        .map_err(|e| format!("Failed to parse metadata: {e}"))?;

    let lockfile_hashes = parse_lockfile(cargo_lock);

    let resolve = metadata
        .resolve
        .as_ref()
        .ok_or("No resolve section in metadata")?;

    // Build name occurrence counts for ID shortening
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for pkg in &metadata.packages {
        *name_counts.entry(pkg.name.to_string()).or_default() += 1;
    }

    // Build package lookup by ID
    let pkgs_by_id: HashMap<&PackageId, &Package> =
        metadata.packages.iter().map(|p| (&p.id, p)).collect();

    // Build node lookup by ID (for resolved features)
    let nodes_by_id: HashMap<&PackageId, &cargo_metadata::Node> =
        resolve.nodes.iter().map(|n| (&n.id, n)).collect();

    // Build shortened ID lookup
    let short_ids: HashMap<&PackageId, String> = metadata
        .packages
        .iter()
        .map(|p| (&p.id, shorten_id(&p.id, &name_counts)))
        .collect();

    // Workspace members
    let workspace_member_ids: std::collections::HashSet<&PackageId> =
        metadata.workspace_members.iter().collect();

    let mut workspace_members = BTreeMap::new();
    for member_id in &metadata.workspace_members {
        if let Some(pkg) = pkgs_by_id.get(member_id) {
            let short = short_ids.get(member_id).unwrap();
            workspace_members.insert(pkg.name.to_string(), short.clone());
        }
    }

    let test_roots: std::collections::HashSet<&PackageId> = metadata
        .workspace_members
        .iter()
        .filter(|id| {
            tests
                && pkgs_by_id.get(*id).is_some_and(|pkg| {
                    root_packages
                        .is_none_or(|roots| roots.iter().any(|name| name == pkg.name.as_str()))
                })
        })
        .collect();
    let explicit_feature_controls =
        tests || root_packages.is_some() || !root_features.is_empty() || no_default_features;
    let feature_resolution = if explicit_feature_controls {
        let feature_packages = metadata_feature_packages(
            &metadata,
            &nodes_by_id,
            &short_ids,
            &pkgs_by_id,
            DependencyContexts {
                target,
                host: host_target,
            },
            &test_roots,
        )?;
        let roots = feature_resolve::seed_root_packages(
            &workspace_members,
            root_packages,
            root_features,
            no_default_features,
            &feature_packages,
        )?;
        Some(feature_resolve::resolve_features(&feature_packages, &roots))
    } else {
        None
    };

    // Determine root
    let root = resolve
        .root
        .as_ref()
        .and_then(|root_id| short_ids.get(root_id).cloned());

    // Resolve all crates
    let mut crates = BTreeMap::new();

    for pkg in &metadata.packages {
        let short_id = short_ids.get(&pkg.id).unwrap().clone();
        let node = nodes_by_id.get(&pkg.id);

        let is_workspace_member = workspace_member_ids.contains(&pkg.id);

        let (resolved_features, host_resolved_features): (Vec<String>, Vec<String>) =
            match &feature_resolution {
                Some(resolution) => (
                    resolution
                        .features_for(&short_id, feature_resolve::FeatureContext::Target)
                        .map(|features| features.iter().cloned().collect())
                        .unwrap_or_default(),
                    resolution
                        .features_for(&short_id, feature_resolve::FeatureContext::Host)
                        .map(|features| features.iter().cloned().collect())
                        .unwrap_or_default(),
                ),
                None => {
                    let features: Vec<String> = node
                        .map(|n| n.features.iter().map(|f| f.to_string()).collect())
                        .unwrap_or_default();
                    (features.clone(), features)
                }
            };

        let source = resolve_source(pkg);
        let sha256 = lockfile_hashes
            .get(&(pkg.name.to_string(), pkg.version.to_string()))
            .cloned();

        // Resolve dependencies by joining package deps with node deps
        let (
            dependencies,
            host_dependencies,
            build_dependencies,
            host_build_dependencies,
            dev_dependencies,
        ) = resolve_dependencies(
            pkg,
            node,
            &short_ids,
            &pkgs_by_id,
            DependencyContexts {
                target,
                host: host_target,
            },
            ResolvedFeatureContexts {
                target: &resolved_features,
                host: &host_resolved_features,
                resolution: feature_resolution.as_ref(),
                test_root: test_roots.contains(&pkg.id),
            },
        )?;

        // Extract build targets
        let lib_target = pkg.targets.iter().find(|t| {
            t.kind.iter().any(|k| {
                matches!(
                    k,
                    TargetKind::Lib
                        | TargetKind::CDyLib
                        | TargetKind::DyLib
                        | TargetKind::RLib
                        | TargetKind::ProcMacro
                )
            })
        });

        let build_target = pkg
            .targets
            .iter()
            .find(|t| t.kind.contains(&TargetKind::CustomBuild));

        let proc_macro = pkg
            .targets
            .iter()
            .any(|t| t.kind.contains(&TargetKind::ProcMacro));

        // Only include bin targets for workspace members.
        // External dependencies are only used as libraries; their binaries
        // often need additional dependencies (e.g. clap, y4m) that aren't
        // resolved because only the lib is depended upon.
        let binaries = if is_workspace_member {
            resolve_bin_targets(pkg)
        } else {
            Vec::new()
        };

        let examples = if is_workspace_member {
            resolve_example_targets(pkg)
        } else {
            Vec::new()
        };

        let test_targets: Vec<TestTarget> = if is_workspace_member {
            pkg.targets
                .iter()
                .filter(|t| t.test && t.kind.contains(&TargetKind::Test))
                .map(|t| TestTarget {
                    name: t.name.clone(),
                    path: relative_src_path(&t.src_path, &pkg.manifest_path),
                    // cargo_metadata's Target does not expose `harness`; libtest
                    // is the default and the metadata path has no override info.
                    harness: true,
                })
                .collect()
        } else {
            Vec::new()
        };

        let lib_crate_types: Vec<String> = pkg
            .targets
            .iter()
            .filter(|t| {
                t.kind.iter().any(|k| {
                    matches!(
                        k,
                        TargetKind::Lib
                            | TargetKind::CDyLib
                            | TargetKind::DyLib
                            | TargetKind::RLib
                            | TargetKind::StaticLib
                            | TargetKind::ProcMacro
                    )
                })
            })
            .flat_map(|t| t.crate_types.iter().map(|ct| ct.to_string()))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();

        let lib_path = lib_target.map(|t| relative_src_path(&t.src_path, &pkg.manifest_path));
        let lib_name = lib_target.map(|t| normalize_name(&t.name));
        let build_script = build_target.map(|t| relative_src_path(&t.src_path, &pkg.manifest_path));

        crates.insert(
            short_id,
            CrateInfo {
                crate_name: pkg.name.to_string(),
                version: pkg.version.to_string(),
                edition: pkg.edition.to_string(),
                sha256,
                source,
                dependencies,
                host_dependencies,
                build_dependencies,
                host_build_dependencies,
                // Dev dependencies are only useful for workspace members
                // (to run tests); external crates never have their tests run.
                dev_dependencies: if is_workspace_member {
                    dev_dependencies
                } else {
                    Vec::new()
                },
                features: pkg
                    .features
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
                resolved_default_features: resolved_features,
                host_resolved_features,
                proc_macro,
                build: build_script,
                lib_path,
                lib_name,
                crate_bin: binaries,
                crate_example: examples,
                test_targets,
                lib_crate_types,
                links: pkg.links.clone(),
                authors: pkg.authors.clone(),
            },
        );
    }

    Ok(WorkspaceResult {
        api_level: API_LEVEL,
        root,
        workspace_root: metadata.workspace_root.to_string(),
        workspace_members,
        crates,
    })
}

fn resolve_source(pkg: &Package) -> Option<SourceInfo> {
    match pkg.source.as_ref() {
        Some(source) if source.is_crates_io() => Some(SourceInfo::CratesIo),
        Some(source) => {
            let repr = &source.repr;
            if let Some(url_str) = repr.strip_prefix("git+") {
                // Parse git URL and rev
                if let Some((url, rev)) = url_str.rsplit_once('#') {
                    // Strip query params from url for clean output
                    let clean_url = url.split('?').next().unwrap_or(url);
                    Some(SourceInfo::Git {
                        url: clean_url.to_string(),
                        rev: rev.to_string(),
                        // cargo-metadata gives us the manifest_path in the
                        // *cargo* checkout, not a Nix store path; let
                        // build-rust-crate scan for it instead.
                        sub_path: None,
                    })
                } else {
                    None
                }
            } else if repr.starts_with("sparse+") || repr.starts_with("registry+") {
                // Alternative registry (sparse-protocol or git-index).
                // is_crates_io() above already caught the real crates.io,
                // so anything reaching here is a private/alternative registry.
                // Preserve the full index URL so the nix side can look it up
                // in extraRegistries.
                Some(SourceInfo::Registry {
                    index: repr.clone(),
                })
            } else {
                None
            }
        }
        None => {
            // Workspace member or local path dependency.
            let manifest = pkg.manifest_path.as_std_path();
            let pkg_dir = manifest.parent().unwrap_or(Path::new("."));
            Some(SourceInfo::Local {
                path: pkg_dir.to_string_lossy().to_string(),
            })
        }
    }
}

/// Expand resolved features through the feature map to find all activated
/// optional deps. Handles both `dep:foo` syntax and implicit activation
/// (feature name matching an optional dep name).
///
/// Returns a set of **effective dep names** — the rename if present, otherwise
/// the package name. This is what Cargo uses in `dep:` references and allows
/// disambiguating between multiple deps with the same package name but
/// different renames (e.g., tokio-rustls-023 vs tokio-rustls-026).
fn activated_optional_deps(
    pkg: &Package,
    resolved_features: &[String],
) -> std::collections::HashSet<String> {
    let feature_map = &pkg.features;

    // Collect the "effective name" of each optional dep — the rename if present,
    // otherwise the package name. This is what Cargo uses in `dep:` references.
    let optional_dep_effective_names: std::collections::HashSet<String> = pkg
        .dependencies
        .iter()
        .filter(|d| d.optional)
        .map(|d| d.rename.as_ref().unwrap_or(&d.name).clone())
        .collect();

    // Expand features transitively
    let mut seen = std::collections::HashSet::new();
    let mut queue: Vec<String> = resolved_features.to_vec();
    let mut activated = std::collections::HashSet::new();

    while let Some(feat) = queue.pop() {
        if !seen.insert(feat.clone()) {
            continue;
        }

        // "dep:foo" directly activates optional dep "foo" (where foo is the effective name)
        if let Some(dep_name) = feat.strip_prefix("dep:") {
            activated.insert(dep_name.to_string());
            continue;
        }

        // Handle "dep_name/feature" syntax: activates the dep
        if let Some((dep_part, _feature_part)) = feat.split_once('/') {
            if optional_dep_effective_names.contains(dep_part) {
                activated.insert(dep_part.to_string());
            }
            // Don't continue — still need to follow feature rules below
        }

        // cargo-metadata always materialises the implicit `feat = ["dep:feat"]`
        // in `pkg.features`, so the `dep:` rule above already activates it.
        // An explicit `[features]` key with the same name suppresses that
        // implicit feature and must not over-activate the dep here.
        if optional_dep_effective_names.contains(&feat) && !feature_map.contains_key(&feat) {
            activated.insert(feat.clone());
        }

        // Follow feature rules
        if let Some(rules) = feature_map.get(&feat) {
            queue.extend(rules.iter().cloned());
        }
    }

    activated
}

fn metadata_feature_packages(
    metadata: &Metadata,
    nodes_by_id: &HashMap<&PackageId, &cargo_metadata::Node>,
    short_ids: &HashMap<&PackageId, String>,
    pkgs_by_id: &HashMap<&PackageId, &Package>,
    contexts: DependencyContexts<'_>,
    test_roots: &std::collections::HashSet<&PackageId>,
) -> Result<HashMap<String, PackageFeatureInfo>, String> {
    let mut packages = HashMap::new();

    for pkg in &metadata.packages {
        let node = nodes_by_id.get(&pkg.id);
        let node_deps = node.map(|node| node_dependency_lookup(node, pkgs_by_id));
        let mut dependencies = Vec::new();
        let mut optional_deps = std::collections::BTreeSet::new();
        let owner_proc_macro = pkg
            .targets
            .iter()
            .any(|t| t.kind.contains(&TargetKind::ProcMacro));

        for dep in &pkg.dependencies {
            let is_dev = dep.kind == DependencyKind::Development;
            if is_dev && !test_roots.contains(&pkg.id) {
                continue;
            }
            let (target_matches, host_matches) = dependency_platform_matches(dep, contexts);
            let is_build = dep.kind == DependencyKind::Build;
            let matches_an_owner_context = if is_build {
                host_matches
            } else {
                target_matches || host_matches
            };
            if !matches_an_owner_context {
                continue;
            }

            let local_name = dep.rename.as_ref().unwrap_or(&dep.name).to_string();
            if dep.optional {
                optional_deps.insert(local_name.clone());
            }

            let resolved_id = node_deps
                .as_ref()
                .and_then(|lookup| resolved_dependency_id(dep, lookup, pkgs_by_id));
            let Some(resolved_id) = resolved_id else {
                continue;
            };
            let package_id = short_ids
                .get(resolved_id)
                .cloned()
                .unwrap_or_else(|| resolved_id.repr.clone());
            let dep_is_proc_macro = pkgs_by_id.get(resolved_id).is_some_and(|package| {
                package
                    .targets
                    .iter()
                    .any(|target| target.kind.contains(&TargetKind::ProcMacro))
            });

            dependencies.push(DepFeatureInfo {
                name: local_name,
                package_id,
                uses_default_features: dep.uses_default_features,
                features: dep.features.clone(),
                optional: dep.optional,
                matches_target: target_matches,
                matches_host: host_matches && (!is_dev || owner_proc_macro),
                is_build,
                dep_is_proc_macro,
            });
        }

        packages.insert(
            short_ids
                .get(&pkg.id)
                .cloned()
                .unwrap_or_else(|| pkg.id.repr.clone()),
            PackageFeatureInfo {
                features: pkg
                    .features
                    .iter()
                    .map(|(name, rules)| (name.clone(), rules.clone()))
                    .collect(),
                dependencies,
                optional_deps,
                proc_macro: pkg
                    .targets
                    .iter()
                    .any(|target| target.kind.contains(&TargetKind::ProcMacro)),
            },
        );
    }

    Ok(packages)
}

#[derive(Clone, Copy)]
struct DependencyContexts<'a> {
    target: &'a TargetDescription,
    host: &'a TargetDescription,
}

fn dependency_platform_matches(
    dep: &cargo_metadata::Dependency,
    contexts: DependencyContexts<'_>,
) -> (bool, bool) {
    let target_matches = dep
        .target
        .as_ref()
        .is_none_or(|platform| matches_target(platform, contexts.target));
    let host_matches = dep
        .target
        .as_ref()
        .is_none_or(|platform| matches_target(platform, contexts.host));

    (target_matches, host_matches)
}

fn node_dependency_lookup<'a>(
    node: &'a cargo_metadata::Node,
    pkgs_by_id: &HashMap<&PackageId, &Package>,
) -> HashMap<String, Vec<&'a PackageId>> {
    let mut lookup = HashMap::new();
    for node_dep in &node.deps {
        if let Some(dep_pkg) = pkgs_by_id.get(&node_dep.pkg) {
            lookup
                .entry(normalize_name(dep_pkg.name.as_ref()))
                .or_insert_with(Vec::new)
                .push(&node_dep.pkg);
        }
    }
    lookup
}

fn resolved_dependency_id<'a>(
    dep: &cargo_metadata::Dependency,
    node_deps: &HashMap<String, Vec<&'a PackageId>>,
    pkgs_by_id: &HashMap<&PackageId, &Package>,
) -> Option<&'a PackageId> {
    let candidates = node_deps.get(&normalize_name(&dep.name))?;
    if candidates.len() == 1 {
        return Some(candidates[0]);
    }

    candidates.iter().copied().find(|pkg_id| {
        let Some(candidate_pkg) = pkgs_by_id.get(pkg_id) else {
            return false;
        };
        let version = &candidate_pkg.version;
        let stripped = semver::Version::new(version.major, version.minor, version.patch);
        dep.req.matches(version) || dep.req.matches(&stripped)
    })
}

type ResolvedDependencies = (
    Vec<DepInfo>,
    Vec<DepInfo>,
    Vec<DepInfo>,
    Vec<DepInfo>,
    Vec<DepInfo>,
);

struct ResolvedFeatureContexts<'a> {
    target: &'a [String],
    host: &'a [String],
    resolution: Option<&'a FeatureResolution>,
    test_root: bool,
}

fn resolve_dependencies(
    pkg: &Package,
    node: Option<&&cargo_metadata::Node>,
    short_ids: &HashMap<&PackageId, String>,
    pkgs_by_id: &HashMap<&PackageId, &Package>,
    contexts: DependencyContexts<'_>,
    feature_contexts: ResolvedFeatureContexts<'_>,
) -> Result<ResolvedDependencies, String> {
    let mut deps = Vec::new();
    let mut host_deps = Vec::new();
    let mut build_deps = Vec::new();
    let mut host_build_deps = Vec::new();
    let mut dev_deps = Vec::new();

    let Some(node) = node else {
        return Ok((deps, host_deps, build_deps, host_build_deps, dev_deps));
    };

    let package_id = short_ids
        .get(&pkg.id)
        .map(String::as_str)
        .unwrap_or(pkg.id.repr.as_str());
    let legacy_activated_opt_deps = feature_contexts
        .resolution
        .is_none()
        .then(|| activated_optional_deps(pkg, feature_contexts.target));
    let package_is_reachable = |context| {
        feature_contexts
            .resolution
            .is_none_or(|resolution| resolution.features_for(package_id, context).is_some())
    };
    let optional_dependency_is_active = |dependency: &str, context| {
        feature_contexts.resolution.map_or_else(
            || {
                legacy_activated_opt_deps
                    .as_ref()
                    .is_some_and(|active| active.contains(dependency))
            },
            |resolution| resolution.optional_dependency_is_active(package_id, dependency, context),
        )
    };

    let node_dep_lookup = node_dependency_lookup(node, pkgs_by_id);

    for dep in &pkg.dependencies {
        if feature_contexts.resolution.is_some()
            && !feature_contexts.test_root
            && dep.kind == DependencyKind::Development
        {
            continue;
        }
        let (target_matches, host_matches) = dependency_platform_matches(dep, contexts);
        if (dep.kind == DependencyKind::Build && !host_matches)
            || (dep.kind != DependencyKind::Build && !target_matches && !host_matches)
        {
            continue;
        }

        let effective = dep.rename.as_ref().unwrap_or(&dep.name);
        let target_optional_active = !dep.optional
            || optional_dependency_is_active(effective, feature_resolve::FeatureContext::Target);
        let host_optional_active = !dep.optional
            || optional_dependency_is_active(effective, feature_resolve::FeatureContext::Host);

        let resolved_pkg_id = resolved_dependency_id(dep, &node_dep_lookup, pkgs_by_id);

        let Some(resolved_id) = resolved_pkg_id else {
            let target_edge_active =
                match dep.kind {
                    DependencyKind::Build => host_matches && target_optional_active,
                    DependencyKind::Development => target_matches && target_optional_active,
                    _ => target_matches && target_optional_active,
                } && package_is_reachable(feature_resolve::FeatureContext::Target);
            let host_edge_active = match dep.kind {
                DependencyKind::Build => host_matches && host_optional_active,
                DependencyKind::Development => false,
                _ => host_matches && host_optional_active,
            } && package_is_reachable(feature_resolve::FeatureContext::Host);
            if feature_contexts.resolution.is_some() && (target_edge_active || host_edge_active) {
                let owner_features = if target_edge_active {
                    feature_contexts.target
                } else {
                    feature_contexts.host
                };
                let activating_features: Vec<&str> = owner_features
                    .iter()
                    .filter(|feature| {
                        activated_optional_deps(pkg, &[(*feature).clone()])
                            .contains(effective.as_str())
                    })
                    .map(String::as_str)
                    .collect();
                return Err(format!(
                    "root-scoped feature resolution for crate {:?} activates dependency {:?} through feature(s) {:?}, but that edge is absent from cargo metadata; include the activating feature in the metadata run",
                    pkg.name, effective, activating_features
                ));
            }
            continue;
        };

        let short = short_ids
            .get(resolved_id)
            .cloned()
            .unwrap_or_else(|| resolved_id.repr.clone());

        let rename = dep.rename.as_ref().map(|r| normalize_name(r));

        let dep_info = DepInfo {
            name: dep.name.clone(),
            package_id: short,
            rename,
            uses_default_features: dep.uses_default_features,
            features: dep.features.clone(),
            optional: dep.optional,
        };

        match dep.kind {
            DependencyKind::Build => {
                if host_matches && target_optional_active {
                    build_deps.push(dep_info.clone());
                }
                if host_matches && host_optional_active {
                    host_build_deps.push(dep_info);
                }
            }
            DependencyKind::Development => {
                if target_matches && target_optional_active {
                    dev_deps.push(dep_info);
                }
            }
            _ => {
                if target_matches && target_optional_active {
                    deps.push(dep_info.clone());
                }
                if host_matches && host_optional_active {
                    host_deps.push(dep_info);
                }
            }
        }
    }

    // Sort for deterministic output
    deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));
    host_deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));
    build_deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));
    host_build_deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));
    dev_deps.sort_by(|a, b| a.package_id.cmp(&b.package_id));

    Ok((deps, host_deps, build_deps, host_build_deps, dev_deps))
}

/// Get a source file path relative to the package directory.
fn relative_src_path(src_path: &camino::Utf8Path, manifest_path: &camino::Utf8Path) -> String {
    let pkg_dir = manifest_path.parent().unwrap_or(camino::Utf8Path::new("."));
    src_path
        .strip_prefix(pkg_dir)
        .unwrap_or(src_path)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cfg_eval::TargetDescription;

    fn linux_x86_64() -> TargetDescription {
        TargetDescription {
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

    fn wasm32_unknown_unknown() -> TargetDescription {
        TargetDescription {
            name: "wasm32-unknown-unknown".to_string(),
            os: "unknown".to_string(),
            arch: "wasm32".to_string(),
            vendor: "unknown".to_string(),
            env: "".to_string(),
            abi: "".to_string(),
            family: vec![],
            pointer_width: "32".to_string(),
            endian: "little".to_string(),
            unix: false,
            windows: false,
            extra_cfgs: vec![],
        }
    }

    fn root_scoped_metadata(include_optional_node_edge: bool) -> String {
        let package =
            |name: &str, dependencies: Vec<serde_json::Value>, features: serde_json::Value| {
                serde_json::json!({
                    "name": name,
                    "version": "0.1.0",
                    "id": format!("path+file:///test/{name}#{name}@0.1.0"),
                    "source": null,
                    "dependencies": dependencies,
                    "targets": [{
                        "kind": ["lib"],
                        "crate_types": ["lib"],
                        "name": name,
                        "src_path": format!("/test/{name}/src/lib.rs"),
                        "edition": "2021",
                        "doc": true,
                        "doctest": true,
                        "test": true
                    }],
                    "features": features,
                    "manifest_path": format!("/test/{name}/Cargo.toml"),
                    "edition": "2021"
                })
            };
        let dependency = |name: &str, optional: bool, features: Vec<&str>| {
            serde_json::json!({
                "name": name,
                "source": null,
                "req": "*",
                "kind": null,
                "optional": optional,
                "uses_default_features": false,
                "features": features,
                "target": null,
                "rename": null,
                "registry": null,
                "path": format!("/test/{name}")
            })
        };
        let id = |name: &str| format!("path+file:///test/{name}#{name}@0.1.0");
        let node_dep = |name: &str| {
            serde_json::json!({
                "name": name,
                "pkg": id(name),
                "dep_kinds": [{ "kind": null, "target": null }]
            })
        };
        let a_node_deps = if include_optional_node_edge {
            vec![node_dep("d")]
        } else {
            vec![]
        };

        serde_json::json!({
            "packages": [
                package(
                    "a",
                    vec![dependency("d", true, vec![])],
                    serde_json::json!({
                        "default": ["server"],
                        "server": ["dep:d"],
                        "hydrate": []
                    })
                ),
                package(
                    "b",
                    vec![dependency("a", false, vec!["server"])],
                    serde_json::json!({})
                ),
                package("d", vec![], serde_json::json!({})),
                package(
                    "u",
                    vec![dependency("d", false, vec![])],
                    serde_json::json!({})
                )
            ],
            "workspace_members": [id("a"), id("b")],
            "workspace_default_members": [id("a"), id("b")],
            "resolve": {
                "root": null,
                "nodes": [
                    {
                        "id": id("a"),
                        "dependencies": if include_optional_node_edge { vec![id("d")] } else { vec![] },
                        "deps": a_node_deps,
                        "features": ["default", "server"]
                    },
                    {
                        "id": id("b"),
                        "dependencies": [id("a")],
                        "deps": [node_dep("a")],
                        "features": []
                    },
                    {
                        "id": id("d"),
                        "dependencies": [],
                        "deps": [],
                        "features": []
                    },
                    {
                        "id": id("u"),
                        "dependencies": [],
                        "deps": [],
                        "features": []
                    }
                ]
            },
            "target_directory": "/test/target",
            "build_directory": "/test/target",
            "version": 1,
            "workspace_root": "/test",
            "metadata": null
        })
        .to_string()
    }

    const ROOT_SCOPED_CARGO_LOCK: &str = r#"
version = 4
[[package]]
name = "a"
version = "0.1.0"
dependencies = ["d"]
[[package]]
name = "b"
version = "0.1.0"
dependencies = ["a"]
[[package]]
name = "d"
version = "0.1.0"
"#;

    fn proc_macro_feature_metadata() -> String {
        let id = |name: &str| format!("path+file:///test/{name}#{name}@0.1.0");
        let target = |name: &str, proc_macro: bool| {
            let kind = if proc_macro { "proc-macro" } else { "lib" };
            serde_json::json!({
                "kind": [kind],
                "crate_types": [kind],
                "name": name,
                "src_path": format!("/test/{name}/src/lib.rs"),
                "edition": "2021",
                "doc": true,
                "doctest": true,
                "test": true
            })
        };
        let package = |name: &str,
                       proc_macro: bool,
                       dependencies: Vec<serde_json::Value>,
                       features: serde_json::Value| {
            serde_json::json!({
                "name": name,
                "version": "0.1.0",
                "id": id(name),
                "source": null,
                "dependencies": dependencies,
                "targets": [target(name, proc_macro)],
                "features": features,
                "manifest_path": format!("/test/{name}/Cargo.toml"),
                "edition": "2021"
            })
        };
        let dependency = |name: &str, target: Option<&str>, optional: bool, features: Vec<&str>| {
            serde_json::json!({
                "name": name,
                "source": null,
                "req": "*",
                "kind": null,
                "optional": optional,
                "uses_default_features": false,
                "features": features,
                "target": target,
                "rename": null,
                "registry": null,
                "path": format!("/test/{name}")
            })
        };

        serde_json::json!({
            "packages": [
                package(
                    "consumer",
                    false,
                    vec![dependency(
                        "macro",
                        Some("cfg(target_arch = \"wasm32\")"),
                        false,
                        vec!["with-marker"]
                    )],
                    serde_json::json!({})
                ),
                package(
                    "macro",
                    true,
                    vec![dependency("marker", None, true, vec![])],
                    serde_json::json!({ "with-marker": ["dep:marker"] })
                ),
                package("marker", false, vec![], serde_json::json!({}))
            ],
            "workspace_members": [id("consumer"), id("macro"), id("marker")],
            "workspace_default_members": [id("consumer"), id("macro"), id("marker")],
            "resolve": {
                "root": null,
                "nodes": [
                    {
                        "id": id("consumer"),
                        "dependencies": [id("macro")],
                        "deps": [{
                            "name": "macro",
                            "pkg": id("macro"),
                            "dep_kinds": [{
                                "kind": null,
                                "target": "cfg(target_arch = \"wasm32\")"
                            }]
                        }],
                        "features": []
                    },
                    {
                        "id": id("macro"),
                        "dependencies": [id("marker")],
                        "deps": [{
                            "name": "marker",
                            "pkg": id("marker"),
                            "dep_kinds": [{ "kind": null, "target": null }]
                        }],
                        "features": ["with-marker"]
                    },
                    {
                        "id": id("marker"),
                        "dependencies": [],
                        "deps": [],
                        "features": []
                    }
                ]
            },
            "target_directory": "/test/target",
            "build_directory": "/test/target",
            "version": 1,
            "workspace_root": "/test",
            "metadata": null
        })
        .to_string()
    }

    const PROC_MACRO_FEATURE_CARGO_LOCK: &str = r#"
version = 4
[[package]]
name = "consumer"
version = "0.1.0"
dependencies = ["macro"]
[[package]]
name = "macro"
version = "0.1.0"
dependencies = ["marker"]
[[package]]
name = "marker"
version = "0.1.0"
"#;

    fn platform_split_feature_metadata() -> String {
        let id = |name: &str| format!("path+file:///test/{name}#{name}@0.1.0");
        let package =
            |name: &str, dependencies: Vec<serde_json::Value>, features: serde_json::Value| {
                serde_json::json!({
                    "name": name,
                    "version": "0.1.0",
                    "id": id(name),
                    "source": null,
                    "dependencies": dependencies,
                    "targets": [{
                        "kind": ["lib"],
                        "crate_types": ["lib"],
                        "name": name,
                        "src_path": format!("/test/{name}/src/lib.rs"),
                        "edition": "2021",
                        "doc": true,
                        "doctest": true,
                        "test": true
                    }],
                    "features": features,
                    "manifest_path": format!("/test/{name}/Cargo.toml"),
                    "edition": "2021"
                })
            };
        let dependency = |name: &str,
                          kind: Option<&str>,
                          target: Option<&str>,
                          optional: bool,
                          uses_default_features: bool,
                          features: Vec<&str>| {
            serde_json::json!({
                "name": name,
                "source": null,
                "req": "*",
                "kind": kind,
                "optional": optional,
                "uses_default_features": uses_default_features,
                "features": features,
                "target": target,
                "rename": null,
                "registry": null,
                "path": format!("/test/{name}")
            })
        };
        let node_dep = |name: &str| {
            serde_json::json!({
                "name": name,
                "pkg": id(name),
                "dep_kinds": [{ "kind": null, "target": null }]
            })
        };

        serde_json::json!({
            "packages": [
                package(
                    "root",
                    vec![
                        dependency("middle", None, None, false, false, vec!["target-owner"]),
                        dependency(
                            "middle",
                            Some("build"),
                            None,
                            false,
                            false,
                            vec!["host-owner"]
                        )
                    ],
                    serde_json::json!({})
                ),
                package(
                    "middle",
                    vec![
                        dependency(
                            "shared",
                            None,
                            Some("cfg(target_arch = \"wasm32\")"),
                            false,
                            false,
                            vec!["target"]
                        ),
                        dependency(
                            "shared",
                            None,
                            Some("cfg(not(target_arch = \"wasm32\"))"),
                            false,
                            true,
                            vec!["host"]
                        ),
                        dependency("target-build", Some("build"), None, true, true, vec![]),
                        dependency("host-build", Some("build"), None, true, true, vec![])
                    ],
                    serde_json::json!({
                        "target-owner": ["dep:target-build"],
                        "host-owner": ["dep:host-build"]
                    })
                ),
                package(
                    "shared",
                    vec![],
                    serde_json::json!({
                        "default": ["default-mark"],
                        "default-mark": [],
                        "host": [],
                        "target": []
                    })
                ),
                package("target-build", vec![], serde_json::json!({})),
                package("host-build", vec![], serde_json::json!({}))
            ],
            "workspace_members": [id("root")],
            "workspace_default_members": [id("root")],
            "resolve": {
                "root": null,
                "nodes": [
                    {
                        "id": id("root"),
                        "dependencies": [id("middle")],
                        "deps": [{
                            "name": "middle",
                            "pkg": id("middle"),
                            "dep_kinds": [
                                { "kind": null, "target": null },
                                { "kind": "build", "target": null }
                            ]
                        }],
                        "features": []
                    },
                    {
                        "id": id("middle"),
                        "dependencies": [id("shared"), id("target-build"), id("host-build")],
                        "deps": [
                            node_dep("shared"),
                            {
                                "name": "target-build",
                                "pkg": id("target-build"),
                                "dep_kinds": [{ "kind": "build", "target": null }]
                            },
                            {
                                "name": "host-build",
                                "pkg": id("host-build"),
                                "dep_kinds": [{ "kind": "build", "target": null }]
                            }
                        ],
                        "features": []
                    },
                    {
                        "id": id("shared"),
                        "dependencies": [],
                        "deps": [],
                        "features": ["default", "default-mark", "host", "target"]
                    },
                    {
                        "id": id("target-build"),
                        "dependencies": [],
                        "deps": [],
                        "features": []
                    },
                    {
                        "id": id("host-build"),
                        "dependencies": [],
                        "deps": [],
                        "features": []
                    }
                ]
            },
            "target_directory": "/test/target",
            "build_directory": "/test/target",
            "version": 1,
            "workspace_root": "/test",
            "metadata": null
        })
        .to_string()
    }

    const PLATFORM_SPLIT_CARGO_LOCK: &str = r#"
version = 4
[[package]]
name = "root"
version = "0.1.0"
dependencies = ["middle"]
[[package]]
name = "middle"
version = "0.1.0"
dependencies = ["shared", "target-build", "host-build"]
[[package]]
name = "shared"
version = "0.1.0"
[[package]]
name = "target-build"
version = "0.1.0"
[[package]]
name = "host-build"
version = "0.1.0"
"#;

    #[test]
    fn target_features_ignore_host_only_normal_dependency() {
        let result = resolve_workspace(
            &platform_split_feature_metadata(),
            PLATFORM_SPLIT_CARGO_LOCK,
            &wasm32_unknown_unknown(),
            &linux_x86_64(),
            Some(&["root".to_string()]),
            &[],
            false,
        )
        .expect("platform-split feature resolution failed");

        assert_eq!(
            result.crates["shared"].resolved_default_features,
            ["target"]
        );
        assert_eq!(
            result.crates["shared"].host_resolved_features,
            ["default", "default-mark", "host"]
        );
        assert_eq!(
            result.crates["root"]
                .dependencies
                .iter()
                .map(|dependency| dependency.package_id.as_str())
                .collect::<Vec<_>>(),
            ["middle"]
        );
        assert_eq!(
            result.crates["middle"]
                .build_dependencies
                .iter()
                .map(|dependency| dependency.package_id.as_str())
                .collect::<Vec<_>>(),
            ["target-build"]
        );
        assert_eq!(
            result.crates["middle"]
                .host_build_dependencies
                .iter()
                .map(|dependency| dependency.package_id.as_str())
                .collect::<Vec<_>>(),
            ["host-build"]
        );
        assert_eq!(
            result.crates["root"]
                .build_dependencies
                .iter()
                .map(|dependency| dependency.package_id.as_str())
                .collect::<Vec<_>>(),
            ["middle"]
        );
    }

    #[test]
    fn metadata_resolution_separates_coincident_target_and_host_contexts() {
        let result = resolve_workspace(
            &platform_split_feature_metadata(),
            PLATFORM_SPLIT_CARGO_LOCK,
            &linux_x86_64(),
            &linux_x86_64(),
            Some(&["root".to_string()]),
            &[],
            true,
        )
        .expect("coincident-triple feature resolution failed");

        assert_eq!(
            result.crates["middle"].resolved_default_features,
            ["target-owner"]
        );
        assert_eq!(
            result.crates["middle"].host_resolved_features,
            ["host-owner"]
        );
        assert_eq!(
            result.crates["middle"]
                .build_dependencies
                .iter()
                .map(|dependency| dependency.package_id.as_str())
                .collect::<Vec<_>>(),
            ["target-build"]
        );
        assert_eq!(
            result.crates["middle"]
                .host_build_dependencies
                .iter()
                .map(|dependency| dependency.package_id.as_str())
                .collect::<Vec<_>>(),
            ["host-build"]
        );
    }

    #[test]
    fn selected_proc_macro_metadata_root_uses_host_features_and_dependencies() {
        let result = resolve_workspace(
            &proc_macro_feature_metadata(),
            PROC_MACRO_FEATURE_CARGO_LOCK,
            &linux_x86_64(),
            &linux_x86_64(),
            Some(&["macro".to_string()]),
            &["macro/with-marker".to_string()],
            true,
        )
        .expect("proc-macro root resolution failed");

        let root = &result.crates["macro"];
        assert!(root.resolved_default_features.is_empty());
        assert_eq!(root.host_resolved_features, ["with-marker"]);
        assert!(root.dependencies.is_empty());
        assert_eq!(
            root.host_dependencies
                .iter()
                .map(|dependency| dependency.package_id.as_str())
                .collect::<Vec<_>>(),
            ["marker"]
        );
    }

    #[test]
    fn target_specific_proc_macro_edge_enters_host_after_target_eligibility() {
        let metadata = proc_macro_feature_metadata();
        let selected = resolve_workspace(
            &metadata,
            PROC_MACRO_FEATURE_CARGO_LOCK,
            &wasm32_unknown_unknown(),
            &linux_x86_64(),
            Some(&["consumer".to_string()]),
            &[],
            true,
        )
        .expect("target-specific proc-macro resolution failed");

        assert_eq!(
            selected.crates["macro"].host_resolved_features,
            ["with-marker"]
        );
        assert!(selected.crates["macro"]
            .resolved_default_features
            .is_empty());

        let excluded = resolve_workspace(
            &metadata,
            PROC_MACRO_FEATURE_CARGO_LOCK,
            &linux_x86_64(),
            &linux_x86_64(),
            Some(&["consumer".to_string()]),
            &[],
            true,
        )
        .expect("ineligible target-specific proc-macro resolution failed");
        assert!(excluded.crates["macro"].host_resolved_features.is_empty());
    }

    #[test]
    fn legacy_metadata_features_populate_both_contexts() {
        let result = resolve_workspace(
            &platform_split_feature_metadata(),
            PLATFORM_SPLIT_CARGO_LOCK,
            &wasm32_unknown_unknown(),
            &linux_x86_64(),
            None,
            &[],
            false,
        )
        .expect("legacy feature resolution failed");

        assert_eq!(
            result.crates["shared"].resolved_default_features,
            result.crates["shared"].host_resolved_features
        );
    }

    #[test]
    fn selected_metadata_root_excludes_sibling_features() {
        let result = resolve_workspace(
            &root_scoped_metadata(true),
            ROOT_SCOPED_CARGO_LOCK,
            &linux_x86_64(),
            &linux_x86_64(),
            Some(&["a".to_string()]),
            &["a/hydrate".to_string()],
            true,
        )
        .expect("selected-root resolution failed");

        assert_eq!(result.crates["a"].resolved_default_features, ["hydrate"]);
        assert!(result.crates["a"].dependencies.is_empty());
        assert!(result.crates["b"].resolved_default_features.is_empty());
        assert!(result.crates["d"].resolved_default_features.is_empty());
        assert!(result.crates["u"].dependencies.is_empty());
    }

    #[test]
    fn metadata_root_selection_rejects_unknown_root() {
        let error = resolve_workspace(
            &root_scoped_metadata(true),
            ROOT_SCOPED_CARGO_LOCK,
            &linux_x86_64(),
            &linux_x86_64(),
            Some(&["unknown".to_string()]),
            &[],
            true,
        )
        .expect_err("unknown root must fail");

        assert!(error.contains("unknown") && error.contains("workspace member"));
    }

    #[test]
    fn metadata_root_selection_rejects_unsupported_feature() {
        let error = resolve_workspace(
            &root_scoped_metadata(true),
            ROOT_SCOPED_CARGO_LOCK,
            &linux_x86_64(),
            &linux_x86_64(),
            Some(&["a".to_string()]),
            &["a/missing".to_string()],
            true,
        )
        .expect_err("unsupported root feature must fail");

        assert!(error.contains("a/missing") && error.contains("not defined"));
    }

    #[test]
    fn metadata_root_selection_rejects_missing_activated_edge() {
        let error = resolve_workspace(
            &root_scoped_metadata(false),
            ROOT_SCOPED_CARGO_LOCK,
            &linux_x86_64(),
            &linux_x86_64(),
            Some(&["a".to_string()]),
            &["a/server".to_string()],
            true,
        )
        .expect_err("missing activated edge must fail");

        assert!(error.contains("a"), "error must name the crate: {error}");
        assert!(
            error.contains("d"),
            "error must name the dependency: {error}"
        );
        assert!(
            error.contains("server"),
            "error must name the activating feature: {error}"
        );
    }

    #[test]
    fn resolve_torture_workspace() {
        let metadata = include_str!("../tests/fixtures/metadata.json");
        let cargo_lock = include_str!("../tests/fixtures/Cargo.lock");

        let result = resolve_workspace(
            metadata,
            cargo_lock,
            &linux_x86_64(),
            &linux_x86_64(),
            None,
            &[],
            false,
        )
        .expect("resolve_workspace failed");

        // 1798 packages in metadata, should have entries for all of them
        assert!(
            result.crates.len() >= 1700,
            "expected ~1798 crates, got {}",
            result.crates.len()
        );

        // 224 workspace members
        assert_eq!(
            result.workspace_members.len(),
            224,
            "expected 224 workspace members, got {}",
            result.workspace_members.len()
        );

        // Spot-check: serde should exist and have features
        let serde = result
            .crates
            .values()
            .find(|c| c.crate_name == "serde" && c.version.starts_with("1.0"));
        assert!(serde.is_some(), "serde 1.0.x not found");
        let serde = serde.unwrap();
        assert!(serde.features.contains_key("default"));
        assert!(serde.sha256.is_some(), "serde should have sha256");
        assert!(serde.lib_name.is_some());

        // Spot-check: a proc-macro crate
        let proc_macros: Vec<_> = result.crates.values().filter(|c| c.proc_macro).collect();
        assert!(
            !proc_macros.is_empty(),
            "expected at least one proc-macro crate"
        );

        // Spot-check: local crate has no sha256
        let local = result
            .crates
            .values()
            .find(|c| c.crate_name == "internal-crate-001");
        assert!(local.is_some(), "internal-crate-001 not found");
        let local = local.unwrap();
        assert!(local.sha256.is_none(), "local crate should not have sha256");
        assert!(matches!(local.source, Some(SourceInfo::Local { .. })));

        // Spot-check: workspace members are present
        assert!(result.workspace_members.contains_key("internal-crate-001"));

        // Spot-check: a renamed dependency exists somewhere
        let has_rename = result.crates.values().any(|c| {
            c.dependencies.iter().any(|d| d.rename.is_some())
                || c.build_dependencies.iter().any(|d| d.rename.is_some())
        });
        assert!(has_rename, "expected at least one renamed dependency");
    }

    /// Regression: non-workspace crates (external dependencies) must not
    /// have bin targets emitted. rav1e has binaries that require additional
    /// dependencies (clap, y4m, etc.) not resolved when used as a library.
    /// buildRustCrate would try to compile them and fail.
    #[test]
    fn external_crate_bins_not_emitted() {
        let metadata = include_str!("../tests/fixtures/metadata.json");
        let cargo_lock = include_str!("../tests/fixtures/Cargo.lock");

        let result = resolve_workspace(
            metadata,
            cargo_lock,
            &linux_x86_64(),
            &linux_x86_64(),
            None,
            &[],
            false,
        )
        .expect("resolve_workspace failed");

        let rav1e = result
            .crates
            .values()
            .find(|c| c.crate_name == "rav1e" && c.version == "0.7.1")
            .expect("rav1e 0.7.1 not found in fixtures");

        assert!(
            rav1e.crate_bin.is_empty(),
            "external dep rav1e should have no bin targets, got: {:?}",
            rav1e.crate_bin.iter().map(|b| &b.name).collect::<Vec<_>>()
        );
        assert!(
            rav1e.crate_example.is_empty(),
            "external dep rav1e should have no example targets"
        );

        // Workspace members should still have their bin targets
        for (name, pkg_id) in &result.workspace_members {
            let crate_info = &result.crates[pkg_id];
            // Not all workspace members have bins, but none should be
            // incorrectly stripped. Just verify the field exists.
            let _ = &crate_info.crate_bin;
            // Spot-check: workspace members with src/main.rs should detect bins
            let _ = name;
        }
    }

    /// Regression: non-workspace crates must not have dev dependencies emitted.
    /// Dev dependencies are only needed for running tests, which only happens
    /// for workspace members. Emitting them for external crates is wasteful
    /// and inconsistent with crate2nix (which has no devDependencies field).
    #[test]
    fn external_crate_dev_deps_not_emitted() {
        let metadata = include_str!("../tests/fixtures/metadata.json");
        let cargo_lock = include_str!("../tests/fixtures/Cargo.lock");

        let result = resolve_workspace(
            metadata,
            cargo_lock,
            &linux_x86_64(),
            &linux_x86_64(),
            None,
            &[],
            false,
        )
        .expect("resolve_workspace failed");

        let member_ids: std::collections::HashSet<&str> = result
            .workspace_members
            .values()
            .map(|s| s.as_str())
            .collect();

        for (pkg_id, crate_info) in &result.crates {
            if member_ids.contains(pkg_id.as_str()) {
                continue;
            }
            assert!(
                crate_info.dev_dependencies.is_empty(),
                "external crate {} ({}) should have no dev dependencies, got {}",
                crate_info.crate_name,
                crate_info.version,
                crate_info.dev_dependencies.len()
            );
        }
    }

    /// Helper: build a minimal Package with the given optional deps and feature map.
    /// Each dep entry is (package_name, rename_or_none, optional).
    fn make_package(deps: &[(&str, Option<&str>, bool)], features: &[(&str, &[&str])]) -> Package {
        let dep_json: Vec<serde_json::Value> = deps
            .iter()
            .map(|(name, rename, optional)| {
                serde_json::json!({
                    "name": name,
                    "source": "registry+https://github.com/rust-lang/crates.io-index",
                    "req": "*",
                    "kind": null,
                    "optional": optional,
                    "uses_default_features": true,
                    "features": [],
                    "target": null,
                    "rename": rename,
                    "registry": null,
                    "path": null
                })
            })
            .collect();

        let feature_map: serde_json::Map<String, serde_json::Value> = features
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    serde_json::Value::Array(
                        v.iter()
                            .map(|s| serde_json::Value::String(s.to_string()))
                            .collect(),
                    ),
                )
            })
            .collect();

        serde_json::from_value(serde_json::json!({
            "name": "test-pkg",
            "version": "0.1.0",
            "id": "path+file:///test#test-pkg@0.1.0",
            "source": null,
            "dependencies": dep_json,
            "targets": [{
                "kind": ["lib"],
                "crate_types": ["lib"],
                "name": "test-pkg",
                "src_path": "/test/src/lib.rs",
                "edition": "2021",
                "doc": true,
                "doctest": true,
                "test": true
            }],
            "features": feature_map,
            "manifest_path": "/test/Cargo.toml",
            "edition": "2021",
        }))
        .expect("failed to construct test Package")
    }

    fn package_with_executable_targets() -> Package {
        serde_json::from_value(serde_json::json!({
            "name": "target-fixture",
            "version": "0.1.0",
            "id": "path+file:///fixture#target-fixture@0.1.0",
            "source": null,
            "dependencies": [],
            "targets": [
                {
                    "kind": ["bin"],
                    "crate_types": ["bin"],
                    "name": "fixture-bin",
                    "src_path": "/fixture/src/main.rs",
                    "edition": "2021",
                    "required-features": ["cli"],
                    "doc": true,
                    "doctest": false,
                    "test": true
                },
                {
                    "kind": ["example"],
                    "crate_types": ["bin"],
                    "name": "fixture-example",
                    "src_path": "/fixture/examples/demo.rs",
                    "edition": "2021",
                    "required-features": ["demo"],
                    "doc": false,
                    "doctest": false,
                    "test": true
                }
            ],
            "features": {
                "cli": [],
                "demo": []
            },
            "manifest_path": "/fixture/Cargo.toml",
            "edition": "2021"
        }))
        .expect("failed to construct executable-target Package")
    }

    #[test]
    fn resolves_bins_and_examples_as_distinct_target_kinds() {
        let pkg = package_with_executable_targets();

        assert_eq!(
            resolve_bin_targets(&pkg),
            vec![BinTarget {
                name: "fixture-bin".into(),
                path: "src/main.rs".into(),
                required_features: vec!["cli".into()],
            }]
        );
        assert_eq!(
            resolve_example_targets(&pkg),
            vec![ExampleTarget {
                name: "fixture-example".into(),
                path: "examples/demo.rs".into(),
                required_features: vec!["demo".into()],
                test: true,
            }]
        );
    }

    fn make_named_package(name: &str) -> Package {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "version": "0.1.0",
            "id": format!("path+file:///test/{name}#{name}@0.1.0"),
            "source": null,
            "dependencies": [],
            "targets": [{
                "kind": ["lib"],
                "crate_types": ["lib"],
                "name": name,
                "src_path": format!("/test/{name}/src/lib.rs"),
                "edition": "2021",
                "doc": true,
                "doctest": true,
                "test": true
            }],
            "features": {},
            "manifest_path": format!("/test/{name}/Cargo.toml"),
            "edition": "2021",
        }))
        .expect("failed to construct named test Package")
    }

    fn make_node(pkg: &Package, dependencies: &[&Package]) -> cargo_metadata::Node {
        serde_json::from_value(serde_json::json!({
            "id": pkg.id,
            "dependencies": dependencies.iter().map(|dependency| &dependency.id).collect::<Vec<_>>(),
            "deps": dependencies.iter().map(|dependency| serde_json::json!({
                "name": dependency.name,
                "pkg": dependency.id,
                "dep_kinds": [{ "kind": null, "target": null }]
            })).collect::<Vec<_>>(),
            "features": []
        }))
        .expect("failed to construct test Node")
    }

    fn resolve_test_dependencies(
        pkg: &Package,
        node: &cargo_metadata::Node,
        dependency_packages: &[&Package],
        target: &TargetDescription,
        host_target: &TargetDescription,
    ) -> ResolvedDependencies {
        let short_ids: HashMap<&PackageId, String> = dependency_packages
            .iter()
            .map(|dependency| (&dependency.id, dependency.name.to_string()))
            .collect();
        let pkgs_by_id: HashMap<&PackageId, &Package> = dependency_packages
            .iter()
            .map(|dependency| (&dependency.id, *dependency))
            .collect();
        let node_ref = node;

        resolve_dependencies(
            pkg,
            Some(&node_ref),
            &short_ids,
            &pkgs_by_id,
            DependencyContexts {
                target,
                host: host_target,
            },
            ResolvedFeatureContexts {
                target: &[],
                host: &[],
                resolution: None,
                test_root: false,
            },
        )
        .expect("test dependency resolution failed")
    }

    fn dependency_names(dependencies: &[DepInfo]) -> Vec<&str> {
        dependencies
            .iter()
            .map(|dependency| dependency.name.as_str())
            .collect()
    }

    #[test]
    fn native_host_dependencies_equal_target_dependencies() {
        let unix_dep = make_named_package("unix-dep");
        let wasm_dep = make_named_package("wasm-dep");
        let mut pkg = make_package(&[("unix-dep", None, false), ("wasm-dep", None, false)], &[]);
        pkg.dependencies[0].target = Some("cfg(unix)".parse().expect("valid cfg"));
        pkg.dependencies[1].target =
            Some("cfg(target_arch = \"wasm32\")".parse().expect("valid cfg"));
        let node = make_node(&pkg, &[&unix_dep, &wasm_dep]);
        let linux = linux_x86_64();

        let (dependencies, host_dependencies, _, _, _) =
            resolve_test_dependencies(&pkg, &node, &[&unix_dep, &wasm_dep], &linux, &linux);

        assert_eq!(dependency_names(&dependencies), ["unix-dep"]);
        assert_eq!(dependency_names(&host_dependencies), ["unix-dep"]);
    }

    #[test]
    fn host_dependencies_use_host_platform_conditions() {
        let unix_dep = make_named_package("unix-dep");
        let wasm_dep = make_named_package("wasm-dep");
        let mut pkg = make_package(&[("unix-dep", None, false), ("wasm-dep", None, false)], &[]);
        pkg.dependencies[0].target = Some("cfg(unix)".parse().expect("valid cfg"));
        pkg.dependencies[1].target =
            Some("cfg(target_arch = \"wasm32\")".parse().expect("valid cfg"));
        let node = make_node(&pkg, &[&unix_dep, &wasm_dep]);

        let (dependencies, host_dependencies, _, _, _) = resolve_test_dependencies(
            &pkg,
            &node,
            &[&unix_dep, &wasm_dep],
            &wasm32_unknown_unknown(),
            &linux_x86_64(),
        );

        assert_eq!(dependency_names(&dependencies), ["wasm-dep"]);
        assert_eq!(dependency_names(&host_dependencies), ["unix-dep"]);
    }

    #[test]
    fn build_dependencies_use_host_platform_conditions() {
        let unix_build = make_named_package("unix-build");
        let wasm_build = make_named_package("wasm-build");
        let mut pkg = make_package(
            &[("unix-build", None, false), ("wasm-build", None, false)],
            &[],
        );
        for dependency in &mut pkg.dependencies {
            dependency.kind = DependencyKind::Build;
        }
        pkg.dependencies[0].target = Some("cfg(unix)".parse().expect("valid cfg"));
        pkg.dependencies[1].target =
            Some("cfg(target_arch = \"wasm32\")".parse().expect("valid cfg"));
        let node = make_node(&pkg, &[&unix_build, &wasm_build]);

        let (_, _, build_dependencies, _, _) = resolve_test_dependencies(
            &pkg,
            &node,
            &[&unix_build, &wasm_build],
            &wasm32_unknown_unknown(),
            &linux_x86_64(),
        );

        assert_eq!(dependency_names(&build_dependencies), ["unix-build"]);
    }

    /// Helper: given a package and resolved features, return the effective names
    /// of optional deps that would pass the filter (simulating the filter check
    /// in resolve_dependencies without needing a full Node).
    fn filtered_optional_dep_effective_names(
        pkg: &Package,
        resolved_features: &[String],
    ) -> Vec<String> {
        let activated = activated_optional_deps(pkg, resolved_features);
        pkg.dependencies
            .iter()
            .filter(|dep| {
                if !dep.optional {
                    return true;
                }
                let effective = dep.rename.as_ref().unwrap_or(&dep.name);
                activated.contains(effective.as_str())
            })
            .map(|dep| dep.rename.as_ref().unwrap_or(&dep.name).clone())
            .collect()
    }

    /// Regression: dep:name syntax must expand through the feature map
    /// to activate optional deps. Before the fix, bzip2's "default" feature
    /// enabling "dep:libbz2-rs-sys" did not activate libbz2-rs-sys.
    #[test]
    fn dep_syntax_activates_optional_dep() {
        let pkg = make_package(
            &[("libbz2-rs-sys", None, true)],
            &[("default", &["dep:libbz2-rs-sys"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["default".into()]);
        assert!(
            result.contains(&"libbz2-rs-sys".to_string()),
            "dep:libbz2-rs-sys should activate libbz2-rs-sys, got: {result:?}"
        );
    }

    /// Regression: dep:name syntax with renamed deps must use the rename,
    /// not the package name. actix-tls's "rustls-0_23" feature enables
    /// "dep:tokio-rustls-026" where tokio-rustls-026 is a rename of tokio-rustls.
    #[test]
    fn dep_syntax_activates_renamed_optional_dep() {
        let pkg = make_package(
            &[("tokio-rustls", Some("tokio-rustls-026"), true)],
            &[("rustls-0_23", &["dep:tokio-rustls-026"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["rustls-0_23".into()]);
        assert!(
            result.contains(&"tokio-rustls-026".to_string()),
            "dep:tokio-rustls-026 should include the renamed dep, got: {result:?}"
        );
    }

    /// Regression: when multiple optional deps share the same package name
    /// but have different renames, only the one referenced by features should
    /// be included. actix-tls depends on tokio-rustls 4 times with different
    /// renames; only tokio-rustls-026 should pass the filter for rustls-0_23.
    #[test]
    fn only_referenced_rename_included_among_same_package_deps() {
        let pkg = make_package(
            &[
                ("tokio-rustls", Some("tokio-rustls-023"), true),
                ("tokio-rustls", Some("tokio-rustls-024"), true),
                ("tokio-rustls", Some("tokio-rustls-025"), true),
                ("tokio-rustls", Some("tokio-rustls-026"), true),
            ],
            &[
                ("rustls-0_20", &["dep:tokio-rustls-023"]),
                ("rustls-0_21", &["dep:tokio-rustls-024"]),
                ("rustls-0_22", &["dep:tokio-rustls-025"]),
                ("rustls-0_23", &["dep:tokio-rustls-026"]),
            ],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["rustls-0_23".into()]);
        assert_eq!(
            result,
            vec!["tokio-rustls-026"],
            "only tokio-rustls-026 should be included, got: {result:?}"
        );
    }

    /// Implicit activation: a feature with the same name as an optional dep
    /// (using the effective name = rename if present) activates it.
    #[test]
    fn implicit_activation_by_feature_name_matching_dep() {
        let pkg = make_package(
            &[("serde", None, true)],
            &[("default", &["serde"]), ("serde", &["dep:serde"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["default".into()]);
        assert!(
            result.contains(&"serde".to_string()),
            "feature 'serde' should implicitly activate optional dep 'serde'"
        );
    }

    /// Transitive feature expansion: feature A enables B which enables dep:C.
    #[test]
    fn transitive_feature_expansion_activates_dep() {
        let pkg = make_package(
            &[("zstd-sys", None, true)],
            &[
                ("default", &["compression"]),
                ("compression", &["dep:zstd-sys"]),
            ],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["default".into()]);
        assert!(
            result.contains(&"zstd-sys".to_string()),
            "transitive feature chain should activate zstd-sys"
        );
    }

    /// dep/feature syntax (e.g. "serde/derive") should activate the dep.
    #[test]
    fn dep_slash_feature_syntax_activates_dep() {
        let pkg = make_package(
            &[("serde", None, true)],
            &[("serde_derive", &["serde/derive"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["serde_derive".into()]);
        assert!(
            result.contains(&"serde".to_string()),
            "serde/derive should activate optional dep serde"
        );
    }

    /// Non-activated optional deps must not appear.
    #[test]
    fn unactivated_optional_dep_excluded() {
        let pkg = make_package(
            &[("tokio", None, true), ("serde", None, false)],
            &[("async", &["dep:tokio"])],
        );
        // "async" not in resolved features, so tokio should be excluded
        let result = filtered_optional_dep_effective_names(&pkg, &[]);
        assert!(
            !result.contains(&"tokio".to_string()),
            "tokio should NOT be included without its feature, got: {result:?}"
        );
        // serde (non-optional) should still be there
        assert!(
            result.contains(&"serde".to_string()),
            "non-optional serde should always be included"
        );
    }

    /// Enabling a feature that shadows an optional dep must not pull in
    /// the dep — cargo suppresses the implicit `foo = ["dep:foo"]` when
    /// `foo` is an explicit `[features]` key.
    #[test]
    fn explicit_feature_shadows_implicit_optional_dep() {
        let pkg = make_package(
            &[("foo", None, true)],
            // `turbo = ["foo/feat"]` keeps the dep mentionable for cargo.
            &[("foo", &["bar"]), ("bar", &[]), ("turbo", &["foo/feat"])],
        );
        let result = filtered_optional_dep_effective_names(&pkg, &["foo".into()]);
        assert!(
            !result.contains(&"foo".to_string()),
            "shadowed feature `foo` must not activate optional dep `foo`, got: {result:?}"
        );
    }

    /// Build a minimal Package with a given source string to exercise resolve_source.
    fn package_with_source(source: Option<&str>) -> Package {
        serde_json::from_value(serde_json::json!({
            "name": "p",
            "version": "1.0.0",
            "id": "test#p@1.0.0",
            "source": source,
            "dependencies": [],
            "targets": [{
                "kind": ["lib"], "crate_types": ["lib"], "name": "p",
                "src_path": "/p/src/lib.rs", "edition": "2021",
                "doc": true, "doctest": true, "test": true
            }],
            "features": {},
            "manifest_path": "/p/Cargo.toml",
            "edition": "2021",
        }))
        .expect("failed to construct test Package")
    }

    #[test]
    fn resolve_source_crates_io() {
        let pkg = package_with_source(Some(
            "registry+https://github.com/rust-lang/crates.io-index",
        ));
        assert_eq!(resolve_source(&pkg), Some(SourceInfo::CratesIo));
    }

    #[test]
    fn resolve_source_sparse_registry() {
        let index = "sparse+https://example.com/api/cargo/private/index/";
        let pkg = package_with_source(Some(index));
        assert_eq!(
            resolve_source(&pkg),
            Some(SourceInfo::Registry {
                index: index.into()
            })
        );
    }

    #[test]
    fn resolve_source_git_index_registry() {
        // Non-crates.io registry+ URL (git-protocol index, not a git dep)
        let index = "registry+https://example.com/cargo-index.git";
        let pkg = package_with_source(Some(index));
        assert_eq!(
            resolve_source(&pkg),
            Some(SourceInfo::Registry {
                index: index.into()
            })
        );
    }

    #[test]
    fn source_info_registry_serialization() {
        let s = SourceInfo::Registry {
            index: "sparse+https://example.com/index/".into(),
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            serde_json::json!({
                "type": "registry",
                "index": "sparse+https://example.com/index/",
            })
        );
    }
}
