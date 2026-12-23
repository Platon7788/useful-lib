# useful-lib

Collection of headless, UI-agnostic Rust libraries reusable across
projects (CLI tools, daemons, alternative UIs). Nothing here depends on
`dear-imgui-rs`, `wgpu`, `winit`, or any windowing primitive — that
boundary is the whole point of the workspace.

## Workspace members

| Crate | Purpose |
|---|---|
| [`proc_control`](proc_control/) | Owned Windows process handles, explicit rights, process identity, bounded waits, cancellation and structured diagnostics. |
| [`proc_enum`](proc_enum/) | Windows process enumeration with delta updates. Wraps `NtQuerySystemInformation(SystemProcessInformation)` behind an `Arc<str>`-caching, single-allocation-per-tick API. |
| [`drv_enum`](drv_enum/) | Windows kernel-driver enumeration. Same pattern as `proc_enum`, backed by `NtQuerySystemInformation(SystemModuleInformation)` + Win32 SCM enrichment. |
| [`disasm-knowledge`](disasm-knowledge/) | Static reference data for x86/x64 disassembly (mnemonics, operand shapes, ABI info, anti-disasm patterns). No runtime disassembly — just canonicalised metadata. |
| [`prof-core`](prof-core/) | Headless instrumentation profiler: zones, frames, plots, counters, messages, lock wrappers (`sync::{Mutex, RwLock, Condvar}`); bounded per-thread rings, background collector, event-driven live history (`LiveCollector`), `.prof` files (lz4), Chrome trace export, `tracing` layer; indexed capture with LOD, analysis and insights. No UI (panel: `egui-custom-mods/egui-prof`). Spec: `prof-core/docs/SPEC.md`. |
| [`prof-core-macros`](prof-core-macros/) | `#[profile]` attribute for `prof-core` (sync and `async fn`). |
| [`prof-fast`](prof-fast/) | Faster recording front-end (`unsafe` TLS binding), `prof-core` feature `fast`. |
| [`prof-stack`](prof-stack/) | Call stack capture (cached x64 unwinder over image unwind tables, `ntdll` fallback), process-wide lock-free stack table and module journal — shared by `prof-alloc` and the `prof-core` feature `callstack` (stacks of zones, messages, lock waits). Minimal audited `unsafe`. |
| [`prof-cli`](prof-cli/) | `prof` binary: check / info / stats / export / diff / insights over `.prof` files; `--symbols` symbolizes memory stacks. |
| [`prof-alloc`](prof-alloc/) | Opt-in memory accounting: `#[global_allocator]` wrapper recording allocations, frees and reallocations (or a byte-weighted sample) with zone attribution, pools and deduplicated call stacks (`prof-stack`); leaks, churn, peaks and `alloc.*` insights in `prof-core`. Minimal audited `unsafe`. |
| [`prof-symbols`](prof-symbols/) | Offline symbolization of `prof-core` call stacks for viewers and the CLI: PDB (`pdb-addr2line`, GUID/age verified, symbol-store layout, local cache), DWARF in ELF/Mach-O/PE (`addr2line`), PE export fallback; LRU-style frame cache, event-driven background `SymbolService`, `FrameNames` adapters. Network only behind the opt-in `symbol-server` feature. No `unsafe`. |
| [`prof-shm`](prof-shm/) | Live transport of a recording to an external viewer over shared memory (`xshm`, Windows); wire protocol: `prof-shm/PROTOCOL.md`. |

## Quick start

```rust
use proc_enum::ProcessEnumerator;

let mut enumerator = ProcessEnumerator::new();
loop {
    let delta = enumerator.enumerate_delta()?;
    for pid in delta.added   { /* new process */ }
    for pid in delta.removed { /* exited process */ }
    std::thread::sleep(std::time::Duration::from_secs(1));
}
```

## Runtime dependencies

* **[`syscalls`](https://github.com/Platon7788/syscalls_rust)** (path
  dep `../syscalls-rust`) — direct NT syscall stubs on Windows,
  compile-time-hashed by name to bypass user-mode ntdll hooks.
* **`foldhash`** — non-cryptographic u32 hasher, ~5× faster than the
  stdlib SipHash on integer keys.
* **`serde`** (derive) — optional serialisation of enumeration payloads.
* **`windows-sys`** — SCM bindings for `drv_enum`'s service enrichment.
* **[`xshm`](https://github.com/Platon7788/xshm)** (path dep `../../xshm`)
  — safe Rust IPC over the shared C core xipc 2.3 or a later 2.x for `prof-shm` (xshm 1.2).

## Build

```bash
cargo build --release
cargo test --workspace
```

Requires **Rust 1.100+** (edition 2024). Rust 1.100.0 is pinned in `rust-toolchain.toml`.

The completed `proc_enum` / `drv_enum` refactor, correctness fixes, platform
matrix and measurements are recorded in [docs/ENUMERATOR-AUDIT.md](docs/ENUMERATOR-AUDIT.md).

## Non-Windows targets

`proc_enum` and `drv_enum` compile on non-Windows (the API surface is
there), but every enumeration call returns `Error::NotSupported`. This
lets downstream code avoid `#[cfg]` clutter while still being honest
about the platform.

## License

Dual-licensed under [MIT](LICENSE-MIT) OR
[Apache-2.0](LICENSE-APACHE), at your option.
