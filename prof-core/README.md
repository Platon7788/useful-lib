# prof-core

Headless instrumentation profiler for Rust: zones (with text, value and
color), named and discontinuous frame sets, plots with units, monotonic
counters, leveled colored messages and annotations from any thread; one
binary stream format for the in-process panel, capture files and the
shared-memory transport (`prof-shm`). No UI, no `unsafe`. The egui viewer lives in
`egui-custom-mods/egui-prof`; the roadmap and the normative format are in
`docs/SPEC.md`.

Requires **Rust 1.100+** (edition 2024).

## Record

```rust
use prof_core::prelude::*;

let profiler = Profiler::builder()     // TSC clock by default (falls back to Instant)
    .memory_budget(64 << 20)           // rings + sink backlog
    .app_info("demo, level=forest")
    .enabled(true)
    .build();
let profiler = install(profiler).expect("once per process");
let mut collector = Collector::new(profiler.clone()); // a sink that owns the live Capture

fn step(rows: &[u32]) {
    let _fn = profile_function!();                     // named after the function
    for row in rows {
        let row_zone = profile_scope!("row", row);      // argument formatted only while recording
        row_zone.value(*row);                           // ZoneValue on this zone
        let _io = profile_scope!("read", category = "io", color = 0x4080FF);
        zone_text!("offset {}", row * 16);              // ZoneText on the innermost zone
    }
}

profile_frame!();                                       // main frame set "frame"
{
    let _load = frame_scope!("load");                   // discontinuous frame
    step(&[1, 2, 3]);
}
profile_plot!("heap", 4096.0, PlotDef::new(PlotFormat::Memory));
profile_counter!("bytes", 4096);
profile_message!(color = 0xFF8800, warn: "short read: {} bytes", 12);

collector.update();                                     // once per UI frame
# assert!(!prof_core::MACROS_ENABLED || collector.capture().zone_count() == 7);
# assert!(!prof_core::MACROS_ENABLED || collector.capture().frame_sets().len() == 2);
```

Bind every guard: `let _ = profile_scope!(..)` ends the zone at the
semicolon. `#[prof_core::profile]` (feature `macros`, default) wraps a whole
function; on an `async fn` it opens a zone per `poll`, so the future stays
`Send`. `scope!` / `frame_mark!` are short aliases.

`profile_scope!` takes the name, then the named options in any order —
`category = …`, `color = …`, `callstack` / `callstack = N` (each at most
once) — then an optional zone text: a format string with arguments or one
`Display` expression. `profile_function!` takes the same without the name;
`#[profile(…, arg = expr)]` adds the text on the attribute:

```rust
# use prof_core::{profile_function, profile_scope};
fn query(entry: u64) {
    let _q = profile_scope!("db::high", category = "db", "{:#x}", entry);
    let _s = profile_scope!("db::scan", color = 0x40A0FF, callstack, category = "db", entry);
    let _f = profile_function!(category = "db", "{:#x}", entry);
}
# query(1);
```

**Cost** (`benches/scope.rs`, thresholds in its header). Disabled at run
time: one relaxed load and a branch — no clock read, arguments not
evaluated. Without the `enabled` feature the macros expand to an empty
guard. Enabled: a TSC read and two relaxed + one release store into the
thread's own ring; arguments are formatted straight into the ring.

**Cost of creating a profiler.** `Profiler::new` / `builder().build()` do
not wait for the clock: the TSC is read raw from the start and its
ns-per-tick ratio is measured lazily against the OS clock — a (tick, OS ns)
pair when the first TSC profiler of the process is created and a second
one at least `CALIBRATION_WINDOW` (50 ms) later, when the ratio is first
needed. The first TSC profiler of a process costs 30–95 µs in release
(i7-11700, Windows 11; the previous `quanta` calibration blocked the
creating thread for 200 ms), later ones and `ClockSource::Instant` ≈ 6.5 µs.
Events recorded before the calibration completes are converted with the
final ratio: the stream header is issued once it is known. Only the header
readers — `stream_info`, `stream_info_arc`, `now_ns`, `sync` and drains
that deliver to sinks (or convert ns to ticks: `min_zone_ns`, auto-mute) —
complete it, waiting for the rest of the window if it has not passed yet; a
drain with no sinks (the background collector before any consumer attaches)
never waits, so the rings do not back up. `Profiler::is_clock_calibrated`
tells whether a header reader would wait.

**Threads and memory.** Every OS thread writes into its own SPSC ring
(`ring::ThreadRing`, one `Arc<[AtomicU64]>`, 256 KiB by default). The
collector reads the published part of *every* ring at any time: the tail of
an idle or exited thread is never lost. Rings come from a budget
(`memory_budget`, 64 MiB, shared with sink backlogs); under pressure a new
thread gets a smaller ring, but never less than `min_ring_bytes` (32 KiB)
— every thread stays visible. A full ring drops the newest events,
counts them (`RecorderStats::dropped_events`, `Capture::integrity`) and
marks the stream with a `Gap`; a dropped zone begin drops its end too, so
pairs never break. A forgotten (`mem::forget`) or out-of-order guard does
not corrupt nesting.

