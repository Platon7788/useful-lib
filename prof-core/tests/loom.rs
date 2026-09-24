//! Модельная проверка (loom) кольца потока и бюджета: публикация слов
//! (`head` Release/Acquire), возврат места (`tail`), закрытие кольца при
//! выходе потока (слив хвоста), счёт потерь при полном кольце, бюджет с
//! гарантированным минимумом.
//!
//! Запуск (атомики кольца под `--cfg loom` — модельные, кольцо — 4 слова):
//!
//! ```text
//! RUSTFLAGS="--cfg loom" cargo test -p prof-core --test loom --release
//! # глубже (дольше):
//! LOOM_MAX_PREEMPTIONS=3 RUSTFLAGS="--cfg loom" cargo test -p prof-core --test loom --release
//! ```
//!
//! Без `--cfg loom` файл пуст. Другие тесты под `--cfg loom` не запускайте:
//! модельные атомики вне `loom::model` паникуют.
#![cfg(loom)]

use std::sync::Arc;

use loom::thread;
use prof_core::raw::Words;
use prof_core::ring::{Budget, MIN_RING_WORDS, RingReader, RingWriter, ThreadRing};

/// Записи производителя: пары `(n, n ^ MAGIC)` — порванную пару видно.
const MAGIC: u64 = 0xA5A5_0000_0000_5A5A;

fn record(n: u64) -> (u64, u64) {
    (n, n ^ MAGIC)
}

/// Потребитель читает всё до закрытия кольца; проверяет порядок и
/// целостность пар. Возвращает прочитанные номера.
fn consume_all(mut reader: RingReader) -> Vec<u64> {
    let mut got = Vec::new();
    loop {
        // `closed` — до данных: всё записанное до закрытия уже видно.
        let closed = reader.ring().is_closed();
        let view = reader.view();
        let n = view.len();
        assert_eq!(n % 2, 0, "опубликована половина записи");
        let mut i = 0;
        while i < n {
            let (a, b) = (view.at(i), view.at(i + 1));
            assert_eq!(b, a ^ MAGIC, "порванная запись");
            got.push(a);
            i += 2;
        }
        reader.consume(n);
        if closed && reader.is_drained() {
            return got;
        }
        thread::yield_now();
    }
}

#[test]
fn published_records_arrive_in_order_across_wraparound() {
    loom::model(|| {
        let ring = Arc::new(ThreadRing::new(MIN_RING_WORDS));
        assert_eq!(ring.capacity(), 4);
        let reader = RingReader::new(Arc::clone(&ring));
        let producer = {
            let ring = Arc::clone(&ring);
            thread::spawn(move || {
                let mut w = RingWriter::new(ring);
                let mut sent = Vec::new();
                // Три записи по 2 слова в кольцо на 4 слова: третья
                // пишется поверх прочитанного — оборот кольца.
                for n in 1..=3 {
                    let (a, b) = record(n);
                    if w.try_push2(a, b) {
                        sent.push(n);
                    } else {
                        w.add_dropped(1);
                    }
                }
                sent
                // `w` уходит — кольцо закрыто.
            })
        };
        let got = consume_all(reader);
        let sent = producer.join().unwrap();
        assert_eq!(got, sent, "потребитель видит ровно опубликованное");
        assert_eq!(
            ring.dropped(),
            3 - sent.len() as u64,
            "потери посчитаны: отправлено + потеряно = всего"
        );
    });
}

#[test]
fn closing_the_ring_publishes_the_tail() {
    loom::model(|| {
        let ring = Arc::new(ThreadRing::new(MIN_RING_WORDS));
        let producer = {
            let ring = Arc::clone(&ring);
            thread::spawn(move || {
                let mut w = RingWriter::new(ring);
                let (a, b) = record(7);
                assert!(w.try_push2(a, b), "пустое кольцо принимает запись");
                drop(w);
            })
        };
        let mut reader = RingReader::new(Arc::clone(&ring));
        // Потребитель заглядывает в произвольный момент; увидев `closed`,
        // обязан увидеть и запись.
        if ring.is_closed() {
            let view = reader.view();
            assert_eq!(view.len(), 2, "хвост закрытого кольца виден");
            assert_eq!(view.at(0), 7);
            reader.consume(2);
        }
        producer.join().unwrap();
        assert!(ring.is_closed());
    });
}

#[test]
fn producer_never_overwrites_unread_words() {
    loom::model(|| {
        let ring = Arc::new(ThreadRing::new(MIN_RING_WORDS));
        let reader = RingReader::new(Arc::clone(&ring));
        let producer = {
            let ring = Arc::clone(&ring);
            thread::spawn(move || {
                let mut w = RingWriter::new(ring);
                // Запись из 3 слов через reserve/put/publish (путь текста).
                for n in 1..=2u64 {
                    if w.reserve(2) {
                        w.put(0, n);
                        w.put(1, n ^ MAGIC);
                        w.publish(2);
                    } else {
                        w.add_dropped(1);
                    }
                }
            })
        };
        let got = consume_all(reader);
        producer.join().unwrap();
        // Всё, что прочитано, — целые записи по порядку (проверено в
        // `consume_all`), без повторов.
        let mut sorted = got.clone();
        sorted.dedup();
        assert_eq!(sorted, got);
        assert_eq!(got.len() as u64 + ring.dropped(), 2);
    });
}

#[test]
fn budget_hands_out_the_minimum_even_when_exhausted() {
    loom::model(|| {
        // Бюджет на одно минимальное кольцо; два потока просят по два.
        let min = MIN_RING_WORDS;
        let budget = Arc::new(Budget::new(min * 8));
        let spawn = |budget: Arc<Budget>| thread::spawn(move || budget.reserve_ring(min * 2, min));
        let a = spawn(Arc::clone(&budget));
        let b = spawn(Arc::clone(&budget));
        let (wa, _) = a.join().unwrap();
        let (wb, _) = b.join().unwrap();
        assert_eq!((wa, wb), (min, min), "оба получили минимум");
        assert_eq!(budget.used(), 2 * min * 8);
        assert_eq!(budget.overcommitted(), 1, "ровно один — сверх бюджета");
        budget.release(wa * 8);
        budget.release(wb * 8);
        assert_eq!(budget.used(), 0);
    });
}
