//! Кольца потоков, пишущих учёт памяти (SPEC §4.3, обратная связь VectRE):
//! 8 потоков пула со стеками глубины 16 при настройках профайлера **по
//! умолчанию** — ноль потерь. Потоки завели кольца зонами (256 КиБ), пока
//! учёт был выключен; первое выделение при учёте пересаживает поток на
//! кольцо `mem_ring_bytes` (4 МиБ) на быстром пути `prof-fast` (фича
//! `fast` у dev-зависимости) — без разрыва потока: выделения внутри
//! открытой до роста зоны приписаны ей. Слива во время нагрузки нет —
//! весь объём должен поместиться в кольцо (в 256 КиБ он не помещается).
//! Свой процесс: глобальный аллокатор и установка — одни на процесс.

use std::alloc::System;
use std::sync::{Arc, Barrier};

use prof_alloc::{Config, ProfAlloc};
use prof_core::{Capture, Location, LocationSlot, Profiler};

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 16,
        sample_bytes: 0,
    },
);

const THREADS: usize = 8;
/// Выделений (и освобождений) на поток: ≈ 11 слов пара — 220 Ki слов на
/// поток, в 4 МиБ (512 Ki слов) без слива.
const ALLOCS: usize = 20_000;

/// Разные стеки: глубина рекурсии от номера.
#[inline(never)]
fn alloc_at(depth: usize, size: usize) -> Vec<u8> {
    if depth == 0 {
        std::hint::black_box(vec![0u8; size])
    } else {
        std::hint::black_box(alloc_at(depth - 1, size))
    }
}

#[test]
fn eight_pool_threads_with_stacks_lose_nothing_by_default() {
    let p = prof_core::install(Profiler::builder().enabled(true).build()).expect("установка");
    prof_alloc::set_enabled(false);

    static WORK: LocationSlot = LocationSlot::new();
    let bound = Arc::new(Barrier::new(THREADS + 1));
    let go = Arc::new(Barrier::new(THREADS + 1));
    let done = Arc::new(Barrier::new(THREADS + 1));
    let workers: Vec<_> = (0..THREADS)
        .map(|t| {
            let (bound, go, done) = (Arc::clone(&bound), Arc::clone(&go), Arc::clone(&done));
            std::thread::Builder::new()
                .name(format!("pool-{t}"))
                .spawn(move || {
                    let p = prof_core::installed().expect("установлен");
                    let zone = p.zone(&WORK, Location::new("pool-work", file!(), line!(), "ring"));
                    bound.wait();
                    go.wait();
                    for i in 0..ALLOCS {
                        drop(alloc_at(i % 7, 16 + (i * 13 + t) % 200));
                    }
                    drop(zone);
                    // Выход потока — после сверки: кольца ещё открыты.
                    done.wait();
                })
                .unwrap()
        })
        .collect();
    bound.wait();
    prof_alloc::set_enabled(true);
    go.wait();
    done.wait();

    let stats = p.recorder_stats();
    assert_eq!(stats.dropped_events, 0, "{stats:?}");
    assert!(stats.grown_rings >= THREADS, "{stats:?}");
    assert!(stats.fast_path, "быстрый путь prof-fast");
    let c = {
        // Приём снимка — память профайлера, не программы.
        let _q = prof_alloc::quiet();
        let mut c = Capture::new();
        c.ingest(&p.sync());
        c
    };
    for w in workers {
        w.join().unwrap();
    }
    assert!(c.integrity().is_complete(), "{:?}", c.integrity());
    assert!(
        c.mem().integrity().is_complete(),
        "{:?}",
        c.mem().integrity()
    );
    let work = c
        .mem()
        .callsites()
        .find(|(id, _)| c.location(*id).is_some_and(|l| l.name == "pool-work"))
        .map(|(_, m)| m)
        .expect("выделения внутри зоны");
    assert!(work.allocs >= (THREADS * ALLOCS) as u64, "{work:?}");
    assert_eq!(
        c.mem().events().iter().any(|e| e.stack != 0),
        prof_alloc::callstacks_supported(),
        "выделения со стеками — где они поддержаны"
    );
}