256 KiB is plenty for zones, messages and locks; memory accounting
(`prof-alloc`, 3–8 words per event, orders of magnitude more events with
call stacks) is not. A thread that writes memory events therefore gets a
bigger ring, `mem_ring_bytes` (4 MiB by default): its first memory event
moves it to a successor ring taken from the budget (half as big when the
budget is tight, never smaller than the current one), and a thread started
while accounting is on gets it right away. The stream does not break: the
collector finishes the old ring and continues in the new one with the same
transcoder (open zones stay open, allocations stay attributed to them).
The cost is one TLS read per memory event; zones are unchanged
(`RecorderStats::grown_rings`). Memory losses are reported apart from zone
losses before accounting started: `MemIntegrity::dropped_events` /
`lost_blocks` / `is_complete()`, `MemSummary::recording_complete()` —
"recording incomplete, leaks are inaccurate".

**Collector and sinks.** `ProfilerBuilder::background_collector()` starts
the `prof-collector` thread. While data flows its interval is adaptive: it
measures how fast the fullest ring fills and wakes before it is a quarter
full (never later than the 1 ms interval; a dense stream is drained back
to back), sleeping with a precise timer and correcting for the OS timer
overshoot. It returns ring space in 8 Ki-word chunks, so a big ring is not
held while it is being transcoded. After an empty and a control drain
and at least one interval of silence it **sleeps without a timer** —
recording on or off. The first record
written after that (zone, text, mark, plot, message, lock event, extension,
thread exit) wakes it: the writer already loads the recording flag after
every record, and that word also carries a "consumer sleeps" bit — the fast
path compares the whole word, only the first writer after the sleep takes
the cold path (Dekker-style handshake; the consumer side pays an asymmetric
heavy barrier, `ntdll!NtFlushProcessWriteBuffers` / `membarrier`, once per idle
period, so the hot path gets no `mfence`; model-checked with loom). Sinks
get `Sink::on_sleep` before the collector sleeps (a file flushes its
tail). Without it, `Profiler::drain_now()` / `Collector::update()` drain
synchronously; `Collector::set_on_data` then reports new data by event
(first write after `update` found the rings empty), so a UI repaints
without polling.

**Parallel drain.** Thread rings are independent (own reader, own
transcoder, own block numbering), so the collector splits a drain across
worker threads: `ProfilerBuilder::collector_threads(n)` (default
`default_collector_threads()` — half the logical cores, 1 to 8) runs the
collector plus `n − 1` `prof-collector-N` workers. A ring is never split:
each is transcoded whole by one thread (heaviest first) into its own
output, and the outputs are gathered in ring order, so the drain is byte
for byte what a single collector produces — per-thread block order and
numbering, the file format and the `prof-shm` protocol are unchanged.
Workers wait on a condition variable without a timeout and are woken only
by a drain that has enough pending words to share
(`RecorderStats::parallel_drains`); in idle they cost nothing. The
collector threads raise their priority one step (`prof_fast::sched`,
Windows): with more writers than cores, draining does not wait behind
them. Measured on an i7-11700 (8 cores / 16 threads, 256 KiB rings; SPEC
§14, the parallel drain section): the drain now sustains 290–360 M zone events/s
from 8–32 writing threads (was 10–60 M), and a paced load of 50–100 M
events/s (zones, or zones plus memory events) from 8 or 32 threads loses
nothing (was 20–80 % lost) — as long as `memory_budget` fits every
memory-accounting thread's ring (threads × `mem_ring_bytes`; with the
default 64 MiB, threads started after the budget ran out get the 32 KiB
minimum ring). One ring is drained by one thread, so a single writing
thread is bounded by one core's transcoding speed
(≈ 80–95 M events/s here); above that its ring overflows.

Every drain is transcoded once
into wire blocks and handed to all sinks (`trait Sink`): `Collector` (live
`Capture`, bounded backlog, drop-oldest), `export::StreamRecorder` (file),
`ChannelSink` (tests). A sink added later first receives a prelude with all
definitions. `Profiler::record_to_file(path)` writes a `.prof` file;
`Profiler::shutdown()` flushes and closes all sinks (call it before exit —
a file without the footer still loads).

