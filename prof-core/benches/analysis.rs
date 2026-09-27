//! Бенчмарки анализа Фазы 2 на синтетических захватах (`analysis::synth`):
//! `cargo bench -p prof-core --bench analysis`.
//!
//! Захват строится один раз на размер (1 и 10 млн зон: главный поток
//! ≈ 990 зон на кадр, 2 рабочих потока, фриз каждые 97 кадров), второй
//! захват для сравнения — тот же сценарий с другим зерном и `draw` × 1.5.
//!
//! # Пороги (SPEC §12 «Фаза 2», §8.4; x86-64, release)
//!
//! | Бенч | Порог |
//! |---|---|
//! | `ingest` (10 млн зон, из байт потока) | ≤ 2 с |
//! | `window_query` (10 млн зон, окно 1 мс, все потоки и глубины) | ≤ 1 мс |
//! | `window_stats_frame` (окно одного кадра) | ≤ 1 мс |
//! | остальное (проход по всей истории) | измеряется, порогов в SPEC нет |

use std::sync::OnceLock;

use divan::{Bencher, black_box};
use prof_core::analysis::synth::{SynthConfig, synth_stream};
use prof_core::analysis::{
    CompareOptions, FindQuery, FrameOptions, FrameTable, OverheadOptions, ZoneMatcher,
    analyze_frames, compare, find_zones, overhead, thread_usage,
};
use prof_core::insights::{self, Budgets, FrameBudget};
use prof_core::{Capture, StatsOrder, TimeRange};

fn main() {
    divan::main();
}

const SIZES: [u64; 2] = [1_000_000, 10_000_000];

fn cfg(n: u64, slow: bool) -> SynthConfig {
    let mut c = SynthConfig::with_zone_count(n);
    if slow {
        c.seed = 99;
        c.slow = vec![("draw".into(), 1.5)];
    }
    c
}

fn stream(n: u64) -> &'static [u8] {
    static S: [OnceLock<Vec<u8>>; 2] = [OnceLock::new(), OnceLock::new()];
    let i = SIZES.iter().position(|&s| s == n).unwrap_or(0);
    S[i].get_or_init(|| synth_stream(&cfg(n, false)))
}

fn capture(n: u64) -> &'static Capture {
    static C: [OnceLock<Capture>; 2] = [OnceLock::new(), OnceLock::new()];
    let i = SIZES.iter().position(|&s| s == n).unwrap_or(0);
    C[i].get_or_init(|| {
        let mut c = Capture::new();
        c.ingest_stream(stream(n)).unwrap();
        c
    })
}

fn slow_capture(n: u64) -> &'static Capture {
    static C: [OnceLock<Capture>; 2] = [OnceLock::new(), OnceLock::new()];
    let i = SIZES.iter().position(|&s| s == n).unwrap_or(0);
    C[i].get_or_init(|| {
        let mut c = Capture::new();
        c.ingest_stream(&synth_stream(&cfg(n, true))).unwrap();
        c
    })
}

/// Приём потока байт в пустой захват (декодирование + индексация).
#[divan::bench(args = SIZES, sample_count = 3, sample_size = 1)]
fn ingest(b: Bencher, n: u64) {
    let bytes = stream(n);
    b.bench(|| {
        let mut c = Capture::new();
        c.ingest_stream(black_box(bytes)).unwrap();
        c.zone_count()
    });
}

/// Окно 1 мс в середине: зоны всех потоков и глубин (двоичный поиск).
#[divan::bench(args = SIZES)]
fn window_query(b: Bencher, n: u64) {
    let c = capture(n);
    let mid = c.start_ns() + c.time_range().len() / 2;
    let w = TimeRange::new(mid, mid + 1_000_000);
    b.bench(|| {
        let mut k = 0usize;
        for lane in c.lanes() {
            for d in 0..lane.depth_count() {
                k += lane.zones_in(d, black_box(w)).len();
            }
        }
        k
    });
}

/// Статистика окна одного кадра (как таблица вьюера при выборе кадра).
#[divan::bench(args = SIZES)]
fn window_stats_frame(b: Bencher, n: u64) {
    let c = capture(n);
    let set = c.main_frames().unwrap();
    let w = set.frame(set.len() / 2).unwrap();
    b.bench(|| c.stats(black_box(w)).len());
}

/// Статистика всей истории (инкрементальная, `O(колсайтов)`).
#[divan::bench(args = SIZES)]
fn history_stats(b: Bencher, n: u64) {
    let c = capture(n);
    b.bench(|| c.history_stats(StatsOrder::SelfDesc).len());
}

/// Статистика окна «вся история» (проход по всем зонам).
#[divan::bench(args = SIZES, sample_count = 5)]
fn full_window_stats(b: Bencher, n: u64) {
    let c = capture(n);
    b.bench(|| c.stats(TimeRange::all()).len());
}

