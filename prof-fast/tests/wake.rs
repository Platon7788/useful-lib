//! Проверка бита «потребитель спит» самой полосой (`prof_fast::armed`):
//! каждая опубликованная запись (начало, конец, готовая запись) при
//! поднятом [`armed::SLEEPING`] зовёт обработчик пробуждения — сразу, а не
//! при следующей записи; без бита — не зовёт. Отдельный бинарник: слово и
//! обработчик — на весь процесс.
#![cfg(not(loom))]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use prof_fast::armed::{self, WORD};
use prof_fast::lane::{self, Begin};
use prof_fast::{Clock, Layout, Producer, raw};

const LAYOUT: Layout = Layout {
    head: 0,
    tail: 8,
    dropped: 16,
    closed: 17,
    data: 24,
};

static WAKES: AtomicU64 = AtomicU64::new(0);

fn wake() {
    WAKES.fetch_add(1, Ordering::SeqCst);
}

fn wakes() -> u64 {
    WAKES.load(Ordering::SeqCst)
}

#[test]
fn every_published_write_checks_the_sleep_bit() {
    assert!(armed::set_wake(wake));
    assert!(!armed::set_wake(wake), "второй раз не ставится");
    let mem: Arc<[AtomicU64]> = (0..LAYOUT.data + 1024).map(|_| AtomicU64::new(0)).collect();
    lane::bind(Producer::new(Arc::clone(&mem), LAYOUT).unwrap(), Clock::Tsc).unwrap();
    let head = || mem[LAYOUT.head].load(Ordering::Acquire);

    // Потребитель не спит (запись включена и выключена) — обработчик молчит.
    for word in [0, armed::ENABLED] {
        WORD.store(word, Ordering::SeqCst);
        let Begin::Open(d) = lane::zone_begin(1, 0) else {
            panic!("зона не открылась");
        };
        lane::zone_end(d);
        assert_eq!(
            lane::write(&[raw::header(raw::BEGIN, 1, 0, 2), 1], 1),
            Ok(true)
        );
    }
    assert_eq!(wakes(), 0);

    // Спит: будит каждая запись, и к моменту вызова она уже опубликована
    // (начало долгой зоны не ждёт её конца).
    WORD.store(armed::ENABLED | armed::SLEEPING, Ordering::SeqCst);
    let before = head();
    let Begin::Open(d) = lane::zone_begin(1, 0) else {
        panic!("зона не открылась");
    };
    assert_eq!(wakes(), 1, "начало зоны будит сразу");
    assert!(head() > before, "начало опубликовано до пробуждения");
    lane::zone_end(d);
    assert_eq!(wakes(), 2, "конец зоны будит");
    assert_eq!(
        lane::write(&[raw::header(raw::BEGIN, 1, 0, 2), 1], 1),
        Ok(true)
    );
    assert_eq!(wakes(), 3, "готовая запись будит");
    // Медленный путь конца (внутренняя зона забыта — её конец
    // синтезируется): тоже будит.
    let Begin::Open(outer) = lane::zone_begin(1, 0) else {
        panic!("зона не открылась");
    };
    let Begin::Open(_inner) = lane::zone_begin(1, 0) else {
        panic!("зона не открылась");
    };
    assert_eq!(wakes(), 5);
    lane::zone_end(outer);
    assert_eq!(wakes(), 6);
    assert_eq!(lane::depth(), 0);

    WORD.store(0, Ordering::SeqCst);
    drop(lane::unbind());
}
