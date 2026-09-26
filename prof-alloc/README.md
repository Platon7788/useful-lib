# prof-alloc

Opt-in memory accounting for [`prof-core`](../prof-core): a
`#[global_allocator]` wrapper around any `GlobalAlloc` that records every
allocation, free and reallocation (or a byte-weighted sample of them) into
the profiler's stream — with the innermost open zone ("delta by zone"),
named pools, deduplicated call stacks and the modules they point into.
Analysis (live set, per-pool usage series with peaks, leaks grouped by
stack, churn per frame, size histogram, `alloc.churn` / `alloc.leak`
insights) is in `prof-core` (`Capture::mem`, `analysis::memory_report`) and
works the same for the in-process panel, `prof-shm` viewers, `.prof` files
and `prof` CLI.

Everything that needs `unsafe` lives here: the `GlobalAlloc` impl and the
OS calls for stacks (Windows, linked directly against `ntdll`). Each
`unsafe` block carries a `// SAFETY:` comment (clippy
`undocumented_unsafe_blocks` = deny, one operation per block).

Requires **Rust 1.98+** (edition 2024).

## Enable

```rust
use std::alloc::System;

#[global_allocator]
static ALLOC: prof_alloc::ProfAlloc<System> = prof_alloc::ProfAlloc::new(
    System,
    prof_alloc::Config {
        callstack_depth: 12, // 0 = no stacks (default)
        sample_bytes: 0,     // 0 = every allocation; n = byte sampling (jemalloc-style)
    },
);

fn main() {
    let profiler = prof_core::Profiler::builder().enabled(true).build();
    let _profiler = prof_core::install(profiler).expect("once per process");
    // … the installed profiler now also records memory
}
```

Nothing is recorded before a profiler is installed and enabled; then each
allocation costs one relaxed load of the macro word (`ENABLED | MEMORY`)
when accounting is off (`prof_alloc::set_enabled(false)`, profiler
disabled, on-demand mode without a viewer).

## What is recorded

* **Alloc / Free / Realloc** — address, size, alignment, pool, stack id;
  a free's tick is taken *before* the block is returned to the allocator
  and an allocation's *after* it is obtained, so address reuse across
  threads is always ordered. A realloc records the old block's free before
  calling the allocator and the new block after it.
* **Zone attribution** — the collector-side analysis assigns each event
  to the innermost open zone of its thread (`MemEvent::callsite`); frees
  keep the allocation's zone (`alloc_callsite`). Allocations inside a
  short zone dropped by `min_zone_ns` go to its parent.
* **Pools** — `prof_alloc::pool!("textures")` returns a `&'static Pool`;
  `pool.scope()` attributes heap allocations of the thread to the pool
  until the guard drops. Your own allocators/arenas are accounted manually
  (no global allocator needed): `pool.record_alloc(ptr, size)`,
  `record_free`, `record_realloc` — such a pool has its own address space
  (an arena block may share the address of the heap block beneath it).
* **Byte sampling** — `sample_bytes = n`: each thread counts bytes down to
  the next sample drawn from an exponential distribution with mean `n`; a
  sample of size `s` weighs `s / (1 − e^(−s/n))` bytes (unbiased), large
  allocations are almost always sampled with weight ≈ their size. Frees
  are recorded only for sampled blocks (lock-free table of sampled
  addresses, 2 MiB, allocated when sampling is enabled).
* **Quiet code** — `prof_alloc::quiet()` (a guard) and
  `prof_core::mem::quiet_thread()` exclude the profiler's own work on the
  program's threads (a viewer panel, a transport);
  `prof_core::mem::register_internal_thread(name)` makes threads with
  that name quiet from their first allocation — before their own code can
  call `quiet_thread` (`egui-prof` registers its analysis thread).
* **Restarts** — pausing accounting (profiler disabled, `set_enabled`,
  changed sampling) loses frees; on resume the collector writes a
  `MemSampleMark`, and the analysis treats blocks live before it as
  "unknown fate" (not leaks, not in live memory).

## Call stacks

