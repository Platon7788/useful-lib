# prof-cli

`prof` — command-line analysis of [`prof-core`](../prof-core) captures
(`.prof` files): summary, statistics, hitches with culprits, find-zone,
capture comparison, budget checks for CI and Chrome Trace export. It runs
exactly the analysis and insight rules the egui viewer shows
(`prof_core::analysis`, `prof_core::insights`), so a CI failure and the
Insights panel always agree. No UI, no `unsafe`.

Requires **Rust 1.100+** (edition 2024).

```text
cargo install --path prof-cli        # or: cargo run -p prof-cli -- <command>
```

## Commands

| Command | What it prints |
|---|---|
| `prof info <file>` | header (app, system, clock), zone pair cost and instrumentation overhead, zones/threads/callsites, integrity (drops, gaps, lost blocks), recording restrictions (`min_zone_ns`, on-demand, auto-mute, callsites off/sampled, filtered zones — only when present), frame sets, per-thread utilization; `prof_core::sync` locks — only when the capture has them: instances and names, acquisitions (shared), contention, total/max wait and hold, holds with a lost end, top 5 locks by wait; memory (`prof-alloc` / `prof_core::mem`) — only when the capture has memory records: allocations, frees, net, live at the end, peak, pools, leak groups in one line, then tables: memory by zone (allocs, bytes, frees, net, live, max per frame), live at end grouped by stack (`module+offset` frames) or zone, pools (live, peak, allocs, frees); sampled captures say so |
| `prof stats <file> [--top N] [--thread] [--sort self\|total\|count\|mean\|p95\|max] [--range A..B] [--frame SET]` | per-callsite table: count, total, self, self %, mean, p50/p95/p99, max, calls per frame; `--thread` — one table per thread; `--range` — window in ms from the capture start; when the capture has locks — the same lock summary and the top `N` locks by wait for the window; when it has memory records — the memory line and tables for the window (top `N` zones) |
| `prof hitches <file> [--frame SET] [--budget-ms X] [--k 2] [--window 120] [--top N] [--culprits N]` | frame distribution (mean, median, p95/p99, max, jitter), hitches (frame > budget **or** > k × rolling median) with culprits: callsites whose self time exceeds their median over normal frames |
| `prof find <file> <name> [--contains] [--thread ID] [--group thread\|parent\|text\|callsite] [--top N]` | all instances of a zone: exact summary, log histogram, groups, longest instances (thread, depth, start) |
| `prof diff <base> <new> [--top N] [--all] [--rel 0.10] [--min-abs-us 1] [--sigma 3] [--metric auto\|frame\|call] [--fail-on-regression]` | frame distribution before/after, significant regressions and improvements per callsite (Δ, relative Δ, z-score) |
| `prof check <file> [--budgets budgets.toml] [--baseline base.prof] [--format text\|md\|json\|junit]` | all insight rules; **exit code 1** if any `Error` |
| `prof export-chrome <file> <out.json>` (= `prof export <file> --chrome <out.json>`) | Chrome Trace Event JSON (Perfetto, `chrome://tracing`): zones, messages, frames, plots |

Every command except `export` accepts `--json` (`check`: `--format json`)
for machine-readable output. `info --json` and `stats --json` add a `locks`
object (totals and `top` with per-lock acquisition sites, waiters and
blockers) only when the capture has locks, and a `memory` object
(totals, `peak` / `peak_all`, `uncertain`, sampling, integrity counters,
`top_callsites`, `pools`, `leaks` with stack ids and `where` text, `churn`,
`growth`, `sizes`) only when it has memory records. Tables use ASCII units (`ns`,
`us`, `ms`, `s`).

**Exit codes:** `0` — success; `1` — `check` found an `Error` (or
`diff --fail-on-regression` found a significant regression); `2` — the
capture, baseline or budgets could not be read or parsed, or bad arguments.
A capture cut by a crash (no footer, torn tail) is still read up to the last
whole frame.

