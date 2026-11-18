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

Everything that needs `unsafe` for accounting lives here: the
`GlobalAlloc` impl and the OS thread name on the hook path (Windows,
linked directly against `ntdll`). Stack capture — the unwinder, the
process-wide stack table and the module journal — lives in
[`prof-stack`](../prof-stack) and is **shared with `prof-core`** (feature
`callstack`: stacks of zones, messages and lock waits): one stack gets one
id whether it came from an allocation or a zone. Each `unsafe` block
carries a `// SAFETY:` comment (clippy `undocumented_unsafe_blocks` =
deny, one operation per block).

Requires **Rust 1.100+** (edition 2024).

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
  allocations are almost always sampled with weight ≈ their size. The
  countdown of a thread is seeded before its first allocation (the first
  allocation of a thread is a sample only with the same probability as
  any other). Frees are recorded only for sampled blocks (their addresses
  live in the block table below); a sample that finds its table bucket
  full is not recorded (`stats().sample_table_full`) — the countdown is
  not reset, so the next sample is not biased.
* **Profiler-internal blocks** — `prof_alloc::quiet()` (a guard),
  internal threads (`prof_core::mem::quiet_thread()` as the first line of
  the thread, `prof_core::mem::spawn_internal` to create one) and nested
  hook entries do not record their allocations; the addresses go to a
  lock-free **block table** (4 MiB, cache-line buckets, generation in the
  top bits of a slot; shared with the sampled addresses). **Frees are
  recorded everywhere** — on internal threads and inside quiet sections
  too — except for blocks found in the table, which are removed silently.
  So a program object freed by a profiler thread (or inside a quiet
  section) does not stay "alive", and a profiler block freed by a program
  thread gives no "free of an unknown address". A program block
  reallocated inside a quiet section: free of the old one, the new one is
  internal; an internal block stays internal. The first align-2
  allocation of a thread is internal too — `std`'s UTF-16 buffer for the
  thread name, allocated and freed before the thread's own code. Cost for
  the program: one table probe (one cache line) per free. The legacy
  `prof_core::mem::register_internal_thread(name)` still works (checked
  by the thread's OS name at its first record) but leaves `std`'s spawn
  blocks of the parent live — prefer `spawn_internal`.
* **No `std::thread::current` on the hook path** — it panics after
  `rt::thread_cleanup` (a panic in `GlobalAlloc` is UB) and aborts
  re-entering `init_current`: "internal thread" is a TLS flag, the thread
  name of a ring created from the hook comes from the OS
  (`NtQueryInformationThread`, `ThreadNameInformation`), and the thread
  that installs the profiler (usually `main`) is labelled at `install`.
* **Restarts** — pausing accounting (profiler disabled, `set_enabled`,
  changed sampling) loses frees; on resume the collector writes a
  `MemSampleMark`, and the analysis treats blocks live before it as
  "unknown fate" (not leaks, not in live memory).

## Call stacks

`callstack_depth > 0` captures up to 62 return addresses per recorded
allocation and deduplicates them in the process-wide lock-free table of
[`prof-stack`](../prof-stack) (open addressing on a 64-bit hash, frames
compared on a hash match; ≈ 20 MiB of virtual memory, touched as it
fills). The same table holds the stacks of zones, messages and lock waits
recorded by `prof-core` with its `callstack` feature (which this crate
enables): ids are shared, the collector publishes one journal of
`DefCallstack` / `DefModule` records.

On Windows x86-64 the stack is walked by a built-in unwinder over the
images' unwind tables (`UNWIND_INFO`, chained entries, `RBP` frames) with
a per-thread cache "return address → frame recipe" (256 sets × 2 ways,
8 KiB, failures cached too): in the steady state a frame is a cache probe
and one bounds-checked stack read — ≈ 6 ns per frame against ≈ 75 ns for
`ntdll!RtlCaptureStackBackTrace`, which stays the fallback (a frame the
fast path cannot handle — machine frame, frame register other than `RBP`
— stops the walk; if the very first one fails, the OS walker is used) and
the only walker on AArch64. `tests/unwind.rs` checks the fast walker
against it frame for frame, `tests/unwind_images.rs` checks the recipe of
**every** function of `ntdll`, `kernelbase` and `kernel32` against
`RtlVirtualUnwind` on a fake stack (both tests are in `prof-stack` now; unwind info versions 1 and 2; in
version 2 an `UWOP_EPILOG` descriptor takes one slot). The recipe cache is
reset when a module is loaded or unloaded (`LdrRegisterDllNotification`
bumps a process-wide generation), and addresses outside loaded images
(JIT code, dynamic function tables) are never looked up by the fast
walker — it stops there. `RtlLookupFunctionEntry` takes loader locks only
in shared mode, and their exclusive holders (the loader, function table
registration) run no code that could enter this allocator, so the hook
cannot deadlock against them; the one remaining case — a function-table
*callback* that itself allocates through this allocator while the OS
holds the shared lock — is avoided by not unwinding into non-image code
(the OS fallback walker, used only when the very first frame fails and
on AArch64, is not protected). Stacks start
at the caller of `alloc::alloc::alloc` — the allocator machinery (hook,
`GlobalAlloc`, `__rust_alloc`) is skipped by a calibration that
allocates from a known function and locates it with
`RtlLookupFunctionEntry` (retried lazily on later stack captures if the
first attempt fails, at most 4 attempts; the calibration is the only
stack logic left in this crate). A journal entry whose publisher
died between taking an id and publishing (a killed thread) is skipped
after 1 s instead of stalling the journal forever
(`stats().stacks_abandoned`); modules are keyed by base **and** path — a
module loaded at the base of an unloaded one gets a new id. The collector thread publishes `DefCallstack`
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
  transport and the xshm worker threads it creates) and its drain/ingest
  paths are internal: their allocations are not the program's and
  recording them would feed events back forever; their frees of program
  blocks are recorded.
