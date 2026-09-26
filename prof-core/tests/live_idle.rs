//! Событийная модель живой истории: простой при включённой записи —
//! ноль публикаций, вызовов `on_change` и пробуждений потока приёма;
//! выключенная запись — ноль пробуждений коллектора; концы зон,
//! закрытых после выключения, доходят до истории без опроса.
//!
//! Отдельный процесс: таблица колсайтов и журнал состояний общие для
//! процесса — чужие тесты давали бы «данные» в простое. Тесты файла идут
//! по одному (`SERIAL`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use prof_core::{LiveCollector, Location, LocationSlot, Profiler};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

fn at(name: &'static str) -> Location {
    Location::new(name, file!(), line!(), "live_idle")
}

/// Ждать `cond` не дольше 5 с (без `flush`: данные должен довезти сам
/// коллектор).
fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < deadline, "не дождались: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn idle_with_recording_on_publishes_nothing() {
    let _serial = serial();
    // Часы по умолчанию (TSC, если есть): калибровка часов раз в секунду
    // не должна превращаться в публикацию и перерисовку.
    let p = Profiler::builder().enabled(true).build();
    let live = LiveCollector::new(p.clone()).unwrap();
    let changes = Arc::new(AtomicU64::new(0));
    {
        let changes = Arc::clone(&changes);
        live.set_on_change(Some(Arc::new(move || {
            changes.fetch_add(1, Ordering::Relaxed);
        })));
    }
    static SLOT: LocationSlot = LocationSlot::new();
    {
        let _z = p.zone(&SLOT, at("idle.work"));
    }
    wait_for("зона принята", || {
        let c = live.read();
        c.zone_count() == 1 && c.open_zones().count() == 0
    });
    // Коллектор уснул; хвосты публикации (отложенная — через ≤ 16 мс)
    // успокоились.
    let wakeups = settle(&p);
    std::thread::sleep(Duration::from_millis(100));
    let stats = live.stats();
    let seen_changes = changes.load(Ordering::Relaxed);
    assert_eq!(p.recorder_stats().collector_wakeups, wakeups);

    std::thread::sleep(Duration::from_millis(1_500));

    let after = live.stats();
    assert_eq!(after.publishes, stats.publishes, "публикаций в простое нет");
    assert_eq!(
        changes.load(Ordering::Relaxed),
        seen_changes,
        "on_change в простое не зовётся"
    );
    assert_eq!(
        after.syncs, stats.syncs,
        "поток приёма в простое не просыпается"
    );
    // Коллектор спит без таймера и при включённой записи.
    assert_eq!(
        p.recorder_stats().collector_wakeups,
        wakeups,
        "коллектор в простое не просыпается"
    );
}

#[test]
fn zone_closed_after_disable_reaches_history_without_polling() {
    let _serial = serial();
    let p = Profiler::builder().enabled(true).build();
    let live = LiveCollector::new(p.clone()).unwrap();
    let (opened_tx, opened_rx) = mpsc::channel();
    let (close_tx, close_rx) = mpsc::channel::<()>();
    let (exit_tx, exit_rx) = mpsc::channel::<()>();
    let worker = {
        let p = p.clone();
        std::thread::spawn(move || {
            static SLOT: LocationSlot = LocationSlot::new();
            let zone = p.zone(&SLOT, at("idle.long"));
            opened_tx.send(()).unwrap();
            close_rx.recv().unwrap();
            drop(zone);
            // Поток жив дальше: проверяется именно конец зоны.
            exit_rx.recv().unwrap();
        })
    };
    opened_rx.recv().unwrap();
    wait_for("начало зоны принято", || {
        live.read().open_zones().count() == 1
    });
    let before = p.recorder_stats().collector_wakeups;
    p.set_enabled(false);
    // Коллектор замечает выключение и паркуется без таймаута.
    let parked = settle_after(&p, before);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        p.recorder_stats().collector_wakeups,
        parked,
        "без записи коллектор не просыпается"
    );
    close_tx.send(()).unwrap();
    wait_for("конец зоны принят", || {
        let c = live.read();
        c.zone_count() == 1 && c.open_zones().count() == 0
    });
    exit_tx.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn implicit_collector_lives_while_live_collectors_do() {
    let _serial = serial();
    let p = Profiler::builder().enabled(true).build();
    assert!(!p.collector_running());
    let a = LiveCollector::new(p.clone()).unwrap();
    let b = LiveCollector::new(p.clone()).unwrap();
    assert!(p.collector_running(), "запущен неявно");
    drop(a);
    assert!(p.collector_running(), "второй ещё пользуется");
    drop(b);
    assert!(
        !p.collector_running(),
        "последний ушёл — коллектор остановлен"
    );

    // Запущенный явно — остаётся.
    assert!(p.start_collector(Duration::from_millis(1)));
    drop(LiveCollector::new(p.clone()).unwrap());
    assert!(p.collector_running());
    // Явный запуск поверх неявного делает коллектор явным.
    p.stop_collector();
    let c = LiveCollector::new(p.clone()).unwrap();
    assert!(!p.start_collector(Duration::from_millis(1)));
    drop(c);
    assert!(p.collector_running());
    p.stop_collector();
}

