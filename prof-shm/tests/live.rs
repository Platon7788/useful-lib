//! Продюсер и сервер в одном процессе (xshm это позволяет): обнаружение
//! вьюера, история, живые данные, команды, завершение, переподключение,
//! отказы вьюера, вьюер без мест, отступ после ошибок, границы протокола.

#![cfg(windows)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use prof_core::{
    CallsiteState, ClockSource, Location, LocationId, LocationSlot, Profiler, callsite_state,
};
use prof_shm::proto::{self, Bye, ByeReason, Header};
use prof_shm::{Control, ServerTrust, SessionStatus, ShmConfig, ShmError, ShmProducer, ShmServer};
use xshm::{
    ChannelConfig, Client, ClientEvent, ClientSender, ClientWorker, ConnectBudget,
    DispatchClientOptions, DispatchOptions, DispatchPeer, DispatchSender, DispatchWorker,
    DispatchWorkerEvent, QueueLimits, Server, ServerWatch, Wait, WatchOptions,
};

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

fn until(what: &str, cond: impl FnMut() -> bool) {
    until_in(Duration::from_secs(10), what, cond);
}

/// То же о том, что происходит по сигналу вьюера: появился, кончился, дал
/// место. Срок меньше 10 с, через которые ядро перепроверяет само: иначе тест
/// не заметил бы потерянного сигнала. Отсчёт — когда старт вьюера вернулся.
fn signalled(what: &str, cond: impl FnMut() -> bool) {
    until_in(Duration::from_secs(5), what, cond);
}

/// Вьюер готов. Старту — свои 10 с (ядро ждёт прежнего сервера до 6,3 с), в
/// срок [`signalled`] он не входит.
fn started<T>(start: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let viewer = start();
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    viewer
}

fn viewer(lobby: &str) -> ShmServer {
    started(|| ShmServer::start(lobby).unwrap())
}

