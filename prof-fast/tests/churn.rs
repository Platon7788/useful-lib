//! Стресс со сменой потоков: потоки привязывают полосу к своим кольцам,
//! пишут зоны и завершаются, пока потребитель в другом потоке читает
//! кольца (протокол prof-core: `closed` до данных, `head` Acquire, `tail`
//! Release). Проверяется: каждое записанное начало дошло, по порядку и без
//! порванных записей; конец есть у каждой зоны, кроме посчитанных потерь
//! (`GAP.open_depth`, выход потока); каждое кольцо закрыто выходом потока.
//!
//! Под miri — меньше потоков и зон (`cargo +nightly miri test -p prof-fast`).
#![cfg(not(loom))]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use prof_fast::lane::{self, Begin};
use prof_fast::{Clock, Layout, Producer, raw};

const LAYOUT: Layout = Layout {
    head: 0,
    tail: 8,
    dropped: 16,
    closed: 17,
    data: 24,
};

#[cfg(miri)]
const THREADS: usize = 6;
#[cfg(not(miri))]
const THREADS: usize = 128;
#[cfg(miri)]
const ZONES: u32 = 40;
#[cfg(not(miri))]
const ZONES: u32 = 20_000;
/// Маленькое кольцо — чтобы запись оборачивалась и упиралась в потребителя.
const DATA_WORDS: usize = 64;

fn memory() -> Arc<[AtomicU64]> {
    (0..LAYOUT.data + DATA_WORDS)
        .map(|_| AtomicU64::new(0))
        .collect()
}

/// Что потребитель узнал о кольце.
#[derive(Default)]
struct Seen {
    begins: u64,
    ends: u64,
    depth: i64,
    /// Зоны, закрытые записью `GAP` (их конец потерян).
    orphans: u64,
    closed: bool,
}

/// Прочитать опубликованное; `true` — кольцо закрыто и дочитано.
fn drain(mem: &[AtomicU64], tail: &mut u64, seen: &mut Seen) -> bool {
    let closed = mem[LAYOUT.closed].load(Ordering::Acquire) != 0;
    let head = mem[LAYOUT.head].load(Ordering::Acquire);
    assert!(
        head - *tail <= DATA_WORDS as u64,
        "непрочитанное переписано"
    );
    let mask = DATA_WORDS as u64 - 1;
    let word = |p: u64| mem[LAYOUT.data + (p & mask) as usize].load(Ordering::Relaxed);
    let mut p = *tail;
    while p < head {
        let h = word(p);
        let len = (h >> 8) & 0xFF;
        assert!(len >= 1 && p + 1 + len <= head, "порванная запись");
        let kind = (h & 0xFF) as u8;
        let aux = ((h >> 16) & 0xFFFF) as i64;
        match kind {
            raw::BEGIN => {
                assert_eq!(aux, seen.depth, "глубина начала");
                seen.begins += 1;
                seen.depth += 1;
            }
            raw::END => {
                assert_eq!(aux, seen.depth - 1, "глубина конца");
                seen.ends += 1;
                seen.depth -= 1;
            }
            raw::GAP => {
                // Открытых зон у производителя при возобновлении не больше,
                // чем видит потребитель: более глубокие потеряли конец.
                assert!(aux <= seen.depth, "GAP.open_depth");
                seen.orphans += (seen.depth - aux) as u64;
                seen.depth = aux;
            }
            other => panic!("неизвестная запись {other}"),
        }
        p += 1 + len;
    }
    *tail = head;
    mem[LAYOUT.tail].store(head, Ordering::Release);
    closed && mem[LAYOUT.head].load(Ordering::Acquire) == head
}

#[test]
fn threads_come_and_go_while_the_consumer_reads() {
    let rings: Arc<Mutex<Vec<Arc<[AtomicU64]>>>> = Arc::default();
    let done = Arc::new(AtomicBool::new(false));
    let consumer = {
        let (rings, done) = (Arc::clone(&rings), Arc::clone(&done));
        std::thread::spawn(move || {
            let mut states: Vec<(u64, Seen)> = Vec::new();
            let mut closed = 0;
            loop {
                let finished = done.load(Ordering::Acquire);
                let list = rings.lock().unwrap().clone();
                states.resize_with(list.len(), Default::default);
                for (mem, (tail, seen)) in list.iter().zip(&mut states) {
                    if !seen.closed && drain(mem, tail, seen) {
                        seen.closed = true;
                        closed += 1;
                    }
                }
                if finished && closed == list.len() {
                    return (states, list);
                }
                std::thread::yield_now();
            }
        })
    };
    let producers: Vec<_> = (0..THREADS)
        .map(|t| {
            let rings = Arc::clone(&rings);
            std::thread::spawn(move || {
                let mem = memory();
                rings.lock().unwrap().push(Arc::clone(&mem));
                lane::bind(Producer::new(mem, LAYOUT).unwrap(), Clock::Tsc).unwrap();
                let mut written = 0u64;
                for n in 0..ZONES {
                    let id = (t as u32) << 16 | n;
                    if let Begin::Open(outer) = lane::zone_begin(id, 0) {
                        written += 1;
                        if let Begin::Open(inner) = lane::zone_begin(id, 0) {
                            written += 1;
                            lane::zone_end(inner);
                        }
                        lane::zone_end(outer);
                    }
                }
                assert_eq!(lane::depth(), 0);
                written
                // Выход потока закрывает кольцо (полоса уничтожается).
            })
        })
        .collect();
    let written: u64 = producers.into_iter().map(|p| p.join().unwrap()).sum();
    done.store(true, Ordering::Release);
    let (states, rings) = consumer.join().unwrap();
    assert_eq!(states.len(), THREADS);
    let begins: u64 = states.iter().map(|(_, s)| s.begins).sum();
    let dropped: u64 = rings
        .iter()
        .map(|m| m[LAYOUT.dropped].load(Ordering::Relaxed))
        .sum();
    assert_eq!(begins, written, "каждое записанное начало дошло");
    for (_, s) in &states {
        assert!(s.closed);
        // Потерянное начало не пишет конца; потерянный конец закрывает
        // `GAP.open_depth`, а если после потери записей не было — выход
        // потока (зоны, открытые к закрытию кольца, анализ закрывает сам).
        assert!(s.depth >= 0);
        assert_eq!(s.begins, s.ends + s.orphans + s.depth as u64);
    }
    // Попытано 2 зоны на итерацию; потерянные начала и концы посчитаны.
    assert!(written + dropped >= u64::from(ZONES) * THREADS as u64);
}
