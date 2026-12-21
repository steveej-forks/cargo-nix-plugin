// SPDX-License-Identifier: Apache-2.0

fn main() {
    assert!(cfg!(all(test, feature = "custom")));
    println!("custom harness ran");
}
