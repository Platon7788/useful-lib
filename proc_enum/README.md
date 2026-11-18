# proc_enum

Headless Windows process enumeration with delta-update support, powered by direct NT syscalls (syscalls-rust). UI-agnostic.

Requires Rust 1.100+ (edition 2024). This crate is a path dependency in the
useful-lib workspace and is not published to crates.io.

## API and guarantees

Use the crate-root `ProcessEnumerator`, `ProcessInfo`, `ProcessDelta`, and
`ProcStatus` exports. `enumerator` is the implementation module; the original
`core` path remains a compatible alias.

`enumerate_into` reuses a snapshot vector; `enumerate_delta_into` reuses both
delta vectors and internal scratch storage. The first successful delta after
construction or `clear_cache` is a full snapshot. Later deltas report new or
reused PIDs, status changes, bitness becoming known, and removals. Snapshots and
upserts sort by descending creation time, then ascending PID; removals sort by PID.
An error clears the supplied output and preserves the previous successful delta
baseline. Truncated records, duplicate PIDs, and invalid UTF-16 ranges are errors.

Names and bitness caches bind to `(pid, create_time)`. A bitness probe checks the
opened process's creation time before caching its result; `bits == 0` means
unknown and is retried on later ticks. Native Windows x86 and x64 are supported;
Linux and Windows ARM64 expose allocation-free `NotSupported` enumerators.

The `serde` feature is enabled by default. Disable default features to omit
serialization. Serialized field names and enum variants remain compatible.

See [MIGRATION.md](MIGRATION.md) and the [audit](../docs/ENUMERATOR-AUDIT.md).

## Checks

Run from the workspace root:

```sh
cargo fmt --all --check
cargo clippy -p proc_enum --all-targets --all-features -- -D warnings
cargo test -p proc_enum --all-features
RUSTDOCFLAGS="-D warnings" cargo doc -p proc_enum --no-deps --all-features
```

Repeat Clippy and tests with default features and `--no-default-features`.
