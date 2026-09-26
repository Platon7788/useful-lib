//! Рост кольца потока под учёт памяти (SPEC §4.3): поток, писавший только
//! зоны (кольцо 256 КиБ), при первом событии памяти пересаживается на
//! кольцо `mem_ring_bytes` без разрыва потока — открытая зона остаётся
//! открытой, выделения внутри неё приписаны ей, потерь нет. Безопасный
//! путь записи (`fast_path(false)`); быстрый путь `prof-fast` —
//! `prof-alloc/tests/ring_growth.rs`. Свой процесс: установка одна.

use std::sync::{Arc, Barrier};

use prof_core::{Capture, ClockSource, Location, LocationSlot, Profiler, mem};

/// Пар «выделение + освобождение» на поток: ≈ 10 слов пара, 300 Ki слов —
/// в 4 МиБ (512 Ki слов) без единого слива, в 256 КиБ (32 Ki) — никак.
const PAIRS: usize = 30_000;
const THREADS: usize = 4;

#[test]
fn memory_writers_get_a_bigger_ring_without_breaking_the_stream() {
    let p = prof_core::install(
        Profiler::builder()
            .clock(ClockSource::Manual)
            .fast_path(false)
            .enabled(true)
            .build(),
    )
    .expect("установка");
    mem::set_enabled(false);

    static WORKER: LocationSlot = LocationSlot::new();
    let bound = Arc::new(Barrier::new(THREADS + 1));
    let go = Arc::new(Barrier::new(THREADS + 1));
    let workers: Vec<_> = (0..THREADS)
        .map(|t| {
            let (bound, go) = (Arc::clone(&bound), Arc::clone(&go));
            std::thread::spawn(move || {
                let p = prof_core::installed().expect("установлен");
                // Кольцо потока заводится зоной, пока учёт памяти выключен.
                let zone = p.zone(
                    &WORKER,
                    Location::new("worker", file!(), line!(), "mem_ring"),
                );
                bound.wait();
                go.wait();
                let pool = prof_core::pool!("ring.pool");
                let base = 0x1000_0000 * (t + 1);
                for i in 0..PAIRS {
                    let ptr = base + i * 16;
                    assert!(pool.record_alloc(ptr, 16), "кольцо полно: {i}");
                    assert!(pool.record_free(ptr));
                }
                drop(zone);
            })
        })
        .collect();
    bound.wait();
    assert_eq!(p.recorder_stats().grown_rings, 0, "только зоны — не растёт");
    mem::set_enabled(true);
    go.wait();
    for w in workers {
        w.join().unwrap();
    }

    let stats = p.recorder_stats();
    assert_eq!(stats.dropped_events, 0);
    assert_eq!(stats.grown_rings, THREADS);
    let mut c = Capture::new();
    c.ingest(&p.sync());
    assert!(c.integrity().is_complete(), "{:?}", c.integrity());
    assert!(c.mem().integrity().is_complete());
    // Зона открыта в прежнем кольце, выделения — в новом: приписаны ей.
    let worker = c
        .mem()
        .callsites()
        .find(|(id, _)| c.location(*id).is_some_and(|l| l.name == "worker"))
        .map(|(_, m)| m)
        .expect("выделения внутри зоны");
    assert_eq!(worker.allocs, (THREADS * PAIRS) as u64);
    assert_eq!(worker.frees, (THREADS * PAIRS) as u64);
    let lane_zones: usize = c
        .lanes()
        .map(|l| {
            (0..l.depth_count())
                .flat_map(|d| l.zones(d).iter())
                .filter(|z| c.location(z.location).is_some_and(|l| l.name == "worker"))
                .count()
        })
        .sum();
    assert_eq!(lane_zones, THREADS, "зона на поток, закрыта своим концом");
    assert_eq!(c.integrity().orphan_zones, 0);
}