fn until_in(limit: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !cond() {
        assert!(Instant::now() < deadline, "не дождались: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Условие держится `for_` (проверка «ничего не происходит»).
fn stays(what: &str, for_: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + for_;
    while Instant::now() < deadline {
        assert!(cond(), "нарушено: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn config(lobby: &str) -> ShmConfig {
    ShmConfig {
        lobby: lobby.to_owned(),
        name: Some("shm-test".into()),
        ..ShmConfig::default()
    }
}

fn first_session(server: &ShmServer) -> Arc<prof_shm::Session> {
    signalled("сессия", || !server.sessions().is_empty());
    server.sessions()[0].clone()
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

    // Вьюер появился — продюсер просыпается.
    let server = viewer(&lobby);
    let session = first_session(&server);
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
    let sent = session
        .send_control(Control::CallsiteState(id, CallsiteState::Off))
        .unwrap()
        .wait(Wait::For(Duration::from_secs(5)));
    assert_eq!(sent.unwrap().overwritten, 0);
    until("команда применена", || {
        callsite_state(id) == CallsiteState::Off
    });
    // Считается после применения.
    until("команда учтена", || {
        producer.stats().controls == 1
    });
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
        let server = viewer(&lobby);
        signalled("первое подключение", || {
            producer.is_connected()
        });
        record(&p, &slot, "shm.first", 10);
        let s = first_session(&server);
        until("первые данные", || {
            s.live().read().zone_count() >= 10
        });
    } // вьюер закрыт
    signalled("отключение", || !producer.is_connected());
    record(&p, &slot, "shm.offline", 10);

    let server = viewer(&lobby);
    signalled("второе подключение", || {
        producer.stats().connects == 2
    });
    let s = first_session(&server);
    until("история с обоих периодов", || {
        s.live().read().zone_count() >= 20
    });
    assert_eq!(producer.stats().failures, 0, "без ошибок");
}

/// Учёт памяти (фаза 6) идёт по транспорту обычными блоками: выделения,
/// освобождения, пулы, стеки и модули (определения — из источника
/// расширения, в том числе в истории до подключения вьюера).
#[test]
fn memory_records_reach_the_viewer_with_stacks_and_modules() {
    use prof_core::format::AllocRecord;
    use prof_core::mem::{DefSource, Definition};
    struct Defs;
    impl DefSource for Defs {
        fn definitions(&self, from: u64, emit: &mut dyn FnMut(Definition<'_>)) -> u64 {
            if from == 0 {
                emit(Definition::Module {
                    id: 1,
                    base: 0x7000_0000,
                    size: 0x1_0000,
                    path: "shm.exe",
                    identity: &prof_core::ModuleIdentity::Pdb {
                        guid: [0x5A; 16],
                        age: 2,
                    },
                });
                emit(Definition::Callstack {
                    id: 1,
                    frames: &[0x7000_1234, 0x7000_2000],
                });
            }
            1
        }
    }
    static DEFS: Defs = Defs;
    prof_core::mem::register_definitions(&DEFS);
    let lobby = lobby();
    let p = profiler();
    let zone = LocationSlot::new();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    {
        let _z = p.zone(&zone, Location::new("shm.load", file!(), line!(), "shm"));
        p.advance(10);
        for i in 0..100u64 {
            assert!(p.record_mem_alloc(&AllocRecord {
                ptr: 0x10_0000 + i * 64,
                size: 64,
                align: 8,
                callstack: 1,
                ..AllocRecord::default()
            }));
            p.advance(10);
        }
        for i in 0..40u64 {
            assert!(p.record_mem_free(0x10_0000 + i * 64, 0));
            p.advance(10);
        }
    }
    // Вьюер подключается после записи: память — из истории. Ждать всю
    // историю, а не «живых 60»: коллектор мог слить запись посреди цикла
    // выделений (под нагрузкой — так и бывает), история тогда приходит
    // несколькими блоками, и промежуточное состояние «60 выделений, ни
    // одного освобождения» тоже даёт 60 живых.
    let server = viewer(&lobby);
    let session = first_session(&server);
    until("память в истории вьюера", || {
        let totals = session.live().read().mem().totals();
        totals.allocs == 100 && totals.frees == 40
    });
    let cap = session.live().read();
    let m = cap.mem();
    assert_eq!(m.live_bytes(), 60 * 64);
    assert_eq!(m.totals().allocs, 100);
    assert_eq!(m.callstack(1), Some(&[0x7000_1234, 0x7000_2000][..]));
    assert_eq!(
        m.module_of(0x7000_1234).map(|(m, off)| (m.id, off)),
        Some((1, 0x1234))
    );
    // Идентичность сборки доходит до вьюера (хвост `DefModule`).
    assert_eq!(
        m.module_of(0x7000_1234).map(|(m, _)| m.identity.clone()),
        Some(prof_core::ModuleIdentity::Pdb {
            guid: [0x5A; 16],
            age: 2
        })
    );
    let zone_id = zone.get().unwrap();
    assert_eq!(m.callsite(zone_id).map(|c| c.allocs), Some(100));
    // Живые данные после подключения.
    assert!(p.record_mem_free(0x10_0000 + 40 * 64, 0));
    until("живое освобождение", || {
        session.live().read().mem().live_len() == 59
    });
    assert_eq!(session.stats().lost_messages, 0);
    producer.stop();
}

/// Регрессия (аудит 2026-09-25): все определения шли одним сообщением —
/// при сотнях колсайтов `MessageTooLarge` и шторм переподключений.
#[test]
fn thousands_of_callsites_fit_the_transport() {
    const SITES: usize = 2000;
    let lobby = lobby();
    let p = profiler();
    let slots: Vec<LocationSlot> = (0..SITES).map(|_| LocationSlot::new()).collect();
    for (i, slot) in slots.iter().enumerate() {
        let name: &'static str = Box::leak(
            format!("shm.many.callsites.with.a.long.descriptive.name.{i:05}").into_boxed_str(),
        );
        record(&p, slot, name, 1);
    }
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    let server = viewer(&lobby);
    let s = first_session(&server);
    until("все колсайты", || {
        s.live().read().zone_count() >= SITES && s.stats().backlog_done
    });
    let cap = s.live().read();
    let known = cap
        .locations()
        .iter()
        .filter(|l| l.name.starts_with("shm.many.callsites"))
        .count();
    assert_eq!(known, SITES, "определения всех колсайтов дошли");
    let st = producer.stats();
    assert_eq!(
        (st.connects, st.failures),
        (1, 0),
        "одно подключение, без ошибок"
    );
    assert_eq!(s.stats().lost_messages, 0);
}

/// Коллектор запускается последним, после синка: иначе его первый слив
/// выбросил бы записанное до `start`. Отказ `start` его не запускает.
#[test]
fn a_refused_start_leaves_no_collector() {
    let p = profiler();
    let refused = ShmProducer::start(&p, config(""));
    assert!(refused.is_err(), "{refused:?}");
    assert!(!p.collector_running());
    assert_eq!(p.sink_count(), 0);
}

/// Регрессия (аудит 2026-09-25): второй вьюер получал `Ok`, а его `Drop`
/// прятал первого от продюсеров.
#[test]
fn second_viewer_on_the_same_lobby_fails_and_keeps_the_first_intact() {
    let lobby = lobby();
    let first = viewer(&lobby);
    let mut watch = ServerWatch::open(&lobby, WatchOptions::default()).unwrap();
    let found = watch.current().unwrap();
    assert!(found.is_some());
    let second = ShmServer::start(&lobby);
    assert!(matches!(second, Err(ShmError::NameCollision)), "{second:?}");
    assert_eq!(watch.current().unwrap(), found, "первый вьюер на месте");

    let p = profiler();
    let slot = LocationSlot::new();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    record(&p, &slot, "shm.second.viewer", 5);
    let s = first_session(&first);
    until("данные к первому вьюеру", || {
        s.live().read().zone_count() >= 5
    });
    drop(producer);
}

/// Регрессия (аудит 2026-09-25): `stop` писал флаг без мьютекса очереди —
/// поток передачи мог уснуть навсегда, `Drop` висел; отправка истории не
/// проверяла остановку.
#[test]
fn stop_is_prompt_in_every_state() {
    let lobby = lobby();
    // Без вьюера — много раз подряд.
    for _ in 0..20 {
        let p = profiler();
        let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
        stops_at_once(producer, "ожидание вьюера");
    }
    // С вьюером, во время отправки большой истории.
    let server = viewer(&lobby);
    for round in 0..5 {
        let p = profiler();
        let slot = LocationSlot::new();
        let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
        record(&p, &slot, "shm.stop.history", 20_000);
        signalled("подключение", || producer.is_connected());
        let state = format!("отправка истории, раунд {round}");
        stops_within(producer, Duration::from_secs(2), &state);
    }
    // Пока ждёт конца отказавшего вьюера.
    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    signalled("сессия", || producer.is_connected());
    until("отказ", || {
        for s in server.sessions() {
            server.disconnect_session(s.id());
        }
        producer.stats().rejections == 1
    });
    std::thread::sleep(Duration::from_millis(50));
    stops_at_once(producer, "ожидание конца вьюера");
    drop(server);
    // Пока ждёт места у полного вьюера.
    let (mut full, occupant) = full_viewer(&lobby);
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(!producer.is_connected());
    stops_at_once(producer, "ожидание места");
    drop(occupant);
    full.stop().unwrap();
    // Пока выдерживает отступ: пятый — не короче 1200 мс. Первые 100 мс его —
    // простая пауза, дальше продюсер следит и за концом вьюера.
    let wrong = Server::bind(&lobby, ChannelConfig::default()).unwrap();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    until("отступ", || producer.stats().failures == 5);
    std::thread::sleep(Duration::from_millis(200));
    stops_within(producer, Duration::from_millis(400), "отступ");
    drop(wrong);
}

fn stops_at_once(producer: ShmProducer, state: &str) {
    stops_within(producer, Duration::from_secs(1), state);
}

/// `drop` — в другом потоке: зависшая остановка роняет тест, а не вешает его.
fn stops_within(producer: ShmProducer, limit: Duration, state: &str) {
    let (done, stopped) = std::sync::mpsc::channel();
    let stopping = std::thread::spawn(move || {
        drop(producer);
        let _ = done.send(());
    });
    assert!(
        stopped.recv_timeout(limit).is_ok(),
        "{state}: не остановился за {limit:?}"
    );
    stopping.join().unwrap();
}

/// Вьюер с одним местом и тот, кто его занял.
fn full_viewer(lobby: &str) -> (DispatchWorker, Client) {
    let options = DispatchOptions {
        max_clients: 1,
        ..DispatchOptions::default()
    };
    let viewer = DispatchWorker::start(lobby, options, QueueLimits::default(), |_, _| {}).unwrap();
    let (occupant, _) = Client::connect_dispatch(
        lobby,
        proto::PROTO_REV,
        "occupant",
        DispatchClientOptions::default(),
        ConnectBudget::Attempt,
        None,
    )
    .unwrap();
    (viewer, occupant)
}

/// У вьюера нет мест: продюсер ждёт свободного, а не повторяет попытки, и
/// занимает его, как только оно появилось.
#[test]
fn a_full_viewer_is_waited_out_without_attempts() {
    let lobby = lobby();
    let (mut viewer, occupant) = full_viewer(&lobby);
    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    stays("ждёт места", Duration::from_secs(1), || {
        let st = producer.stats();
        (st.connects, st.failures, st.rejections) == (0, 0, 0)
    });
    drop(occupant);
    signalled("место занято", || producer.is_connected());
    assert_eq!(producer.stats().failures, 0);
    drop(producer);
    viewer.stop().unwrap();
}

/// Под именем лобби — сервер другого вида. Ошибка видна, попытки редеют:
/// 100, 200, 400… мс с разбросом ±25 %, то есть за 5 с — не больше семи.
#[test]
fn a_foreign_server_is_tried_rarely_and_the_error_is_seen() {
    let lobby = lobby();
    let _foreign = Server::bind(&lobby, ChannelConfig::default()).unwrap();
    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    std::thread::sleep(Duration::from_secs(5));
    let st = producer.stats();
    assert!((3..=7).contains(&st.failures), "{st:?}");
    assert_eq!((st.connects, st.halted), (0, false));
    let error = producer.last_error().unwrap();
    assert!(matches!(*error, ShmError::ObjectTypeMismatch), "{error}");
}

/// Неудачи с одним запуском вьюера не удлиняют паузу следующему: его застают
/// не позже чем через наименьшую паузу, и счёт пауз начинается заново.
#[test]
fn a_new_viewer_run_does_not_pay_for_the_previous_one() {
    let lobby = lobby();
    let first = Server::bind(&lobby, ChannelConfig::default()).unwrap();
    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    // Шестая пауза — не короче 2,4 с, седьмая — 4,8 с.
    until("шесть неудач", || producer.stats().failures >= 6);
    drop(first);
    let _second = Server::bind(&lobby, ChannelConfig::default()).unwrap();
    let t = Instant::now();
    until("ещё три", || producer.stats().failures >= 9);
    let took = t.elapsed();
    assert!(took < Duration::from_millis(1500), "{took:?}");
}

/// Вьюер, который кончается сразу после старта и запускается снова, не
/// крутит продюсер без пауз: и когда к нему не подключиться, и когда он успел
/// отказать.
#[test]
fn a_restarting_viewer_is_met_with_a_pause_every_time() {
    const RUNS: u64 = 10;
    /// Между попытками — не меньше 75 мс.
    const LEAST: Duration = Duration::from_millis(75 * (RUNS - 1));
    let p = profiler();

    let foreign = lobby();
    let producer = ShmProducer::start(&p, config(&foreign)).unwrap();
    let t = Instant::now();
    for run in 1..=RUNS {
        let _viewer = Server::bind(&foreign, ChannelConfig::default()).unwrap();
        until("неудача", || producer.stats().failures >= run);
    }
    assert!(t.elapsed() >= LEAST, "чужой: {:?}", t.elapsed());
    drop(producer);

    let refusing = lobby();
    let producer = ShmProducer::start(&p, config(&refusing)).unwrap();
    let t = Instant::now();
    for run in 1..=RUNS {
        let viewer = viewer(&refusing);
        until("отказ", || {
            for s in viewer.sessions() {
                viewer.disconnect_session(s.id());
            }
            producer.stats().rejections >= run
        });
    }
    assert!(t.elapsed() >= LEAST, "отказавший: {:?}", t.elapsed());
}

/// Доступ задаёт вьюер, доверие — продюсер: вместе они не мешают
/// подключению.
#[test]
fn explicit_object_security_connects() {
    let lobby = lobby();
    let p = profiler();
    let producer = ShmProducer::start(
        &p,
        ShmConfig {
            trust: ServerTrust::AnyUser,
            ..config(&lobby)
        },
    )
    .unwrap();
    let server =
        started(|| ShmServer::start_with(&lobby, &prof_shm::ObjectSecurity::Everyone).unwrap());
    signalled("подключение", || producer.is_connected());
    assert_eq!(first_session(&server).status(), SessionStatus::Streaming);
}

/// Закрытие сессии во вьюере: `BYE` «закрыто», продюсер не
/// переподключается к этому вьюеру; вьюер перезапущен — подключается.
#[test]
fn closed_session_is_not_reopened_until_the_viewer_restarts() {
    let lobby = lobby();
    let p = profiler();
    let slot = LocationSlot::new();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    let server = viewer(&lobby);
    let s = first_session(&server);
    record(&p, &slot, "shm.closed", 5);
    until("данные", || s.live().read().zone_count() >= 5);

    assert!(server.disconnect_session(s.id()));
    assert!(!server.disconnect_session(s.id()), "уже нет");
    assert!(server.sessions().is_empty(), "сессия убрана из списка");
    assert_eq!(s.status(), SessionStatus::Exited);
    until("отказ принят", || {
        producer.stats().rejections == 1
    });
    assert!(!producer.is_connected());
    let reason = producer.stats().last_rejection;
    assert_eq!(reason, Some(ByeReason::Closed));
    record(&p, &slot, "shm.closed", 5);
    stays(
        "не переподключается к тому же вьюеру",
        Duration::from_millis(500),
        || producer.stats().connects == 1 && server.sessions().is_empty(),
    );

    drop(server);
    let server = viewer(&lobby);
    signalled("новый вьюер — подключение", || {
        producer.stats().connects == 2
    });
    let s = first_session(&server);
    until("история обоих периодов", || {
        s.live().read().zone_count() >= 10
    });
}

/// Команда с id колсайта вне таблицы продюсера отвергается.
#[test]
fn control_with_unknown_callsite_is_rejected() {
    let lobby = lobby();
    let p = profiler();
    let slot = LocationSlot::new();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    record(&p, &slot, "shm.control", 3);
    let server = viewer(&lobby);
    let s = first_session(&server);
    until("данные", || s.live().read().zone_count() >= 3);
    let bogus = LocationId::from_raw(4_000_000);
    for id in [bogus, LocationId::from_raw(0)] {
        s.send_control(Control::CallsiteState(id, CallsiteState::Off))
            .unwrap()
            .wait(Wait::For(Duration::from_secs(5)))
            .unwrap();
    }
    until("отвергнуто", || {
        producer.stats().rejected_controls == 2
    });
    assert_eq!(producer.stats().controls, 0);
    assert_eq!(
        callsite_state(bogus),
        CallsiteState::On,
        "таблица не тронута"
    );
}

/// Режим `on_demand`: колсайт, объявленный до вьюера, узнаваем — преамбула
/// позднего синка не теряется.
#[test]
fn on_demand_delivers_the_late_sink_prelude() {
    let lobby = lobby();
    let p = profiler();
    let slot = LocationSlot::new();
    let producer = ShmProducer::start(
        &p,
        ShmConfig {
            on_demand: true,
            ..config(&lobby)
        },
    )
    .unwrap();
    record(&p, &slot, "shm.ondemand", 5);
    p.drain_now(); // определение ушло в пустоту: синка ещё нет
    let server = viewer(&lobby);
    signalled("подключение", || producer.is_connected());
    let s = first_session(&server);
    record(&p, &slot, "shm.ondemand", 10);
    until("данные", || s.live().read().zone_count() >= 10);
    let cap = s.live().read();
    assert!(
        cap.locations().iter().any(|l| l.name == "shm.ondemand"),
        "имя колсайта из преамбулы"
    );
}

/// Сырой клиент лобби (как продюсер другой версии) — видит ответы вьюера.
#[derive(Default)]
struct RawClient {
    got: Mutex<Vec<Vec<u8>>>,
    up: AtomicU32,
    down: AtomicU32,
}

struct RawTransport {
    worker: Mutex<ClientWorker>,
    sender: ClientSender,
}
impl RawTransport {
    fn stop(&self) {
        self.worker.lock().unwrap().stop().unwrap();
    }
    fn try_send(&self, data: &[u8]) -> xshm::Result<()> {
        self.sender
            .submit_lossless(data)?
            .wait(Wait::Infinite)
            .map(drop)
    }
}
fn raw_client(lobby: &str, revision: u16) -> (RawTransport, Arc<RawClient>) {
    let h = Arc::new(RawClient::default());
    let events = h.clone();
    let (client, _) = Client::connect_dispatch(
        lobby,
        revision,
        "raw",
        DispatchClientOptions::default(),
        ConnectBudget::Attempt,
        None,
    )
    .unwrap();
    let worker = ClientWorker::spawn(
        client,
        QueueLimits::default(),
        move |_, event| match event {
            ClientEvent::Connected { .. } => {
                events.up.fetch_add(1, Ordering::AcqRel);
            }
            ClientEvent::Disconnected { .. } => {
                events.down.fetch_add(1, Ordering::AcqRel);
            }
            ClientEvent::Message { data } => events.got.lock().unwrap().push(data.to_vec()),
            _ => {}
        },
    )
    .unwrap();
    let sender = worker.sender();
    (
        RawTransport {
            worker: Mutex::new(worker),
            sender,
        },
        h,
    )
}

fn raw_message(ty: u8, seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut m = Vec::new();
    Header { ty, flags: 0, seq }.write(&mut m);
    m.extend_from_slice(payload);
    m
}

/// Последний `BYE` клиенту.
fn bye_of(h: &RawClient) -> Option<Bye> {
    h.got.lock().unwrap().iter().rev().find_map(|m| {
        let (h, p) = Header::parse(m)?;
        (h.ty == proto::BYE).then(|| Bye::decode(p))
    })
}

/// Регрессия (аудит 2026-09-25): чужая ревизия протокола — тихий разрыв,
/// продюсер переподключался без паузы. Теперь `BYE` с причиной, сессия не
/// создаётся.
#[test]
fn foreign_revision_gets_a_bye_with_reason() {
    let lobby = lobby();
    let server = viewer(&lobby);
    let (client, h) = raw_client(&lobby, proto::PROTO_REV + 1);
    until("отключён", || h.down.load(Ordering::Acquire) == 1);
    let bye = bye_of(&h).expect("BYE до отключения");
    assert_eq!(bye.reason, ByeReason::Revision);
    assert!(server.sessions().is_empty(), "сессии нет");
    client.stop();
}

/// Данные до заголовка потока не копятся: нарушение протокола — `BYE`
/// и отключение. Потеря первого сообщения видна (нумерация с 0).
#[test]
fn data_before_hello_is_a_protocol_error_and_first_loss_is_counted() {
    let lobby = lobby();
    let server = viewer(&lobby);

    // Первое сообщение с номером 1 — потеряно одно.
    let (client, h) = raw_client(&lobby, proto::PROTO_REV);
    let s = first_session(&server);
    let mut info = Vec::new();
    profiler().stream_info_arc().encode(&mut info);
    client
        .try_send(&raw_message(proto::HELLO, 1, &info))
        .unwrap();
    until("принят HELLO", || s.stats().messages == 1);
    assert_eq!(s.stats().lost_messages, 1, "потеря первого сообщения");
    client.stop();
    until("завершена", || {
        s.status() != SessionStatus::Streaming
    });
    drop(h);

    // Данные без заголовка.
    let (client, h) = raw_client(&lobby, proto::PROTO_REV);
    until("вторая сессия", || server.sessions().len() == 2);
    let s = server.sessions()[1].clone();
    client
        .try_send(&raw_message(proto::DATA, 0, &[4, 0, 0, 0, 1, 2, 3, 4]))
        .unwrap();
    until("отключён", || h.down.load(Ordering::Acquire) == 1);
    assert_eq!(bye_of(&h).map(|b| b.reason), Some(ByeReason::Protocol));
    assert_eq!(s.status(), SessionStatus::Exited);
    assert_eq!(s.stats().dropped_blocks, 1, "не накоплено");
    client.stop();
}

/// Большой поток доходит целиком: и история, и живые данные, которых больше,
/// чем вмещают канал и очередь xshm, пока вьюер не читает. Продюсер спит до
/// события «вьюер освободил место» (без опроса) и ничего не теряет.
#[test]
fn heavy_stream_is_lossless_under_backpressure() {
    let lobby = lobby();
    let p = profiler();
    let producer = ShmProducer::start(
        &p,
        ShmConfig {
            history_bytes: 64 << 20,
            ..config(&lobby)
        },
    )
    .unwrap();
    let slot = LocationSlot::new();
    const BATCH: usize = 2_000;
    const HISTORY: usize = 500_000;
    const LIVE: usize = 1_200_000;
    let fill = |n: usize| {
        for _ in 0..n / BATCH {
            record(&p, &slot, "shm.heavy", BATCH);
            // Слив после каждой пачки: кольца профайлера не переполняются,
            // вся нагрузка — на транспорт.
            p.drain_now();
        }
    };
    fill(HISTORY);
    let server = viewer(&lobby);
    let s = first_session(&server);
    until("история", || s.live().read().zone_count() >= HISTORY);
    // Поток вьюера один на всех клиентов: он стоит в обработчике, пока очередь
    // продюсера не заполнится. Обработчик зовёт подключение второго клиента.
    let full = Arc::new(AtomicU32::new(0));
    let stands = Arc::new(AtomicU32::new(0));
    let hook = (Arc::clone(&full), Arc::clone(&stands));
    server.set_on_change(Some(Arc::new(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        hook.1.store(1, Ordering::Release);
        while hook.0.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    })));
    let second = ShmProducer::start(&profiler(), config(&lobby)).unwrap();
    signalled("вьюер стоит", || {
        stands.load(Ordering::Acquire) == 1
    });
    let before = producer.stats().backpressure_waits;
    fill(LIVE);
    until("очередь заполнена", || {
        producer.stats().backpressure_waits > before
    });
    full.store(1, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(60);
    while s.live().read().zone_count() < HISTORY + LIVE {
        assert!(
            Instant::now() < deadline,
            "не дошло: {:?}",
            producer.stats()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let cap = s.live().read();
    assert_eq!(
        cap.integrity().dropped_events,
        0,
        "профайлер ничего не терял"
    );
    assert_eq!(cap.integrity().lost_blocks, 0, "разрывов seq нет");
    let st = producer.stats();
    assert_eq!(st.dropped_blocks, 0, "без потерь у продюсера");
    assert_eq!(s.stats().lost_messages, 0, "без потерь в транспорте");
    assert_eq!(s.stats().dropped_blocks, 0, "без потерь при приёме");
    assert_eq!(st.failures, 0, "ошибок нет");
    assert_eq!(st.connects, 1, "одна сессия, без переподключений");
    second.stop();
    eprintln!("heavy: {st:?}");
}

/// Вьюер другой ревизии (моделируется сырым `DispatchServer`): отказывает
/// `BYE(Revision)` сразу после подключения, как `refuse`.
#[derive(Default)]
struct NewerViewer {
    registrations: AtomicU32,
}

impl NewerViewer {
    fn on_client_connect(&self, sender: &DispatchSender, peer: &DispatchPeer) {
        self.registrations.fetch_add(1, Ordering::AcqRel);
        let mut msg = Vec::new();
        Header {
            ty: proto::BYE,
            flags: 0,
            seq: 0,
        }
        .write(&mut msg);
        Bye {
            reason: ByeReason::Revision,
        }
        .encode(&mut msg);
        let _ = sender.submit_try_send(peer, &msg);
        let _ = sender.submit_disconnect(peer);
    }
}

impl NewerViewer {
    fn start(self: &Arc<Self>, lobby: &str) -> DispatchWorker {
        let handler = Arc::clone(self);
        DispatchWorker::start(
            lobby,
            DispatchOptions::default(),
            QueueLimits::default(),
            move |sender, event| {
                if let DispatchWorkerEvent::Connected { peer, .. } = event {
                    handler.on_client_connect(sender, &peer);
                }
            },
        )
        .unwrap()
    }
}

/// Отказ сразу после подключения доходит как отказ: продюсер не
/// переподключается к этому вьюеру, пока тот не кончится, а к следующему —
/// подключается.
#[test]
fn revision_refusal_from_on_client_connect_is_a_rejection() {
    let lobby = lobby();
    let viewer = Arc::new(NewerViewer::default());
    let mut server = viewer.start(&lobby);
    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    until("отказ принят", || {
        producer.stats().rejections == 1
    });
    assert!(!producer.is_connected());
    let reason = producer.stats().last_rejection;
    assert_eq!(reason, Some(ByeReason::Revision));
    stays(
        "спит до конца вьюера — без повторных регистраций",
        Duration::from_millis(600),
        || viewer.registrations.load(Ordering::Acquire) == 1 && producer.stats().rejections == 1,
    );

    server.stop().unwrap();
    let mut server = started(|| viewer.start(&lobby));
    signalled("новая регистрация", || {
        viewer.registrations.load(Ordering::Acquire) == 2
    });
    drop(producer);
    server.stop().unwrap();
}

/// Вьюер не принял саму регистрацию, причины нет. К нему тоже не
/// возвращаются, пока он не кончится.
#[test]
fn a_viewer_that_admits_nobody_is_asked_once() {
    let lobby = lobby();
    let asked = Arc::new(AtomicU32::new(0));
    let count = Arc::clone(&asked);
    let mut strict = DispatchWorker::start_with_admission(
        &lobby,
        DispatchOptions::default(),
        QueueLimits::default(),
        move |_| {
            count.fetch_add(1, Ordering::AcqRel);
            false
        },
        |_, _| {},
    )
    .unwrap();
    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    until("отказ принят", || {
        producer.stats().rejections == 1
    });
    stays(
        "вторично не спрашивает",
        Duration::from_millis(600),
        || asked.load(Ordering::Acquire) == 1,
    );
    let st = producer.stats();
    assert_eq!((st.connects, st.failures, st.last_rejection), (0, 0, None));
    strict.stop().unwrap();
    let _server = viewer(&lobby);
    signalled("подключение к следующему", || {
        producer.is_connected()
    });
}

/// Собственный дескриптор передаётся C-ядру и работает для лобби и
/// созданного позднее канала. Команда подтверждается фактической отправкой.
#[test]
fn descriptor_security_and_control_completion_use_the_c_core() {
    let lobby = lobby();
    let mut bytes = vec![0; 20];
    bytes[0] = 1;
    bytes[2] = 4;
    bytes[3] = 0x80;
    let security = prof_shm::ObjectSecurity::Descriptor(bytes.into());
    let server = ShmServer::start_with(&lobby, &security).unwrap();
    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    let session = first_session(&server);
    session
        .send_control(Control::CallsiteState(
            LocationId::from_raw(0xFFFF_FFFE),
            CallsiteState::Off,
        ))
        .unwrap()
        .wait(Wait::For(Duration::from_secs(5)))
        .unwrap();
    until(
        "команда принята и проверена продюсером",
        || producer.stats().rejected_controls == 1,
    );
    drop(producer);
    until("сессия завершилась", || {
        session.status() == SessionStatus::Exited
    });
    assert_eq!(session.stats().lost_messages, 0);
}