**Live history off the UI thread, event-driven.** `Collector::update()`
ingests on the calling (UI) thread — ≈ 90 ns per zone, fine for ordinary
loads. `LiveCapture` (any `LiveSource`) / `LiveCollector` (this process'
profiler) ingest on their own `prof-ingest` thread and **publish
snapshots** (RCU): the thread owns the mutable history and publishes an
`Arc<Capture>` produced by `Capture::snapshot()` (closed event chunks are
shared) at most every 16 ms and at most every 8× the measured publication cost; the UI takes
the latest snapshot with `live.read()` — a pointer copy — so the UI never
waits for ingestion and ingestion never waits for the UI. Everything is
driven by events: the ingest thread sleeps until the source wakes it
(`LiveWaker`; the profiler's collector drain does), a delayed publish waits
for its deadline, `set_on_change` notifies the UI on each publish (the
panel requests a repaint — no timer, no frames while idle or paused;
`set_ignore_thread` keeps an app that profiles its own UI frame from
repainting itself forever); the background collector sleeps without a
timer whenever there is no data. Retention keeps 5 % headroom so a
history at its limit is not trimmed on every batch. Measured with 8 threads
recording flat out and a 1080p panel: UI wait median 0.4 µs, frame median
0.4 ms.

**Hide the history without losing it.** `LiveCollector::detach()` removes
the history's sink but keeps the history: the profiler stops writing into
it (an `on_demand` profiler with no other sink stops recording; other
sinks such as `prof-shm` keep receiving data), the ingest thread is never
woken, the backlog's memory returns to the budget. `attach()` (or
`set_attached(bool)`, `is_attached()`) reconnects: the new sink gets the
prelude with every definition, so callsites, threads and stacks that
appeared during the gap are known. The gap is marked on purpose, not as
loss: zones and lock holds open at `detach` are closed at the thread's
last known moment (like a pause), the jump in block numbers after
`attach` is not counted in `Integrity::lost_blocks`, memory accounting
restarts (blocks allocated before the gap become "fate unknown", not
leaks; their frees after it are not anomalies), and the interval carries a
non-user annotation with the text `LiveCollector::DETACHED_ANNOTATION`.

**Guards and async.** `Guard` is `!Send`, but that does not stop it from
living across `.await` on a single-threaded executor — the zone would then
cover the wait and unrelated tasks. Use `#[profile]` on the `async fn` or
the `tracing` adapter (feature `tracing`) — both record one zone per poll.

**Fast front-end (feature `fast`).** Flip one feature and the installed
profiler records through the `prof-fast` lane: no `RefCell`, no binding
lookup, no bounds checks, `rdtsc` directly. Rings, the collector, the stream
format and analysis are unchanged; this crate stays
`forbid(unsafe_code)` — the audited `unsafe` lives in `prof-fast` (miri,
loom). `ProfilerBuilder::fast_path(false)` opts out at run time,
`Profiler::uses_fast_path()` tells which path records. Numbers: SPEC §14
«Фаза 1b — итог».

**Recording volume (SPEC §4.6).** Every callsite has a state — on, off or
sampled 1-in-N — checked with one more relaxed load after the callsite id
(process-wide, like the callsite interner):

```rust
use prof_core::{AutoMute, CallsiteState, Profiler, set_callsite_state_by_name};

let profiler = Profiler::builder()
    .min_zone_ns(200)            // leaf zones < 200 ns → FilteredZones aggregate, not the stream
    .auto_mute(AutoMute::default()) // > 1 M calls/s and cheap → sampled, reported in the stream
    .on_demand(true)             // record only while a sink (viewer, file, Collector) is attached
    .build();
set_callsite_state_by_name("alloc*", CallsiteState::Off);        // now and future callsites
set_callsite_state_by_name("parse::token", CallsiteState::Sampled(64));
# prof_core::clear_callsite_rules();
# drop(profiler);
```

`min_zone_ns` works in the collector while transcoding: the hot path costs
the same, the stream, file and `Capture` shrink, and the dropped leaves are
counted per callsite (`FilteredZones`: count, total, max). Auto-mute counts
zones per callsite in the collector too. State changes, filter settings
and filtered aggregates are service records in the stream
(`control::ControlRecord`, kinds `0x67`–`0x69`), and a late sink gets the
current states in its prelude — captures are self-describing. `Capture`
reads them back: `callsite_state` / `callsite_control` (who restricted the
callsite, since when, rate and mean for auto-mute), `restricted_callsites`,
the `state_changes` journal, `filtered_zones*` and `recording_settings`;
`export::save_capture` writes them again, and the `data.restricted`
insight tells that those callsites' counts are partial on purpose.

## Locks