// ── Событийный коллектор (ворота сна, `prof_core::gate`) ────────────────

/// Дождаться сна коллектора без таймера (`RecorderStats::collector_asleep`
/// — наблюдаемый сон, не «N мс без пробуждений»: под нагрузкой поток
/// коллектора мог просто не успеть проснуться). Число пробуждений в
/// момент сна.
fn settle(p: &Profiler) -> u64 {
    settle_after(p, 0)
}

/// [`settle`] после пробуждения номер `since`: действие, будившее
/// коллектор только `unpark` (включение записи, новый синк), флаг сна не
/// гасит, пока коллектор не проснулся.
fn settle_after(p: &Profiler, since: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = p.recorder_stats();
        if s.collector_asleep && s.collector_wakeups > since {
            return s.collector_wakeups;
        }
        assert!(Instant::now() < deadline, "коллектор не уснул: {s:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Слив с событиями потоков (не только системными блоками).
fn has_thread_blocks(s: &prof_core::Snapshot) -> bool {
    s.blocks.iter().any(|b| b.stream_id != 0)
}

#[test]
fn recording_on_idle_collector_sleeps_and_first_write_wakes_it() {
    let _serial = serial();
    let p = Profiler::builder()
        .enabled(true)
        .background_collector()
        .build();
    let (sink, rx) = prof_core::ChannelSink::new();
    let _ = p.add_sink(Box::new(sink));
    static SLOT: LocationSlot = LocationSlot::new();
    drop(p.zone(&SLOT, at("gate.first")));
    rx.recv_timeout(Duration::from_secs(5)).expect("слив");
    let parked = settle(&p);
    while rx.try_recv().is_ok() {}

    // Запись включена, данных нет: ни одного пробуждения за секунду.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(
        p.recorder_stats().collector_wakeups,
        parked,
        "запись включена, данных нет — коллектор спит без таймера"
    );
    assert!(rx.try_recv().is_err(), "в простое синки ничего не получают");

    // Первая запись после сна (из другого потока) будит коллектор.
    {
        let p = p.clone();
        std::thread::spawn(move || drop(p.zone(&SLOT, at("gate.first"))))
            .join()
            .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let s = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("первая зона после сна не разбудила коллектор");
        if has_thread_blocks(&s) {
            break;
        }
    }
    assert!(p.recorder_stats().collector_wakeups > parked);
    p.shutdown();
}

#[test]
fn every_record_kind_wakes_the_sleeping_collector() {
    let _serial = serial();
    let p = Profiler::builder()
        .enabled(true)
        .background_collector()
        .build();
    let (sink, rx) = prof_core::ChannelSink::new();
    let _ = p.add_sink(Box::new(sink));
    static ZONE: LocationSlot = LocationSlot::new();
    static MARK: LocationSlot = LocationSlot::new();
    let zone = ZONE.get_or_intern(|| at("gate.kind.zone"));
    let mark = MARK.get_or_intern(|| at("gate.kind.mark"));
    type Write = Box<dyn Fn(&Profiler)>;
    let kinds: Vec<(&str, Write)> = vec![
        ("зона", Box::new(move |p| drop(p.zone_id(zone)))),
        ("кадр", Box::new(move |p| p.frame(mark))),
        ("график", Box::new(move |p| p.plot(mark, 1.0))),
        ("счётчик", Box::new(move |p| p.counter(mark, 1.0))),
        (
            "сообщение",
            Box::new(move |p| p.message(mark, prof_core::Level::Info, "m")),
        ),
        (
            "расширение",
            Box::new(|p| {
                let _ = p.ext_record(0xE0, true, b"x");
            }),
        ),
        (
            "выделение памяти",
            Box::new(|p| {
                let _ = p.record_mem_alloc(&prof_core::format::AllocRecord {
                    ptr: 0x10,
                    size: 8,
                    align: 8,
                    ..Default::default()
                });
            }),
        ),
        (
            "освобождение памяти",
            Box::new(|p| {
                let _ = p.record_mem_free(0x10, 0);
            }),
        ),
    ];
    for (what, write) in kinds {
        settle(&p);
        while rx.try_recv().is_ok() {}
        write(&p);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let s = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("{what}: запись не разбудила спящий коллектор"));
            if has_thread_blocks(&s) {
                break;
            }
        }
    }
    p.shutdown();
}

