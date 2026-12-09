// SPDX-License-Identifier: Apache-2.0

pub fn compiled_profile() -> (bool, &'static str) {
    (cfg!(debug_assertions), env!("BUILD_PROFILE"))
}