`prof_core::sync::{Mutex, RwLock, Condvar}` are drop-in `std::sync` wrappers
with the same traits — `Debug` (`Mutex { data: .., poisoned: .., .. }` via
`try_lock` on the inner `std` lock: no waiting, no profiler events),
`Default`, `From<T>`, `Send`/`Sync`, `UnwindSafe`/`RefUnwindSafe`; guards
are `Debug` and `Display` — so `#[derive(Debug, Default)]` on a struct of
locks works as with `std`
(`new` / `named` are `const fn`, fine in a `static`): the name is the creation
call site (`Mutex::named("assets", v)` adds a name), instances are numbered.
Uncontended acquisitions record only obtain/release (`try_lock` first);
contention records the wait and the acquiring call site (`#[track_caller]`).
A recorded acquisition always records its release, even across a pause;
`Condvar::wait*` records release/re-acquire, not contention.
`Capture::locks()` gives holds and waits per instance sorted by start
(`wait_range` / `holds_in` for a time window, ongoing waits — e.g. a
deadlock — as `ongoing_waits`, the holder a wait was blocked
by, the last reader for a writer), `analysis::lock_report` the summary,
insights `lock.hotspot` (share of the waiting thread's lifetime) /
`lock.long_hold` (budgets `[lock."name"] wait_total_pct / max_hold_us`).

## Call stacks

With the feature `callstack` (off by default) zones, messages and lock
waits can carry call stacks — only where asked, so everything else keeps
its cost:

```rust
# use prof_core::{profile_scope, CallstackConfig, Level, Profiler};
fn load() {
    let _z = profile_scope!("load", callstack);        // profiler depth (12)
    let _p = profile_scope!("parse", callstack = 24);  // own depth
}
fn upload() {
    let _z = prof_core::profile_function!(callstack);  // or #[prof_core::profile(callstack)]
}

let profiler = Profiler::builder()
    .callstacks(CallstackConfig {
        messages: Some(Level::Warn),                    // warn/error messages with stacks
        lock_waits: true,                               // `sync` waits with the waiting site's stack
        ..CallstackConfig::DEFAULT
    })
    .build();
// At run time: any callsite by id or by name mask (in process); an external
// viewer sets a callsite's stack over prof-shm (`Control::CallsiteStack`,
// CONTROL kind 4: callsite id + depth).
prof_core::set_callsite_stack_by_name("render::*", prof_core::CallsiteStack::Depth(16));
# load(); upload(); drop(profiler);
```

The request lives in the same per-callsite word as its on/off/sampled
state, so a zone without a stack still costs one load and a compare; a
callsite with a stack takes a cold branch that captures the stack (the
`prof-stack` crate: cached x86-64 unwinder, ≈ 6 ns per frame) and dedups it
in the process-wide stack table shared with `prof-alloc`. The first frame
is the function containing the macro (attribute, `profile_message!`,
`lock()`), in debug and in release builds. Reading:
`Capture::zone_callstack(zone_ref)`, `Lane::zone_callstack(&zone)`,
`MessageEvent::callstack`, `LockWaitSpan::callstack`, frames by
`Capture::callstack(id)`, module and offset by `Capture::module_of`;
`analysis::{zone_stacks, message_stacks, lock_wait_stacks}` group events by
stack ("hot stacks": count, total and max time, threads). Stacks go into
the stream as `ZoneBeginEx` flag 3, `Message` and `LockWait` fields plus
`DefCallstack` / `DefModule` definitions — no format version change (old
readers skip the fields), through files and `prof-shm` alike.
`callstack::capture(depth)` captures the caller's stack for custom
records. Without the feature, or on targets without stack capture
(anything but Windows x86-64 / AArch64), nothing is captured and a stack
request is not even stored.

## Memory

Memory accounting (phase 6) is recorded by the opt-in crate
[`prof-alloc`](../prof-alloc) (a `#[global_allocator]` wrapper with call
stacks) or by hand — `prof_core::mem` has everything that needs no
`unsafe`: named pools (`pool!("textures")`, `Pool::scope` for heap
allocations of the thread, `record_alloc` / `record_free` /
`record_realloc` for your own allocators and arenas), byte sampling
(`mem::set_sample_bytes`, unbiased weights), `mem::quiet()` for code whose
allocations are not the program's (a viewer panel's frame, say),
`mem::spawn_internal` / `mem::quiet_thread()` for helper threads (a TLS
flag — the allocator hook never asks `std::thread::current`), and
`Profiler::record_mem_*` for direct records. Allocations in quiet code are
kept in a lock-free table of internal blocks; frees are recorded
everywhere except for those blocks, so nothing freed by the profiler or
inside quiet code turns into a false leak or an unknown free
(`mem::alloc_hook` / `free_hook` / `realloc_hook` — the hook API used by
`prof-alloc`). The profiler's own call-site table is quiet too. Records `MemAlloc` / `MemFree` / `MemRealloc` /
`MemSampleMark`, `DefModule` / `DefCallstack` — format minor 2 (SPEC §3.4).

