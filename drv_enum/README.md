# drv_enum

Headless Windows kernel-driver enumeration with delta-update support and SCM service join. UI-agnostic.

Requires Rust 1.99+ (edition 2024). This crate is a path dependency in the
useful-lib workspace and is not published to crates.io.

## Checks

Run from the workspace root:

```sh
cargo fmt --all --check
cargo clippy -p drv_enum --all-targets --all-features -- -D warnings
cargo test -p drv_enum --all-features
```