/// Кадры: распределение, фризы, виновники (таблица «колсайт × кадр»).
#[divan::bench(args = SIZES, sample_count = 5)]
fn frames_hitches_culprits(b: Bencher, n: u64) {
    let c = capture(n);
    let set = c.main_frames().unwrap();
    b.bench(|| {
        analyze_frames(c, set, &FrameOptions::default())
            .hitches
            .len()
    });
}

/// Таблица «колсайт × кадр».
#[divan::bench(args = SIZES, sample_count = 5)]
fn frame_table(b: Bencher, n: u64) {
    let c = capture(n);
    let set = c.main_frames().unwrap();
    b.bench(|| FrameTable::build(c, set).frames());
}

/// Загрузка потоков (префиксные суммы).
#[divan::bench(args = SIZES)]
fn thread_usage_all(b: Bencher, n: u64) {
    let c = capture(n);
    b.bench(|| thread_usage(c, TimeRange::all()).len());
}

/// «Найти зону»: все экземпляры `draw` (≈ 96 % зон).
#[divan::bench(args = SIZES, sample_count = 5)]
fn find_zone_draw(b: Bencher, n: u64) {
    let c = capture(n);
    b.bench(|| {
        find_zones(c, &FindQuery::new(ZoneMatcher::Name("draw".into())))
            .hits
            .len()
    });
}

/// «Найти зону»: редкий колсайт (1 на кадр).
#[divan::bench(args = SIZES, sample_count = 5)]
fn find_zone_rare(b: Bencher, n: u64) {
    let c = capture(n);
    b.bench(|| {
        find_zones(c, &FindQuery::new(ZoneMatcher::Name("submit".into())))
            .hits
            .len()
    });
}

/// Накладные расходы (дерево вызовов всей истории).
#[divan::bench(args = SIZES)]
fn overhead_estimate(b: Bencher, n: u64) {
    let c = capture(n);
    b.bench(|| overhead(c, &OverheadOptions::default()).callsites.len());
}

/// Сравнение двух захватов по N зон (с bootstrap).
#[divan::bench(args = SIZES, sample_count = 3, sample_size = 1)]
fn compare_captures(b: Bencher, n: u64) {
    let (a, s) = (capture(n), slow_capture(n));
    b.bench(|| compare(a, s, &CompareOptions::default()).rows.len());
}

/// Все встроенные правила с бюджетом кадра и базой (`prof check`).
#[divan::bench(args = SIZES, sample_count = 3, sample_size = 1)]
fn insights_check(b: Bencher, n: u64) {
    let (a, s) = (capture(n), slow_capture(n));
    let mut budgets = Budgets::default();
    budgets.frame.insert(
        "main".into(),
        FrameBudget {
            budget_ms: Some(20.0),
            p99_ms: Some(30.0),
            ..FrameBudget::default()
        },
    );
    b.bench(|| insights::run(s, &budgets, Some(a)).insights.len());
}

/// Огибающая графика на 1908 корзин (ширина 1080p) по всей истории ряда
/// в 2,5 млн точек (`Series::envelope_into`, пирамида min/max; аудит UI,
/// этап 4) — огибающая на кадр для одной дорожки графика.
#[divan::bench]
fn series_envelope_2_5m(b: Bencher) {
    static CAP: OnceLock<Capture> = OnceLock::new();
    let cap = CAP.get_or_init(|| {
        use prof_core::format::{BlockWriter, MAX_BLOCK_BYTES};
        use prof_core::{Location, LocationId};
        let mut cap = Capture::new();
        let mut sys = BlockWriter::new();
        sys.begin(Vec::new(), 0, 0, 0);
        sys.def_callsite(
            LocationId::from_raw(1),
            &Location::new("plot", "bench.rs", 1, "bench"),
        );
        sys.def_thread(1, 1, "main");
        cap.ingest_block(&sys.finish());
        let mut w = BlockWriter::new();
        let mut seq = 0;
        w.begin(Vec::new(), 1, seq, 0);
        for k in 0..2_500_000u64 {
            w.plot(
                1_000 + k * 100,
                LocationId::from_raw(1),
                (k % 1000) as f64,
                false,
            );
            if w.len() > MAX_BLOCK_BYTES - 4096 {
                cap.ingest_block(&w.finish());
                seq += 1;
                w.begin(Vec::new(), 1, seq, 0);
            }
        }
        cap.ingest_block(&w.finish());
        cap
    });
    let s = &cap.series()[0];
    let r = TimeRange::new(cap.start_ns(), cap.end_ns());
    let mut out = Vec::new();
    b.bench_local(|| {
        s.envelope_into(black_box(r), 1908, &mut out);
        out.len()
    });
}
