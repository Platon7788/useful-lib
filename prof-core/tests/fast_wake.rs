//! Быстрый путь `prof-fast` и спящий коллектор: проверку бита «спит»
//! после публикации делает сама полоса (`prof_fast::armed`), а будит
//! коллектор установленного профайлера обработчик prof-core. Начало долгой
//! зоны доходит до потребителя, пока зона ещё открыта; её конец, отметка
//! кадра и график тоже будят спящий коллектор.
//!
//! Отдельный процесс: `install` один на процесс.
#![cfg(all(feature = "fast", feature = "enabled", not(loom)))]

use std::sync::mpsc;
use std::time::{Duration, Instant};

use prof_core::{ChannelSink, Profiler, Snapshot};

/// Дождаться, пока коллектор уснёт: счётчик пробуждений не меняется
/// 150 мс подряд.
fn settle(p: &Profiler) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last = p.recorder_stats().collector_wakeups;
    loop {
        std::thread::sleep(Duration::from_millis(150));
        let now = p.recorder_stats().collector_wakeups;
        if now == last {
            return;
        }
        assert!(Instant::now() < deadline, "коллектор не уснул");
        last = now;
    }
}

/// Дождаться слива с событиями потоков (без `flush`: данные должен
/// довезти сам коллектор).
fn expect_thread_data(rx: &mpsc::Receiver<Snapshot>, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let s = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| panic!("{what}: запись не разбудила спящий коллектор"));
        if s.blocks.iter().any(|b| b.stream_id != 0) {
            return;
        }
    }
}

#[test]
fn fast_path_writes_wake_the_sleeping_collector() {
    let p = prof_core::install(
        Profiler::builder()
            .enabled(true)
            .fast_path(true)
            .background_collector()
            .build(),
    )
    .unwrap_or_else(|_| panic!("install в этом процессе — один"));
    assert!(p.uses_fast_path(), "установленный пишет быстрым путём");
    let (sink, rx) = ChannelSink::new();
    let _ = p.add_sink(Box::new(sink));

    // Полоса потока привязывается первой записью.
    drop(prof_core::profile_scope!("fast_wake.bind"));
    expect_thread_data(&rx, "первая запись");

    // Поток-писатель: привязывает полосу заранее и живёт до конца теста —
    // ни привязка нового кольца, ни выход потока не будят коллектор
    // вместо проверяемой записи.
    let (cmd_tx, cmd_rx) = mpsc::channel::<u8>();
    let (ack_tx, ack_rx) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        drop(prof_core::profile_scope!("fast_wake.warmup"));
        ack_tx.send(()).unwrap();
        let mut zone = None;
        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                0 => zone = Some(prof_core::profile_scope!("fast_wake.long")),
                1 => zone = None,
                _ => break,
            }
            ack_tx.send(()).unwrap();
        }
        drop(zone);
    });
    ack_rx.recv().unwrap();

    // Долгая зона: начало видно, пока она открыта.
    settle(&p);
    while rx.try_recv().is_ok() {}
    cmd_tx.send(0).unwrap();
    ack_rx.recv().unwrap();
    expect_thread_data(&rx, "начало долгой зоны");

    // Конец той же зоны после нового сна.
    settle(&p);
    while rx.try_recv().is_ok() {}
    cmd_tx.send(1).unwrap();
    ack_rx.recv().unwrap();
    expect_thread_data(&rx, "конец долгой зоны");
    cmd_tx.send(2).unwrap();
    worker.join().unwrap();

    // Готовые записи полосы (кадр, график) — тоже.
    for (what, write) in [
        (
            "кадр",
            Box::new(|| prof_core::profile_frame!("fast_wake.frame")) as Box<dyn Fn()>,
        ),
        (
            "график",
            Box::new(|| prof_core::profile_plot!("fast_wake.plot", 1.0)),
        ),
    ] {
        settle(&p);
        while rx.try_recv().is_ok() {}
        write();
        expect_thread_data(&rx, what);
    }
    p.shutdown();
}
