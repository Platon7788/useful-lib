# prof-core

Headless instrumentation profiler for Rust: zones (with text, value and
color), named and discontinuous frame sets, plots with units, monotonic
counters, leveled colored messages and annotations from any thread; one
binary stream format for the in-process panel, capture files and (Phase 4)
the shared-memory transport. No UI, no `unsafe`. The egui viewer lives in
`egui-custom-mods/egui-prof`; the roadmap and the normative format are in
`docs/SPEC.md`.

Requires **Rust 1.98+** (edition 2024).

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

**Cost** (`benches/scope.rs`, thresholds in its header). Disabled at run
time: one relaxed load and a branch — no clock read, arguments not
evaluated. Without the `enabled` feature the macros expand to an empty
guard. Enabled: a TSC read and two relaxed + one release store into the
thread's own ring; arguments are formatted straight into the ring.

**Threads and memory.** Every OS thread writes into its own SPSC ring
(`ring::ThreadRing`, `Box<[AtomicU64]>`, 256 KiB by default). The
collector reads the published part of *every* ring at any time: the tail of
an idle or exited thread is never lost. Rings come from a budget
(`memory_budget`, 64 MiB, shared with sink backlogs); under pressure a new
thread gets a smaller ring, but never less than `min_ring_bytes` (32 KiB)
— every thread stays visible. A full ring drops the newest events,
counts them (`RecorderStats::dropped_events`, `Capture::integrity`) and
marks the stream with a `Gap`; a dropped zone begin drops its end too, so
pairs never break. A forgotten (`mem::forget`) or out-of-order guard does
not corrupt nesting.

**Collector and sinks.** `ProfilerBuilder::background_collector()` starts
the `prof-collector` thread (1 ms, adaptive up to 10 ms when idle; no sleep
while the stream is dense). Without it, `Profiler::drain_now()` /
`Collector::update()` drain synchronously. Every drain is transcoded once
into wire blocks and handed to all sinks (`trait Sink`): `Collector` (live
`Capture`, bounded backlog, drop-oldest), `export::StreamRecorder` (file),
`ChannelSink` (tests). A sink added later first receives a prelude with all
definitions. `Profiler::record_to_file(path)` writes a `.prof` file;
`Profiler::shutdown()` flushes and closes all sinks (call it before exit —
a file without the footer still loads).

**Guards and async.** `Guard` is `!Send`, but that does not stop it from
living across `.await` on a single-threaded executor — the zone would then
cover the wait and unrelated tasks. Use `#[profile]` on the `async fn` or
the `tracing` adapter (feature `tracing`) — both record one zone per poll.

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
p50/p95/p99 (log histogram, ≤ 6.25 % error), per thread, per frame. The
whole-history call tree is maintained incrementally at ingest and
retention. Frame sets are continuous (`FrameMark`) or discontinuous
(`FrameStart`/`FrameEnd`); plots carry `PlotDef` (units, style, color);
annotations, app info and clock calibration pairs are kept too.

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
dump (golden tests in `tests/golden/`). `export::write_chrome_trace`
(feature `chrome`) writes Chrome Trace Event JSON.

## Features

| Feature    | Default | Meaning |
|------------|---------|---------|
| `enabled`  | yes     | Macros record. Off: macros are no-ops, types and analysis stay |
| `macros`   | yes     | `#[prof_core::profile]` (crate `prof-core-macros`) |
| `tsc`      | yes     | TSC clock via `quanta` when the TSC is invariant; otherwise `Instant` (recorded in the header) |
| `compress` | yes     | lz4 segments in files (`lz4_flex`, safe mode) |
| `chrome`   | yes     | `export::write_chrome_trace` |
| `tracing`  | no      | `tracing::ProfLayer`: spans → zones, fields → zone text, events → messages |

## Verification

```text
cargo test -p prof-core --all-features            # unit, integration, golden, proptest, kill -9
cargo test -p prof-core --no-default-features
RUSTFLAGS="--cfg loom" cargo test -p prof-core --test loom --release
cargo test -p prof-core --release --test stress -- --ignored --nocapture
cargo +nightly fuzz run decode_block    # also decode_stream, load_capture (prof-core/fuzz)
cargo bench -p prof-core
```

## Not here

Sampling, allocation tracking and lock hooks need `unsafe` or OS APIs; they
are planned as separate opt-in crates (`prof-alloc`, `prof-sys`) writing
into the same stream (reserved record kinds `0x80–0xBF`). A faster
recording front-end with `unsafe` TLS (`prof-fast`) can reuse `ring` and
`raw` and replace only the thread binding.
