// SPDX-License-Identifier: Apache-2.0

#[test]
fn installed_helpers() {
    for (binary, expected) in [
        (env!("CARGO_BIN_EXE_explicit"), "explicit ok (ws-inherited)"),
        (env!("CARGO_BIN_EXE_nodeps-mixed"), "mixed-main ok"),
    ] {
        let output = std::process::Command::new(binary).output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    }
}
