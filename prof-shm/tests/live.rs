//! Продюсер и сервер в одном процессе (xshm это позволяет): обнаружение
//! по маяку, история, живые данные, команды, завершение, переподключение,
//! отказы вьюера и их поколения, маяк упавшего вьюера, границы протокола.

#![cfg(windows)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use prof_core::{
    CallsiteState, ClockSource, Location, LocationId, LocationSlot, Profiler, callsite_state,
};
use prof_shm::proto::{self, Bye, ByeReason, Header};
use prof_shm::{Control, SessionStatus, ShmConfig, ShmProducer, ShmServer};
use xshm::c_core::{
    Beacon, Client, ClientEvent, ClientSender, ClientWorker, DispatchClientOptions, DispatchEvent,
    DispatchOptions, DispatchPeer, DispatchSender, DispatchWorker, QueueLimits,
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

fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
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
    until("сессия", || !server.sessions().is_empty());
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

    // Вьюер появился — продюсер просыпается по маяку.
    let server = ShmServer::start(&lobby).unwrap();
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
        let s = first_session(&server);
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
    let s = first_session(&server);
    until("история с обоих периодов", || {
        s.live().read().zone_count() >= 20
    });
    assert_eq!(producer.stats().failures, 0, "без ошибок и отступов");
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
    let server = ShmServer::start(&lobby).unwrap();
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
    let server = ShmServer::start(&lobby).unwrap();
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

/// Регрессия (аудит 2026-09-25): лобби создавалось асинхронно — второй
/// вьюер получал `Ok`, а его `Drop` гасил маяк первого.
#[test]
fn second_viewer_on_the_same_lobby_fails_and_keeps_the_first_intact() {
    let lobby = lobby();
    let first = ShmServer::start(&lobby).unwrap();
    assert!(ShmServer::start(&lobby).is_err(), "лобби занято");
    let beacon = Beacon::open(&lobby).unwrap();
    assert!(beacon.is_raised().unwrap(), "маяк первого вьюера цел");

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
        let t = Instant::now();
        drop(producer);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }
    // С вьюером, во время отправки большой истории.
    let server = ShmServer::start(&lobby).unwrap();
    for round in 0..5 {
        let p = profiler();
        let slot = LocationSlot::new();
        let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
        record(&p, &slot, "shm.stop.history", 20_000);
        until("подключение", || producer.is_connected());
        let t = Instant::now();
        drop(producer);
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "раунд {round}: {:?}",
            t.elapsed()
        );
    }
    drop(server);
}

/// Переменная окружения дочернего процесса [`beacon_raiser_child`].
const RAISER_ENV: &str = "PROF_SHM_TEST_RAISE_BEACON";

/// Дочерний процесс теста «упавшего вьюера»: взводит маяк лобби из
/// [`RAISER_ENV`] и выходит, не сбросив его. Без переменной — пустой тест.
#[test]
fn beacon_raiser_child() {
    if let Ok(lobby) = std::env::var(RAISER_ENV) {
        Beacon::open(&lobby).unwrap().raise().unwrap();
    }
}

/// Маяк лобби взвёл процесс, которого уже нет («вьюер упал, не сбросив
/// маяк»). Событие и его состояние живут, пока открыт `keep`.
fn raise_beacon_from_dead_process(lobby: &str, keep: &Beacon) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "beacon_raiser_child", "--quiet"])
        .env(RAISER_ENV, lobby)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "дочерний процесс: {status}");
    assert!(keep.is_raised().unwrap());
}

/// Регрессия (аудит 2026-09-25): вьюер, упавший со взведённым маяком,
/// заставлял продюсеров пробовать подключиться раз в секунду вечно.
/// Теперь продюсер сбрасывает маяк за упавшего вьюера (xshm 0.10:
/// `clear_if_stale` — процесса, взводившего маяк, нет) и спит до нового
/// взвода.
#[test]
fn stale_beacon_is_lowered_and_the_producer_sleeps_until_a_viewer_appears() {
    let lobby = lobby();
    let beacon = Beacon::open(&lobby).unwrap();
    raise_beacon_from_dead_process(&lobby, &beacon);
    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    until("маяк сброшен продюсером", || {
        !beacon.is_raised().unwrap()
    });
    stays(
        "ни подключений, ни ошибок",
        Duration::from_millis(300),
        || {
            let st = producer.stats();
            st.connects == 0 && st.failures == 0
        },
    );
    let server = ShmServer::start(&lobby).unwrap();
    until("подключение к новому вьюеру", || producer.is_connected());
    assert_eq!(first_session(&server).status(), SessionStatus::Streaming);
}

