//! Shared JSON input boundary for the plugin and standalone resolver.

use crate::cfg_eval::TargetDescription;
use crate::resolve::{resolve_workspace_with_roots, MetadataRoots, WorkspaceResult};

/// Access permitted by the calling transport.
pub enum ResolverAccess {
    /// Preserve the evaluator plugin's existing registry and host behavior.
    Plugin,
    /// Use explicit inputs without consulting the host registry or network.
    Offline,
}

/// Failure at the shared JSON or workspace-resolution boundary.
#[derive(Debug)]
pub enum InputError {
    /// The request cannot be decoded as the resolver input contract.
    Parse(serde_json::Error),
    /// Standalone lockfile resolution lacks its required explicit inputs.
    OfflineInputsRequired,
    /// The existing validator or resolver rejected the request.
    Resolve(String),
}

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(error) => write!(f, "Failed to parse plugin input: {error}"),
            Self::OfflineInputsRequired => f.write_str(
                "Standalone lockfile resolution requires explicit storeDir and cargoHome inputs.",
            ),
            Self::Resolve(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for InputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Parse(error) => Some(error),
            Self::OfflineInputsRequired | Self::Resolve(_) => None,
        }
    }
}

/// Resolver request serialized by the Nix library.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginInput {
    metadata: Option<String>,
    cargo_lock: Option<String>,
    manifest_path: Option<String>,
    target: TargetDescription,
    host_target: TargetDescription,
    #[serde(default)]
    root_packages: Option<Vec<String>>,
    #[serde(default)]
    root_features: Vec<String>,
    #[serde(default)]
    no_default_features: bool,
    #[serde(default)]
    test_roots: bool,
    #[serde(default)]
    proc_macro_crates: Vec<String>,
    #[serde(default)]
    cargo_home: Option<String>,
    #[serde(default)]
    crates_io_index: Option<String>,
    #[serde(default)]
    store_dir: Option<std::path::PathBuf>,
    #[serde(default)]
    git_sources: std::collections::HashMap<String, std::path::PathBuf>,
    #[serde(default)]
    allow_external_path_deps: bool,
}

/// Decode and validate one request, then run the existing workspace resolver.
///
/// Lockfile mode reads manifests and registry inputs synchronously. Errors retain
/// the plugin's parse, validation and resolver diagnostics.
pub fn resolve_json(
    input_json: &str,
    access: ResolverAccess,
) -> Result<WorkspaceResult, InputError> {
    let input = serde_json::from_str(input_json).map_err(InputError::Parse)?;
    validate_and_resolve(&input, access)
}

fn validate_and_resolve(
    input: &PluginInput,
    access: ResolverAccess,
) -> Result<WorkspaceResult, InputError> {
    match (&input.metadata, &input.manifest_path) {
        (Some(_), Some(_)) => Err(InputError::Resolve(
            "Provide either 'metadata' or 'manifestPath', not both.".to_string(),
        )),
        (None, None) => Err(InputError::Resolve(
            "Provide either 'metadata' (pre-generated cargo metadata JSON) or \
                 'manifestPath' (path to Cargo.toml for lockfile resolve)."
                .to_string(),
        )),
        (Some(metadata), None) => {
            let cargo_lock = input.cargo_lock.as_deref().ok_or_else(|| {
                InputError::Resolve(
                    "'cargoLock' is required when 'metadata' is provided.".to_string(),
                )
            })?;
            resolve_workspace_with_roots(
                metadata,
                cargo_lock,
                &input.target,
                &input.host_target,
                MetadataRoots {
                    packages: input.root_packages.as_deref(),
                    features: &input.root_features,
                    no_default_features: input.no_default_features,
                    tests: input.test_roots,
                },
            )
            .map_err(InputError::Resolve)
        }
        (None, Some(manifest_path)) => {
            if input.test_roots {
                return Err(InputError::Resolve(
                    "testRoots requires explicit Cargo metadata".into(),
                ));
            }
            let workspace_root = std::path::Path::new(manifest_path)
                .parent()
                .ok_or_else(|| {
                    InputError::Resolve(format!(
                        "Cannot determine parent directory of {manifest_path}"
                    ))
                })?;
            let (cargo_home, crates_io_index, registry_access) = match access {
                ResolverAccess::Offline => {
                    let (Some(store_dir), Some(cargo_home)) = (&input.store_dir, &input.cargo_home)
                    else {
                        return Err(InputError::OfflineInputsRequired);
                    };
                    validate_store_path(std::path::Path::new(manifest_path), store_dir)
                        .map_err(InputError::Resolve)?;
                    validate_store_path(std::path::Path::new(cargo_home), store_dir)
                        .map_err(InputError::Resolve)?;
                    for path in input.git_sources.values() {
                        validate_store_path(path, store_dir).map_err(InputError::Resolve)?;
                    }
                    (
                        std::path::PathBuf::from(cargo_home),
                        crate::registry::normalize_index_url(
                            input
                                .crates_io_index
                                .as_deref()
                                .unwrap_or(crate::registry::CRATES_IO_SPARSE_URL),
                        ),
                        crate::registry::RegistryAccess::Offline { store_dir },
                    )
                }
                ResolverAccess::Plugin => {
                    let cargo_home = input
                        .cargo_home
                        .as_deref()
                        .map(std::path::PathBuf::from)
                        .or_else(|| {
                            std::env::var("CARGO_HOME")
                                .ok()
                                .map(std::path::PathBuf::from)
                        })
                        .unwrap_or_else(|| dirs_home().join(".cargo"));
                    let index = crate::registry::resolve_crates_io_index(
                        input.crates_io_index.as_deref(),
                        workspace_root,
                        &cargo_home,
                    );
                    (cargo_home, index, crate::registry::RegistryAccess::Online)
                }
            };
            let lock_path = workspace_root.join("Cargo.lock");
            if let crate::registry::RegistryAccess::Offline { store_dir } = registry_access {
                validate_store_path(&lock_path, store_dir).map_err(InputError::Resolve)?;
            }
            let cargo_lock_str = std::fs::read_to_string(&lock_path).map_err(|e| {
                InputError::Resolve(format!("Failed to read {}: {e}", lock_path.display()))
            })?;

            crate::lockfile_resolve::resolve_from_lockfile_with_access(
                workspace_root,
                &cargo_lock_str,
                &cargo_home,
                &crates_io_index,
                &input.target,
                &input.host_target,
                input.root_packages.as_deref(),
                &input.root_features,
                input.no_default_features,
                &input.git_sources,
                input.allow_external_path_deps,
                &input.proc_macro_crates,
                registry_access,
            )
            .map_err(InputError::Resolve)
        }
    }
}

pub(crate) fn validate_store_path(
    path: &std::path::Path,
    store_dir: &std::path::Path,
) -> Result<(), String> {
    if !store_dir.is_absolute() || store_dir.parent().is_none() {
        return Err("offline storeDir must name an absolute store directory".into());
    }
    if !path.is_absolute() || !path.starts_with(store_dir) {
        return Err(format!(
            "unsupported offline input {}: path is outside storeDir {}",
            path.display(),
            store_dir.display()
        ));
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| format!("missing offline input {}: {e}", path.display()))?;
    if !canonical.starts_with(store_dir) {
        return Err(format!(
            "unsupported offline input {}: resolved path is outside storeDir {}",
            path.display(),
            store_dir.display()
        ));
    }
    Ok(())
}

fn dirs_home() -> std::path::PathBuf {
    std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/root"))
}