#[test]
fn dense_stream_does_not_wake_the_collector_per_record() {
    let _serial = serial();
    let p = Profiler::builder()
        .enabled(true)
        .ring_bytes(8 << 20)
        .memory_budget(256 << 20)
        .background_collector()
        .build();
    let live = LiveCollector::new(p.clone()).unwrap();
    settle(&p);
    let before = p.recorder_stats().collector_wakeups;
    static SLOT: LocationSlot = LocationSlot::new();
    let started = Instant::now();
    let zones = 200_000u64;
    for _ in 0..zones {
        drop(p.zone(&SLOT, at("gate.dense")));
    }
    let elapsed = started.elapsed();
    wait_for("плотный поток принят", || {
        live.read().zone_count() as u64 == zones
    });
    let wakeups = p.recorder_stats().collector_wakeups - before;
    assert_eq!(p.recorder_stats().dropped_events, 0, "потерь нет");
    // Пока идут данные — слив раз в интервал (1 мс) или подряд при
    // плотном потоке, но не на каждую запись.
    assert!(
        wakeups < zones / 100,
        "пробуждений {wakeups} на {zones} зон за {elapsed:?}"
    );
}

#[test]
fn sparse_writes_wake_once_per_idle_period() {
    let _serial = serial();
    let p = Profiler::builder()
        .enabled(true)
        .background_collector()
        .build();
    let live = LiveCollector::new(p.clone()).unwrap();
    settle(&p);
    let before = p.recorder_stats().collector_wakeups;
    static SLOT: LocationSlot = LocationSlot::new();
    // Пять «кадров» по сто зон с паузой: каждый кадр будит коллектор
    // один раз (первая запись), дальше — слив по интервалу и сон.
    for frame in 1..=5u64 {
        for _ in 0..100 {
            drop(p.zone(&SLOT, at("gate.sparse")));
        }
        wait_for("кадр принят", || {
            live.read().zone_count() as u64 == frame * 100
        });
        settle(&p);
    }
    let wakeups = p.recorder_stats().collector_wakeups - before;
    // На кадр: пробуждение, слив, контрольный слив, сон (+ редкие лишние
    // пробуждения `park`).
    assert!(wakeups <= 5 * 6, "пробуждений {wakeups} на 5 кадров");
}

#[test]
fn lock_release_after_disable_reaches_history_without_flush() {
    let _serial = serial();
    // Блокировки пишет только установленный профайлер: единственный
    // `install` в этом процессе.
    let p = prof_core::install(Profiler::builder().enabled(true).build())
        .unwrap_or_else(|_| panic!("install в этом процессе — один"));
    let live = LiveCollector::new(p.clone()).unwrap();
    let m = prof_core::sync::Mutex::named("gate.lock", 0u32);
    let guard = m.lock().unwrap();
    wait_for("захват принят", || live.stats().bytes > 0);
    let before = p.recorder_stats().collector_wakeups;
    p.set_enabled(false);
    settle_after(&p, before);
    std::thread::sleep(Duration::from_millis(50));
    let bytes = live.stats().bytes;
    // «Отпущена» записанного захвата пишется и при выключенной записи —
    // и будит спящий коллектор (без `flush` и без опроса).
    drop(guard);
    wait_for("отпускание принято", || {
        live.stats().bytes > bytes
    });
    p.set_enabled(true);
}

