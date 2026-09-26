# prof-stack

Call stack capture for the prof suite: one process-wide stack table shared
by allocation stacks (`prof-alloc`) and by the stacks of zones, messages
and lock waits (`prof-core`, feature `callstack`). A leaf crate like
`prof-fast` — it does not depend on `prof-core`, which stays
`#![forbid(unsafe_code)]` and pulls this crate in through its `callstack`
feature. All `unsafe` of stack capture lives here, one operation per
block, each with a `// SAFETY:` comment (clippy
`undocumented_unsafe_blocks = deny`, `multiple_unsafe_ops_per_block =
deny`).

## What is inside

* **Fast x86-64 unwinder** (`src/unwind.rs`): walks the images' unwind
  tables (`UNWIND_INFO` versions 1 and 2, chained entries, frames with an
  `RBP` frame register) with a per-thread cache "return address → frame
  recipe" (256 sets × 2 ways, 8 KiB, failures cached too). In the steady
  state a frame is a cache probe and one bounds-checked stack read
  (`StackLimit ≤ addr < StackBase` from the TEB): ≈ 6 ns per frame against
  ≈ 75 ns for `ntdll!RtlCaptureStackBackTrace`, which stays the fallback
  (only if the very first frame fails) and the only walker on AArch64.
  The recipe cache is reset when a module is loaded or unloaded
  (`LdrRegisterDllNotification` bumps a process-wide generation); code
  outside loaded images (JIT, dynamic function tables) is never looked
  up — the walk stops there, so the walker never runs a function-table
  callback and can be used from inside a `GlobalAlloc` hook.
* **Stack table** (`StackTable`, `table()`): lock-free open addressing on
  a 64-bit hash with frames compared on a hash match, dense ids from 1,
  an append-only arena of frames; no allocation and no locks on the
  capture path (`intern`), ≈ 20 MiB of virtual memory reserved on first
  use and touched as it fills (2^17 stacks, 2^21 frames). A stack whose
  publisher is still writing it is returned as "no stack" to a racing
  thread; a full table or arena gives "no stack" too (counted in
  `stats().dropped`).
* **Definition journal** (`definitions(from, emit)`): the collector reads
  newly published stacks in id order and, for their addresses, the
  modules (`DefModule`: base, size, full path via `RtlPcToFileHeader`,
  `RtlImageNtHeader`, `LdrGetDllFullName`, the module pinned with
  `LdrAddRefDll` meanwhile) — modules before the stacks that point into
  them. Every consumer (sink, late sink's preamble, shared-memory
  transport) keeps its own position. An entry whose publisher died
  between taking an id and publishing is skipped after `GIVE_UP` (1 s)
  instead of stalling the journal (`stats().abandoned`). Modules are
  keyed by base **and** path: a module loaded at the base of an unloaded
  one gets a new id.
* `function_start(addr)` — start of the function containing a code
  address (`RtlLookupFunctionEntry`), for checks and "function + offset";
  `module_of(addr)` — image of an address: base, size, path and **build
  identity** (`ModuleIdentity::Pdb { guid, age }` from the CodeView
  `RSDS` record of the loaded image's debug directory — read from the
  mapped image in memory, within `SizeOfImage`, headers and readable
  sections only, module pinned; not from the file on disk, which may
  have been replaced since). It travels in the `DefModule` tail (prof-shm
  PROTOCOL §3.5) so the symbolizer can fetch symbols of exactly this
  build.

All OS calls go straight to `ntdll` (`#[link(name = "ntdll")]`, and
`raw-dylib` for `LdrRegisterDllNotification`), like `prof_fast::barrier`
and xshm — no kernel32, no syscall numbers.

## API

```rust
// Return addresses of the calling thread: out[0] is the return address
// into the function that called `capture` (skip = 0), then outwards.
let mut buf = [0u64; 64];
let n = prof_stack::capture(0, &mut buf[..12]);
let id = prof_stack::table().intern(&buf[..n]); // 0 — no stack

// Collector side (quiet thread): definitions since `pos`.
let pos = prof_stack::definitions(0, &mut |d| match d {
    prof_stack::Definition::Module { id, base, size, path, identity } => {
        // DefModule; identity — PDB GUID/age from the loaded image's
        // CodeView `RSDS` record (`ModuleIdentity::Unknown` if none).
    }
    prof_stack::Definition::Callstack { id, frames } => { /* DefCallstack */ }
});
```

Applications normally do not use this crate directly: `prof-core` (feature
`callstack`: `profile_scope!("load", callstack)`, `#[profile(callstack)]`,
`CallstackConfig`) and `prof-alloc` (`Config::callstack_depth`) do.

On targets other than Windows x86-64 / AArch64 there are no stacks:
`SUPPORTED == false`, `capture` returns 0 frames, everything else still
compiles and works.

## Tests and checks

* `tests/unwind.rs` — the fast walker against `RtlCaptureStackBackTrace`
  frame for frame: large frames (`__chkstk`, `UWOP_ALLOC_LARGE`),
  over-aligned locals (`UWOP_SET_FPREG`), `dyn` calls, closures, `std`
  iterators, recursion to 60 frames, several threads; a second capture
  from the cache gives the same result.
* `tests/unwind_images.rs` — the recipe of **every** function of `ntdll`,
  `kernelbase` and `kernel32` against `RtlVirtualUnwind` on a fake stack
  (return address, caller's `RSP` and `RBP`); module load and unload
  reset the recipe cache.
* Unit tests of the table (dedup, full arena, abandoned entry, hash
  collisions) and a loom model: two threads interning the same and
  different stacks while a third reads the journal —
  `RUSTFLAGS="--cfg loom" cargo test -p prof-stack --lib --release loom_model`.
* Miri — the table (no OS calls): `cargo +nightly miri test -p prof-stack --lib table`.
* Bench: `cargo bench -p prof-stack --bench capture` — fast vs OS walker
  and capture + intern at depths 12 and 32.
