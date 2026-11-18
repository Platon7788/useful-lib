# prof-core fuzz targets

This separate workspace checks block decoding, stream decoding and capture
loading through the `decode_block`, `decode_stream` and `load_capture` targets.
It uses prof-core by path and libfuzzer-sys 0.4.13; it is not published.
The parent workspace pins Rust 1.100.0, and this package requires Rust 1.100+.

Stable build and formatting checks, run from this directory:

```sh
cargo check --all-targets --all-features --locked
cargo fmt --all --check
```

These commands validate compilation, not a fuzzing campaign. The profiler's
format, bounds and integrity requirements are described in the parent
[README](../README.md) and [specification](../docs/SPEC.md).
