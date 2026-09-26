//! Заведение таблицы стеков процесса не трогает её страницы: ≈ 21 МиБ
//! таблицы выделяются обнулёнными у ОС (`src/zeroed.rs`), рабочий набор
//! растёт по мере заполнения. Раньше заведение писало нули во все
//! страницы: ≈ 19 МиБ рабочего набора и ≈ 4 мс на первом потоке (аудит
//! 5b). Свой процесс: таблица — одна на процесс.

#![cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]

use std::time::Instant;

use prof_stack::__test::working_set;

#[test]
fn creating_the_process_table_does_not_touch_its_pages() {
    assert!(
        prof_stack::table_if_ready().is_none(),
        "таблица ещё не заведена"
    );
    let before = working_set().expect("рабочий набор");
    let started = Instant::now();
    let t = prof_stack::table();
    let took = started.elapsed();
    let after = working_set().expect("рабочий набор");
    let grew = after.saturating_sub(before);
    eprintln!(
        "заведение таблицы: {took:?}, рабочий набор +{} КиБ",
        grew / 1024
    );
    assert!(
        grew < 2 << 20,
        "заведение таблицы тронуло страницы: +{} КиБ",
        grew / 1024
    );
    // Таблица рабочая: стеки заводятся и находятся.
    let id = t.intern(&[0x1000, 0x2000]);
    assert_ne!(id, 0);
    assert_eq!(t.intern(&[0x1000, 0x2000]), id);
}
