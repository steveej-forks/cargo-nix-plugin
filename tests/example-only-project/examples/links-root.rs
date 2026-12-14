fn main() {}

#[test]
fn example_links_its_root_library() {
    assert_eq!(nodeps_example_only::answer(), 37);
}