## Symbols (`--symbols`)

`prof info` and `prof stats` accept `--symbols` and
`--symbol-path PATHS` (a directory or a `;`-list in `_NT_SYMBOL_PATH`
syntax, repeatable; implies `--symbols`). Memory stacks are then shown as
`function (file:line)` (the physical function; frames without symbols
stay `module+0xoffset`) and a `symbols` line names every module of the
stacks and where its symbols came from, or why there are none:

```text
symbols    2 module(s): 2 with symbols, 0 without; app.exe (pdb), ntdll.dll (exports) — PDB not found
  96.0 KiB      12  cli.leak  heap  alloc::boxed::box_new_uninit (boxed.rs:248) ← app::leak (leak.rs:28) ← app::main (main.rs:45) ← … +10
```

Symbols are local only ([`prof-symbols`](../prof-symbols)): the PDB at the
module's CodeView path and next to the module, `--symbol-path`
directories (flat or symbol-store layout `name.pdb/GUIDAGE/name.pdb`), the
local directories of `_NT_SYMBOL_PATH` — no network, and network or device
paths *recorded in the capture* (`\\host\share\app.exe`, a UNC PDB path
in CodeView) are not opened at all. A PDB whose GUID/age does not match
the module — or the build recorded in the capture — is not used; with a
recorded build identity the PDB is found in `--symbol-path` even when the
binary itself is missing. The text `symbols` line names modules by file
name only; `--json` adds `symbols` (modules with their full recorded
`path`, state, source, error) and, per leak group, `symbolized` frames
(function, file, line, inline frames, precision) next to the raw
`frames`.

Profiler frames — the global allocator (`<prof_alloc::ProfAlloc as
GlobalAlloc>::alloc`, `__rust_alloc`) and stack capture code inlined into
the user function — are hidden from symbolized stacks (text `where`/stack
column and `symbolized`); `--all-frames` shows them. Raw `frames`
addresses are always complete.

A corrupt or truncated PDB does not crash `prof`: parser panics are
caught by `prof-symbols` and the module is reported as `unreadable file`.
This relies on `panic = "unwind"` (the workspace release profile);
building `prof` with `panic = "abort"` is a compile error.

## Examples

```text
$ prof hitches run.prof --budget-ms 20 --top 1
frame set 'frame' (continuous): 600 frames, mean 17.0 ms (58.9 fps), median 16.7 ms, p95 16.7 ms, p99 16.7 ms, max 48.4 ms, jitter 4.39 ms
hitch: > budget 20.0 ms or > 2.0x rolling median of 120 previous frames
6 hitch(es) (1.0 %), 6 frame(s) over budget

frame #193 at 3.247 s: 48.4 ms (2.90x median 16.7 ms), over budget
  culprit        excess     self  typical    total  typical  calls  typical
  narrowphase  +39.1 ms  40.7 ms  1.60 ms  40.7 ms  1.60 ms      4        4

$ prof diff base.prof new.prof
base base.prof -> new new.prof; metric: time per frame; significant = |delta| > 3.0 sigma, > 1.00 us and > 10 %
frames 'frame': mean 17.0 ms -> 17.0 ms (+10.7 us), p95 16.7 ms -> 16.7 ms, p99 16.7 ms -> 16.7 ms, hitches 6 -> 6

regressions (2)
  name       base      new     delta      rel       z  calls  verdict
  render  4.85 ms  6.35 ms  +1.50 ms  +31.0 %   561.7     +0  REGRESSION
  draw    3.00 ms  4.50 ms  +1.50 ms  +50.1 %  1058.3     +0  REGRESSION

$ prof check new.prof --budgets budgets.toml --baseline base.prof --format md > report.md
$ echo $?
1
```

More outputs: `tests/snapshots/*.txt` (golden files of the integration
tests, generated from deterministic synthetic captures).

## Budgets (`--budgets`)

TOML, schema `prof_core::insights::Budgets`. Unknown keys are an error
(a typo must not silently disable a check). All sections are optional.