```rust
use prof_core::analysis::{MemoryQuery, memory_report};
use prof_core::format::AllocRecord;
use prof_core::{Capture, Location, LocationSlot, Profiler, TimeRange};

let p = Profiler::manual();
p.set_enabled(true);
let load = LocationSlot::new();
{
    let _z = p.zone(&load, Location::new("load", file!(), line!(), "doc"));
    p.advance(10);
    let block = |ptr, size| AllocRecord { ptr, size, align: 8, ..AllocRecord::default() };
    assert!(p.record_mem_alloc(&block(0x1000, 100)));   // freed below
    assert!(p.record_mem_alloc(&block(0x2000, 64)));    // never freed
    p.advance(10);
    assert!(p.record_mem_free(0x1000, 0));
}
let mut capture = Capture::new();
capture.ingest(&p.sync());

let m = capture.mem();                                  // O(1) snapshot like the rest
assert_eq!((m.live_count(), m.live_bytes()), (1, 64));
assert_eq!(m.total().peak().map(|(bytes, _)| bytes), Some(164)); // (bytes, when)
let report = memory_report(&capture, &MemoryQuery::new(TimeRange::all()));
assert_eq!(report.leaks[0].bytes, 64);                  // live at the end, grouped
assert_eq!(report.callsites[0].net(), 64);              // delta by zone
```

`Capture::mem()` keeps the live set (`ptr → allocation`, versions of a
reused address are ordered by time), every event attributed to the
innermost open zone of its thread (a free keeps the allocation's zone
too), usage series per pool and in total with a min/max pyramid
(`envelope` / `envelope_into` — one bucket per pixel, no allocation per
frame — for plots, `peak`, `value_at`), per-callsite alloc/free
counts and bytes, a size histogram, modules and stacks. A pause of
accounting (profiler disabled, sampling changed) is a `MemSampleMark`:
blocks live before it get an "unknown fate" and are neither leaks nor
live memory. Frees that arrive before their allocation (another thread
drained earlier) wait in the batch until the ingest frontier; lost frees
are counted (`MemTrack::integrity`). `analysis::memory_report` gives the
summary, top callsites (`MemOrder`), pools, leaks grouped by stack (or
zone; `MemoryQuery::by_callsite` groups by the allocating zone even with
stacks; `leak_*_total` are the full totals before the group limit),
per-stack rows (`MemoryReport::stacks`), churn per frame, growth without
return (judged only on frames after the last accounting restart), and
`analysis::callstack_text` prints a stack as `module+offset`. A live
viewer keeps `analysis::MemoryReportCache`: the same report computed
from the already counted prefix plus the new events (events cut by
retention are subtracted per 64 K block, frames are appended) — 0.1 ms
per refresh instead of ≈ 50 ms for 2 M events; equal to the full report
(property test). `StackTree::build` turns the per-stack rows into a
top-down or bottom-up allocation stack tree in `O(stacks × depth)`
(frames are labelled `module+offset` via `write_frame_label` and a
`FrameNames` resolver — plug symbols in later), `alloc_list` lists
individual allocations of a window as event indices with free time and
"unknown fate" (live only, pool, thread, minimum size). Insights
`alloc.churn` / `alloc.leak` use budgets `[alloc] per_frame_max,
bytes_per_frame_max, leak_frames, leak_min_bytes,
live_at_exit_max_bytes`. Ingest: ≈ 0.4 s for 1.74 M events (262 k live),
≈ 105 B per event (`benches/memory.rs`).

## Read

```rust
use prof_core::{CallTree, Capture, Location, LocationSlot, Profiler, TimeRange};

let profiler = Profiler::manual();                     // test clock
profiler.set_enabled(true);
let slot = LocationSlot::new();
{
    let _z = profiler.zone(&slot, Location::new("work", file!(), line!(), "doc"));
    profiler.advance(1_000);
}
let mut capture = Capture::new();
capture.ingest(&profiler.sync());

let window = TimeRange::new(0, 2_000);
let stats = capture.stats(window);                     // O(zones in window)
assert_eq!(stats[0].total_ns, 1_000);
let all = capture.history_stats(Default::default());   // incremental, O(callsites)
assert_eq!(all[0].count, 1);
let one = capture.stats_for(slot.get().unwrap(), window);
assert_eq!(one.map(|s| s.count), Some(1));
let mut tree = CallTree::new();
capture.history_tree_into(&mut tree);                  // whole history, O(nodes)
assert_eq!(tree.nodes().len(), 1);
```

`Capture` stores zones per thread lane and per depth, sorted by time:
window queries are binary searches, `Lane::duration_sum` gives the exact
sum of any run of zones in O(64) (chunked prefix sums), `retain_since` /
`enforce(Retention)` drop old zones with `drain`, and a long outer zone
crossing the cut keeps its self time while its old children are freed.
Statistics: count, total (recursion counted once), self, min, max,
p50/p90/p95/p99 (log histogram, 16 buckets per octave, ≤ 3.125 % error;
`Capture::history_histogram` gives any quantile), exact stddev, per thread,
per frame. The
whole-history call tree is maintained incrementally at ingest and
retention. Frame sets are continuous (`FrameMark`) or discontinuous
(`FrameStart`/`FrameEnd`); plots carry `PlotDef` (units, style, color).
Plot and counter series keep a min/max pyramid (fan-out 16):
`Series::envelope_into(range, buckets, &mut out)` gives one bucket per
pixel on a **fixed time grid** (`envelope_bucket_ns`: a power-of-two width,
buckets at multiples of it) with first/last point, min, max and count, so a
one-sample spike stays visible at any pan or zoom and the line does not
flicker while the window scrolls; `O(buckets × log n)`, no allocation per
frame. `Series::value_range` is exact after retention (an outlier that left
the history no longer stretches the scale), `value_range_in` gives a
window's range. `MemSeries::envelope_aligned_into` is the same grid for
memory usage series. Annotations, app info and clock calibration pairs are kept too.