/// xshm 0.10: маяк живого вьюера продюсер не гасит, даже если лобби нет
/// (до 0.10 продюсер делал `lower` — и гасил маяк вьюера, поднявшегося за
/// мгновение до сброса). Маяк остаётся взведённым, а продюсер не крутится
/// в холостом цикле: между попытками — отступ.
#[test]
fn live_viewer_beacon_is_not_lowered_and_attempts_back_off() {
    let lobby = lobby();
    let beacon = Beacon::open(&lobby).unwrap();
    beacon.raise().unwrap(); // «вьюер» — этот процесс, он жив
    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    stays(
        "маяк живого вьюера взведён",
        Duration::from_millis(400),
        || beacon.is_raised().unwrap(),
    );
    let st = producer.stats();
    assert_eq!((st.connects, st.failures), (0, 0), "{st:?}");
    assert!(producer.last_error().is_none());

    // Лобби появилось — продюсер подключается после очередного отступа.
    let server = ShmServer::start(&lobby).unwrap();
    until("подключение", || producer.is_connected());
    assert_eq!(first_session(&server).status(), SessionStatus::Streaming);
}

/// Политика безопасности объектов задаётся с обеих сторон и не мешает
/// подключению.
#[test]
fn explicit_object_security_connects() {
    let lobby = lobby();
    let p = profiler();
    let producer = ShmProducer::start(
        &p,
        ShmConfig {
            security: prof_shm::ObjectSecurity::Everyone,
            ..config(&lobby)
        },
    )
    .unwrap();
    let server = ShmServer::start_with(&lobby, &prof_shm::ObjectSecurity::Everyone).unwrap();
    until("подключение", || producer.is_connected());
    assert_eq!(first_session(&server).status(), SessionStatus::Streaming);
}

/// Закрытие сессии во вьюере: `BYE` «закрыто», продюсер не
/// переподключается к этому вьюеру; вьюер перезапущен — подключается.
#[test]
fn closed_session_is_not_reopened_until_a_new_viewer_generation() {
    let lobby = lobby();
    let p = profiler();
    let slot = LocationSlot::new();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    let server = ShmServer::start(&lobby).unwrap();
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
    record(&p, &slot, "shm.closed", 5);
    stays(
        "не переподключается к тому же вьюеру",
        Duration::from_millis(500),
        || producer.stats().connects == 1 && server.sessions().is_empty(),
    );

    drop(server); // поколение кончилось
    let server = ShmServer::start(&lobby).unwrap();
    until(
        "новое поколение — подключение",
        || producer.stats().connects == 2,
    );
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
    let server = ShmServer::start(&lobby).unwrap();
    let s = first_session(&server);
    until("данные", || s.live().read().zone_count() >= 3);
    let bogus = LocationId::from_raw(4_000_000);
    s.send_control(Control::CallsiteState(bogus, CallsiteState::Off))
        .unwrap();
    s.send_control(Control::CallsiteState(
        LocationId::from_raw(0),
        CallsiteState::Off,
    ))
    .unwrap();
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
    let server = ShmServer::start(&lobby).unwrap();
    until("подключение", || producer.is_connected());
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
    fn try_send(&self, data: &[u8]) -> xshm::c_core::Result<()> {
        self.sender.submit_lossless(data)?.wait()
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
/// продюсер переподключался без паузы. Теперь `BYE` с причиной и
/// поколением, сессия не создаётся.
#[test]
fn foreign_revision_gets_a_bye_with_reason_and_generation() {
    let lobby = lobby();
    let server = ShmServer::start(&lobby).unwrap();
    let (client, h) = raw_client(&lobby, proto::PROTO_REV + 1);
    until("отключён", || h.down.load(Ordering::Acquire) == 1);
    let bye = bye_of(&h).expect("BYE до отключения");
    assert_eq!(bye.reason, ByeReason::Revision);
    assert!(bye.generation.is_some(), "поколение вьюера");
    assert!(server.sessions().is_empty(), "сессии нет");
    client.stop();
}

/// Данные до заголовка потока не копятся: нарушение протокола — `BYE`
/// и отключение. Потеря первого сообщения видна (нумерация с 0).
#[test]
fn data_before_hello_is_a_protocol_error_and_first_loss_is_counted() {
    let lobby = lobby();
    let server = ShmServer::start(&lobby).unwrap();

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

/// Большой поток доходит целиком: история в десятки МиБ уходит пачкой
/// быстрее, чем вьюер читает, — очередь xshm заполняется, продюсер спит до
/// события «вьюер освободил место» (без опроса) и ничего не теряет; живые
/// данные после неё — тоже.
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
    const HISTORY: usize = 1_500_000;
    const LIVE: usize = 200_000;
    let fill = |n: usize| {
        for _ in 0..n / BATCH {
            record(&p, &slot, "shm.heavy", BATCH);
            // Слив после каждой пачки: кольца профайлера не переполняются,
            // вся нагрузка — на транспорт.
            p.drain_now();
        }
    };
    fill(HISTORY);
    let server = ShmServer::start(&lobby).unwrap();
    let s = first_session(&server);
    // Под нагрузкой (параллельные тесты) регистрация может не уложиться в
    // `lobby_timeout` продюсера (200 мс): он штатно повторяет после отступа,
    // ничего не теряя. Проверяется передача — ошибки только до подключения.
    let failures_before = producer.stats().failures;
    fill(LIVE);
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
    assert_eq!(st.failures, failures_before, "ошибок после подключения нет");
    assert_eq!(st.connects, 1, "одна сессия, без переподключений");
    eprintln!("heavy: {st:?}");
}

/// Вьюер другой ревизии (моделируется сырым `DispatchServer`): отказывает
/// `BYE(Revision, g)` прямо в `on_client_connect`, как `refuse`.
struct NewerViewer {
    generation: u64,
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
            generation: Some(self.generation),
        }
        .encode(&mut msg);
        let _ = sender.submit_try_send(peer, &msg);
        let _ = sender.submit_disconnect(peer);
    }
}

