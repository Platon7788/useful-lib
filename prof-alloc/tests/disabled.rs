//! Выключенный учёт — нулевые события и одна загрузка флага: хук не
//! заходит дальше проверки слова (`ENABLED | MEMORY`) — счётчик входов в
//! медленный путь (фича `test-counters`) не растёт ни до установки
//! профайлера, ни при запрещённом учёте, ни при выключенной записи.
//! Свой процесс (глобальный аллокатор и установка — одни на процесс).

#![cfg(feature = "test-counters")]

use std::alloc::System;

use prof_alloc::{Config, ProfAlloc, hook_entries};
use prof_core::{Collector, Profiler};

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 8,
        sample_bytes: 0,
    },
);

#[inline(never)]
fn churn(n: usize) {
    for i in 0..n {
        let v = std::hint::black_box(vec![i as u8; 64 + i % 512]);
        drop(v);
    }
}

#[test]
fn disabled_accounting_is_one_load_and_zero_events() {
    // До установки профайлера.
    assert!(!prof_alloc::is_recording());
    let before = hook_entries();
    churn(10_000);
    assert_eq!(
        hook_entries(),
        before,
        "до установки — ни одного входа в хук"
    );

    let p = prof_core::install(Profiler::builder().enabled(true).build()).unwrap();
    let mut col = Collector::new(p.clone());
    col.update();

    // Учёт запрещён: запись профайлера включена, хук — только загрузка.
    prof_alloc::set_enabled(false);
    col.update();
    let events = col.capture().mem().events().len();
    let base = hook_entries();
    churn(10_000);
    assert_eq!(
        hook_entries(),
        base,
        "учёт выключен — только загрузка слова"
    );
    col.update();
    col.update();
    assert_eq!(
        col.capture().mem().events().len(),
        events,
        "учёт выключен — ни одного события"
    );

    // Запись профайлера выключена — то же.
    prof_alloc::set_enabled(true);
    p.set_enabled(false);
    let base = hook_entries();
    churn(10_000);
    assert_eq!(
        hook_entries(),
        base,
        "запись выключена — только загрузка слова"
    );

    // Включено: хук работает, события есть.
    p.set_enabled(true);
    let base = hook_entries();
    churn(100);
    assert!(
        hook_entries() >= base + 200,
        "выделение и освобождение — два входа"
    );
    col.update();
    col.update();
    let m = col.capture().mem();
    assert!(m.events().len() >= events + 200, "{}", m.events().len());
}
