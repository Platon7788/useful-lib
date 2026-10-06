# proc_enum

Headless Windows process enumeration with delta-update support, powered by direct NT syscalls (syscalls-rust). UI-agnostic.

Requires Rust 1.99+ (edition 2024). This crate is a path dependency in the
useful-lib workspace and is not published to crates.io.

## Checks

Run from the workspace root:

```sh
cargo fmt --all --check
cargo clippy -p proc_enum --all-targets --all-features -- -D warnings
cargo test -p proc_enum --all-features
```
