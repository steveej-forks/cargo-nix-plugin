//! Shared JSON input boundary for the plugin and standalone resolver.

use crate::cfg_eval::TargetDescription;
use crate::resolve::{resolve_workspace, WorkspaceResult};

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
                "Standalone lockfile resolution requires explicit offline registry inputs; use metadata mode.",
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
    proc_macro_crates: Vec<String>,
    #[serde(default)]
    cargo_home: Option<String>,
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
            resolve_workspace(
                metadata,
                cargo_lock,
                &input.target,
                &input.host_target,
                input.root_packages.as_deref(),
                &input.root_features,
                input.no_default_features,
            )
            .map_err(InputError::Resolve)
        }
        (None, Some(manifest_path)) => {
            if matches!(access, ResolverAccess::Offline) {
                return Err(InputError::OfflineInputsRequired);
            }
            let workspace_root = std::path::Path::new(manifest_path)
                .parent()
                .ok_or_else(|| {
                    InputError::Resolve(format!(
                        "Cannot determine parent directory of {manifest_path}"
                    ))
                })?;
            let lock_path = workspace_root.join("Cargo.lock");
            let cargo_lock_str = std::fs::read_to_string(&lock_path).map_err(|e| {
                InputError::Resolve(format!("Failed to read {}: {e}", lock_path.display()))
            })?;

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

            let crates_io_index =
                crate::registry::resolve_crates_io_index(None, workspace_root, &cargo_home);

            crate::lockfile_resolve::resolve_from_lockfile(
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
            )
            .map_err(InputError::Resolve)
        }
    }
}

fn dirs_home() -> std::path::PathBuf {
    std::env::var("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/root"))
}
