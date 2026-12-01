//! Pinned `uniffi-bindgen` CLI entrypoint for generating Swift/Kotlin bindings
//! using the exact `uniffi` version compiled into `merry-uniffi`.

fn main() {
    uniffi::uniffi_bindgen_main();
}
