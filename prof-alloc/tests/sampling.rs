//! Семплинг по байтам из `Config`: оценка занятой памяти по образцам с
//! весами, событий — на порядки меньше выделений, освобождения — только
//! образцов, стеки — только у образцов. Свой процесс и один тест: образец,
//! выделенный соседним тестом до начала истории, освободился бы при ней, и
//! счётчик сирот перестал бы быть строгим.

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

#[test]
fn byte_sampling_estimates_live_memory_from_few_weighted_samples() {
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
