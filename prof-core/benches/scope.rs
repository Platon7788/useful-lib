//! Бенчмарки записи и анализа: `cargo bench -p prof-core [--no-default-features
//! --features enabled]` (без `tsc` — часы `Instant`).
//!
//! Быстрый путь `prof-fast` (Фаза 1b): `cargo bench -p prof-core --features
//! fast`. Тот же бинарь с `PROF_FAST_PATH=0` пишет безопасным путём —
//! сравнение двух передних краёв без пересборки (в конце прогона печатается,
//! какой путь мерили).
//!
//! Запись идёт в установленный профайлер с фоновым коллектором (1 мс):
//! перекодирование в wire-формат идёт в потоке `prof-collector` и его
//! рабочих слива, а не в замере. Синков нет — слитые блоки
//! выбрасываются. Кольцо потока — 16 МиБ (512 Ki пар зон): вмещает целую
//! серию замеров без слива, поэтому замер — путь записи, а не путь потери
//! (потери печатаются в конце прогона).
//!
//! # Пороги (SPEC §1.4; x86-64, release)
//!
//! | Бенч | Порог | Фаза 0 | Фаза 1b: безопасный / `fast` |
//! |---|---|---|---|
//! | `scope_disabled` | ≤ 1 нс | 1,4 нс | < 0,01 / < 0,01 нс (одна загрузка и ветка; ниже разрешения divan, см. `baseline_empty`) |
//! | `scope_enabled` (1 поток, TSC) | ≤ 25 нс (цель 20; `fast` — 10–15) | 17,9 нс | 17–18 / 12,7–13,9 нс |
//! | `scope_enabled` (8 / 32 потока, медиана) | — | 35 / 67 нс | 19–32 / 21–23 нс; 32–34 / 21–24 нс |
//! | `scope_enabled` (1 поток, `Instant`) | ≤ 60 нс | 53 нс | — |
//! | `scope_enabled_text` (≤ 32 байт) | ≤ 45 нс | — | 31–32 / 39–43 нс |
//! | `plot`, `frame_mark` | ≤ 15 нс | — | 8,6–9,8 и 7,1–7,6 / 8,6–9,8 и 7,5–8,6 нс |
//! | `transcode_1m_records` | ≥ 50 млн записей/с | — | — (115 → 150 млн/с, SPEC §14 «Параллельный слив») |
//! | `transcode_1m_records_ring` (из кольца, как коллектор) | — | — | ≈ 140 млн/с |
//! | `scope_stack` (фича `callstack`, глубина 12 / 32) | ≤ 300 нс (12) | — | см. SPEC §14 «Фаза 5b — ход» |
//! | `message_stack` / `message` (фича `callstack`) | — | — | см. SPEC §14 «Фаза 5b — ход» |
//! | `capture_window_query` (10 млн зон) | ≤ 1 мс | 3,8 мкс | — |
//!
//! Пол пары зон на этой машине (i7-11700) — два `rdtsc`, 11,1–12,3 нс
//! (`cargo bench -p prof-fast` → `tsc_pair`); быстрый путь добавляет к нему
//! ≈ 1–1,5 нс.
//!
//! Регрессия больше 10 % относительно прошлого прогона — повод
//! разбираться (SPEC §11). На 8/32 потоках запись без пауз быстрее
//! предела слива (рабочие коллектора делят кольца, но писателей больше,
//! чем ядер): кольца переполняются, и замер включает путь потери (он тоже
//! без блокировок). Пропускная способность слива — бенч `drain`.

use std::sync::OnceLock;

use divan::{Bencher, black_box};
use prof_core::format::{BlockMeta, BlockReader};
use prof_core::raw::{self, BlockSink, Transcoder};
use prof_core::{
    Capture, ClockSource, Location, LocationSlot, Profiler, ProfilerConfig, Snapshot, StatsQuery,
    StatsScratch, TimeRange, export, install, profile_scope,
};

