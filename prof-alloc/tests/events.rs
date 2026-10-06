//! Событийность с учётом памяти (SPEC §4.2): простой — ноль пробуждений
//! коллектора, хотя сам коллектор (и слив, и синки) выделяет память —
//! его потоки «тихие»; выделение программы после сна будит коллектор, как
//! любая запись; выход потоков с выделениями и освобождениями в
//! деструкторах TLS — без паник и взаимоблокировок, с учётом.

use std::alloc::System;
use std::cell::RefCell;
use std::time::{Duration, Instant};

use prof_alloc::{Config, ProfAlloc};
use prof_core::{Collector, Profiler};

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 12,
        sample_bytes: 0,
    },
);

fn profiler() -> &'static Profiler {
    static P: std::sync::OnceLock<Profiler> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let p = Profiler::builder()
            .enabled(true)
            // 16 колец памяти по 4 МиБ плюс кольца тестового потока и
            // бэклог коллектора: проверяем TLS, а не drop-oldest бюджета.
            .memory_budget(128 << 20)
            .background_collector()
            .build();
        prof_core::install(p).unwrap()
    })
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Дождаться сна коллектора: счётчик пробуждений стоит 200 мс.
fn settle(p: &Profiler) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = p.recorder_stats().collector_wakeups;
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let now = p.recorder_stats().collector_wakeups;
        if now == last {
            return now;
        }
        assert!(
            Instant::now() < deadline,
            "коллектор не уснул: учёт памяти крутит его"
        );
        last = now;
    }
}

#[test]
fn idle_with_memory_accounting_sleeps_and_an_allocation_wakes_it() {
    let _s = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let p = profiler();
    let (sink, rx) = prof_core::ChannelSink::new();
    let sink_id = p.add_sink(Box::new(sink));
    std::hint::black_box(vec![1u8; 100]);
    rx.recv_timeout(Duration::from_secs(5)).expect("слив");
    // Снимки принимаем в «тихом» участке: их освобождение — память
    // профайлера, не программы.
    let drain_quiet = |rx: &std::sync::mpsc::Receiver<prof_core::Snapshot>| {
        let _q = prof_alloc::quiet();
        while rx.try_recv().is_ok() {}
    };
    let parked = settle(p);
    drain_quiet(&rx);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        p.recorder_stats().collector_wakeups,
        parked,
        "учёт памяти включён, программа молчит — коллектор спит без таймера"
    );
    // Выделение из другого потока будит.
    std::thread::spawn(|| {
        std::hint::black_box(Box::leak(Box::new([0u8; 256])));
    })
    .join()
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let woke = loop {
        let s = {
            let _q = prof_alloc::quiet();
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        };
        let Ok(s) = s else { break false };
        let _q = prof_alloc::quiet();
        let memory = s.blocks.iter().any(|b| {
            b.reader().is_ok_and(|r| {
                r.flatten()
                    .any(|rec| matches!(rec, prof_core::format::Record::MemAlloc { .. }))
            })
        });
        if memory {
            break true;
        }
    };
    assert!(woke, "выделение после сна не разбудило коллектор");
    assert!(p.recorder_stats().collector_wakeups > parked);
    // Общий профайлер живёт дольше теста: синк и накопленные снимки
    // не должны удерживать его бюджет в следующем тесте.
    let _q = prof_alloc::quiet();
    assert!(p.remove_sink(sink_id));
    drop(rx);
}

thread_local! {
    /// Деструктор TLS выделяет и освобождает.
    static LATE: RefCell<Late> = const { RefCell::new(Late(Vec::new())) };
}

// Боксы нарочно: каждое значение — отдельное выделение кучи.
#[allow(clippy::vec_box)]
struct Late(Vec<Box<[u8; 32]>>);

impl Drop for Late {
    fn drop(&mut self) {
        // Выделение и освобождение в деструкторе TLS.
        let extra = Box::new([9u8; 32]);
        self.0.push(extra);
        self.0.clear();
    }
}

#[test]
fn threads_exiting_with_allocations_in_tls_destructors_are_accounted() {
    let _s = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let p = profiler();
    let mut col = Collector::new(p.clone());
    col.update();
    let before = {
        let m = col.capture().mem();
        (m.totals().allocs, m.totals().frees)
    };
    let threads: Vec<_> = (0..16)
        .map(|t| {
            std::thread::spawn(move || {
                let mut kept = Vec::new();
                for i in 0..500usize {
                    let b = vec![t as u8; 16 + (i % 64)];
                    if i % 5 == 0 {
                        kept.push(b);
                    }
                }
                LATE.with(|l| l.borrow_mut().0.push(Box::new([1u8; 32])));
                drop(kept);
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    // Коллектор сливает хвосты вышедших потоков сам.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        col.update();
        let m = col.capture().mem();
        // Выделения могут прийти раньше освобождений из хвоста TLS.
        // Ждём обе границы, иначе проверка frees зависит от расписания.
        if m.totals().allocs - before.0 >= 16 * 502 && m.totals().frees - before.1 >= 16 * 500 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "хвосты потоков не дошли: allocs={}, frees={}, integrity={:?}",
            m.totals().allocs - before.0,
            m.totals().frees - before.1,
            m.integrity(),
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let m = col.capture().mem();
    assert!(
        m.totals().frees - before.1 >= 16 * 500,
        "освобождения, в том числе в деструкторах TLS: {}",
        m.totals().frees - before.1
    );
    assert_eq!(m.integrity().missed_frees, 0);
    assert_eq!(m.integrity().dropped_events, 0);
    assert_eq!(m.integrity().lost_blocks, 0);
}