## Analyze

`analysis` and `insights` (SPEC §5–§6) are plain functions over a
`Capture` — the viewer runs them on a background thread, the `prof` CLI
(`prof-cli`) and CI call them directly.

```rust
use prof_core::analysis::synth::{SynthConfig, synth_capture};
use prof_core::analysis::{
    CompareOptions, FindQuery, FrameOptions, ZoneMatcher, analyze_frames, compare, find_zones,
};
use prof_core::insights::{self, Budgets, FrameBudget};

// Deterministic synthetic game loop: 600 frames, a hitch every 97th frame.
let capture = synth_capture(&SynthConfig::default());
let frames = capture.main_frames().unwrap();
let fa = analyze_frames(&capture, frames, &FrameOptions { budget_ns: Some(20_000_000), ..Default::default() });
assert_eq!(fa.hitches.len(), 6);                        // > budget or > 2 × rolling median
let culprit = fa.hitches[0].culprits[0].location;       // self time above its median
assert_eq!(capture.location(culprit).unwrap().name, "narrowphase");

let draws = find_zones(&capture, &FindQuery::new(ZoneMatcher::Name("draw".into())));
assert_eq!(draws.hits.len(), 600 * 20);                 // exact p50/p99, groups, navigation

let slower = synth_capture(&SynthConfig { seed: 7, slow: vec![("draw".into(), 1.5)], ..Default::default() });
let diff = compare(&capture, &slower, &CompareOptions::default());
assert!(diff.regressions().any(|r| r.key.name == "draw")); // bootstrap noise, 3σ, 10 %

let mut budgets = Budgets::default();
budgets.frame.insert("main".into(), FrameBudget { max_ms: Some(20.0), ..Default::default() });
let report = insights::run(&slower, &budgets, Some(&capture));
assert!(report.has_errors());                            // frame.budget, zone.regression
```

| Module | What |
|---|---|
| `analysis::analyze_frames` | frame distribution (exact median/p90/p95/p99, jitter), hitches (budget or `k ×` rolling median, `k = 2`, 120 frames), worst frames, per-hitch culprits |
| `analysis::FrameTable`, `per_frame_stats` | sparse callsite × frame table: calls, self and inclusive time per frame |
| `analysis::thread_usage`, `thread_stats` | busy/idle per thread (prefix sums, `O(log n)`), stats per thread |
| `analysis::find_zones` | all instances of a callsite / name / substring: exact summary, log and linear histograms, groups by thread/parent/text, next/prev, longest |
| `analysis::overhead`, `data_loss` | instrumentation cost from the calibrated pair cost (`StreamInfo::zone_pair_ns`), flagged callsites; drops, `Gap` records (`Capture::gaps`), lost blocks |
| `analysis::compare` | two captures matched by `(name, file, function)`: Δ time per frame or per call, bootstrap / Welch noise, symmetric significance |
| `analysis::memory_report`, `MemoryReportCache` | memory in a window: totals, peak, per-callsite alloc/free/net, per-stack rows, pools, leaks grouped by stack (with full totals), churn per frame, size histogram, growth without return; incremental recompute for live captures; `callstack_text` |
| `analysis::StackTree`, `alloc_list` | allocation stack tree (top-down / bottom-up, all or live, `FrameNames` resolver for labels); individual allocations of a window (event indices, free time, fate) |
| `analysis::synth` | deterministic synthetic captures written through the real wire format (tests, benches) |
| `insights::run`, `Rule`, `Budgets` | rules `frame.hitch`, `frame.budget`, `zone.budget`, `zone.regression`, `overhead.*`, `data.loss`, `data.restricted`, `thread.idle_main`, `zone.noisy`, `lock.hotspot`, `lock.long_hold`, `alloc.churn`, `alloc.leak`; reserved `thread.starved`; `Report` with evidence links (time range, callsite, thread, frame, lock, call stack) |

## Stream format and files