#[test]
fn stopping_an_explicit_collector_keeps_it_for_leaseholders() {
    let _serial = serial();
    let p = Profiler::builder().enabled(true).build();
    // A: арендован, потом запущен явно и остановлен явно — арендатор не
    // остаётся без слива.
    let live = LiveCollector::new(p.clone()).unwrap();
    assert!(!p.start_collector(Duration::from_millis(1)), "уже запущен");
    p.stop_collector();
    assert!(p.collector_running(), "аренда держит поток");
    static SLOT: LocationSlot = LocationSlot::new();
    drop(p.zone(&SLOT, at("gate.lease")));
    wait_for("данные доходят без flush", || {
        live.read().zone_count() == 1
    });
    drop(live);
    assert!(!p.collector_running(), "последний арендатор ушёл");

    // B: `shutdown` при аренде тоже не отнимает поток; уход одного
    // арендатора не останавливает поток другого.
    let a = LiveCollector::new(p.clone()).unwrap();
    p.shutdown();
    assert!(p.collector_running());
    let b = LiveCollector::new(p.clone()).unwrap();
    drop(a);
    assert!(p.collector_running(), "у второго аренда жива");
    drop(p.zone(&SLOT, at("gate.lease")));
    wait_for("второй получает данные", || {
        b.read().zone_count() == 1
    });
    drop(b);
    assert!(!p.collector_running());
}

#[test]
fn file_tail_is_flushed_before_the_collector_sleeps() {
    let _serial = serial();
    let p = Profiler::builder()
        .enabled(true)
        .background_collector()
        .build();
    let path = std::env::temp_dir().join(format!("prof-gate-tail-{}.prof", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();
    let recorder = prof_core::export::StreamRecorder::with_writer(
        std::io::BufWriter::with_capacity(1 << 20, file),
        p.stream_info(),
        prof_core::export::RecorderOptions {
            // Сброс по времени — через час: хвост на диске только если
            // коллектор сбросил синк перед сном.
            flush_interval: Duration::from_secs(3600),
            ..prof_core::export::RecorderOptions::default()
        },
    )
    .unwrap();
    let _ = p.add_sink(Box::new(recorder));
    settle(&p);
    let empty = std::fs::metadata(&path).unwrap().len();
    static SLOT: LocationSlot = LocationSlot::new();
    for _ in 0..10 {
        drop(p.zone(&SLOT, at("gate.file")));
    }
    wait_for("хвост на диске", || {
        std::fs::metadata(&path).unwrap().len() > empty
    });
    p.shutdown();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sync_collector_reports_new_data_by_event() {
    let _serial = serial();
    let p = Profiler::manual();
    p.set_enabled(true);
    let mut c = prof_core::Collector::new(p.clone());
    let calls = Arc::new(AtomicU64::new(0));
    {
        let calls = Arc::clone(&calls);
        c.set_on_data(Some(Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
        })));
    }
    static SLOT: LocationSlot = LocationSlot::new();
    let zone_elsewhere = |p: &Profiler| {
        let p = p.clone();
        std::thread::spawn(move || {
            let _z = p.zone(&SLOT, at("gate.sync"));
            p.advance(10);
        })
        .join()
        .unwrap();
    };
    let _ = c.update();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // `update` слил всё и уснул: первая запись другого потока — событие,
    // следующие — нет (до следующего `update`).
    zone_elsewhere(&p);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "первая запись после сна");
    zone_elsewhere(&p);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "не чаще раза на простой");
    assert!(c.update());
    assert_eq!(c.capture().zone_count(), 2);

    // Поток UI (этот), профилирующий свой кадр, событий не даёт; другой —
    // даёт.
    c.set_ignore_thread(Some(prof_core::current_thread_id()));
    let _ = c.update();
    let seen = calls.load(Ordering::SeqCst);
    {
        let _z = p.zone(&SLOT, at("gate.sync"));
        p.advance(10);
    }
    assert_eq!(calls.load(Ordering::SeqCst), seen, "свой поток не будит");
    zone_elsewhere(&p);
    assert_eq!(calls.load(Ordering::SeqCst), seen + 1, "чужой будит");
    assert!(c.update());
    assert_eq!(c.capture().zone_count(), 4, "данные своего потока приняты");

    // Хвост после выключения записи — тем же событием.
    let (opened_tx, opened_rx) = mpsc::channel();
    let (close_tx, close_rx) = mpsc::channel::<()>();
    let worker = {
        let p = p.clone();
        std::thread::spawn(move || {
            let z = p.zone(&SLOT, at("gate.sync"));
            opened_tx.send(()).unwrap();
            close_rx.recv().unwrap();
            drop(z);
        })
    };
    opened_rx.recv().unwrap();
    let _ = c.update();
    p.set_enabled(false);
    let seen = calls.load(Ordering::SeqCst);
    close_tx.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        seen + 1,
        "конец зоны после выключения — событие"
    );
    let _ = c.update();
    assert_eq!(c.capture().open_zones().count(), 0);
    c.set_on_data(None);
}