fn main() {
    let _ = global();
    divan::main();
    global().shutdown();
    let stats = global().recorder_stats();
    eprintln!(
        "часы: {:?}; путь записи: {}; потеряно событий: {} (0 — все замеры на пути записи)",
        global().stream_info().clock,
        if stats.fast_path {
            "prof-fast"
        } else {
            "безопасный prof-core"
        },
        stats.dropped_events
    );
}

fn global() -> &'static Profiler {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        // `PROF_FAST_PATH=0` — безопасный путь даже с фичей `fast`.
        let fast = std::env::var("PROF_FAST_PATH").map_or(true, |v| v != "0");
        let p = Profiler::builder()
            .clock(ClockSource::default())
            .memory_budget(1 << 30)
            .ring_bytes(16 << 20)
            .fast_path(fast)
            .background_collector()
            .build();
        let _ = install(p);
    });
    prof_core::installed().expect("установлен")
}

/// Напечатать, если за бенч `name` были потери (замер тогда включал путь
/// потери, а не записи).
fn report_drops(name: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEEN: AtomicU64 = AtomicU64::new(0);
    let now = global().recorder_stats().dropped_events;
    let before = SEEN.swap(now, Ordering::Relaxed);
    if now > before {
        eprintln!("  ! {name}: потеряно {} событий", now - before);
    }
}

// ── Запись ──────────────────────────────────────────────────────────────

/// Пол измерения: пустое тело с тем же `black_box` (накладные divan).
#[divan::bench]
fn baseline_empty(b: Bencher) {
    b.bench(|| black_box(()));
}

#[divan::bench]
fn scope_disabled(b: Bencher) {
    global().set_enabled(false);
    b.bench(|| {
        let _z = profile_scope!("disabled");
        black_box(());
    });
}

#[divan::bench(threads = [1, 8, 32], sample_size = 2000)]
fn scope_enabled(b: Bencher) {
    global().set_enabled(true);
    b.bench(|| {
        let _z = profile_scope!("enabled");
        black_box(());
    });
    report_drops("scope_enabled");
}

#[divan::bench(threads = [1, 8], sample_size = 2000)]
fn scope_enabled_arg(b: Bencher) {
    global().set_enabled(true);
    let mut i = 0u32;
    b.bench_local(|| {
        i = i.wrapping_add(1);
        let _z = profile_scope!("arg", i);
        black_box(());
    });
    report_drops("scope_enabled_arg");
}

#[divan::bench(threads = [1, 8, 32], sample_size = 2000)]
fn scope_enabled_text(b: Bencher) {
    global().set_enabled(true);
    b.bench(|| {
        let _z = profile_scope!("text", "row {}", "0123456789abcdef");
        black_box(());
    });
    report_drops("scope_enabled_text");
}

#[divan::bench]
fn scope_nested_4(b: Bencher) {
    global().set_enabled(true);
    b.bench(|| {
        let _a = profile_scope!("n0");
        let _b = profile_scope!("n1");
        let _c = profile_scope!("n2");
        let _d = profile_scope!("n3");
        black_box(());
    });
    report_drops("scope_nested_4");
}

#[divan::bench(sample_size = 2000)]
fn plot(b: Bencher) {
    global().set_enabled(true);
    b.bench(|| prof_core::profile_plot!("value", 1.5));
    report_drops("plot");
}

#[divan::bench(sample_size = 2000)]
fn frame_mark(b: Bencher) {
    global().set_enabled(true);
    b.bench(|| prof_core::profile_frame!("bench"));
    report_drops("frame_mark");
}

#[divan::bench]
fn zone_value(b: Bencher) {
    global().set_enabled(true);
    b.bench(|| {
        let z = profile_scope!("valued");
        z.value(42u32);
    });
    report_drops("zone_value");
}

// ── Стеки (фаза 5b, фича `callstack`) ──────────────────────────────────

