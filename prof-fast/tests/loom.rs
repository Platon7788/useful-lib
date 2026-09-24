//! Модельная проверка (loom) производителя `prof_fast::Producer` против
//! потребителя с протоколом prof-core (`RingReader`): публикация слов
//! (`head` Release / Acquire), возврат места (`tail`), оборот кольца,
//! закрытие при `drop` производителя, счёт потерь при полном кольце.
//!
//! ```text
//! RUSTFLAGS="--cfg loom" cargo test -p prof-fast --test loom --release
//! LOOM_MAX_PREEMPTIONS=3 RUSTFLAGS="--cfg loom" cargo test -p prof-fast --test loom --release
//! ```
//!
//! Без `--cfg loom` файл пуст.
#![cfg(loom)]

use std::sync::Arc;

use loom::sync::atomic::{AtomicU64, Ordering};
use loom::thread;
use prof_fast::{Layout, Producer};

/// Раскладка prof-core в миниатюре: данные — 4 слова.
const LAYOUT: Layout = Layout {
    head: 0,
    tail: 1,
    dropped: 2,
    closed: 3,
    data: 4,
};
const DATA: u64 = 4;

/// Пары `(n, n ^ MAGIC)` — порванную запись видно.
const MAGIC: u64 = 0xA5A5_0000_0000_5A5A;

fn memory() -> Arc<[AtomicU64]> {
    (0..LAYOUT.data + DATA as usize)
        .map(|_| AtomicU64::new(0))
        .collect()
}

/// Потребитель с протоколом `prof_core::ring::RingReader`: `closed` —
/// до данных, `head` — Acquire, слова — Relaxed, `tail` — Release.
fn consume_all(mem: &Arc<[AtomicU64]>) -> (Vec<u64>, u64) {
    let mut got = Vec::new();
    let mut tail = 0u64;
    loop {
        let closed = mem[LAYOUT.closed].load(Ordering::Acquire) != 0;
        let head = mem[LAYOUT.head].load(Ordering::Acquire);
        let n = head - tail;
        assert!(n <= DATA, "производитель переписал непрочитанное");
        assert_eq!(n % 2, 0, "опубликована половина записи");
        let mut p = tail;
        while p < head {
            let a = mem[LAYOUT.data + (p % DATA) as usize].load(Ordering::Relaxed);
            let b = mem[LAYOUT.data + ((p + 1) % DATA) as usize].load(Ordering::Relaxed);
            assert_eq!(b, a ^ MAGIC, "порванная запись");
            got.push(a);
            p += 2;
        }
        tail = head;
        mem[LAYOUT.tail].store(tail, Ordering::Release);
        if closed && mem[LAYOUT.head].load(Ordering::Acquire) == tail {
            let dropped = mem[LAYOUT.dropped].load(Ordering::Relaxed);
            return (got, dropped);
        }
        thread::yield_now();
    }
}

#[test]
fn records_arrive_whole_and_in_order_across_wraparound() {
    loom::model(|| {
        let mem = memory();
        let producer = {
            let mem = Arc::clone(&mem);
            thread::spawn(move || {
                let mut p = Producer::new(mem, LAYOUT).unwrap();
                let mut sent = Vec::new();
                // Три записи по 2 слова в 4 слова данных: третья — оборот.
                for n in 1..=3u64 {
                    if p.try_push2(n, n ^ MAGIC) {
                        sent.push(n);
                    } else {
                        p.add_dropped(1);
                    }
                }
                sent
                // `p` уходит — кольцо закрыто.
            })
        };
        let (got, dropped) = consume_all(&mem);
        let sent = producer.join().unwrap();
        assert_eq!(got, sent, "получено ровно отправленное, по порядку");
        assert_eq!(dropped as usize, 3 - sent.len(), "потери посчитаны");
    });
}

#[test]
fn reserve_put_publish_is_atomic_for_the_consumer() {
    loom::model(|| {
        let mem = memory();
        let producer = {
            let mem = Arc::clone(&mem);
            thread::spawn(move || {
                let mut p = Producer::new(mem, LAYOUT).unwrap();
                let mut sent = 0;
                for n in 1..=2u64 {
                    if p.reserve(2) {
                        p.put(0, n);
                        p.put(1, n ^ MAGIC);
                        p.publish(2);
                        sent += 1;
                    }
                }
                sent
            })
        };
        let (got, _) = consume_all(&mem);
        let sent = producer.join().unwrap();
        assert_eq!(got.len(), sent);
    });
}
