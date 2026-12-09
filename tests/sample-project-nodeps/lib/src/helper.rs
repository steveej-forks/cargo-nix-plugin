// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

fn main() {}

#[test]
fn helper_must_not_run_as_test() {
    panic!("a bin with test = false should not be a test harness");
}