```toml
[frame.main]              # "main" = the main frame set; otherwise the set name
budget_ms = 16.6          # longer frame = hitch (and counted as over budget)
mean_ms = 12              # frame distribution limits
p95_ms = 18
p99_ms = 20
max_ms = 100
hitch_k = 2.0             # hitch = frame > k × rolling median
max_hitches = 5           # more hitches = Error
max_hitch_pct = 1.0       # or a larger share of hitches, %

[zone."render::draw"]     # callsite name, or function path
mean_us = 300
p95_us = 800              # exact percentiles over the whole capture
p99_us = 1500
max_us = 5000
per_frame_ms = 2          # mean inclusive time per frame of the main set
calls_per_frame = 64      # mean calls per frame

[data]
max_drop_pct = 0.1        # dropped events, % of all; without it drops are a Warn

[regression]              # needs --baseline
rel = 0.10                # significant slowdown > 10 % = Error
min_abs_us = 50           # and > 50 us
sigma = 3                 # and > 3 sigma of noise
severity = "error"        # or "warn" / "info"

[overhead]
max_pct = 5               # estimated instrumentation cost, % of busy time
parent_share_pct = 5      # a callsite costing > 5 % of its parent = Warn

[thread]
max_idle_main_pct = 60    # main thread idle inside frames (Error above)

[hygiene]
noisy_ratio = 4           # p99/p50 >= 4 = "noisy" callsite (Info)

[alloc]                   # memory accounting (prof-alloc / prof_core::mem)
per_frame_max = 200       # frame-thread allocations in any main frame (Error above)
bytes_per_frame_max = 1048576   # frame-thread allocated bytes in any main frame (Error above)
leak_frames = 120         # window of "growth without return", frames
leak_min_bytes = 1048576  # growth that is an Error (default Warn from 1 MiB); live at exit: Warn from it, Info below
live_at_exit_max_bytes = 0      # live bytes at the end of the capture (Error above)
[lock."assets"]           # prof_core::sync lock by name (Mutex::named)
wait_total_pct = 1        # a thread waits >= 1 % of its lifetime (Error above)
max_hold_us = 2000        # any hold longer than 2 ms (Error above)
```

## Rules

| id | Severity | Fires when |
|---|---|---|
| `data.loss` | Warn / Error over `data.max_drop_pct` | the capture has dropped events or `Gap` records — every other insight is then marked "incomplete data" |
| `data.restricted` | Info | callsites switched off or sampled (API, name rule, auto-mute) and leaf zones dropped by `min_zone_ns` — their counts are partial on purpose |
| `overhead.profiler` | Warn | blocks lost by the transport/backlog (seq gaps) or malformed records |
| `frame.hitch` | Warn / Error over `max_hitches`, `max_hitch_pct` | hitches, with the worst frames and their culprits |
| `frame.budget` | Error; Warn for an unknown set | frame mean/p95/p99/max over the set budget |
| `zone.budget` | Error; Warn for an unknown zone | callsite mean/p95/p99/max, time or calls per frame over budget |
| `zone.regression` / `zone.improvement` | `regression.severity` / Info | significant change vs `--baseline` |
| `overhead.instrumentation` | Warn / Error over `overhead.max_pct` | a callsite whose instrumentation (calls × calibrated pair cost) is a large share of its parent, or whose mean is within 5× the pair cost |
| `thread.idle_main` | Info / Error over `thread.max_idle_main_pct` | the main thread is not under a top-level zone for a large share of frame time |
| `zone.noisy` | Info | long tail (p99 ≫ p50) on a callsite with a noticeable share of time |
| `lock.hotspot` | Warn over 5 % / Error over `lock."name".wait_total_pct` | a thread waits for a `prof_core::sync` lock for a large share of **its own lifetime** in the capture (first to last event of the thread); lists acquisition sites, holders and the worst wait. Also Warn: a lock budget names no lock in the capture, or has an invalid threshold |
| `lock.long_hold` | Warn over 16 ms / Error over `lock."name".max_hold_us` | without a budget — the longest hold **somebody waited for** is longer than a frame; with a budget — any hold over it |
| `alloc.churn` | Warn when p95 allocations per frame ≥ 1000 / Error over `alloc.per_frame_max`, `alloc.bytes_per_frame_max` | allocation churn per main frame on the **frame thread** (the thread that marked most frames; worker threads do not count); the worst frame and its hottest zones. Warn: an `[alloc]` budget but no memory records; Info: a per-frame budget but no frames |
| `alloc.leak` | Warn / Error with `alloc.leak_min_bytes`, `alloc.live_at_exit_max_bytes` | growth without return: over the last `leak_frames` frames the floor of used memory (per-frame minimum) grew by ≥ 1 MiB and rose in ≥ 1/8 of them (not a single loading step); live memory at the end (all groups, not only the listed ones) when the program exited (every recording thread finished): Warn from `leak_min_bytes` (1 MiB), Info below (statics, `OnceLock`, TLS) — or Error over `live_at_exit_max_bytes` regardless. Blocks of unknown fate (accounting restarted, events lost) are not leaks. Evidence: zone, call stack (`module+offset`), time range, frame |
| `thread.starved` | Info | reserved: a budget is configured but the data (prof-sys) does not exist yet |

