//! Продюсер и сервер в одном процессе (xshm это позволяет): обнаружение
//! по маяку, история, живые данные, команды, завершение, переподключение.

#![cfg(windows)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use prof_core::{CallsiteState, ClockSource, Location, LocationSlot, Profiler, callsite_state};
use prof_shm::{Control, SessionStatus, ShmConfig, ShmProducer, ShmServer};

fn lobby() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        "prof.shm.test.{}.{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn profiler() -> Profiler {
    Profiler::builder()
        .clock(ClockSource::Manual)
        .enabled(true)
        .build()
}

fn record(p: &Profiler, slot: &LocationSlot, name: &'static str, n: usize) {
    for _ in 0..n {
        let _z = p.zone(slot, Location::new(name, file!(), line!(), "shm"));
        p.advance(100);
    }
}

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "не дождались: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn config(lobby: &str) -> ShmConfig {
    ShmConfig {
        lobby: lobby.to_owned(),
        name: Some("shm-test".into()),
        ..ShmConfig::default()
    }
}

#[test]
fn producer_waits_for_the_viewer_then_streams_history_and_live_data() {
    let lobby = lobby();
    let p = profiler();
    let slot = LocationSlot::new();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    record(&p, &slot, "shm.before", 50);
    std::thread::sleep(Duration::from_millis(30));
    assert!(
        !producer.is_connected(),
        "вьюера нет — ждём, не подключаемся"
    );
    assert_eq!(producer.stats().connects, 0);

    // Вьюер появился — продюсер просыпается по маяку.
    let server = ShmServer::start(&lobby).unwrap();
    until("сессия", || !server.sessions().is_empty());
    let session = server.sessions()[0].clone();
    assert_eq!(session.name(), "shm-test");
    assert_eq!(session.pid(), std::process::id());
    assert_eq!(session.status(), SessionStatus::Streaming);
    until("история до подключения", || {
        session.live().read().zone_count() >= 50
    });
    until("конец истории", || session.stats().backlog_done);

    // Живые данные (свой колсайт: слот запоминает первое имя).
    let after = LocationSlot::new();
    record(&p, &after, "shm.after", 30);
    until("живые данные", || {
        session.live().read().zone_count() >= 80
    });
    let cap = session.live().read();
    let names: Vec<_> = cap.locations().iter().map(|l| l.name.to_string()).collect();
    assert!(names.contains(&"shm.before".to_owned()) && names.contains(&"shm.after".to_owned()));
    assert_eq!(session.stats().lost_messages, 0, "без потерь");
    assert!(producer.stats().connected);

    // Команда из вьюера — в таблицу колсайтов приложения.
    let id = slot.get().unwrap();
    session
        .send_control(Control::CallsiteState(id, CallsiteState::Off))
        .unwrap();
    until("команда применена", || {
        callsite_state(id) == CallsiteState::Off
    });
    assert_eq!(producer.stats().controls, 1);
    prof_core::set_callsite_state(id, CallsiteState::On);

    // Штатная остановка приложения.
    producer.stop();
    until("сессия завершена", || {
        session.status() == SessionStatus::Exited
    });
    assert!(session.live().read().zone_count() >= 80, "история осталась");
}

#[test]
fn producer_reconnects_to_a_new_viewer_with_history() {
    let lobby = lobby();
    let p = profiler();
    let slot = LocationSlot::new();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    {
        let server = ShmServer::start(&lobby).unwrap();
        until("первое подключение", || {
            producer.is_connected()
        });
        record(&p, &slot, "shm.first", 10);
        let s = loop {
            if let Some(s) = server.sessions().first().cloned() {
                break s;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        until("первые данные", || {
            s.live().read().zone_count() >= 10
        });
    } // вьюер закрыт — маяк сброшен
    until("отключение", || !producer.is_connected());
    record(&p, &slot, "shm.offline", 10);

    let server = ShmServer::start(&lobby).unwrap();
    until("второе подключение", || {
        producer.stats().connects == 2
    });
    until("сессия", || !server.sessions().is_empty());
    let s = server.sessions()[0].clone();
    until("история с обоих периодов", || {
        s.live().read().zone_count() >= 20
    });
}
