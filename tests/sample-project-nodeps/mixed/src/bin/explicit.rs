fn main() {
    println!("explicit ok ({})", env!("CARGO_PKG_DESCRIPTION"));
}

#[test]
fn explicit_harness() {
    assert_eq!(env!("CARGO_BIN_NAME"), "explicit");
}
