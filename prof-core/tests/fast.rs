//! Установленный профайлер: макросы на быстром пути `prof-fast` (фича
//! `fast`) или на безопасном (без фичи) — поведение одно. Отдельный бинарь:
//! `install` один на процесс, поэтому всё — в одном тесте по шагам.
//!
//! Шаги: переход кольца безопасной привязки в полосу при установке (зона,
//! открытая до `install`, закрывается после), вложенность и приписки,
//! повторный вход из `Display` аргумента, паника в зоне и в `Display`,
//! состояние колсайтов на быстром пути, стресс со сменой потоков (потоки
//! создаются и завершаются во время записи, коллектор работает в фоне).
#![cfg(feature = "enabled")]

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prof_core::format::{BlockReader, Record};
use prof_core::{
    CallsiteState, Capture, Location, LocationSlot, Profiler, Sink, Snapshot, StatsOrder, install,
    profile_scope, set_callsite_state, zone_text, zone_value,
};

/// Синк, копящий все сливы.
struct Keep(Arc<Mutex<Snapshot>>);

impl Sink for Keep {
    fn on_snapshot(&mut self, snapshot: &Snapshot) {
        self.0.lock().unwrap().append_copy(snapshot);
    }
}

struct Env {
    p: Profiler,
    kept: Arc<Mutex<Snapshot>>,
}

impl Env {
    fn capture(&self) -> Capture {
        self.p.drain_now();
        let mut c = Capture::new();
        c.ingest(&self.kept.lock().unwrap());
        c
    }

    fn count(&self, name: &str) -> u64 {
        let c = self.capture();
        c.history_stats(StatsOrder::CountDesc)
            .iter()
            .find(|s| c.location(s.location).is_some_and(|l| l.name == name))
            .map_or(0, |s| s.count)
    }

    fn thread_exits(&self) -> usize {
        self.p.drain_now();
        let kept = self.kept.lock().unwrap();
        kept.blocks
            .iter()
            .flat_map(|b| BlockReader::new(&b.bytes).unwrap())
            .filter(|r| matches!(r, Ok(Record::ThreadExit { .. })))
            .count()
    }
}

#[test]
fn installed_profiler_records_through_one_lane_per_thread() {
    let p = Profiler::builder()
        .memory_budget(1 << 30)
        .ring_bytes(1 << 20)
        .enabled(true)
        .build();
    let kept = Arc::new(Mutex::new(Snapshot::new()));
    p.add_sink(Box::new(Keep(Arc::clone(&kept))));

    // Зона, открытая безопасным путём до установки, закрывается после неё:
    // кольцо и глубина переходят в полосу, поток остаётся одним.
    static PRE: LocationSlot = LocationSlot::new();
    let handle = p.clone();
    let pre = p.zone(&PRE, Location::new("fast.pre", file!(), line!(), "fast"));
    let p = install(handle).expect("первая установка");
    assert_eq!(p.uses_fast_path(), prof_core::FAST_PATH);
    assert_eq!(p.recorder_stats().fast_path, prof_core::FAST_PATH);
    {
        let _inner = profile_scope!("fast.after_install");
    }
    drop(pre);
    let env = Env { p, kept };
    assert_eq!(env.count("fast.pre"), 1);
    assert_eq!(env.count("fast.after_install"), 1);
    let c = env.capture();
    let lanes: Vec<_> = c.lanes().filter(|l| l.zone_count() > 0).collect();
    assert_eq!(lanes.len(), 1, "один поток — одна дорожка");

    nesting_and_extras(&env);
    reentrant_display_is_skipped(&env);
    panics_unwind_cleanly(&env);
    callsite_states_apply(&env);
    thread_churn(&env);
    thread_exit_while_off(&env);

    let integrity = env.capture().integrity();
    assert_eq!(integrity.dropped_events, 0);
    assert_eq!(integrity.orphan_zones, 0, "все зоны закрыты: {integrity:?}");
    assert_eq!(integrity.unmatched_ends, 0);
    assert_eq!(integrity.malformed_records, 0);
}

fn nesting_and_extras(env: &Env) {
    {
        let outer = profile_scope!("fast.outer");
        outer.value(7u32);
        outer.color(0x00FF_8800);
        let _text = profile_scope!("fast.text", "row {}", 42);
        zone_text!("n = {}", 3);
        zone_value!(3u32);
        let _deep = profile_scope!("fast.deep");
    }
    let c = env.capture();
    let find = |name: &str| {
        c.lanes()
            .flat_map(|lane| {
                (0..lane.depth_count())
                    .flat_map(move |d| lane.zones(d).iter().map(move |z| (d, *z)))
            })
            .find(|(_, z)| c.location(z.location).is_some_and(|l| l.name == name))
    };
    let (d_outer, _) = find("fast.outer").expect("outer");
    let (d_text, _) = find("fast.text").expect("text");
    let (d_deep, _) = find("fast.deep").expect("deep");
    assert_eq!((d_text, d_deep), (d_outer + 1, d_outer + 2));
}

/// `Display`, который сам пишет зону (повторный вход в полосу).
struct Reentrant;

impl fmt::Display for Reentrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let _nested = profile_scope!("fast.reentrant.nested");
        f.write_str("reentrant")
    }
}

fn reentrant_display_is_skipped(env: &Env) {
    {
        let _z = profile_scope!("fast.reentrant", Reentrant);
    }
    assert_eq!(env.count("fast.reentrant"), 1);
    // Вложенная из `Display` на быстром пути пропускается (полоса занята),
    // на безопасном — тоже (привязка занята): поток цел в обоих случаях.
    assert_eq!(env.count("fast.reentrant.nested"), 0);
}