`format` is the normative wire format of `docs/SPEC.md` §3: `PROFSTRM`
header (TLV: process, clock calibration, overhead), then typed frames
(`BLOCK`, `LZ4` segment, `INDEX`) of self-contained blocks (≤ 60 KiB,
zigzag-delta timestamps, `kind + len` records; unknown kinds and trailing
payload bytes are skipped). A `.prof` file is the same stream with blocks
in ~256 KiB lz4 segments (default), an index (blocks, frame events, user
annotations) and a CRC-protected footer; a file cut by a crash
(`kill -9`) loads up to the last whole frame and `export::file_index`
rebuilds the index by scanning. `format::dump` prints a stable textual
dump (golden tests in `tests/golden/`). The current version is 1.2
(minor 2 — memory records; extension records never move the `dt`
chain, so older readers skip them without shifting times).
`export::write_chrome_trace`
(feature `chrome`) writes Chrome Trace Event JSON.

## Features

| Feature    | Default | Meaning |
|------------|---------|---------|
| `enabled`  | yes     | Macros record. Off: macros are no-ops, types and analysis stay |
| `macros`   | yes     | `#[prof_core::profile]` (crate `prof-core-macros`) |
| `tsc`      | yes     | TSC clock (raw `rdtsc`, calibrated in the background — creating a profiler does not wait) when the TSC is invariant; otherwise `Instant` (recorded in the header) |
| `compress` | yes     | lz4 segments in files (`lz4_flex`, safe mode) |
| `chrome`   | yes     | `export::write_chrome_trace` |
| `tracing`  | no      | `tracing::ProfLayer`: spans → zones, fields → zone text, events → messages |
| `serde`    | no      | `Deserialize` for `insights::Budgets` (TOML in `prof-cli`), `Serialize` for `insights::Report` |
| `fast`     | no      | The installed profiler records through `prof-fast` (thread-local lane without `RefCell`, unchecked ring stores, raw `rdtsc`; all `unsafe` lives there). Same macros, API and stream |
| `callstack` | no     | Call stacks of zones (per callsite), messages (from a level) and lock waits (see *Call stacks*); capture in `prof-stack` (all `unsafe` lives there), stack table shared with `prof-alloc` |

## Verification

```text
cargo test -p prof-core --all-features            # unit, integration, golden, proptest, kill -9
cargo test -p prof-core --no-default-features
RUSTFLAGS="--cfg loom" cargo test -p prof-core --test loom --release
cargo test -p prof-core --release --test stress -- --ignored --nocapture
cargo test -p prof-core --release --test parallel_drain -- --ignored --nocapture  # no loss at 50 M events/s
cargo +nightly fuzz run decode_block    # also decode_stream, load_capture (prof-core/fuzz)
cargo bench -p prof-core                           # recording (scope) + analysis on 1M/10M zones
cargo bench -p prof-core --bench drain             # drain throughput and losses, 1/8/32 writers
cargo test -p prof-cli                              # the `prof` CLI: golden outputs, exit codes
```

## Not here

The global allocator hook and stack capture need `unsafe` and OS APIs:
they are the opt-in crates `prof-alloc` (records `0x80–0x83` here, in
`prof_core::mem`) and `prof-stack` (feature `callstack`; also used by
`prof-alloc`). CPU sampling and context switches (ETW) are planned as
`prof-sys` (kinds `0xA0–0xBF`). Locks are here (`prof_core::sync`); the
`unsafe` TLS front-end is `prof-fast` (feature `fast`).

## Capture safety policies

`export::load_capture_with(bytes, LoadLimits::default(), keep_going)` is
an opt-in bounded loader (256 MiB input, 512 MiB estimated model). The
callback returns `false` to cancel before decoding or between blocks.
Cancelled/over-budget captures are not returned. The existing
`load_capture` retains its unrestricted compatibility behavior.

The model estimate is `Capture::memory().total()`, **not process RSS**.
It excludes metadata strings, allocator overhead, input bytes, other
captures and retained snapshots. One header, block or finalization can
overshoot before the next check; cancellation cannot interrupt a single
block or finalization. Callers choose larger limits explicitly.

`export::write_atomic` writes a uniquely owned temporary file in the
same directory, syncs it, then renames it over the destination. A failed
body preserves the previous file. Concurrent successful saves are
last-successful-rename-wins; this is not a path lock or a power-loss
transaction for the parent directory.

Detached `ZoneToken` is now a non-`Send`, non-`Copy` RAII owner. Drop or
`finish()` closes through its original profiler, including when passed to
another profiler's compatibility `end_detached` method. Ordinary guards
retain their existing fast path.

`ProfLayer` keeps current field values (up to 32 fields, bounded UTF-8
values), not a record-update history. Multiple layers isolate span and
thread-local state. `Lane::messages_revision()` identifies mutation of
one lane lineage; clones preserve the unchanged revision.

`Integrity::transport_dropped_blocks` counts explicit inbox overload;
`lost_blocks` counts sequence gaps that can refer to the same blocks. Do
not sum them. Both overload-only and malformed-only batches publish
integrity updates and wake the UI.

Live retention limits are **not a global memory cap**: event retention
leaves live allocations, metadata definitions, frame/plot series and
external snapshots to their individual policies. See
[resource policy follow-up](docs/RESOURCE-POLICY.md).

