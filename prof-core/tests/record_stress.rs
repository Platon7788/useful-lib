//! Запись в файл при фоновом коллекторе: много коротких потоков, первая
//! запись потока после сна коллектора, учёт памяти (VectRE RV-F4, п. 3:
//! «один прогон `record_to_file` потерял почти всё»). Каждый раунд —
//! новый файл: ни одной потери, в файле — все зоны всех потоков.
//!
//! Свой процесс: установка одна (нужна пулам учёта памяти).

use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use prof_core::{ClockSource, Location, LocationSlot, Profiler, export, mem};

const ROUNDS: usize = 2;
const WAVES: usize = 4;
const THREADS: usize = 24;
const ZONES: usize = 40;
const PAIRS: usize = 25;

static SLOT: LocationSlot = LocationSlot::new();

fn temp_file(round: usize) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "prof-core-stress-{round}-{}-{nanos}.prof",
        std::process::id()
    ))
}

fn run(profiler: &Profiler, round: usize, with_memory: bool) {
    let path = temp_file(round);
    let sink = profiler.record_to_file(&path).expect("файл");
    mem::set_enabled(with_memory);
    let before = profiler.recorder_stats().dropped_events;
    for wave in 0..WAVES {
        let start = Arc::new(Barrier::new(THREADS));
        let workers: Vec<_> = (0..THREADS)
            .map(|t| {
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    let p = prof_core::installed().expect("установлен");
                    let pool = prof_core::pool!("record_stress.pool");
                    // Шаг — с запасом на адреса потока (16 КБ), а сумма для
                    // всех потоков помещается и в 32-битный адрес.
                    let base = 0x0100_0000usize * (t + 1);
                    start.wait();
                    for z in 0..ZONES {
                        let _zone = p.zone(
                            &SLOT,
                            Location::new("stress", file!(), line!(), "record_stress"),
                        );
                        if with_memory {
                            for i in 0..PAIRS {
                                let ptr = base + (z * PAIRS + i) * 16;
                                pool.record_alloc(ptr, 16);
                                pool.record_free(ptr);
                            }
                        }
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        // Пауза: коллектор доходит до сна без таймера, следующая волна
        // будит его первой записью нового потока.
        if wave % 2 == 0 {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    assert!(profiler.remove_sink(sink));
    let stats = profiler.recorder_stats();
    assert_eq!(
        stats.dropped_events, before,
        "раунд {round}: потери производителей {stats:?}"
    );
    let file = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    let capture = export::load_capture(&file).unwrap();
    assert_eq!(
        capture.zone_count(),
        WAVES * THREADS * ZONES,
        "раунд {round}: в файле все зоны ({:?})",
        capture.integrity()
    );
    assert!(
        capture.integrity().is_complete(),
        "{:?}",
        capture.integrity()
    );
}

#[test]
fn record_to_file_with_short_lived_threads_loses_nothing() {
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
        run(&p, round, round % 2 == 1);
    }
}
