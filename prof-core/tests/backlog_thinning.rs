//! Переполнение бэклога коллектора прореживает **память**, а не выбрасывает
//! зоны (VectRE RV-F4, п. 1б): записи учёта памяти убираются из блоков,
//! блоки с зонами остаются; убранное видно как потеря памяти (`MemIntegrity::thinned_events`,
//! «запись памяти неполная»), счётчик — `CollectorStats::backlog_thinned_events`.
//! Когда и без памяти не помещается — как прежде drop-oldest
//! (`backlog_dropped_blocks`).
//!
//! Свой процесс: установка одна (пулы учёта памяти).

use prof_core::{ClockSource, Collector, Location, LocationSlot, Profiler, mem};

static SLOT: LocationSlot = LocationSlot::new();

const ZONES: usize = 3_000;
const PAIRS: usize = 20;

fn produce(p: &Profiler, col: &Collector, from: usize, to: usize) {
    let pool = prof_core::pool!("backlog_thinning.pool");
    for z in from..to {
        let _zone = p.zone(
            &SLOT,
            Location::new("thin", file!(), line!(), "backlog_thinning"),
        );
        for i in 0..PAIRS {
            let ptr = 0x1000_0000 + (z * PAIRS + i) * 16;
            assert!(pool.record_alloc(ptr, 16), "кольцо полно");
            assert!(pool.record_free(ptr));
        }
        p.advance(10);
        // Слив в бэклог — UI (`update`) не зовётся: бэклог растёт.
        if z % 8 == 7 {
            p.drain_now();
        }
    }
    let _ = col;
}

#[test]
fn backlog_overflow_thins_memory_and_keeps_every_zone() {
    // Бюджет — кольцо и ~300 КиБ на бэклог: поток записей памяти
    // (≈ 3000 × 40 событий) в нём не помещается, зоны (≈ 3000 × 6 Б) — да.
    let p = prof_core::install(
        Profiler::builder()
            .clock(ClockSource::Manual)
            .fast_path(false)
            .ring_bytes(128 << 10)
            .min_ring_bytes(128 << 10)
            .mem_ring_bytes(128 << 10)
            .memory_budget(500 << 10)
            .enabled(true)
            .build(),
    )
    .expect("установка");
    mem::set_enabled(true);
    let mut col = Collector::new(p.clone());
    // Начало истории принято целиком: учёт памяти в ней уже есть, и потеря
    // после него — потеря, а не «история начинается позже».
    produce(&p, &col, 0, 100);
    p.drain_now();
    assert!(col.update());
    assert_eq!(col.stats().backlog_thinned_events, 0);
    // Дальше UI молчит: бэклог переполняется.
    produce(&p, &col, 100, ZONES);
    p.drain_now();
    assert!(col.update());

    let stats = col.stats();
    assert!(
        stats.backlog_thinned_events > 0,
        "память прорежена: {stats:?}"
    );
    assert_eq!(
        stats.backlog_dropped_blocks, 0,
        "блоки с зонами не выброшены: {stats:?}"
    );
    assert_eq!(
        p.recorder_stats().dropped_events,
        0,
        "кольца не переполнялись"
    );
    let c = col.capture();
    assert_eq!(c.zone_count(), ZONES, "все зоны на месте");
    assert_eq!(c.integrity().lost_blocks, 0);
    // Прореженное — потеря учёта памяти, а не зон и блокировок.
    assert_eq!(c.integrity().dropped_events, 0);
    assert!(c.integrity().is_complete(), "{:?}", c.integrity());
    let mi = c.mem().integrity();
    assert_eq!(mi.thinned_events, stats.backlog_thinned_events);
    assert!(!mi.is_complete(), "память помечена неполной");
    let totals = c.mem().totals();
    assert!(
        totals.allocs < (ZONES * PAIRS) as u64,
        "часть событий памяти убрана: {totals:?}"
    );
    assert!(p.recorder_stats().memory_used <= 500 << 10);
}
