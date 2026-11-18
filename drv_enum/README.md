# drv_enum

Headless Windows kernel-driver enumeration with delta-update support and SCM service join. UI-agnostic.

Requires Rust 1.100+ (edition 2024). This crate is a path dependency in the
useful-lib workspace and is not published to crates.io.

## API and guarantees

Use the crate-root `DriverEnumerator`, `DriverInfo`, `DriverDelta`, and
`DriverState` exports. `enumerator` is the implementation module; the original
`core` path remains a compatible alias. The first successful delta after
construction or `clear_cache` is a full snapshot. Later deltas compare every
public field, including path, size, load index, and the actual service name.
Removal keys use the canonical, case-preserving module name first seen by the
enumerator. Duplicate case-insensitive names and malformed offsets are errors.
An error clears the supplied output and preserves the previous delta baseline.

`*_into` methods reuse output and scratch vectors, canonical names, and unchanged
paths. Fresh SCM snapshots still allocate. SCM enumeration follows resume handles
with bounded pages; UTF-16 pointers are validated against the current page.
`last_scm_error()` reports optional enrichment failures. A transient failure
retains previously known service/state data for an unchanged module; a successful
snapshot with no match clears that metadata.

SCM matching uses a case-insensitive service-name/module-basename heuristic,
not a verified binary-path identity. Ambiguous keys have no match, and services
whose names differ from their image filename may be missing. `None` and fallback
`Running` describe unavailable enrichment, not a verified SCM state.

`new()` makes a best-effort attempt to enable `SeDebugPrivilege` on the process
token, preserving the original API behavior. Non-admin or restricted accounts
may receive redacted addresses or an NT error, depending on Windows policy.
Native Windows x86/x64 are supported; Linux and Windows ARM64 expose
allocation-free `NotSupported` enumerators. The `serde` feature is enabled by
default; disable default features to omit serialization.

See [MIGRATION.md](MIGRATION.md) and the [audit](../docs/ENUMERATOR-AUDIT.md).

## Checks

Run from the workspace root:

```sh
cargo fmt --all --check
cargo clippy -p drv_enum --all-targets --all-features -- -D warnings
cargo test -p drv_enum --all-features
RUSTDOCFLAGS="-D warnings" cargo doc -p drv_enum --no-deps --all-features
```

Repeat Clippy and tests with default features and `--no-default-features`.