/// Вызвать `f` на глубине `n` собственных кадров: стек заведомо глубже
/// захватываемого.
#[inline(never)]
fn nest(n: u32, f: &mut dyn FnMut()) {
    if n == 0 {
        f();
    } else {
        nest(black_box(n - 1), f);
    }
    black_box(n);
}

/// Пара зон колсайта со стеком (установившийся режим: стек уже в таблице
/// — захват своей раскруткой и поиск). Без фичи `callstack` — обычная
/// зона (колсайт со «стеком» не запоминается).
#[divan::bench(args = [12, 32], sample_size = 2000)]
fn scope_stack(b: Bencher, depth: usize) {
    global().set_enabled(true);
    let mut b = Some(b);
    nest(40, &mut || {
        let Some(b) = b.take() else { return };
        if depth == 12 {
            b.bench_local(|| {
                let _z = profile_scope!("stack12", callstack = 12);
                black_box(());
            });
        } else {
            b.bench_local(|| {
                let _z = profile_scope!("stack32", callstack = 32);
                black_box(());
            });
        }
    });
    report_drops("scope_stack");
}

/// Сообщение без стека (уровень ниже порога стеков).
#[divan::bench(sample_size = 2000)]
fn message(b: Bencher) {
    global().set_enabled(true);
    global().set_callstacks(prof_core::CallstackConfig {
        messages: Some(prof_core::Level::Warn),
        ..prof_core::CallstackConfig::DEFAULT
    });
    let mut b = Some(b);
    nest(40, &mut || {
        let Some(b) = b.take() else { return };
        b.bench_local(|| prof_core::profile_message!(info: "info {}", 7));
    });
    report_drops("message");
}

/// Сообщение со стеком глубины 12 (уровень `Warn` от порога).
#[divan::bench(sample_size = 2000)]
fn message_stack(b: Bencher) {
    global().set_enabled(true);
    global().set_callstacks(prof_core::CallstackConfig {
        messages: Some(prof_core::Level::Warn),
        ..prof_core::CallstackConfig::DEFAULT
    });
    let mut b = Some(b);
    nest(40, &mut || {
        let Some(b) = b.take() else { return };
        b.bench_local(|| prof_core::profile_message!(warn: "warn {}", 7));
    });
    report_drops("message_stack");
}

#[divan::bench]
fn clock_read(b: Bencher) {
    let p = global();
    b.bench(|| black_box(p.now_ticks()));
}

// ── Перекодирование и файл ──────────────────────────────────────────────

/// Сырые слова: миллион записей (пары начало/конец).
fn raw_words() -> &'static [u64] {
    static WORDS: OnceLock<Vec<u64>> = OnceLock::new();
    WORDS.get_or_init(|| {
        let mut w = Vec::with_capacity(2_000_000);
        let mut t = 1_000u64;
        for i in 0..250_000u32 {
            w.extend_from_slice(&[raw::header(raw::BEGIN, 1, 0, 1 + i % 16), t]);
            t += 7;
            w.extend_from_slice(&[raw::header(raw::BEGIN, 1, 1, 17), t]);
            t += 30;
            w.extend_from_slice(&[raw::header(raw::END, 1, 1, 0), t]);
            t += 3;
            w.extend_from_slice(&[raw::header(raw::END, 1, 0, 0), t]);
            t += 11;
        }
        w
    })
}

struct Discard(Vec<Vec<u8>>);

impl BlockSink for Discard {
    fn buffer(&mut self) -> Vec<u8> {
        self.0.pop().unwrap_or_default()
    }
    fn block(&mut self, _stream_id: u32, mut bytes: Vec<u8>, _meta: BlockMeta) {
        bytes.clear();
        self.0.push(bytes);
    }
}

