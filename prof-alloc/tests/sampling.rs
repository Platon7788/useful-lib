//! Семплинг по байтам из `Config`: оценка занятой памяти по образцам с
//! весами, событий — на порядки меньше выделений, освобождения — только
//! образцов, стеки — только у образцов; первое выделение каждого потока
//! — не образец наверняка (оценка несмещённа и для потоков с одним
//! выделением). Свой процесс; тесты файла идут по одному.

use std::alloc::System;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use prof_alloc::{Config, ProfAlloc};
use prof_core::{Collector, Profiler};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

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

#[test]
fn byte_sampling_estimates_live_memory_from_few_weighted_samples() {
    let _s = serial();
    let mut col = Collector::new(profiler().clone());
    col.set_retention(prof_core::Retention {
        max_age_ns: None,
        max_zones: None,
    });
    col.update();
    let before = col.capture().mem().live_bytes();
    let n = 40_000usize;
    let mut kept: Vec<Box<[u8; 1024]>> = Vec::with_capacity(n);
    for _ in 0..n {
        kept.push(Box::new([3u8; 1024]));
        if kept.len().is_multiple_of(4096) {
            col.update();
        }
    }
    col.update();
    col.update();
    let m = col.capture().mem();
    assert!(m.is_sampled());
    assert_eq!(m.sample_bytes(), SAMPLE);
    let actual = (n * 1024) as f64;
    let est = (m.live_bytes() - before) as f64;
    assert!(
        (est - actual).abs() / actual < 0.2,
        "оценка {est:.0} против {actual:.0}"
    );
    let samples = m.events().iter().filter(|e| e.is_alloc()).count();
    assert!(
        samples < n / 20,
        "образцов ≈ {} (n·1 КиБ / 64 КиБ), а не {n}: {samples}",
        n * 1024 / SAMPLE as usize
    );
    assert!(
        m.events()
            .iter()
            .filter(|e| e.is_alloc() && e.size == 1024)
            .all(|e| e.stack != 0 || !prof_alloc::callstacks_supported()),
        "у образцов — стеки"
    );
    let frees_before = m.totals().frees;
    drop(kept);
    col.update();
    col.update();
    let m = col.capture().mem();
    assert!(
        m.totals().frees - frees_before < (n / 20) as u64,
        "освобождения — только образцов"
    );
    let left = m.live_bytes().saturating_sub(before) as f64;
    assert!(
        left < actual * 0.05,
        "после освобождения осталось {left:.0}"
    );
    let i = m.integrity();
    assert_eq!(i.unknown_frees + i.pre_start_frees, 0, "{i:?}");
}

/// Дефект аудита фазы 6 (п. 1): отсчёт потока не засевался до первого
/// выделения — первое выделение каждого потока было образцом всегда (200
/// потоков × 16 Б давали оценку 13 МБ вместо 3,2 КБ). Здесь 2000 потоков
/// по одному выделению 4 КиБ при шаге 64 КиБ: образцом становится
/// ≈ 6 % (1 − e^(−1/16)), оценка — в пределах статистического допуска от
/// 8 МиБ (прежде — ≈ 135 МБ, ×16).
#[test]
fn one_allocation_per_thread_is_estimated_without_bias() {
    let _s = serial();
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