## How the numbers are computed

- **Memory** (`info`, `stats`, `alloc.*`):
  `prof_core::analysis::memory_report`. Every event belongs to the
  innermost open zone of its thread (a free also to the allocation's
  zone); "live at end" are allocations of the window still live at its
  end, grouped by call stack (or zone without stacks) and pool; with byte
  sampling all byte counts are unbiased estimates (sample weights). Blocks
  live before an accounting restart (`MemSampleMark`) have an unknown fate
  and are not counted as live or leaked.

- **Locks** (`info`, `stats`): `prof_core::analysis::lock_report` grouped
  by lock name (creation callsite). Acquisitions are the ones made in the
  window (contended — those that waited first); wait time is
  summed over waiting threads; hold time is the time *somebody* held the
  lock (overlapping `RwLock` readers are not double-counted), summed over
  names; maxima are whole intervals. A hold with a **lost end** was closed
  by lost events or by its thread exiting without releasing — its end is
  the thread's last known moment.
- **Percentiles** in `stats` come from the per-callsite log histogram kept
  at ingest (16 buckets per octave, ≤ 3.125 % error); `find`, `hitches` and
  zone budgets use exact values.
- **Hitch culprits**: per frame, every callsite's self time is compared
  with its median over non-hitch frames (frames without it count as 0);
  culprits explain ≥ 2 % of the frame's excess over its rolling median.
- **Diff**: callsites are matched by `(name, file, function)` (line numbers
  are ignored). The metric is inclusive time per frame when both captures
  have frames, otherwise mean time per call. Noise is a 200-iteration
  bootstrap of the per-frame mean (deterministic seed) or the Welch
  standard error per call. Significant = `|Δ| > sigma·σ`, `|Δ| ≥ min_abs`,
  `|Δ| / min(base, new) ≥ rel` — symmetric, so swapping the captures flips
  regressions and improvements.
- **Overhead**: `zone_pair_ns` is the profiler's startup calibration
  stored in the capture header; without it overhead is reported as not
  calibrated.

## Verification

```text
cargo test -p prof-cli                         # golden text outputs, exit codes, JSON, export, --symbols
UPDATE_SNAPSHOTS=1 cargo test -p prof-cli      # regenerate tests/snapshots after an intended change
```

## Output safety

Chrome export uses same-directory atomic staging via
`prof_core::export::write_atomic`; a failed export preserves an existing
output. Successful concurrent exports use last-successful-rename-wins.
CLI loading retains the unrestricted legacy decoder; applications
requiring a load budget should use `load_capture_with`.