#[divan::bench(sample_count = 20)]
fn transcode_1m_records(b: Bencher) {
    let words = raw_words();
    let mut sink = Discard(Vec::new());
    b.counter(divan::counter::ItemsCount::new(1_000_000usize))
        .bench_local(|| {
            let mut t = Transcoder::new(1);
            let used = t.transcode(words, 0, words.len(), &mut sink);
            t.flush(&mut sink);
            black_box(used)
        });
}

/// Те же записи из кольца потока (окно `RingView`, атомики по маске) — как
/// их читает коллектор; кольцо заполнено заранее, писатель не мешает.
#[divan::bench(sample_count = 20)]
fn transcode_1m_records_ring(b: Bencher) {
    use prof_core::ring::{RingReader, RingWriter, ThreadRing};
    use std::sync::Arc;
    let words = raw_words();
    let ring = Arc::new(ThreadRing::new(words.len()));
    let mut w = RingWriter::new(Arc::clone(&ring));
    for &[a, b] in words.as_chunks::<2>().0 {
        assert!(w.try_push2(a, b));
    }
    let r = RingReader::new(Arc::clone(&ring));
    let mut sink = Discard(Vec::new());
    b.counter(divan::counter::ItemsCount::new(1_000_000usize))
        .bench_local(|| {
            let view = r.view();
            let mut t = Transcoder::new(1);
            let used = t.transcode(&view, 0, raw::Words::len(&view), &mut sink);
            t.flush(&mut sink);
            black_box(used)
        });
    drop(w);
}

/// Слив с миллионом записей (для файла).
fn wire_snapshot() -> &'static Snapshot {
    static SNAP: OnceLock<Snapshot> = OnceLock::new();
    SNAP.get_or_init(|| {
        let mut snap = Snapshot::new();
        let words = raw_words();
        let mut t = Transcoder::new(1);
        t.transcode(words, 0, words.len(), &mut snap);
        t.flush(&mut snap);
        snap
    })
}

#[divan::bench(args = ["none", "lz4"], sample_count = 10)]
fn file_write_1m_records(b: Bencher, mode: &str) {
    let snap = wire_snapshot();
    let compression = if mode == "lz4" {
        export::Compression::default()
    } else {
        export::Compression::None
    };
    b.counter(divan::counter::BytesCount::new(snap.byte_len()))
        .bench_local(|| {
            let mut rec = export::StreamRecorder::in_memory(
                &prof_core::StreamInfo::default(),
                export::RecorderOptions {
                    compression,
                    flush_interval: std::time::Duration::MAX,
                },
            );
            rec.push(snap);
            black_box(rec.finish().map(|v| v.len()).unwrap_or(0))
        });
}

#[divan::bench(sample_count = 20)]
fn decode_1m_records(b: Bencher) {
    let snap = wire_snapshot();
    b.counter(divan::counter::ItemsCount::new(1_000_000usize))
        .bench_local(|| {
            let mut n = 0usize;
            for block in &snap.blocks {
                n += BlockReader::new(&block.bytes).map_or(0, Iterator::count);
            }
            black_box(n)
        });
}

// ── Анализ ──────────────────────────────────────────────────────────────