// ── Отсоединение живой истории (`LiveCollector::detach`) ────────────────

/// Зона на отдельном потоке (закрыта, поток завершён).
fn zone_on_worker(p: &Profiler, name: &'static str) {
    let p = p.clone();
    std::thread::spawn(move || {
        static SLOT: LocationSlot = LocationSlot::new();
        drop(p.zone(&SLOT, at(name)));
    })
    .join()
    .unwrap();
}

#[test]
fn detached_history_of_an_on_demand_profiler_stops_recording_and_sleeps() {
    let _serial = serial();
    // Как VectRE с `prof-shm`: запись запрошена всегда, пишется, пока
    // есть синк.
    let p = Profiler::builder().enabled(true).on_demand(true).build();
    assert!(!p.is_enabled(), "без синков не пишет");
    let live = LiveCollector::new(p.clone()).unwrap();
    assert!(p.is_enabled(), "синк истории включил запись");
    let changes = Arc::new(AtomicU64::new(0));
    {
        let changes = Arc::clone(&changes);
        live.set_on_change(Some(Arc::new(move || {
            changes.fetch_add(1, Ordering::Relaxed);
        })));
    }
    zone_on_worker(&p, "detach.before");
    wait_for("зона принята", || live.read().zone_count() == 1);

    assert!(live.detach());
    assert!(!p.is_enabled(), "история скрыта — запись выключена");
    let stats = live.stats();
    let seen = changes.load(Ordering::Relaxed);
    zone_on_worker(&p, "detach.hidden");
    std::thread::sleep(Duration::from_millis(200));
    let after = live.stats();
    assert_eq!(after.syncs, stats.syncs, "поток приёма не просыпается");
    assert_eq!(after.publishes, stats.publishes, "публикаций нет");
    assert_eq!(
        changes.load(Ordering::Relaxed),
        seen,
        "on_change не зовётся"
    );
    assert_eq!(live.read().zone_count(), 1, "история сохранена");

    assert!(live.attach());
    assert!(p.is_enabled(), "подключена — запись снова идёт");
    zone_on_worker(&p, "detach.after");
    wait_for("приём продолжился", || {
        live.read().zone_count() == 2
    });
    let c = live.read();
    assert_eq!(c.integrity().lost_blocks, 0);
    assert_eq!(c.open_zones().count(), 0);
    live.set_on_change(None);
}

#[test]
fn detached_history_does_not_wake_while_another_sink_records() {
    let _serial = serial();
    let p = Profiler::builder().enabled(true).on_demand(true).build();
    // Другой синк (как `prof-shm`): запись идёт и без истории.
    let (sink, rx) = prof_core::ChannelSink::new();
    let _ = p.add_sink(Box::new(sink));
    let live = LiveCollector::new(p.clone()).unwrap();
    static SLOT: LocationSlot = LocationSlot::new();
    let open = p.zone(&SLOT, at("detach.shared.open"));
    wait_for("открытая зона принята", || {
        live.read().open_zones().count() == 1
    });

    assert!(live.detach());
    assert!(p.is_enabled(), "другой синк держит запись");
    assert_eq!(
        live.read().open_zones().count(),
        0,
        "закрыта при отсоединении"
    );
    let stats = live.stats();
    drop(open);
    zone_on_worker(&p, "detach.shared.hidden");
    // Другой синк данные получил — значит, коллектор их слил.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got = false;
    while !got {
        let s = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("другой синк получает данные");
        got = has_thread_blocks(&s);
    }
    std::thread::sleep(Duration::from_millis(100));
    let after = live.stats();
    assert_eq!(after.syncs, stats.syncs, "история не просыпается");
    assert_eq!(after.publishes, stats.publishes);
    assert_eq!(live.read().zone_count(), 1);

    assert!(live.attach());
    zone_on_worker(&p, "detach.shared.after");
    // И поток, писавший за разрывом (номера его блоков ушли вперёд).
    drop(p.zone(&SLOT, at("detach.shared.open")));
    wait_for("приём продолжился", || {
        live.read().zone_count() == 3
    });
    let c = live.read();
    let i = c.integrity();
    assert_eq!(i.lost_blocks, 0, "разрыв — не потеря");
    assert_eq!(i.unmatched_ends, 0, "конец зоны за разрывом не пришёл");
    assert!(
        c.annotations()
            .iter()
            .any(|a| a.text == LiveCollector::DETACHED_ANNOTATION),
        "отметка «отсоединено»"
    );
}
