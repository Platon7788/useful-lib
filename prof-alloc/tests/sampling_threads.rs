//! Семплинг по байтам: первое выделение каждого потока — не образец
//! наверняка (оценка несмещённа и для потоков с одним выделением). Свой
//! процесс — см. `sampling.rs`.

use std::alloc::System;
use std::sync::OnceLock;

use prof_alloc::{Config, ProfAlloc};
use prof_core::{Collector, Profiler};

fn profiler() -> &'static Profiler {
    static P: OnceLock<Profiler> = OnceLock::new();
    P.get_or_init(|| {
        prof_core::install(Profiler::builder().enabled(true).build()).expect("установка")
    })
}

const SAMPLE: u64 = 64 * 1024;

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 8,
        sample_bytes: SAMPLE,
    },
);

/// Дефект аудита фазы 6 (п. 1): отсчёт потока не засевался до первого
/// выделения — первое выделение каждого потока было образцом всегда (200
/// потоков × 16 Б давали оценку 13 МБ вместо 3,2 КБ). Здесь 2000 потоков
/// по одному выделению 4 КиБ при шаге 64 КиБ: образцом становится
/// ≈ 6 % (1 − e^(−1/16)), оценка — в пределах статистического допуска от
/// 8 МиБ (прежде — ≈ 135 МБ, ×16).
#[test]
fn one_allocation_per_thread_is_estimated_without_bias() {
    let mut col = Collector::new(profiler().clone());
    col.set_retention(prof_core::Retention {
        max_age_ns: None,
        max_zones: None,
    });
    col.update();
    const THREADS: usize = 2000;
    const SIZE: usize = 4096;
    let me = prof_core::current_thread_id();
    for chunk in 0..THREADS / 100 {
        let workers: Vec<_> = (0..100)
            .map(|_| {
                std::thread::spawn(|| {
                    // Единственное выделение потока — живёт до конца теста.
                    let block: &'static mut [u8] = Box::leak(vec![7u8; SIZE].into_boxed_slice());
                    std::hint::black_box(block);
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
        if chunk % 4 == 3 {
            col.update();
        }
    }
    col.update();
    col.update();
    let m = col.capture().mem();
    let (samples, estimate) = m
        .events()
        .iter()
        .filter(|e| e.is_alloc() && e.size == SIZE as u64 && e.thread != me)
        .fold((0u64, 0u64), |(n, b), e| (n + 1, b + e.bytes));
    let actual = (THREADS * SIZE) as f64;
    let rel = (estimate as f64 - actual) / actual;
    // ≈ 121 образец: σ ≈ 9 %; допуск 40 % (> 4σ). Смещённый отсчёт давал
    // образец на каждый поток (+1500 %).
    assert!(
        rel.abs() < 0.4,
        "оценка {estimate} против {actual} (образцов {samples} из {THREADS})"
    );
    assert!(samples < (THREADS / 4) as u64, "образцов {samples}");
}
