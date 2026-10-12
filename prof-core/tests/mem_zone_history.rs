//! Зоны не вытесняются событиями памяти (VectRE RV-F4, п. 1, дополнение):
//! при полном учёте памяти после `flush()` + `read()` в истории должны
//! быть **все** записанные зоны — без потерь у производителей и бэклога.
//!
//! Причина прежней потери: предел удержания `Retention::max_zones` считал
//! события памяти вместе с зонами (вес `MEM_EVENT_ZONES`), и срез по этому
//! пределу уносил зоны вместе с памятью. Теперь у памяти свой предел
//! (`Retention::max_mem_events`), срез по нему зон не трогает.
//!
//! Детерминизм: ручные часы, `fast_path(false)`, обмен раундами через
//! барьеры (кольца не переполняются, слив — `flush` между раундами).
//! Свой процесс: установка одна.

use std::sync::{Arc, Barrier};

use prof_core::{ClockSource, LiveCollector, Location, LocationSlot, Profiler, Retention, mem};

const THREADS: usize = 8;
const ROUNDS: usize = 8;
const ZONES_PER_ROUND: usize = 64;
const PAIRS_PER_ZONE: usize = 32;
const ZONES: usize = THREADS * ROUNDS * ZONES_PER_ROUND;
/// Событий памяти: пара «выделение + освобождение» — два.
const MEM_EVENTS: usize = ZONES * PAIRS_PER_ZONE * 2;

static SLOT: LocationSlot = LocationSlot::new();

#[test]
fn zones_survive_heavy_memory_accounting() {
    let p = prof_core::install(
        Profiler::builder()
            .clock(ClockSource::Manual)
            .fast_path(false)
            .enabled(true)
            .build(),
    )
    .expect("установка");
    mem::set_enabled(true);
    let live = LiveCollector::new(p.clone()).expect("поток приёма");
    // Предел зон — вдвое меньше веса одних лишь событий памяти (в зонах
    // по 3 на событие, как считало прежнее удержание) и в десятки раз
    // больше числа зон: прежний подсчёт срезал бы зоны.
    let weight = MEM_EVENTS * prof_core::MEM_EVENT_ZONES;
    live.set_retention(Retention {
        max_age_ns: None,
        max_zones: Some(weight / 2),
    });

    let start = Arc::new(Barrier::new(THREADS + 1));
    let done = Arc::new(Barrier::new(THREADS + 1));
    let workers: Vec<_> = (0..THREADS)
        .map(|t| {
            let (start, done) = (Arc::clone(&start), Arc::clone(&done));
            std::thread::spawn(move || {
                let p = prof_core::installed().expect("установлен");
                let pool = prof_core::pool!("zone_history.pool");
                let base = 0x1000_0000usize * (t + 1);
                let mut next = 0usize;
                for _ in 0..ROUNDS {
                    start.wait();
                    for _ in 0..ZONES_PER_ROUND {
                        let _z = p.zone(
                            &SLOT,
                            Location::new("zone_history", file!(), line!(), "mem_zone_history"),
                        );
                        for _ in 0..PAIRS_PER_ZONE {
                            let ptr = base + next * 16;
                            next += 1;
                            assert!(pool.record_alloc(ptr, 16), "кольцо полно");
                            assert!(pool.record_free(ptr));
                        }
                        p.advance(10);
                    }
                    done.wait();
                }
            })
        })
        .collect();
    for _ in 0..ROUNDS {
        start.wait();
        done.wait();
        live.flush();
    }
    for w in workers {
        w.join().unwrap();
    }
    live.flush();

    let stats = live.stats();
    assert_eq!(
        p.recorder_stats().dropped_events,
        0,
        "потерь производителей нет"
    );
    assert_eq!(stats.backlog_dropped_blocks, 0, "потерь бэклога нет");
    let c = live.read();
    assert!(c.integrity().is_complete(), "{:?}", c.integrity());
    assert_eq!(
        c.zone_count(),
        ZONES,
        "все зоны в истории при учёте памяти (событий памяти {})",
        c.mem().events().len()
    );
    assert_eq!(c.mem().events().len(), MEM_EVENTS, "и все события памяти");

    // Свой предел событий памяти срезает только память (гистерезис: до
    // 95 %), зоны остаются все.
    let limit = 10_000;
    live.write().set_mem_max_events(Some(limit));
    live.flush();
    let c = live.read();
    let kept = c.mem().events().len();
    assert!(
        kept <= limit && kept >= limit - limit / 10,
        "событий памяти {kept}"
    );
    assert_eq!(c.zone_count(), ZONES, "срез памяти зон не трогает");
}