Native `.prof` save/reload preserves aggregate integrity in the additive
untimed `CaptureIntegrity` record (0x6A, format minor 2). It is emitted
after events and merged fieldwise by maximum, avoiding double counting
metrics reconstructed from those events. Older readers skip this record
without shifting timestamps but cannot display its saved loss totals.

Recording setters are persistent application commands. Call-site state
and stack settings are shared by every profiler in the process; transport
session lifetime does not reset them. Scoped remote rollback is not
provided by these setters. [Future lease requirements](docs/SCOPED-CONTROL.md)
cover atomic ownership, local writes and overlapping sessions.


### Message ownership and text availability

`Capture::message_snapshot_while` creates a cancellable message-only COW snapshot.
`MessageSnapshot` retains message events, thread names/revisions and a dedicated message
text arena; it holds no `Capture`, `Lane`, zone, frame, plot or memory-event owner.
The consumer must opt into this API: a full `Capture::clone` still retains all history.
Old message snapshots can retain dead **message** pages until they are released.
Copying the two open text tails can cost up to two small pages per modified lane;
this is an ownership improvement, not a measured throughput claim or RSS cap.

`Lane::arg_status` returns `None` for an absent zone argument, `Available` for a
complete argument (including an empty string), `Unavailable` after a storage refusal,
and `Incomplete` when an append failed but the previous argument survived.
`Lane` and `MessageLane::message_text_status` distinguish a known empty message
from unavailable text. Text getters require events originating from that lane or
its consistent snapshot: physical spans are not cross-lane identifiers.

`text_storage_losses` is a distinct integrity counter; it is not malformed wire data
or producer event loss. Namespace/length refusal keeps event timestamps, levels,
colors and stack IDs. Fallible text storage handles address/length exhaustion,
**not allocator OOM**. Compaction prepares both replacements before committing;
a refusal preserves both arenas and events without inventing a data-loss count.
The private page count limit is a `u32` span-address namespace, not a byte budget:
long texts occupy their own variable-size page. No total memory cap is promised.

Native files append optional text-status fields to `MESSAGE` and `ZONE_BEGIN_EX`,
and a seventh optional counter to `CaptureIntegrity`. Existing SDK writer methods
retain their available-text wire output. Older readers skip the tails but cannot
show these statuses/counter. Public `Record` constructors/patterns must accommodate
`text_status`; use `..` when the value is irrelevant. Invalid status tails reject the
event; the decoder consumes its time delta so a caller continuing to the next framed
record preserves the temporal chain. The capture importer stops the malformed block.
Legacy malformed callstack tails keep their established stack-less-zone fallback;
ambiguous remaining bytes are not reinterpreted as a status.

`locations_revision` is exact across definition appends and placeholder replacement.
`can_extend_locations_from` keeps append-only cache updates incremental; `clear`
preserves definitions and their key. Independent mutable clone branches still need
separate source identities. `LocationSnapshot` clones only the definitions Arc; a
subsequent definition update can copy all owned strings while that snapshot survives.
Event-driven exact metadata publication is provided by `LiveCapture`/`with_live`;
the legacy collector's pre-ingest callback does not inspect arbitrary remote
same-length definition changes. Keep its configured polling policy where required.

`MessageRef` identifies one message by lane epoch and monotonic ordinal, so two
messages with identical timestamps remain distinct. Use `message_ref(index)` and
`Capture::find_message_ref`; retention expires removed references, while text
compaction preserves retained ones. Clear/recreation and ordinal overflow invalidate
old references. References across mutable clone branches require a source identity.

For local profiling, first-registration thread provenance is captured once and
carried only in paired in-process snapshots. It preserves quiet ignored-UI updates
even when definitions arrive before their zones. Unknown remote/file provenance is
never guessed: unrelated metadata updates still wake the viewer. Integrity/control/
name revision comparisons are constant time; the rare appended-definition proof
scans new definitions and current ignored records. Concurrent foreign metadata
changes can legitimately notify a collector that ignores its own UI thread.


### Publication and ordinary clone domains

`Capture::clone()` shares closed event chunks, but a capture produced by direct
`ingest` or file decoding can still own its lanes and per-callsite accumulators.
Cloning that unshared capture copies those owned structures, including accumulator
histograms and depth lists; repeated clones repeat that work. Closed zones alone
do not make a high-cardinality capture cheap to clone.

Call `let published = capture.snapshot();` on the owning worker before presenting
heavy immutable history to UI/background analyses. This converts owned cells to
shared storage before publication. `LiveCapture` already does this on its ingest
worker. A synchronous `Collector` and a caller-provided immutable `&Capture` do
not automatically perform that conversion. Wrapping a raw capture in `Arc` does
not change its internal ownership. Snapshot creation and subsequent clones still
visit lanes/callsites and copy some maps and small tails; no constant-time or
frame-latency guarantee is implied. Retained snapshots also affect the first
subsequent writer mutation through COW.
