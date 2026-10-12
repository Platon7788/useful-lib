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
  (`LdrRegisterDllNotification` bumps a process-wide generation; there is
  no unregistration, so `watch_modules` first pins the module holding the
  handler — `LdrAddRefDll(LDR_ADDREF_DLL_PIN)` — and does not subscribe
  if pinning fails: a DLL embedding this crate can never leave the loader
  a handler in unmapped code); code
  outside loaded images (JIT, dynamic function tables) is never looked
  up — the walk stops there, so the walker never runs a function-table
  callback and can be used from inside a `GlobalAlloc` hook.
* **Stack table** (`StackTable`, `table()`): lock-free open addressing on
  a 64-bit hash with frames compared on a hash match, dense ids from 1,
  an append-only arena of frames; no allocation and no locks on the
  capture path (`intern`) apart from growing the arena (below). The key,
  id and entry arrays (≈ 10 MiB for the default 2^18 stacks) come
  zeroed straight from the OS allocator (`System::alloc_zeroed`, bypassing
  the program's global allocator) on first use and are touched as they
  fill: creating the table costs ≈ 20 µs and ≈ 30 KiB of working set
  instead of writing 19 MiB of zeros (≈ 4 ms). A stack whose publisher is
  still writing it is returned as "no stack" to a racing thread; a full
  table or arena gives "no stack" too (counted in `stats().dropped`) —
  and a full table stops claiming key slots, so a probe still ends at the
  first empty slot and `intern` stays O(1) (≈ 20 ns in release) no
  matter how many new stacks keep arriving after the overflow.
* **Sizes** (`configure`, `StackTableConfig`): the arena of frames is
  **segmented and grows**: 1 Mi frames (8 MiB) per segment, each
  allocated zeroed from `System` the first time an address inside it is
  written (once per ≈ 100 thousand stacks; readers and writers of existing
  segments never wait, a racing writer of the same new segment waits for
  its allocation — microseconds), up to `max_frames` (default 2^26 frames
  = 512 MiB). A stack never straddles two segments. The number of stacks
  is fixed at creation: `max_stacks` (default 2^18, at most
  `MAX_STACKS` = 2^20, the wire limit of `DefCallstack`; keys take
  `2 × max_stacks` slots). `prof_stack::configure(StackTableConfig { .. })`
  before the first use (start of `main`; `prof_alloc::configure_stacks`
  is the same call) sets both; `Err(AlreadyCreated)` afterwards.
  `stats()` shows `dropped` (stacks that did not fit — the event is
  recorded without a stack), `max_stacks`, `max_frames`, `arena_segments`.
* **Definition journal** (`definitions(from, emit)`): the collector reads
  newly published stacks in id order and, for their addresses, the
  modules (`DefModule`: base, size, full path via `RtlPcToFileHeader`,
  `RtlImageNtHeader`, `LdrGetDllFullName`, the module pinned with
  `LdrAddRefDll` meanwhile) — modules before the stacks that point into
  them. Every consumer (sink, late sink's preamble, shared-memory
  transport) keeps its own position. An entry whose publisher died
  between taking an id and publishing is skipped after `GIVE_UP` (1 s)
  instead of stalling the journal (`stats().abandoned`). Modules are
  keyed by base, path **and** build identity: a module loaded at the base
  of an unloaded one gets a new id. The module of an address is the one
  **at capture time**, not at drain time: each stack records the loader
  generation when it was interned (the frames' modules cannot unload
  while the capturing thread still runs in them), and the loader
  notification handler keeps a ring of the last 64 load/unload snapshots
  (base, size, path; seqlock slots, no allocation, no lock shared with
  anyone waiting on the loader). A DLL unloaded between capture and drain
  is still defined from its snapshot; an address a DLL was loaded at only
  after the capture is not attributed to it. More than 64 loader events
  in between — current state, counted in `stats().stale_modules`.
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
* `tests/modules.rs` — build identity from memory equals the `RSDS`
  record in the image file; system DLLs have one too.
  `tests/module_journal.rs` — a DLL unloaded between capture and drain is
  still defined, an address a DLL was loaded at after the capture is not
  attributed. `tests/table_init.rs` — creating the process table grows
  the working set by < 2 MiB (measured ≈ 30 KiB, ≈ 20 µs).
* Unit tests of the table (dedup, full arena, abandoned entry, hash
  collisions, overflow keeps probes short — slot count and the full-size
  table) and a loom model: two threads interning the same and
  different stacks while a third reads the journal —
  `RUSTFLAGS="--cfg loom" cargo test -p prof-stack --lib --release loom_model`.
* Miri — the table (no OS calls): `cargo +nightly miri test -p prof-stack --lib table`.
* Bench: `cargo bench -p prof-stack --bench capture` — fast vs OS walker
  and capture + intern at depths 12 and 32.
