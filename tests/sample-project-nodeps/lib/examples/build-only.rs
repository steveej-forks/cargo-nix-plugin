// Copyright 2026 Anthropic, PBC
// SPDX-License-Identifier: Apache-2.0

fn main() {}

#[test]
fn build_only_example_must_not_run() {
    panic!("an example without test = true should not be a test harness");
}
