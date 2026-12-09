// SPDX-License-Identifier: Apache-2.0

#[test]
fn development_profile_matches_cargo() {
    assert!(cfg!(debug_assertions));
    assert_eq!(env!("BUILD_PROFILE"), "0,false,debug,true");
    assert_eq!(
        profile_member::compiled_profile(),
        (false, "0,false,debug,false")
    );
    assert_eq!(
        profile_dep::compiled_profile(),
        (true, "1,false,debug,true")
    );
}