`callstack_depth > 0` captures up to 62 return addresses per recorded
allocation and deduplicates them in a lock-free table (open addressing on a 64-bit hash, frames compared on a
hash match; ≈ 20 MiB of virtual memory, touched as it fills).

On Windows x86-64 the stack is walked by a built-in unwinder over the
images' unwind tables (`UNWIND_INFO`, chained entries, `RBP` frames) with
a per-thread cache "return address → frame recipe" (256 sets × 2 ways,
8 KiB, failures cached too): in the steady state a frame is a cache probe
and one bounds-checked stack read — ≈ 6 ns per frame against ≈ 75 ns for
`ntdll!RtlCaptureStackBackTrace`, which stays the fallback (a frame the
fast path cannot handle — machine frame, frame register other than `RBP`
— stops the walk; if the very first one fails, the OS walker is used) and
the only walker on AArch64. `tests/unwind.rs` checks the fast walker
against it frame for frame. Stacks start
at the caller of `alloc::alloc::alloc` — the allocator machinery (hook,
`GlobalAlloc`, `__rust_alloc`) is skipped by a one-time calibration that
allocates from a known function and locates it with
`RtlLookupFunctionEntry`. The collector thread publishes `DefCallstack`
records and, for their addresses, `DefModule` records (base, size, full
path via `RtlPcToFileHeader`, `RtlImageNtHeader`, `LdrGetDllFullName`,
the module pinned with `LdrAddRefDll` meanwhile), so any viewer shows
`module+offset` (`analysis::callstack_text`); symbolization is the
viewer's job (phase 5b). `prof_alloc::callstack(depth)` captures the
caller's stack for manual pool records; `function_start(addr)` returns
the start of the function containing an address.

On targets other than Windows x86-64 / AArch64 there are no stacks
(`callstacks_supported() == false`); everything else works.

## Guarantees

* No allocation on the allocator path in the steady state: an event is
  4–8 words written into the thread's ring (encoding happens in the
  collector). One-time allocations of the profiler (the thread's ring on
  its first event, the stack and sample tables when enabled) go to the
  inner allocator on a "quiet" thread and are not recorded — no recursion.
* The profiler's own threads (collector, live-capture ingest, `prof-shm`
  transport) and its drain/ingest paths are quiet: their allocations are
  not the program's and recording them would feed events back forever.
* Allocations before `install`, in thread-local destructors and during
  process exit pass straight through (no panics, no locks taken on the
  hot path).
* Event-driven: a memory event wakes a sleeping collector exactly like a
  zone; idle means zero wake-ups.

## Performance

`benches/alloc.rs` (divan), `System` inner allocator, Windows 11,
i7-11700, release; the hook is called directly so divan's own allocations
stay out. Medians of three runs on a loaded machine; cost = measurement −
base.

| Bench | Median | Cost | Target (SPEC §12) |
|---|---|---|---|
| `base_system_pair` (alloc + free, no wrapper) | 28–32 ns | — | — |
| `pair_accounting_off` (`set_enabled(false)`) | 28–39 ns | ≈ 0 (one load; within noise) | ≈ 0 |
| `alloc_recorded` (free not recorded) | 44–50 ns | ≈ 13–18 ns | ≤ 50 ns |
| `free_recorded` | 38–49 ns | ≈ 10–17 ns | — |
| `pair_recorded` (both recorded) | 52–65 ns | ≈ 25–34 ns | — |
| `alloc_recorded_stack12` (depth 12) | 143–170 ns | ≈ 115–140 ns | ≤ 300 ns |
| `realloc_recorded` (64 → 128 → 64) vs `base_system_realloc` | 67–75 vs 42–53 ns | ≈ 12–16 ns per realloc | — |
| `capture12_fast` (raw 12-frame walk) | 70–80 ns | — | — |
| `capture12_rtl` (`RtlCaptureStackBackTrace`, 12 frames) | 880–960 ns | — | — |

No events were lost in any run (`потеряно событий: 0`).

## Example

```text
cargo run -p prof-alloc --release --example leak_and_churn
```

Records a frame loop with a steady leak, per-frame churn and a texture
pool, then prints the memory report (top zones, leaks with stacks as
`module+offset`, pools, churn) and the `alloc.*` insights.
