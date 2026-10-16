use std::io::Write;
use std::process::{Command, Stdio};

use cargo_nix_plugin_core::cfg_eval::TargetDescription;
use cargo_nix_plugin_core::input::{resolve_json, InputError, ResolverAccess};
use cargo_nix_plugin_core::resolve::{resolve_workspace, WorkspaceResult, API_LEVEL};

fn target() -> TargetDescription {
    TargetDescription {
        name: "x86_64-unknown-linux-gnu".into(),
        os: "linux".into(),
        arch: "x86_64".into(),
        vendor: "unknown".into(),
        env: "gnu".into(),
        abi: String::new(),
        family: vec!["unix".into()],
        pointer_width: "64".into(),
        endian: "little".into(),
        unix: true,
        windows: false,
        extra_cfgs: vec![],
    }
}

fn metadata_request() -> serde_json::Value {
    serde_json::json!({
        "metadata": include_str!("fixtures/metadata.json"),
        "cargoLock": include_str!("fixtures/Cargo.lock"),
        "target": target(),
        "hostTarget": target(),
    })
}

#[test]
fn metadata_routes_share_the_versioned_graph() {
    let wasm = TargetDescription {
        name: "wasm32-unknown-unknown".into(),
        os: "unknown".into(),
        arch: "wasm32".into(),
        env: String::new(),
        family: vec!["wasm".into()],
        pointer_width: "32".into(),
        unix: false,
        ..target()
    };
    for target in [target(), wasm] {
        let expected = resolve_workspace(
            include_str!("fixtures/metadata.json"),
            include_str!("fixtures/Cargo.lock"),
            &target,
            &self::target(),
            None,
            &[],
            false,
        )
        .unwrap();
        let mut request = metadata_request();
        request["target"] = serde_json::to_value(target).unwrap();
        for access in [ResolverAccess::Plugin, ResolverAccess::Offline] {
            let actual = resolve_json(&request.to_string(), access).unwrap();
            assert_eq!(actual.api_level, API_LEVEL);
            assert!(!actual.workspace_members.is_empty());
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(&expected).unwrap(),
            );
        }
    }
}

#[test]
fn shared_input_errors_match_between_transports() {
    let mut missing_host = metadata_request();
    missing_host.as_object_mut().unwrap().remove("hostTarget");
    for access in [ResolverAccess::Plugin, ResolverAccess::Offline] {
        let err = resolve_json(&missing_host.to_string(), access).unwrap_err();
        assert!(matches!(&err, InputError::Parse(_)));
        assert!(err.to_string().contains("hostTarget"));
    }
    let mut missing_lock = metadata_request();
    missing_lock.as_object_mut().unwrap().remove("cargoLock");
    let mut both = metadata_request();
    both["manifestPath"] = serde_json::json!("unused/Cargo.toml");
    let mut malformed_metadata = metadata_request();
    malformed_metadata["metadata"] = serde_json::json!("invalid metadata");
    let cases = [
        "{".to_string(),
        missing_host.to_string(),
        serde_json::json!({ "target": target(), "hostTarget": target() }).to_string(),
        missing_lock.to_string(),
        both.to_string(),
        malformed_metadata.to_string(),
    ];
    for request in cases {
        let plugin = resolve_json(&request, ResolverAccess::Plugin).unwrap_err();
        let offline = resolve_json(&request, ResolverAccess::Offline).unwrap_err();
        assert_eq!(plugin.to_string(), offline.to_string());
    }
}

#[test]
fn standalone_process_resolves_metadata_and_refuses_ambient_lockfile_inputs() {
    let project = tempfile::tempdir().unwrap();
    let mut missing_host = metadata_request();
    missing_host.as_object_mut().unwrap().remove("hostTarget");
    let lockfile_request = serde_json::json!({
        "manifestPath": project.path().join("Cargo.toml"),
        "target": target(),
        "hostTarget": target(),
    })
    .to_string();
    assert!(matches!(
        resolve_json(&lockfile_request, ResolverAccess::Offline),
        Err(InputError::OfflineInputsRequired),
    ));
    for request in [
        metadata_request().to_string(),
        lockfile_request,
        missing_host.to_string(),
        "{".to_string(),
    ] {
        let expected = resolve_json(&request, ResolverAccess::Offline);
        let mut child = Command::new(env!("CARGO_BIN_EXE_cargo-nix-resolve"))
            .env_clear()
            .env("HOME", project.path())
            .env("CARGO_HOME", project.path())
            .current_dir(project.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        match expected {
            Ok(expected) => {
                assert!(output.status.success(), "{:?}", output);
                assert!(output.stderr.is_empty());
                let actual: WorkspaceResult = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(
                    serde_json::to_value(actual).unwrap(),
                    serde_json::to_value(expected).unwrap(),
                );
            }
            Err(expected) => {
                assert!(!output.status.success());
                assert!(output.stdout.is_empty());
                assert!(String::from_utf8(output.stderr)
                    .unwrap()
                    .contains(&expected.to_string()));
            }
        }
    }
}