* An allocation whose record could not be written (ring full, the thread
  inside the profiler's own record path) becomes an internal block — its
  free is not recorded either (no "free without alloc").
* Allocations before `install`, in thread-local destructors and during
  process exit pass straight through (no panics, no locks taken on the
  hot path).
* Event-driven: a memory event wakes a sleeping collector exactly like a
  zone; idle means zero wake-ups.

## Ring size

A memory event is 3–8 words, and with call stacks a busy thread writes
them orders of magnitude more often than zones: the default 256 KiB ring
(`ProfilerBuilder::ring_bytes`) used to overflow within milliseconds of
collector lag (8 pool threads, stack depth 16: 360–450 thousand lost events
per run). prof-core therefore gives a thread that writes memory events a
bigger ring, `ProfilerBuilder::mem_ring_bytes` — **4 MiB by default**, no
setup needed: the thread's first memory event moves it to a successor ring
without breaking its stream (open zones stay open), and a thread started
while accounting is on gets it right away. Rings come from the profiler's
memory budget (`memory_budget`, 64 MiB): with many allocating threads raise
the budget too (≈ 4 MiB per thread), otherwise late threads get smaller
rings. `tests/ring_growth.rs`: 8 threads × 20 000 allocations with depth-16
stacks and no drain during the load — 0 lost events with the defaults,
127 thousand with `mem_ring_bytes(256 << 10)`.

Losses are visible: `RecorderStats::dropped_events` on the producer,
`MemIntegrity::dropped_events` / `lost_blocks` (losses that ended after
memory accounting began, `MemIntegrity::is_complete`) and
`MemSummary::recording_complete()` in the analysis — show "recording
incomplete, leaks are inaccurate" when it is `false` (live blocks of
threads that lost events are reported as "fate unknown", not as leaks).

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

After the phase 6 audit (internal-block table, frees recorded everywhere,
per-thread sampling seeded before the first allocation) — A/B against the
previous commit, interleaved runs on the same heavily loaded machine
(`base_system_pair` 67–75 ns there instead of 28 ns idle; medians of five
rounds). The bench now creates the block table before measuring, as a
program with the wrapper as its global allocator has it, so every free
pays the probe; `free_recorded_varied` frees different addresses (the
probe is not an L1 hit):

| Bench | Before | After | Δ (loaded) |
|---|---|---|---|
| `alloc_recorded` | 103–113 ns | 101–116 ns | ≈ 0 |
| `alloc_recorded_stack12` | 290–337 ns | 215–337 ns | ≈ 0 |
| `free_recorded` | 95–109 ns | 113–122 ns | +15–20 ns (≈ +6–8 ns at idle scale: the table probe) |
| `pair_recorded` | 138–148 ns | 155–170 ns | +15–20 ns |
| `realloc_recorded` | 173–188 ns | 185–213 ns | +10–20 ns |
| `free_recorded_varied` vs `base_system_free_varied` | — | 77–121 vs 27–44 ns | — |

