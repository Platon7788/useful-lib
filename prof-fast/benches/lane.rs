//! Пол быстрого пути без prof-core: чтение TSC и пара `zone_begin` /
//! `zone_end` на привязанной полосе (без макроса, состояния колсайта и
//! проверки `is_armed`). `cargo bench -p prof-fast`.
//!
//! У каждого потока замера — своё кольцо (SPSC); общий фоновый поток только
//! возвращает место (`tail = head`), поэтому замер — путь записи, а не путь
//! потери.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use divan::{Bencher, black_box};
use prof_fast::lane::{self, Begin};
use prof_fast::{Clock, Layout, Producer, tsc};

const LAYOUT: Layout = Layout {
    head: 0,
    tail: 8,
    dropped: 16,
    closed: 17,
    data: 24,
};

fn main() {
    divan::main();
}

/// Кольца потоков замера; фоновый поток возвращает в них место.
fn rings() -> &'static Mutex<Vec<Arc<[AtomicU64]>>> {
    static RINGS: OnceLock<Mutex<Vec<Arc<[AtomicU64]>>>> = OnceLock::new();
    RINGS.get_or_init(|| {
        std::thread::spawn(|| {
            loop {
                let list = rings().lock().map(|l| l.clone()).unwrap_or_default();
                for m in &list {
                    let head = m[LAYOUT.head].load(Ordering::Acquire);
                    m[LAYOUT.tail].store(head, Ordering::Release);
                }
                std::thread::yield_now();
            }
        });
        Mutex::new(Vec::new())
    })
}

/// Привязать полосу потока к своему кольцу на 1 Mi слов (один раз).
fn ensure_bound() {
    thread_local! {
        static BOUND: Cell<bool> = const { Cell::new(false) };
    }
    if BOUND.get() {
        return;
    }
    let mem: Arc<[AtomicU64]> = (0..LAYOUT.data + (1 << 20))
        .map(|_| AtomicU64::new(0))
        .collect();
    if let Ok(mut list) = rings().lock() {
        list.push(Arc::clone(&mem));
    }
    let _ = lane::unbind();
    let producer = Producer::new(mem, LAYOUT).expect("раскладка");
    lane::bind(producer, Clock::Tsc).expect("привязка");
    BOUND.set(true);
}

#[divan::bench]
fn tsc_now() -> u64 {
    tsc::now()
}

#[divan::bench(threads = [1, 8, 32], sample_size = 2000)]
fn zone_pair(b: Bencher) {
    b.bench(|| {
        ensure_bound();
        if let Begin::Open(d) = lane::zone_begin(black_box(7), 0) {
            lane::zone_end(d);
        }
    });
}

/// Пол пары: два чтения TSC подряд (без записи).
#[divan::bench]
fn tsc_pair() -> (u64, u64) {
    (black_box(tsc::now()), black_box(tsc::now()))
}
