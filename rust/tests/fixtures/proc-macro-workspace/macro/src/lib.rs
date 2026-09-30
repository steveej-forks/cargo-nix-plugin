extern crate proc_macro;

use proc_macro::TokenStream;

#[cfg(feature = "with-marker")]
const _: bool = marker::ENABLED;

#[proc_macro]
pub fn fixture(input: TokenStream) -> TokenStream {
    input
}
