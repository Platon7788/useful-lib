//! Учёт памяти через транспорт: сливы, не влезающие в одно сообщение
//! `DATA` (много блоков потоков на слив), освобождения на другом потоке
//! сразу за выделением (конвейер через канал): в одном сливе блок
//! освобождающего потока идёт **раньше** блока выделяющего (кольца — в
//! порядке регистрации потоков), и между ними может пройти граница
//! сообщения; адреса переиспользуются (освобождённый адрес снова
//! выделяется). Продюсер закрывает каждый слив флагом `FLAG_FLUSH_END`,
//! вьюер отдаёт приёму «целые сливы» только на этой границе — ни
//! «освобождений без выделения», ни потерянных освобождений, ни ложных
//! утечек. Свой процесс: учёт памяти пишет только установленный
//! профайлер.
//!
//! Здесь нарезка выдач приёма между сообщениями одного слива зависит от
//! планировщика (поток приёма обычно забирает слив целиком), поэтому
//! этот тест неверную границу слива ловит не всегда. Детерминированная
//! проверка границы — `server::tests::flush_split_across_messages_is_whole_only_at_flush_end`
//! (тот же путь «продюсер → сообщения → входящий слив → приём», выдача
//! на каждое сообщение; без флага — красный).
//!
//! Выделяющий поток пары заводит кольцо позже освобождающего — иногда
//! посреди слива коллектора. До аудита 5b такое кольцо читалось только
//! следующим сливом, и «целый» слив нёс освобождения без выделений (флак
//! `unknown_frees`, 1 из 8–50 прогонов); теперь коллектор дочитывает
//! кольца, заведённые во время слива (PROTOCOL §3.3 «Что значит
//! „целый“»; детерминированно —
//! `prof-core/tests/recording.rs::ring_registered_during_the_drain_is_drained_in_it`).

#![cfg(windows)]

use std::sync::mpsc;
use std::time::{Duration, Instant};

use prof_core::Profiler;
use prof_shm::{ShmConfig, ShmProducer, ShmServer};

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !cond() {
        assert!(Instant::now() < deadline, "не дождались: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn flushes_spanning_many_messages_give_no_false_leaks_or_orphans() {
    let p = prof_core::install(
        Profiler::builder()
            .enabled(true)
            .ring_bytes(8 << 20)
            .memory_budget(256 << 20)
            .build(),
    )
    .unwrap();
    let lobby = format!("prof.shm.mem.{}", std::process::id());
    let server = ShmServer::start(&lobby).unwrap();
    let producer = ShmProducer::start(
        &p,
        ShmConfig {
            lobby: lobby.clone(),
            name: Some("shm-mem".into()),
            ..ShmConfig::default()
        },
    )
    .unwrap();
    until("сессия", || !server.sessions().is_empty());
    let session = server.sessions()[0].clone();
    until("история отправлена", || {
        session.stats().backlog_done
    });

    const PAIRS: usize = 4;
    const BLOCKS: usize = 50_000;
    let pool: &'static prof_core::mem::Pool = prof_core::pool!("shm.mem");
    let mut workers = Vec::new();
    for pair in 0..PAIRS {
        let (tx, rx) = mpsc::sync_channel::<usize>(1024);
        // Освобождённые адреса возвращаются выделяющему: адреса
        // переиспользуются (256 на пару), как у настоящего аллокатора.
        let (back_tx, back_rx) = mpsc::channel::<usize>();
        let (ready_tx, ready_rx) = mpsc::channel();
        // Освобождающий поток регистрируется первым: его блоки в сливе —
        // раньше блоков выделяющего.
        workers.push(std::thread::spawn(move || {
            assert!(pool.record_alloc(0x6000_0000 + pair * 64, 8));
            assert!(pool.record_free(0x6000_0000 + pair * 64));
            ready_tx.send(()).unwrap();
            while let Ok(ptr) = rx.recv() {
                assert!(pool.record_free(ptr));
                let _ = back_tx.send(ptr);
            }
        }));
        ready_rx.recv().unwrap();
        workers.push(std::thread::spawn(move || {
            let base = 0x1000_0000 * (pair + 1);
            let mut free: Vec<usize> = (0..256).map(|k| base + k * 64).collect();
            for _ in 0..BLOCKS {
                let ptr = match free.pop() {
                    Some(p) => p,
                    None => back_rx.recv().unwrap(),
                };
                assert!(pool.record_alloc(ptr, 64));
                tx.send(ptr).unwrap();
                free.extend(back_rx.try_iter());
            }
        }));
    }
    for w in workers {
        w.join().unwrap();
    }
    let total = (PAIRS * (BLOCKS + 1)) as u64;
    until("все события у вьюера", || {
        let cap = session.live().read();
        let t = cap.mem().totals();
        t.allocs >= total && t.frees >= total
    });
    // Ещё слив: рубеж приёма проходит последние события.
    assert!(pool.record_alloc(0x7000_0000, 8));
    assert!(pool.record_free(0x7000_0000));
    until("рубеж", || {
        let cap = session.live().read();
        let m = cap.mem();
        m.totals().frees > total && m.pool(pool.id().raw()).map(|m| m.live_bytes()) == Some(0)
    });
    let cap = session.live().read();
    let m = cap.mem();
    let integrity = m.integrity();
    assert_eq!(integrity.unknown_frees, 0, "{integrity:?}");
    assert_eq!(integrity.pre_start_frees, 0, "{integrity:?}");
    assert_eq!(integrity.missed_frees, 0, "{integrity:?}");
    assert_eq!(m.totals().allocs, total + 1);
    assert_eq!(m.totals().frees, total + 1);
    assert_eq!(session.stats().lost_messages, 0);
    assert!(
        session.stats().messages > 20,
        "сливы шли многими сообщениями: {:?}",
        session.stats()
    );
    drop(producer);
}