/// Слив с `n` зонами: 8 потоков, вложенность 4 (корень + 3 уровня).
fn snapshot(n: usize) -> &'static Snapshot {
    static SMALL: OnceLock<Snapshot> = OnceLock::new();
    static LARGE: OnceLock<Snapshot> = OnceLock::new();
    let cell = if n <= 1_000_000 { &SMALL } else { &LARGE };
    cell.get_or_init(|| {
        // Кольцо вмещает весь поток: слив один, в конце.
        let per_thread = n / 8;
        let p = Profiler::with_config(ProfilerConfig {
            clock: ClockSource::Manual,
            ring_bytes: (per_thread * 4 * 8).next_power_of_two(),
            memory_budget: 8 << 30,
            enabled: true,
            ..ProfilerConfig::default()
        });
        let slots: [LocationSlot; 4] = Default::default();
        let names = ["frame", "update", "system", "leaf"];
        std::thread::scope(|s| {
            for _ in 0..8 {
                let (p, slots) = (&p, &slots);
                s.spawn(move || {
                    let mut left = per_thread;
                    while left > 0 {
                        let _root =
                            p.zone(&slots[0], Location::new(names[0], file!(), line!(), "b"));
                        left -= 1;
                        for _ in 0..8 {
                            if left == 0 {
                                break;
                            }
                            let _u =
                                p.zone(&slots[1], Location::new(names[1], file!(), line!(), "b"));
                            left -= 1;
                            for _ in 0..4 {
                                if left < 2 {
                                    break;
                                }
                                let _s = p.zone(
                                    &slots[2],
                                    Location::new(names[2], file!(), line!(), "b"),
                                );
                                let _l = p.zone(
                                    &slots[3],
                                    Location::new(names[3], file!(), line!(), "b"),
                                );
                                p.advance(100);
                                left -= 2;
                            }
                        }
                    }
                });
            }
        });
        p.sync()
    })
}

fn capture(n: usize) -> Capture {
    let mut c = Capture::new();
    c.ingest(snapshot(n));
    c
}

#[divan::bench(args = [1_000_000, 10_000_000], sample_count = 3, sample_size = 1)]
fn capture_ingest(b: Bencher, n: usize) {
    let snap = snapshot(n);
    b.bench_local(|| {
        let mut c = Capture::new();
        c.ingest(snap);
        black_box(c.zone_count())
    });
}

#[divan::bench(args = [1_000_000, 10_000_000])]
fn capture_window_query(b: Bencher, n: usize) {
    let c = capture(n);
    let span = c.end_ns() - c.start_ns();
    let range = TimeRange::new(
        c.start_ns() + span / 2,
        c.start_ns() + span / 2 + span / 100,
    );
    b.bench_local(|| {
        let mut visited = 0usize;
        for lane in c.lanes() {
            for d in 0..lane.depth_count() {
                visited += lane.zone_range(d, range).len();
            }
        }
        black_box(visited)
    });
}

#[divan::bench(args = [1_000_000, 10_000_000])]
fn capture_stats_window_1pct(b: Bencher, n: usize) {
    let c = capture(n);
    let span = c.end_ns() - c.start_ns();
    let q = StatsQuery::new(TimeRange::new(
        c.start_ns() + span / 2,
        c.start_ns() + span / 2 + span / 100,
    ));
    let mut scratch = StatsScratch::new();
    let mut out = Vec::new();
    b.bench_local(|| {
        c.stats_into(&q, &mut scratch, &mut out);
        black_box(out.len())
    });
}

#[divan::bench(args = [1_000_000, 10_000_000])]
fn capture_history_stats(b: Bencher, n: usize) {
    let c = capture(n);
    b.bench_local(|| black_box(c.history_stats(Default::default()).len()));
}

#[divan::bench(args = [1_000_000, 10_000_000])]
fn capture_history_tree(b: Bencher, n: usize) {
    let c = capture(n);
    let mut tree = prof_core::CallTree::new();
    b.bench_local(|| {
        c.history_tree_into(&mut tree);
        black_box(tree.nodes().len())
    });
}

#[divan::bench(args = [1_000_000, 10_000_000])]
fn lane_duration_sum_all(b: Bencher, n: usize) {
    let c = capture(n);
    let lane = c.lanes().next().expect("дорожка");
    let len = lane.zones(3).len();
    b.bench_local(|| black_box(lane.duration_sum(3, 0..len, 0)));
}

#[divan::bench(args = [1_000_000, 10_000_000], sample_count = 3, sample_size = 1)]
fn capture_retain_half(b: Bencher, n: usize) {
    b.with_inputs(|| capture(n)).bench_local_values(|mut c| {
        let cut = c.start_ns() + (c.end_ns() - c.start_ns()) / 2;
        c.retain_since(cut);
        black_box(c.zone_count())
    });
}
