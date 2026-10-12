//! Скорость приёма событий памяти живой историей (VectRE RV-F4, п. 1а):
//! полный путь «кольцо → коллектор → бэклог → поток приёма → история»,
//! события памяти вперемешку с зонами, 4 потока. Раунд: потоки пишут пачку,
//! `flush()` принимает всё; меряется время приёма (`CollectorStats::ingest_ns`),
//! слива и полное (стенное) на событие.
//!
//! Числа в debug бессмысленны:
//! `cargo test -p prof-core --release --test mem_ingest_perf -- --ignored --nocapture`
//! (перф-тесты запускать по одному: машина общая, замеры шумят).
//! Свой процесс: установка одна.

use std::sync::{Arc, Barrier};
use std::time::Instant;

use prof_core::{ClockSource, LiveCollector, Location, LocationSlot, Profiler, mem};

const THREADS: usize = 4;
const ROUNDS: usize = 100;
/// Пар «выделение + освобождение» на поток за раунд.
const PAIRS: usize = 10_000;
/// Зон на поток за раунд (по одной на 50 пар).
const ZONES: usize = 100;

/// Колсайтов зон: события памяти приписываются зоне, в которой выделены.
const SITES: usize = 64;
static SLOTS: [LocationSlot; SITES] = [const { LocationSlot::new() }; SITES];
/// Освобождение — через столько выделений после выделения: живое
/// множество ≈ `LAG` блоков на поток (как у программы с кучей).
const LAG: usize = 50_000;

#[test]
#[ignore = "перф: cargo test -p prof-core --release --test mem_ingest_perf -- --ignored --nocapture"]
fn live_memory_ingest_rate() {
    let p = prof_core::install(
        Profiler::builder()
            .clock(ClockSource::Instant)
            .memory_budget(1 << 30)
            .enabled(true)
            .background_collector()
            .build(),
    )
    .expect("установка");
    mem::set_enabled(true);
    let live = LiveCollector::new(p.clone()).expect("поток приёма");
    // PROF_PERF_MEM_CAP — предел событий памяти в истории (по умолчанию без
    // предела; с пределом ниже числа событий приём ещё и срезает историю,
    // как долгая сессия с полной историей).
    let cap = std::env::var("PROF_PERF_MEM_CAP")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    live.write().set_mem_max_events(cap);
    live.set_retention(prof_core::Retention {
        max_age_ns: None,
        max_zones: None,
    });

    let start = Arc::new(Barrier::new(THREADS + 1));
    let done = Arc::new(Barrier::new(THREADS + 1));
    let workers: Vec<_> = (0..THREADS)
        .map(|t| {
            let (start, done) = (Arc::clone(&start), Arc::clone(&done));
            std::thread::spawn(move || {
                let p = prof_core::installed().expect("установлен");
                let pool = prof_core::pool!("ingest_perf.pool");
                let base = 0x1000_0000usize * (t + 1);
                let mut next = 0usize;
                let (mut live, mut free, mut high) = (Vec::<usize>::new(), Vec::<usize>::new(), 0);
                let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ t as u64;
                for _ in 0..ROUNDS {
                    start.wait();
                    for z in 0..ZONES {
                        let _zone = p.zone(
                            &SLOTS[(z + t) % SITES],
                            Location::new("perf", file!(), line!(), "mem_ingest_perf"),
                        );
                        for _ in 0..PAIRS / ZONES {
                            // Как у настоящей кучи: освобождённые адреса
                            // выдаются снова (стек свободных), живое
                            // множество ≈ `LAG` блоков, срок жизни —
                            // случайный.
                            let slot = free.pop().unwrap_or_else(|| {
                                high += 1;
                                high - 1
                            });
                            let ptr = base + slot * 64;
                            next += 1;
                            assert!(pool.record_alloc_with(
                                ptr,
                                48,
                                0,
                                mem::CallstackId((next % 512) as u32 + 1)
                            ));
                            live.push(slot);
                            if live.len() > LAG {
                                rng ^= rng << 13;
                                rng ^= rng >> 7;
                                rng ^= rng << 17;
                                let gone = live.swap_remove(rng as usize % live.len());
                                assert!(pool.record_free(base + gone * 64));
                                free.push(gone);
                            }
                        }
                    }
                    done.wait();
                }
            })
        })
        .collect();

    let wall = Instant::now();
    let mut flush_ns = 0u128;
    for _ in 0..ROUNDS {
        start.wait();
        done.wait();
        let t = Instant::now();
        live.flush();
        flush_ns += t.elapsed().as_nanos();
    }
    let wall = wall.elapsed();
    for w in workers {
        w.join().unwrap();
    }
    live.flush();
    let events = (THREADS * (ROUNDS * PAIRS * 2 - LAG)) as f64;
    let stats = live.stats();
    let c = live.read();
    if cap.is_none() {
        assert_eq!(c.mem().events().len() as f64, events, "приняты все события");
    }
    assert_eq!(p.recorder_stats().dropped_events, 0);
    let ingest = stats.ingest_ns as f64;
    eprintln!(
        "событий {events}: приём (ingest_ns) {:.0} нс/событие = {:.2} млн/с; flush() всего {:.0} нс/событие; \
         публикаций {}, последняя {} мкс; стенное {:.2} с",
        ingest / events,
        events / ingest * 1e3,
        flush_ns as f64 / events,
        stats.publishes,
        stats.last_publish_ns / 1000,
        wall.as_secs_f64()
    );
}
