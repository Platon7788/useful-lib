//! Рост кольца потока под учёт памяти при **работающем** коллекторе и
//! записи в файл (VectRE RV-F4, п. 3): кольцо-продолжение ставится
//! `RingEntry::next` до закрытия прежнего, а коллектор в это время
//! сливает и то, и другое. Ни одной потери, в файле — все зоны и все
//! события памяти каждого потока (новое кольцо не «зависает» непрочитанным).
//!
//! Свой процесс: установка одна.

use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use prof_core::{ClockSource, Location, LocationSlot, Profiler, export, mem};

const ROUNDS: usize = 2;
const THREADS: usize = 8;
const PAIRS: usize = 30_000;
/// Пачка между короткими паузами: ≈ 10 слов пара — 40 Ki слов, кольцо
/// (512 Ki слов) не переполняется, пока коллектор в пределах миллисекунд.
const BATCH: usize = 4_000;

static SLOT: LocationSlot = LocationSlot::new();

fn temp_file(round: usize) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "prof-core-growth-{round}-{}-{nanos}.prof",
        std::process::id()
    ))
}

fn run(profiler: &Profiler, round: usize) {
    let path = temp_file(round);
    let sink = profiler.record_to_file(&path).expect("файл");
    let before = profiler.recorder_stats();
    mem::set_enabled(false);
    let bound = Arc::new(Barrier::new(THREADS + 1));
    let go = Arc::new(Barrier::new(THREADS + 1));
    let workers: Vec<_> = (0..THREADS)
        .map(|t| {
            let (bound, go) = (Arc::clone(&bound), Arc::clone(&go));
            std::thread::spawn(move || {
                let p = prof_core::installed().expect("установлен");
                // Кольцо заводится зоной, пока учёт памяти выключен.
                let zone = p.zone(
                    &SLOT,
                    Location::new("grower", file!(), line!(), "record_growth"),
                );
                let pool = prof_core::pool!("record_growth.pool");
                let base = 0x1000_0000usize * (t + 1);
                bound.wait();
                go.wait();
                for i in 0..PAIRS {
                    let ptr = base + i * 16;
                    pool.record_alloc(ptr, 16);
                    pool.record_free(ptr);
                    if i % BATCH == BATCH - 1 {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                }
                drop(zone);
            })
        })
        .collect();
    bound.wait();
    mem::set_enabled(true);
    go.wait();
    for w in workers {
        w.join().unwrap();
    }
    assert!(profiler.remove_sink(sink));
    let stats = profiler.recorder_stats();
    assert_eq!(
        stats.dropped_events, before.dropped_events,
        "раунд {round}: потери производителей {stats:?}"
    );
    assert!(
        stats.grown_rings >= before.grown_rings + THREADS,
        "{stats:?}"
    );
    let file = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    let capture = export::load_capture(&file).unwrap();
    assert!(
        capture.integrity().is_complete(),
        "раунд {round}: {:?}",
        capture.integrity()
    );
    assert_eq!(capture.zone_count(), THREADS, "раунд {round}: зоны потоков");
    let totals = capture.mem().totals();
    assert_eq!(
        (totals.allocs, totals.frees),
        ((THREADS * PAIRS) as u64, (THREADS * PAIRS) as u64),
        "раунд {round}: события памяти в файле"
    );
}

#[test]
fn growing_rings_are_followed_by_a_running_collector() {
    let p = prof_core::install(
        Profiler::builder()
            .clock(ClockSource::Instant)
            .memory_budget(1 << 30)
            .enabled(true)
            .background_collector()
            .build(),
    )
    .expect("установка");
    for round in 0..ROUNDS {
        run(&p, round);
    }
}