Idle, before the table existed in the bench: `alloc_recorded` 44 ns
(base 28), `alloc_recorded_stack12` 148 ns, `free_recorded` 38 ns,
`capture12_fast` 68 ns, `capture12_rtl` 862 ns — the targets (≤ 50 ns
without a stack, ≤ 300 ns with 12 frames) hold with margin. Calibration of
the allocator-frame skip cannot succeed in the bench (the process global
allocator is `System`, not the wrapper): it is retried a few times, then
stacks keep the hook frames; the capture cost is the same.

## End-to-end cost with a live history

The figures above are **the hook only** — what the allocating thread pays
(25–35 ns per recorded pair, 115–140 ns more with a 12-frame stack). They
are not the cost of keeping a live history. Every event is also
transcoded by the collector (≈ 10–15 ns, a different thread, up to
80–95 M events/s per ring) and then *ingested* by the thread that owns the
history (`LiveCollector`, thread `prof-ingest`): matching a free to its
allocation in the live set, the address index, the series of the pools,
the per-zone totals, the event store (≈ 116 bytes of history per event).
That is the dominant cost and it grows with the live set.

Measured (release, i7-11700, `prof-core/tests/mem_ingest_perf.rs`, 4
producer threads, 7.8 M events with zones, ≈ 200 000 live blocks with
random lifetimes and address reuse, 512 call-stack ids; the machine was
shared, so the best of 9–15 runs is quoted):

| Stage | Cost per event | Throughput |
|---|---|---|
| hook (`alloc_recorded`, no stack / depth 12) | ≈ 15–18 / 115–140 ns | the allocating thread |
| collector transcode | ≈ 10–15 ns | other threads |
| **ingest into the live history** (`CollectorStats::ingest_ns`) | **≈ 410–430 ns** (median 430–480) | **≈ 2.1–2.4 M events/s on one core** |

On the real VectRE workload (every allocation, 16-frame stacks, hundreds
of thousands of live blocks, millions of distinct stacks) ingest was
≈ 2 µs per event: a program that allocates faster than ≈ 0.5–2 million
blocks per second cannot be ingested live with *every* allocation
recorded. The first stall shows up as `CollectorStats::backlog_thinned_events`
(memory records are thinned to keep the zones, see `prof-core` SPEC §4.3),
then `backlog_dropped_blocks`, and in the panel as the "history gap" /
"recording incomplete" warnings. Options, in order of effect:

* **byte sampling** (`Config::sample_bytes`, e.g. 64 KiB): only a fraction of
  the events recorded; live bytes agree with the exact accounting (77.2 vs
  75.3 MiB in the VectRE run) at about +16 % pool CPU instead of +500 %;
* a shorter stack depth (`callstack_depth`) — fewer distinct stacks;
* write to a file (`Profiler::record_to_file`) instead of keeping a live
  history: the sink only compresses (443 MB of lz4 for 28.7 M allocations,
  no losses), the ingest cost is paid when the file is loaded;
* the cap on memory events kept in the history (`Capture::set_mem_max_events`,
  default 6 000 000) bounds RAM (≈ 116 bytes per event) but not the CPU of
  ingesting them.

## Stack table size

The process stack table (`prof-stack`) holds 262 144 stacks by default and
its arena of addresses grows in 8 MiB segments up to 2^26 addresses
(512 MiB). Stacks that do not fit are recorded without a stack and
counted in `AllocStats::stacks_dropped`; the egui-prof memory view shows a
warning when it is non-zero. To change the limits, before the first
allocation with stacks (start of `main`):

```rust
prof_alloc::configure_stacks(prof_alloc::StackTableConfig {
    max_stacks: 1 << 20,        // at most 2^20 (the wire limit)
    max_frames: 1 << 27,        // addresses, grown on demand
}).expect("before the first stack");
```

## Example

```text
cargo run -p prof-alloc --release --example leak_and_churn
```

Records a frame loop with a steady leak, per-frame churn and a texture
pool, then prints the memory report (top zones, leaks with stacks as
`module+offset`, pools, churn) and the `alloc.*` insights.