struct Explodes;

impl fmt::Display for Explodes {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("Display упал")
    }
}

fn panics_unwind_cleanly(env: &Env) {
    // Паника внутри зоны: гард закрывает зону при раскрутке.
    let r = std::panic::catch_unwind(|| {
        let _z = profile_scope!("fast.panic.zone");
        let _inner = profile_scope!("fast.panic.inner");
        panic!("внутри зоны");
    });
    assert!(r.is_err());
    // Паника в `Display` аргумента: полоса освобождается, запись идёт дальше.
    let r = std::panic::catch_unwind(|| {
        let _z = profile_scope!("fast.panic.display", Explodes);
    });
    assert!(r.is_err());
    {
        let _after = profile_scope!("fast.panic.after");
    }
    // Паника в другом потоке с открытыми зонами.
    let t = std::thread::spawn(|| {
        let _z = profile_scope!("fast.panic.thread");
        panic!("поток упал");
    });
    assert!(t.join().is_err());
    assert_eq!(env.count("fast.panic.zone"), 1);
    assert_eq!(env.count("fast.panic.inner"), 1);
    assert_eq!(env.count("fast.panic.after"), 1);
    assert_eq!(env.count("fast.panic.thread"), 1);
}

fn callsite_states_apply(env: &Env) {
    static OFF: LocationSlot = LocationSlot::new();
    let id = OFF.get_or_intern(|| Location::new("fast.state.off", file!(), line!(), "fast"));
    set_callsite_state(id, CallsiteState::Off);
    for _ in 0..100 {
        let z = env.p.zone(
            &OFF,
            Location::new("fast.state.off", file!(), line!(), "fast"),
        );
        assert!(!z.is_active());
    }
    assert_eq!(env.count("fast.state.off"), 0);
    set_callsite_state(id, CallsiteState::On);
    drop(env.p.zone(
        &OFF,
        Location::new("fast.state.off", file!(), line!(), "fast"),
    ));
    assert_eq!(env.count("fast.state.off"), 1);

    // Выборка 1/10 через макрос: состояние читается до полосы.
    prof_core::set_callsite_state_by_name("fast.state.sampled", CallsiteState::Sampled(10));
    for _ in 0..5_000 {
        let _z = profile_scope!("fast.state.sampled");
    }
    let n = env.count("fast.state.sampled");
    assert!((300..=700).contains(&n), "≈500 из 5000, получено {n}");
    prof_core::clear_callsite_rules();
}

fn thread_churn(env: &Env) {
    const WAVES: usize = 8;
    const PER_WAVE: usize = 32;
    const ZONES: usize = 2_000;
    let exits_before = env.thread_exits();
    assert!(env.p.start_collector(Duration::from_millis(1)));
    for _ in 0..WAVES {
        let workers: Vec<_> = (0..PER_WAVE)
            .map(|i| {
                std::thread::spawn(move || {
                    for n in 0..ZONES {
                        let _a = profile_scope!("fast.churn");
                        if n % 16 == 0 {
                            let _b = profile_scope!("fast.churn.text", "{}/{}", i, n);
                        } else {
                            let _b = profile_scope!("fast.churn.leaf");
                        }
                    }
                })
            })
            .collect();
        for w in workers {
            w.join().unwrap();
        }
    }
    env.p.stop_collector();
    let threads = WAVES * PER_WAVE;
    assert_eq!(env.count("fast.churn"), (threads * ZONES) as u64);
    assert_eq!(
        env.count("fast.churn.text") + env.count("fast.churn.leaf"),
        (threads * ZONES) as u64
    );
    assert_eq!(
        env.thread_exits() - exits_before,
        threads,
        "каждый завершённый поток слит и закрыт (`ThreadExit`)"
    );
    assert_eq!(
        env.p.recorder_stats().threads,
        1,
        "кольца завершённых потоков освобождены"
    );
    assert_eq!(env.p.recorder_stats().dropped_events, 0);
}

/// Поток на полосе (быстрый путь) завершается при выключенной записи:
/// коллектор запаркован, но закрытие кольца деструктором полосы будит его —
/// кольцо освобождается без включения записи и без опроса.
fn thread_exit_while_off(env: &Env) {
    use std::sync::mpsc;
    use std::time::Instant;
    let p = &env.p;
    assert!(p.start_collector(Duration::from_millis(1)));
    let base = p.recorder_stats();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let worker = std::thread::spawn(move || {
        {
            let _z = profile_scope!("fast.exit_while_off");
        }
        ready_tx.send(()).unwrap();
        let _ = go_rx.recv();
    });
    ready_rx.recv().unwrap();
    let with_ring = p.recorder_stats();
    assert_eq!(with_ring.threads, base.threads + 1);
    let before = p.recorder_stats().collector_wakeups;
    p.set_enabled(false);
    // Коллектор уснул (наблюдаемо, `collector_asleep`) после пробуждения
    // выключением.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = p.recorder_stats();
        if s.collector_asleep && s.collector_wakeups > before {
            break;
        }
        assert!(Instant::now() < deadline, "коллектор не уснул: {s:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
    go_tx.send(()).unwrap();
    worker.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let s = p.recorder_stats();
        if s.threads == base.threads {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "кольцо потока полосы не освобождено при выключенной записи: {s:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!p.is_enabled(), "запись не включалась");
    p.set_enabled(true);
    p.stop_collector();
}
