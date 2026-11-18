# prof-symbols

Offline symbolization of [`prof-core`](../prof-core) call stacks on the
viewer / CLI side (SPEC phase 5b): a stack address (module + offset, as
recorded by `prof-alloc` and `DefModule` / `DefCallstack`) becomes
`function (file:line)` with the full inline chain. The profiled process
never symbolizes (SPEC §13, decision 8); `prof-core` stays light and does
not depend on this crate — the integration point is
`prof_core::analysis::FrameNames`.

`#![forbid(unsafe_code)]`. Requires **Rust 1.100+** (edition 2024).

## What it does

* **PE / PDB** — the module's CodeView record (RSDS: GUID, age, PDB path)
  from the PE debug directory; the PDB is looked up (in order) at the
  absolute CodeView path, next to the module, in configured directories
  (flat `name.pdb` and symbol-store layout `name.pdb/GUIDAGE/name.pdb`),
  in the local cache; **GUID and age are verified**. With a known build
  identity in the capture (`DefModule` carries the PE's CodeView GUID/age
  or the ELF build-id — `ModuleInfo::identity`, from `prof-stack`) the
  found image *and* PDB must match the recorded build: a file of another
  build is not used (`BuildMismatch` / `PdbMismatch`, "symbols do not
  match"), and when the image is missing or is another build, the PDB is
  looked up by the recorded GUID/age alone (symbol directories, store
  layout, cache, server) — no binary needed. Without an identity (older
  captures) the PDB is verified against the PE found on disk, so a PDB
  that matches a *rebuilt* PE at the same path would still be used — the
  image size check (`ModuleMismatch`) is the only guard then. If the
  module is not at the recorded path it is looked up by file name in the
  symbol directories (captures from another machine).
* **DWARF** — ELF, Mach-O (with a `.dSYM` next to it) and PE with DWARF
  (MinGW) through `addr2line::Loader`; split debug info by build-id
  (`.build-id/xx/rest.debug`) and `.gnu_debuglink` (next to the module,
  `.debug/`, symbol directories, `/usr/lib/debug`).
* **Fallbacks** — without debug info: PE export table (nearest export
  below, `Precision::Export`, label `name+0x1A [export]`) or the ELF
  symbol table (`Precision::Function`). Without anything the frame stays
  `module+0xoffset`.
* **Names** — demangled Rust (legacy and v0, without the hash), MSVC C++,
  Itanium C++; PDB procedure names without argument lists; generic names
  from a PDB are normalized (`Vec<u8,Global> >` → `Vec<u8, Global>`).
  Rust names in a PDB come in rustc's MSVC form and are rewritten to Rust
  form:
  `app::impl$3::run` → `app::{impl#3}::run`, `closure$0` → `{closure#0}`,
  `ref$<slice2$<u8> >` → `&[u8]`, `tuple$<>` → `()`, `enum2$<T>` → `T`,
  `dyn$<…>`, `array$<T,N>`, `ptr_const$<T>`…
* **Inline frames** — from PDB inlinee line info (`S_INLINESITE`) and DWARF
  inlined subroutines: `Frame::inlined`, innermost first; the physical
  function's line is the call site of the inlined one.
* **Return addresses** — stack frames are return addresses: `resolve_return`
  / `AddressKind::Return` look up `addr − 1` (the call instruction), so a
  call at the very end of a function does not land in the next one.
* **Profiler frames hidden on display** — every allocation stack starts
  in `<prof_alloc::ProfAlloc as GlobalAlloc>::alloc` / `__rust_alloc`, and
  zone stacks have `prof_core` capture code inlined into the user function.
  `is_internal_function(name)` recognizes them (`prof_core::`,
  `prof_alloc::`, `prof_stack::`, `prof_fast::`, `prof_shm::`, allocator
  shims; the standard library such as `alloc::raw_vec` is *not* internal),
  `trim_internal(&[StackEntry], hide)` drops leading all-internal physical
  frames, and `LabelStyle::hide_internal` (default `true`) drops leading
  internal inline frames from a label. Nothing is re-symbolized — the
  cached frames keep everything.
* **Network is off by default.** A symbol server (`SymbolConfig::servers`)
  is used only with the `symbol-server` cargo feature **and** a non-empty
  server list **and** a cache directory; `_NT_SYMBOL_PATH` contributes only
  its local directories unless explicitly allowed
  (`with_symbol_path(spec, allow_network = true)`). **Paths that come from
  the data** — the module path in the capture, the PDB path in CodeView,
  the `.gnu_debuglink` name — are checked *before any filesystem access*:
  UNC (`\\host\share`, `//host`, `\\?\UNC\`, WebDAV `\\host@SSL\…`) is
  rejected unless `SymbolConfig::allow_network_paths` is set (a foreign
  `.prof` with `\\attacker\s\app.exe` would otherwise open an SMB session
  and leak the user's NTLM hash), device paths (`\\.\`, `\??\`,
  `\\?\GLOBALROOT`, `CON`, `NUL`, `COM1`…) are always rejected, only regular
  files are opened (`SymbolError::PathRejected`). Directories the user
  configures (`search_paths`, `cache_dir`) may be network shares — that is
  the user's explicit choice. Not covered: split-DWARF `.dwo` paths and
  Mach-O OSO paths that `addr2line::Loader` opens from DWARF data, and
  mapped network drive letters (`Z:\`) — those look local.

## Hostile and broken files

Symbol files come from anywhere (a `.prof` from a colleague points at
their paths; a half-written PDB during a rebuild), so the parsers are
treated as untrusted:

* **Parser panics are contained.** `pdb2` slices by file fields and panics
  on ~1–2 % of mutated PDBs. Opening a module and every lookup run under
  `catch_unwind`: the module becomes `Failed(Format { "parser panicked: …" })`
  (`SymbolStats::panics`), other modules keep working, the service's
  in-flight counter is released by an RAII guard (so `wait_idle` returns
  and no address stays `Pending`). This needs `panic = "unwind"` — the
  workspace release profile uses it and `prof-cli` refuses to build with
  `panic = "abort"`; an application embedding the service must not build
  with `abort` either.
* **Stack overflow is prevented, not caught.** `pdb-addr2line` prints an
  inlinee's name by recursing through `LF_FUNC_ID` scopes without a cycle
  check; a cyclic IPI stream would overflow the stack (a process abort, no
  panic). The IPI stream is checked for function→function scope cycles
  (and chains deeper than 64) before a PDB is used.
* **No allocation from declared sizes.** The stock `pdb2` source allocates
  a buffer of the *declared* stream size before reading: a 2 MiB MSF can
  declare gigabytes. PDBs are read through our own `Source`: a page range
  outside the file, a stream larger than the file, or more than
  `SymbolConfig::pdb_read_limit` in total (default 4 × file size + 64 MiB)
  is a format error, not an allocation. The TPI/IPI headers must not
  declare more records than fit in their stream (`pdb2` sizes its index
  table from `maximum_index − minimum_index`: a mutated 2 MB PDB asked for
  540 MB). These type-stream checks read TPI and IPI once more and scan
  IPI's `LF_FUNC_ID` records: about +15 ms (release) when opening a 77 MB PDB (one
  time per module, in the background).
* **Rebuilds are noticed.** The files a module's symbols came from (image,
  PDB or debug file — and the PDB candidates that were missing or
  unusable) are stamped by size and mtime and re-checked on a cache miss at
  most once a second; `Symbolizer::reload_changed()` checks all modules
  now. A changed module is reopened and its old frames are no longer
  served from the cache.

Fuzzing (`tests/fuzz_pdb.rs`): 2000 mutations of a real PDB (fixed seed;
byte flips, "interesting" integers, MSF header, truncation) through the
synchronous symbolizer and every fourth through `SymbolService` — no panic
escapes, no hang, at most ~7 MB allocated per iteration (limit 256 MiB);
about 2.5 % of the mutants make the parser panic and are contained.
Exploratory runs (`FUZZ_SEED`, `FUZZ_ITERS`, `FUZZ_MAX_ALLOC` — hex;
over-allocating mutants are saved for `replay`) with other seeds — more
than 60 000 iterations in total — found the IPI scope cycle (stack
overflow) and the TPI/IPI header count (540 MB); both are fixed and
covered by deterministic tests. The fixture is built once and reused, so a
seed reproduces a run on the same PDB.

## Usage

Synchronous (CLI, export, tests):

```rust,no_run
use prof_core::analysis::{callstack_text_with, memory_report, MemoryQuery};
use prof_core::TimeRange;
use prof_symbols::{CaptureSymbols, SymbolConfig, Symbolizer};

fn print_leaks(capture: &prof_core::Capture) {
    let sym = Symbolizer::new(SymbolConfig::new().with_search_path(r"D:\symbols").with_env());
    prof_symbols::preload_capture(capture, &sym, 4); // big PDBs load in parallel
    let names = CaptureSymbols::new(capture, &sym);
    let report = memory_report(capture, &MemoryQuery::new(TimeRange::all()));
    for g in &report.leaks {
        // `alloc::boxed::Box<T>::new (boxed.rs:254) ← app::load (loader.rs:88) ← …`
        println!("{}", callstack_text_with(capture, g.stack, 8, &names));
    }
}
```

In a UI (event-driven; the frame never waits for a PDB):

```rust,no_run
use std::sync::Arc;
use prof_symbols::{ServiceNames, SymbolConfig, SymbolService, Symbolizer};

fn setup(repaint: impl Fn() + Send + Sync + 'static) -> SymbolService {
    let sym = Arc::new(Symbolizer::new(SymbolConfig::new().with_env()));
    // A few worker threads (2–4), parked on a condition variable while idle.
    SymbolService::new(sym, move |_ready| repaint()).expect("thread")
}

fn frame_label(capture: &prof_core::Capture, service: &SymbolService, addr: u64) -> String {
    let mut s = String::new();
    // Cached name, or `module+0xoffset` now and a repaint when it is ready.
    prof_core::analysis::write_frame_label(&mut s, capture, addr, &ServiceNames::new(capture, service));
    s
}
```

`StackTree` node labels, `write_frame_label` and `callstack_text_with`
take any `&dyn FrameNames`, so the same adapters work for leak groups,
the stack tree and the allocation list.

## API

| Item | Purpose |
|---|---|
| `Symbolizer::new(SymbolConfig)` | thread-safe (`Send + Sync`), share as `Arc<Symbolizer>` |
| `resolve(&ModuleInfo, addr) -> Resolution` / `resolve_return` | blocking lookup; `Resolution = Result<Arc<Frame>, SymbolError>` |
| `cached(&ModuleInfo, addr) -> Option<Resolution>` / `cached_return` | non-blocking, no loading |
| `preload(&ModuleInfo) -> Result<SymbolSource, SymbolError>` | load a module's symbols ahead of time |
| `modules() -> Vec<ModuleStatus>`, `stats() -> SymbolStats`, `clear_cache()` | per-module state (`Pending` / `Loaded { source, note }` / `Failed(error)`), counters (`modules_bytes`, `evictions`, `reloads`, `panics`), error kinds |
| `reload_changed() -> usize` | re-check symbol files of all modules now (rebuilt PDB → reopened) |
| `SymbolService::new(Arc<Symbolizer>, on_ready)` / `with_workers(.., n, ..)` | background pool (2–4 threads); `lookup(module, addr, AddressKind, Priority) -> Lookup` (`Ready` / `Failed` / `Pending`), `request(items, kind, priority) -> Option<RequestId>`, `cancel(id)`, `cancel_all()`, `wait_idle()`, `stats()`; `ReadyEvent { resolved, failed, remaining, finished }` after each batch of ≤ 64 addresses of one module; `Drop` does not block |
| `is_internal_function(&str) -> bool`, `trim_internal(&[StackEntry], hide) -> &[StackEntry]`, `internal_inline_prefix(&Frame)` | profiler frames for display (see above) |
| `ModuleInfo { path, base, size, identity }` | `ModuleInfo::new(path, base, size)` (identity unknown), `.with_identity(ModuleIdentity)`; `From<&prof_core::Module>` copies the recorded identity |
| `CaptureSymbols`, `ServiceNames` | `FrameNames` for a capture: synchronous / via the service |
| `resolve_callstack(&Capture, &Symbolizer, stack) -> Vec<StackEntry>` | a whole `DefCallstack` with modules and results (Callstack view, JSON) |
| `Frame` | `function`, `module`, `offset`, `symbol_offset`, `file`, `line`, `column`, `inlined: Vec<InlineFrame>`, `precision`; `label()` (cached, default style), `write_label(out, LabelStyle { inline, full_paths, hide_internal })`, `LabelStyle::DEFAULT` for `const` |
| `SymbolConfig` | `search_paths`, `cache_dir`, `use_pdb_path`, `search_module_dir`, `use_exports`, `cache_bytes` (64 MiB), `servers` (empty), `allow_network_paths` (false), `modules_bytes` (1 GiB), `pdb_read_limit` (auto); `with_symbol_path` parses `_NT_SYMBOL_PATH` syntax, `with_env` reads the variable |

## Caching and memory

* A module is opened once (`OnceLock` per module: concurrent first requests
  wait for the same load). PDB streams are read on demand through a
  `File` (`pdb` `Source`): module streams (line info, inlinees) are parsed
  when the first address inside them is looked up and kept by
  `pdb-addr2line`; a multi-hundred-MB PDB is not parsed as a whole.
* Results per address live in a 64-shard cache with CLOCK eviction and a
  byte limit (`cache_bytes`); failures (no symbol) are cached too. A hit
  takes a shared lock of one shard; the module id of recent modules is
  kept per thread (no path hashing, no shared lock).
* Function and file names are interned per module (`SymbolStats::interned`).
* One PDB context per module is used under a mutex (its caches use
  `RefCell`): lookups of different modules run in parallel, lookups inside
  one module are serialized — the cache in front makes this cheap for
  repeated addresses.
* Open module contexts (PDB streams read into memory, interned strings)
  are accounted (`SymbolStats::modules_bytes`) and kept under
  `SymbolConfig::modules_bytes`: least recently used modules are unloaded
  and reopened on demand (a big PDB's context reaches ~169 MiB); their
  cached frames stay valid.
* The service keeps a queue per module (address lookup is O(1)); a batch
  holds addresses of one module and a module is worked on by one thread
  at a time. Fresh visible addresses of already open modules go first, so
  a cold module loading a big PDB occupies one thread while the others
  keep serving the screen. The UI re-requests every visible pending
  address each frame (and repaints on every event); a visible address not
  re-requested for two events has left the screen and drops to the
  background (`ServiceStats::demoted`).

## Dependencies (September 2026)

| Crate | Version | Why |
|---|---|---|
| `pdb-addr2line` | 0.12.1 | address → function, file:line, inline stack from a PDB, lazy per module; the engine behind samply / Firefox Profiler symbolication; builds on `pdb2` 0.10, the maintained fork of `pdb` (0.8, no longer updated) |
| `object` | 0.40 | PE / ELF / Mach-O headers: CodeView, exports, build-id, debuglink, image size — read through `ReadCache<File>` (no full read of big images) |
| `addr2line` | 0.27.1 | DWARF lookups with inline frames, dSYM and split DWARF (`Loader`), uses `gimli` 0.34 and the same `object` |
| `rustc-demangle` 0.1.28, `msvc-demangler` 0.11, `cpp_demangle` 0.5.1 | — | Rust, MSVC and Itanium demangling |
| `self_cell` | 1.3 | owner + borrowing `pdb_addr2line::Context` in one struct (no `unsafe` here) |
| `foldhash` | 0.2 | cache and module map hashing |
| `ureq` | 3.4 (optional, `symbol-server`) | HTTP download of PDBs into the cache |

Not chosen: `symbolic` (Sentry) — 14.0 is alpha, much heavier (many
formats and deps we do not need), the same `pdb`/`gimli` underneath;
`wholesym` / `samply-symbols` — complete solutions but async (tokio),
network-oriented and bigger than needed; plain `pdb` 0.8 — superseded by `pdb2`.
`unsafe` inside dependencies (memory-mapping in `addr2line::Loader`,
`self_cell`) is theirs; this crate has none.

## Measurements

Release with PDB (`--profile release-pdb`), Windows 11, i7-11700;
**the machine was fully loaded (a load generator at 100 % CPU)** — absolute
numbers are pessimistic, parallel ones especially.

| Measurement | Result |
|---|---|
| open the bench's own PDB (41 MB): find, verify GUID/age, context | 1.0–1.8 ms |
| 10 000 addresses spread over `.text`, cold frame cache (bench PDB) | 100–170 ms (10–17 µs/address, mostly first parse of module streams) |
| same, warm cache | 0.63–1.0 ms (≈ 65–95 ns/address) |
| 8 threads × 10 000 warm | 0.19–0.46 s on the loaded machine (lock holders preempted) |
| 135 MB PDB (debug build of a large app, `examples/big_pdb.rs`): load | 0.2–0.39 s, working set 78 MiB after load |
| same, 10 000 addresses uniformly over `.text` (touches thousands of compilation units): cold / warm | 41–82 µs / 0.2–0.48 µs per address; 9 996 of 10 000 found; working set 169 MiB after (module streams kept) |
| frame cache for 10 000 entries / interned strings | 2.5 MiB / 1.8 MiB |

Real stacks concentrate in few compilation units, so the per-address cold
cost is far below the uniform worst case.

```text
cargo bench -p prof-symbols --profile release-pdb
cargo run -p prof-symbols --profile release-pdb --example big_pdb -- path\to\app.exe 10000
```

## Tests

* `tests/resolve.rs` (Windows MSVC, the test's own exe and PDB; also under
  `--profile release-pdb`): function address → name, `resolve.rs:line`
  (relative to `line!()`); return address → physical function plus the
  inlined `#[inline(always)]` function with its line; patched CodeView GUID
  → `PdbMismatch`; wrong image size → `ModuleMismatch`; symbol-store layout;
  no PDB → `PdbNotFound`; `kernel32.dll` without PDB → export
  (`name+0x1 [export]`), `without_exports` → no symbol; parallel requests
  against one symbolizer and fresh ones agree, cache statistics; the
  service: `Pending` → event → `Ready`, batch `finished`, cancel, no events
  while idle.
* `tests/leak.rs` — phase 5b acceptance: a leak recorded by `prof-alloc`,
  saved to `.prof` and loaded back, symbolizes to the leaking function with
  a line inside it (in `release-pdb` the whole allocator path is inlined
  into it — one frame with the inline chain), stack tree labels, the
  service adapter.
* `tests/fuzz_pdb.rs` (Windows MSVC; builds `tests/data/fuzzee.rs` with
  this toolchain's `rustc` into its own directory): the fuzzing above, a
  deterministic parser panic (C13 line size beyond the module stream) →
  `Failed(Format)` with the service alive, an MSF declaring a 2 GiB
  directory / streams and TPI/IPI headers declaring 2^31 records → error
  with < 64 MiB allocated, a rebuilt PDB is
  reloaded (explicitly and on a miss), the context LRU, `Drop` of the
  service while a batch is running and during cold lookups in a big PDB
  takes < 50 ms and the worker still exits.
* `tests/resolve.rs` also: a known identity matching the image resolves; a
  recorded build with another GUID → `BuildMismatch` (the PE and PDB at
  the path are not used); the PDB is found by identity alone in a store
  layout when the image is missing.
* `tests/server.rs` (`--features symbol-server`): a local HTTP server —
  nothing is requested without a configured server; with it the PDB lands
  in the cache in store layout and is used; the second run is served from
  the cache.
* unit tests: labels (and hidden internal inline frames), demangling
  (including rustc's MSVC form), `_NT_SYMBOL_PATH` parsing, candidate
  order, network/device path rejection, identity-derived CodeView,
  symbol-store key, CLOCK eviction, internal frames and `trim_internal`,
  queue priority, O(1) re-request, demotion of stale visible addresses.

## License

MIT OR Apache-2.0.