/// Регрессия (xshm, ревизия 2 от 25.09.2026): отказ из `on_client_connect`
/// терялся — клиент xshm откатывал рукопожатие канала, который сервер уже
/// закрыл, и переподключался к исчезнувшему каналу вечно (`BYE` не доходил,
/// продюсер считал себя подключённым). Теперь отказ по ревизии доходит как
/// `Rejected`: продюсер не переподключается к этому вьюеру, пока не кончится
/// его поколение, а после — подключается снова.
#[test]
fn revision_refusal_from_on_client_connect_is_a_rejection() {
    let lobby = lobby();
    let generation = 0x5EED_0000_0000_0001_u64;
    let generation_end = Beacon::open(&proto::generation_name(&lobby, generation)).unwrap();
    generation_end.lower().unwrap();
    let viewer = Arc::new(NewerViewer {
        generation,
        registrations: AtomicU32::new(0),
    });
    let handler = viewer.clone();
    let mut server = DispatchWorker::start(
        &lobby,
        DispatchOptions::default(),
        QueueLimits::default(),
        move |sender, event| {
            if let DispatchEvent::Connected { peer, .. } = event {
                handler.on_client_connect(sender, &peer);
            }
        },
    )
    .unwrap();
    let beacon = Beacon::open(&lobby).unwrap();
    beacon.raise().unwrap();

    let p = profiler();
    let producer = ShmProducer::start(&p, config(&lobby)).unwrap();
    until("отказ принят", || {
        producer.stats().rejections == 1
    });
    assert!(!producer.is_connected());
    stays(
        "спит до конца поколения — без повторных регистраций",
        Duration::from_millis(600),
        || viewer.registrations.load(Ordering::Acquire) == 1 && producer.stats().rejections == 1,
    );

    // Поколение кончилось (вьюер «перезапущен» тем же сервером) — продюсер
    // просыпается и регистрируется снова.
    generation_end.raise().unwrap();
    until("новая регистрация", || {
        viewer.registrations.load(Ordering::Acquire) >= 2
    });
    drop(producer);
    beacon.lower().unwrap();
    server.stop().unwrap();
}

/// Собственный дескриптор передаётся C-ядру и работает для маяков, лобби
/// и созданного позднее канала. Команда подтверждается фактической отправкой.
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
    let producer = ShmProducer::start(
        &p,
        ShmConfig {
            security,
            ..config(&lobby)
        },
    )
    .unwrap();
    let session = first_session(&server);
    session
        .send_control(Control::CallsiteState(
            LocationId::from_raw(0xFFFF_FFFE),
            CallsiteState::Off,
        ))
        .unwrap()
        .wait_timeout(Duration::from_secs(5))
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
