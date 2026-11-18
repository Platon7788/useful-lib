# disasm-knowledge

Headless x86/x86-64 disassembly knowledge: mnemonic explanations, idiom/boundary/anti-disasm/compiler-pattern detectors, ABI register roles, operand parser. EN/RU locales with three verbosity tiers. UI-agnostic.

Requires Rust 1.100+ (edition 2024). This crate is a path dependency in the
useful-lib workspace and is not published to crates.io.

## Checks

Run from the workspace root:

```sh
cargo fmt --all --check
cargo clippy -p disasm-knowledge --all-targets --all-features -- -D warnings
cargo test -p disasm-knowledge --all-features
```
