//! Блокировки `prof_core::sync`: конкуренция видна с держателем и местом
//! захвата, без конкуренции — только удержания; без записи — чистый `std`.
//! Отдельный бинарь: `install` — один на процесс.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use prof_core::sync::{Mutex, RwLock};
use prof_core::{Capture, Profiler, install};

/// Профайлер процесса и эксклюзивный доступ к нему: `sync` забирает
/// события всех потоков, параллельные тесты растащили бы их друг у друга.
fn profiler() -> (&'static Profiler, std::sync::MutexGuard<'static, ()>) {
    static P: std::sync::OnceLock<Profiler> = std::sync::OnceLock::new();
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let p = P.get_or_init(|| {
        let p = Profiler::new();
        p.set_enabled(true);
        install(p).expect("install")
    });
    let _ = p.sync(); // чужое — прочь
    (p, serial)
}

#[test]
fn contention_is_recorded_with_holder_and_site() {
    let (p, _serial) = profiler();
    let m = Arc::new(Mutex::named("contended", 0u64));
    let held = Arc::new(AtomicBool::new(false));
    let holder = {
        let (m, held) = (Arc::clone(&m), Arc::clone(&held));
        std::thread::Builder::new()
            .name("holder".into())
            .spawn(move || {
                let mut g = m.lock().unwrap();
                held.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(40));
                *g += 1;
            })
            .unwrap()
    };
    while !held.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
    {
        let mut g = m.lock().unwrap(); // ждёт держателя
        *g += 1;
    }
    holder.join().unwrap();
    assert_eq!(*m.lock().unwrap(), 2);

    let mut c = Capture::new();
    c.ingest(&p.sync());
    let track = c
        .locks()
        .iter()
        .find(|t| {
            c.location(t.key().lock)
                .is_some_and(|l| l.name == "contended")
        })
        .expect("блокировка в истории");
    assert!(track.holds().len() >= 3, "три захвата: {:?}", track.holds());
    assert_eq!(track.waits().len(), 1, "одно ожидание: {:?}", track.waits());
    let w = track.waits()[0];
    assert!(
        w.duration() >= 20_000_000,
        "ждали держателя: {} нс",
        w.duration()
    );
    let holder_tid = track.holds()[0].thread_id;
    assert_eq!(w.holder, Some(holder_tid), "держатель известен");
    assert_ne!(w.thread_id, holder_tid);
    let site = w.site.and_then(|s| c.location(s)).expect("место захвата");
    assert!(site.file.ends_with("locks.rs"), "{}", site.file);
    // Удержания не накладываются: «отпущена» раньше чужого «захвачена».
    let hs = track.holds();
    for pair in hs.to_vec().windows(2) {
        assert!(pair[0].end_ns <= pair[1].start_ns, "{pair:?}");
    }
    let waited = hs.iter().find(|h| h.thread_id == w.thread_id).unwrap();
    assert!(waited.waited_ns >= 20_000_000);

    // Анализ: сводка и выводы.
    let report = prof_core::analysis::lock_report(&c, c.time_range(), true);
    let s = report
        .iter()
        .find(|s| {
            c.location(s.key.lock)
                .is_some_and(|l| l.name == "contended")
        })
        .unwrap();
    assert_eq!(s.contended, 1);
    assert!(s.acquisitions >= 3);
    assert!(s.wait_max_ns >= 20_000_000 && s.hold_max_ns >= 20_000_000);
    assert_eq!(s.blockers.first().map(|b| b.0), Some(holder_tid));
    assert_eq!(s.sites.len(), 1);
    use prof_core::insights::{self, Budgets, InsightKind, LockBudget, Severity};
    let r = insights::run(&c, &Budgets::default(), None);
    let hot = r
        .of_kind(InsightKind::LockHotspot)
        .next()
        .expect("lock.hotspot");
    assert_eq!(hot.severity, Severity::Warn);
    assert!(hot.title.contains("contended"), "{}", hot.title);
    assert!(
        r.of_kind(InsightKind::LockLongHold).next().is_some(),
        "lock.long_hold"
    );
    let mut budgets = Budgets::default();
    budgets.lock.insert(
        "contended".into(),
        LockBudget {
            wait_total_pct: Some(1.0),
            max_hold_us: Some(1_000.0),
        },
    );
    budgets.lock.insert("ghost".into(), LockBudget::default());
    let r = insights::run(&c, &budgets, None);
    assert!(
        r.of_kind(InsightKind::LockHotspot)
            .any(|i| i.severity == Severity::Error)
    );
    assert!(
        r.of_kind(InsightKind::LockLongHold)
            .any(|i| i.severity == Severity::Error)
    );
    assert!(
        r.of_kind(InsightKind::LockHotspot)
            .any(|i| i.title.contains("ghost")),
        "бюджет на несуществующую блокировку — сказано"
    );

    // Файл: блокировки переживают сохранение.
    let mut bytes = Vec::new();
    prof_core::export::save_capture(&c, &mut bytes).unwrap();
    let back = prof_core::export::load_capture(&bytes).unwrap();
    let t2 = back
        .locks()
        .iter()
        .find(|t| {
            back.location(t.key().lock)
                .is_some_and(|l| l.name == "contended")
        })
        .expect("после файла");
    assert_eq!(t2.holds().len(), track.holds().len());
    assert_eq!(t2.waits().len(), 1);
    assert_eq!(t2.waits()[0].holder, w.holder);
    // нс → тики → нс: погрешность — тик часов.
    assert!(t2.waits()[0].duration().abs_diff(w.duration()) <= 2);
    assert!(t2.waits()[0].site.and_then(|s| back.location(s)).is_some());
}

#[test]
fn rwlock_readers_share_and_writer_is_exclusive() {
    let (p, _serial) = profiler();
    let l = RwLock::named("rw", vec![1, 2, 3]);
    {
        let a = l.read().unwrap();
        let b = l.read().unwrap(); // разделяемо — без ожидания
        assert_eq!(a.len() + b.len(), 6);
    }
    l.write().unwrap().push(4);
    let mut c = Capture::new();
    c.ingest(&p.sync());
    let track = c
        .locks()
        .iter()
        .find(|t| c.location(t.key().lock).is_some_and(|l| l.name == "rw"))
        .unwrap();
    let shared = track.holds().iter().filter(|h| h.shared).count();
    let exclusive = track.holds().iter().filter(|h| !h.shared).count();
    assert_eq!((shared, exclusive), (2, 1));
    assert!(track.waits().is_empty(), "без конкуренции ожиданий нет");
}

#[test]
fn instances_of_one_site_are_distinct() {
    let (p, _serial) = profiler();
    let locks: Vec<Mutex<u8>> = (0..3).map(|_| Mutex::named("per-item", 0)).collect();
    for l in &locks {
        drop(l.lock().unwrap());
    }
    let mut c = Capture::new();
    c.ingest(&p.sync());
    let tracks: Vec<_> = c
        .locks()
        .iter()
        .filter(|t| {
            c.location(t.key().lock)
                .is_some_and(|l| l.name == "per-item")
        })
        .collect();
    assert_eq!(tracks.len(), 3, "три экземпляра одного места");
    assert!(
        tracks
            .windows(2)
            .all(|w| w[0].key().lock == w[1].key().lock)
    );
}

// ── общие помощники ─────────────────────────────────────────────────────

fn capture(p: &Profiler) -> Capture {
    let mut c = Capture::new();
    c.ingest(&p.sync());
    c
}

fn tracks<'c>(c: &'c Capture, name: &'c str) -> impl Iterator<Item = &'c prof_core::LockTrack> {
    c.locks()
        .iter()
        .filter(move |t| c.location(t.key().lock).is_some_and(|l| l.name == name))
}

fn track<'c>(c: &'c Capture, name: &'c str) -> &'c prof_core::LockTrack {
    tracks(c, name)
        .next()
        .unwrap_or_else(|| panic!("нет блокировки {name}"))
}

fn wait_flag(flag: &AtomicBool) {
    while !flag.load(Ordering::Acquire) {
        std::thread::yield_now();
    }
}

// ── порядок регистрации потоков ─────────────────────────────────────────

#[test]
fn holder_is_known_when_waiter_registered_first() {
    let (p, _serial) = profiler();
    let m = Arc::new(Mutex::named("order", ()));
    let warm = Arc::new(Mutex::named("order-warm", ()));
    let go = Arc::new(AtomicBool::new(false));
    let held = Arc::new(AtomicBool::new(false));
    // Ждущий поток пишет в профайлер первым: его кольцо сливается раньше.
    let waiter = {
        let (m, go, held) = (Arc::clone(&m), Arc::clone(&go), Arc::clone(&held));
        std::thread::spawn(move || {
            drop(warm.lock().unwrap());
            go.store(true, Ordering::Release);
            wait_flag(&held);
            drop(m.lock().unwrap());
        })
    };
    wait_flag(&go);
    let holder = {
        let (m, held) = (Arc::clone(&m), Arc::clone(&held));
        std::thread::spawn(move || {
            let _g = m.lock().unwrap();
            held.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(30));
        })
    };
    waiter.join().unwrap();
    holder.join().unwrap();
    let c = capture(p);
    let t = track(&c, "order");
    assert_eq!(t.waits().len(), 1, "{:?}", t.waits());
    let w = t.waits()[0];
    let first = t.holds()[0];
    assert_ne!(
        first.thread_id,
        w.thread_id,
        "удержания по времени: {:?}",
        t.holds()
    );
    assert_eq!(w.holder, Some(first.thread_id), "держатель определён");
    assert!(
        t.holds()
            .to_vec()
            .windows(2)
            .all(|p| p[0].start_ns <= p[1].start_ns)
    );
    assert_eq!(t.blocking_hold(&w), Some(&first));
    assert_eq!(t.waits_in(c.time_range()).len(), 1);
    assert_eq!(t.wait_range(c.time_range()), 0..1);
}

// ── пауза и «выкл» посреди удержания ────────────────────────────────────

#[test]
fn pause_in_the_middle_of_a_hold_closes_it() {
    let (p, _serial) = profiler();
    let m = Mutex::named("paused", 0);
    let g = m.lock().unwrap();
    p.set_enabled(false);
    drop(g);
    drop(m.lock().unwrap()); // выключено — не пишется
    p.set_enabled(true);
    let c = capture(p);
    let t = track(&c, "paused");
    assert_eq!(t.holds().len(), 1, "{:?}", t.holds());
    assert_ne!(t.holds()[0].end_ns, prof_core::OPEN, "закрыто");
    assert!(!t.holds()[0].lost_end);
}

#[test]
fn callsite_off_in_the_middle_of_a_hold_closes_it() {
    use prof_core::control::CallsiteState;
    let (p, _serial) = profiler();
    let m = Mutex::named("switched-off", 0);
    drop(m.lock().unwrap());
    let mut c = capture(p);
    let id = track(&c, "switched-off").key().lock;
    let g = m.lock().unwrap();
    p.set_callsite_state(id, CallsiteState::Off);
    drop(g);
    drop(m.lock().unwrap()); // «выкл» — не пишется
    p.set_callsite_state(id, CallsiteState::On);
    c.ingest(&p.sync());
    let t = track(&c, "switched-off");
    assert_eq!(t.holds().len(), 2, "{:?}", t.holds());
    assert!(t.holds().iter().all(|h| h.end_ns != prof_core::OPEN));
}

// ── RwLock под конкуренцией ─────────────────────────────────────────────

#[test]
fn rwlock_writer_waits_for_readers_and_reader_for_writer() {
    let (p, _serial) = profiler();
    let l = Arc::new(RwLock::named("rw-contended", 0u32));
    use std::sync::mpsc;

    // Держатели отпускают только по сигналу, а не по таймеру: даже задержка
    // старта второго читателя не должна менять число держателей писателя.
    let hold = |name: &str, take: fn(&RwLock<u32>, &dyn Fn())| {
        let l = Arc::clone(&l);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                take(&l, &|| {
                    ready_tx.send(()).unwrap();
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("держатель не получил сигнал отпустить");
                });
            })
            .unwrap();
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("поток не захватил блокировку");
        (release_tx, thread)
    };
    let (release_short, short) = hold("reader-short", |l, hold| {
        let _g = l.read().unwrap();
        hold();
    });
    let (release_long, long) = hold("reader-long", |l, hold| {
        let _g = l.read().unwrap();
        hold();
    });
    let lw = Arc::clone(&l);
    let waiting_writer = std::thread::Builder::new()
        .name("waiting-writer".into())
        .spawn(move || *lw.write().unwrap() += 1)
        .unwrap();
    let mut c = Capture::new();
    ingest_until(
        p,
        &mut c,
        "писатель ждёт двух читателей",
        |c| tracks(c, "rw-contended").any(|t| !t.ongoing_waits().is_empty()),
    );
    // Сначала завершается короткое удержание, длинное — строго последним.
    release_short.send(()).unwrap();
    short.join().unwrap();
    release_long.send(()).unwrap();
    long.join().unwrap();
    waiting_writer.join().unwrap();

    // Читатель действительно ждёт писателя: отпускаем после записи ожидания.
    let (release_writer, writer) = hold("writer", |l, hold| {
        let mut g = l.write().unwrap();
        *g += 1;
        hold();
    });
    let lr = Arc::clone(&l);
    let reader = std::thread::Builder::new()
        .name("waiting-reader".into())
        .spawn(move || assert_eq!(*lr.read().unwrap(), 2))
        .unwrap();
    ingest_until(
        p,
        &mut c,
        "читатель ждёт писателя",
        |c| tracks(c, "rw-contended").any(|t| !t.ongoing_waits().is_empty()),
    );
    release_writer.send(()).unwrap();
    writer.join().unwrap();
    reader.join().unwrap();
    c.ingest(&p.sync());

    let t = track(&c, "rw-contended");
    let name = |tid: u32| c.lane(tid).map(|l| l.name().to_owned()).unwrap_or_default();
    assert_eq!(t.waits().len(), 2, "{:?}", t.waits());
    let (w1, w2) = (t.waits()[0], t.waits()[1]);
    assert_eq!(name(w1.holder.unwrap()), "reader-long", "{w1:?}");
    assert_eq!(w1.holders, 2, "в начале ожидания — два читателя: {w1:?}");
    assert_eq!(name(w2.holder.unwrap()), "writer", "{w2:?}");
    assert_eq!(w2.holders, 1);
    let report = prof_core::analysis::lock_report(&c, c.time_range(), false);
    let s = report
        .iter()
        .find(|s| s.key == t.key())
        .expect("сводка экземпляра");
    assert_eq!(s.instances, 1);
    assert_eq!(s.contended, 2);
    assert!(s.contention_ratio() <= 1.0);
    assert_eq!(s.blockers.len(), 2, "{:?}", s.blockers);
    assert!(s.blockers.iter().any(|b| name(b.0) == "reader-long"));
    // Наложение читателей не удваивает занятость.
    assert!(s.hold_total_ns <= c.time_range().len());
}

// ── try_lock, отравление, Condvar, static ───────────────────────────────

#[test]
fn try_lock_records_holds_without_waits() {
    let (p, _serial) = profiler();
    let m = Arc::new(Mutex::named("try", 0));
    let rw = RwLock::named("try-rw", 0);
    {
        let g = m.try_lock().expect("свободна");
        let m2 = Arc::clone(&m);
        let busy = std::thread::spawn(move || {
            matches!(m2.try_lock(), Err(std::sync::TryLockError::WouldBlock))
        })
        .join()
        .unwrap();
        assert!(busy);
        drop(g);
    }
    {
        let _r1 = rw.try_read().unwrap();
        let _r2 = rw.try_read().unwrap();
        assert!(rw.try_write().is_err());
    }
    drop(rw.try_write().unwrap());
    let c = capture(p);
    let t = track(&c, "try");
    assert_eq!(t.holds().len(), 1);
    assert!(t.waits().is_empty());
    let t = track(&c, "try-rw");
    let shared = t.holds().iter().filter(|h| h.shared).count();
    assert_eq!((shared, t.holds().len()), (2, 3));
    assert!(t.waits().is_empty());
}

#[test]
fn poisoned_lock_still_releases_and_can_be_cleared() {
    let (p, _serial) = profiler();
    let m = Arc::new(Mutex::named("poison", 0));
    let rw = Arc::new(RwLock::named("poison-rw", 0));
    let (m2, rw2) = (Arc::clone(&m), Arc::clone(&rw));
    let r = std::thread::spawn(move || {
        let _g = m2.lock().unwrap();
        let _w = rw2.write().unwrap();
        panic!("отравить");
    })
    .join();
    assert!(r.is_err());
    assert!(m.is_poisoned() && rw.is_poisoned());
    drop(m.lock().expect_err("отравлена").into_inner());
    m.clear_poison();
    rw.clear_poison();
    assert!(!m.is_poisoned() && !rw.is_poisoned());
    drop(m.lock().unwrap());
    let c = capture(p);
    let t = track(&c, "poison");
    assert_eq!(t.holds().len(), 3);
    assert!(
        t.holds().iter().all(|h| h.end_ns != prof_core::OPEN),
        "паника отпустила"
    );
    assert!(
        track(&c, "poison-rw")
            .holds()
            .iter()
            .all(|h| h.end_ns != prof_core::OPEN)
    );
}

#[test]
fn condvar_wait_releases_and_reacquires_without_contention() {
    use prof_core::sync::Condvar;
    let (p, _serial) = profiler();
    let pair = Arc::new((Mutex::named("cv", false), Condvar::new()));
    let pair2 = Arc::clone(&pair);
    let notifier = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        let (m, cv) = &*pair2;
        *m.lock().unwrap() = true;
        cv.notify_all();
    });
    {
        let (m, cv) = &*pair;
        let g = cv.wait_while(m.lock().unwrap(), |ready| !*ready).unwrap();
        assert!(*g);
        let (g, timeout) = cv.wait_timeout(g, Duration::from_millis(1)).unwrap();
        assert!(timeout.timed_out());
        drop(g);
    }
    notifier.join().unwrap();
    let c = capture(p);
    let t = track(&c, "cv");
    // Ждавший: захват → ожидание на condvar → захват → таймаут → захват;
    // уведомитель — захват.
    assert!(t.holds().len() >= 4, "{:?}", t.holds());
    assert!(t.holds().iter().all(|h| h.end_ns != prof_core::OPEN));
    for pair in t.holds().to_vec().windows(2) {
        assert!(
            pair[0].end_ns <= pair[1].start_ns,
            "не накладываются: {pair:?}"
        );
    }
    assert!(
        t.waits().iter().all(|w| w.duration() < 20_000_000),
        "ожидание на condvar — не конкуренция: {:?}",
        t.waits()
    );
}

static STATIC_LOCK: Mutex<u32> = Mutex::named("static-lock", 0);
static STATIC_RW: RwLock<u32> = RwLock::new(0);

#[test]
fn const_static_locks_and_one_line_sites() {
    let (p, _serial) = profiler();
    *STATIC_LOCK.lock().unwrap() += 1;
    *STATIC_RW.write().unwrap() += 1;
    let (a, b) = (Mutex::named("one-line", 0), Mutex::named("one-line", 0));
    drop((a.lock().unwrap(), b.lock().unwrap()));
    let c = capture(p);
    assert_eq!(track(&c, "static-lock").holds().len(), 1);
    let rw = c
        .locks()
        .iter()
        .find(|t| {
            c.location(t.key().lock)
                .is_some_and(|l| l.name == "RwLock" && l.file.ends_with("locks.rs"))
        })
        .expect("static RwLock::new");
    assert_eq!(rw.holds().len(), 1);
    let same: Vec<_> = tracks(&c, "one-line").collect();
    assert_eq!(same.len(), 2, "два экземпляра");
    assert_eq!(
        same[0].key().lock,
        same[1].key().lock,
        "одна строка — один колсайт"
    );
    assert_ne!(same[0].key().instance, same[1].key().instance);
}

// ── синтетика: удержание истории, отчёт по окну, формат ─────────────────

mod synthetic {
    use prof_core::analysis::lock_report;
    use prof_core::format::{BlockWriter, LockOp};
    use prof_core::{Capture, LocationId, Retention, TimeRange};

    const LOCK: LocationId = LocationId::from_raw(7);
    const EXCLUSIVE: LockOp = LockOp::Obtain { shared: false };
    const SHARED: LockOp = LockOp::Obtain { shared: true };

    /// Блок потока `stream` с событиями `(тик, событие, экземпляр)`.
    fn block(stream: u32, seq: u64, events: &[(u64, LockOp, u32)]) -> Vec<u8> {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), stream, seq, 0);
        for &(tick, op, instance) in events {
            w.lock(op, tick, LOCK, instance);
        }
        w.finish()
    }

    #[test]
    fn retention_bounds_lock_history_and_drops_empty_tracks() {
        let mut c = Capture::new();
        for i in 0..200u64 {
            let t = i * 100;
            let instance = if i < 100 { 1 } else { 2 };
            c.ingest_block(&block(
                1,
                i,
                &[
                    (t, EXCLUSIVE, instance),
                    (t + 10, LockOp::Release, instance),
                ],
            ));
        }
        assert_eq!(c.locks().len(), 2);
        let cut = c
            .enforce(&Retention {
                max_age_ns: None,
                max_zones: Some(100),
            })
            .expect("предел превышен");
        let held: usize = c.locks().iter().map(|t| t.holds().len()).sum();
        assert!(held <= 100, "{held}");
        assert!(
            c.locks()
                .iter()
                .all(|t| t.holds().iter().all(|h| h.end_ns >= cut))
        );
        assert_eq!(c.locks().len(), 1, "опустевший экземпляр удалён");
        assert_eq!(c.locks()[0].key().instance, 2);
        assert!(c.memory().other > 0, "блокировки в оценке памяти");
    }

    #[test]
    fn lost_blocks_close_open_holds() {
        let mut c = Capture::new();
        c.ingest_block(&block(1, 0, &[(10, EXCLUSIVE, 1)]));
        // seq 1 потерян: «отпущена» не пришла.
        c.ingest_block(&block(1, 2, &[(50, EXCLUSIVE, 2)]));
        let t = &c.locks()[0];
        assert!(t.holds()[0].lost_end, "{:?}", t.holds());
        assert_ne!(t.holds()[0].end_ns, prof_core::OPEN);
    }

    #[test]
    fn report_window_is_consistent() {
        let mut c = Capture::new();
        // Экземпляр 1: поток 1 держит [100, 300); поток 2 ждёт [150, 300),
        // держит [300, 400). Экземпляр 2: читатели 3 и 4 — [100, 200) и
        // [150, 250) (наложение).
        c.ingest_block(&block(
            1,
            0,
            &[(100, EXCLUSIVE, 1), (300, LockOp::Release, 1)],
        ));
        c.ingest_block(&block(
            2,
            0,
            &[
                (150, LockOp::Wait, 1),
                (
                    150,
                    LockOp::Mark {
                        site: LocationId::from_raw(9),
                    },
                    1,
                ),
                (300, EXCLUSIVE, 1),
                (400, LockOp::Release, 1),
            ],
        ));
        c.ingest_block(&block(3, 0, &[(100, SHARED, 2), (200, LockOp::Release, 2)]));
        c.ingest_block(&block(4, 0, &[(150, SHARED, 2), (250, LockOp::Release, 2)]));
        // Окно [200, 350): ожидание обрезано до [200, 300), захват потока 2
        // (300) — в окне, захват потока 1 (100) — нет.
        let r = lock_report(&c, TimeRange::new(200, 350), false);
        let one = r.iter().find(|s| s.key.instance == 1).unwrap();
        assert_eq!((one.acquisitions, one.contended), (1, 1));
        assert_eq!(one.wait_total_ns, 100);
        assert_eq!(one.wait_max_ns, 150, "максимум — целое ожидание");
        assert_eq!(one.hold_total_ns, 150, "[200, 350) занято целиком");
        assert_eq!(one.blockers, vec![(1, 100)]);
        assert_eq!(one.sites, vec![(LocationId::from_raw(9), 1, 100)]);
        assert_eq!(one.longest_blocking_hold.map(|h| h.thread_id), Some(1));
        let two = r.iter().find(|s| s.key.instance == 2).unwrap();
        assert_eq!(two.acquisitions, 0, "захваты читателей — до окна");
        assert_eq!(two.hold_total_ns, 50, "[200, 250) — объединение");
        // Вся история: наложение читателей не удваивается.
        let all = lock_report(&c, c.time_range(), false);
        let two = all.iter().find(|s| s.key.instance == 2).unwrap();
        assert_eq!((two.acquisitions, two.shared_acquisitions), (2, 2));
        assert_eq!(two.hold_total_ns, 150);
        // Окно, где экземпляр 2 неактивен: по имени — один экземпляр.
        let late = lock_report(&c, TimeRange::new(260, 1_000), true);
        assert_eq!(late.len(), 1);
        assert_eq!(late[0].instances, 1, "активен только экземпляр 1");
        assert!(late[0].contended <= late[0].acquisitions);
    }

    #[test]
    fn unknown_core_kind_keeps_the_time_chain() {
        use prof_core::format::{self, BlockReader, Record};
        const { assert!(format::FORMAT_MINOR >= 1) };
        assert!(format::kind::is_timed_core(0x3E));
        assert!(!format::kind::is_timed_core(format::kind::ZONE_TEXT));
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, 0, 0);
        w.zone_begin(1_000, LocationId::from_raw(1));
        // Будущий вид ядра: dt и свои поля.
        w.raw_timed(0x3E, 5_000, &[1, 2, 3]);
        w.zone_end(5_010, false);
        let bytes = w.finish();
        let ticks: Vec<_> = BlockReader::new(&bytes)
            .unwrap()
            .map(Result::unwrap)
            .filter_map(|r| match r {
                Record::ZoneEnd { tick, .. } => Some(tick),
                _ => None,
            })
            .collect();
        assert_eq!(
            ticks,
            vec![5_010],
            "время после неизвестного вида не сдвинуто"
        );
    }
}

// ── идущие ожидания, пауза живой истории ────────────────────────────────

/// Принимать сливы, пока `cond` не станет истинным (не дольше 5 с).
fn ingest_until(p: &Profiler, c: &mut Capture, what: &str, cond: impl Fn(&Capture) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        c.ingest(&p.sync());
        if cond(c) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "не дождались: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn threads_stuck_waiting_are_visible_as_ongoing_waits() {
    use prof_core::TimeRange;
    use prof_core::analysis::lock_report;
    let (p, _serial) = profiler();
    let a = Arc::new(Mutex::named("stuck-a", ()));
    let b = Arc::new(Mutex::named("stuck-b", ()));
    // Обе держит этот поток, двое ждут: как при взаимоблокировке —
    // «захвачена» нет ни у кого, пока держатель не отпустит.
    let ga = a.lock().unwrap();
    let gb = b.lock().unwrap();
    let spawn = |name: &str, m: &Arc<Mutex<()>>| {
        let m = Arc::clone(m);
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || drop(m.lock().unwrap()))
            .unwrap()
    };
    let t1 = spawn("stuck-1", &a);
    let t2 = spawn("stuck-2", &b);
    let mut c = Capture::new();
    ingest_until(p, &mut c, "оба ждут", |c| {
        ["stuck-a", "stuck-b"]
            .iter()
            .all(|n| tracks(c, n).any(|t| t.ongoing_waits().iter().any(|w| w.site.is_some())))
    });
    let me = prof_core::current_thread_id();
    let report = lock_report(&c, c.time_range(), true);
    for name in ["stuck-a", "stuck-b"] {
        let t = track(&c, name);
        let w = t.ongoing_waits()[0];
        assert!(w.is_ongoing());
        assert_eq!(w.holder, Some(me), "{name}: кто держит");
        assert_eq!(t.blocking_hold(&w).map(|h| h.thread_id), Some(me));
        // Полоса ожиданий потока: идущее — последний участок, до «сейчас».
        let tw = c.thread_waits(w.thread_id);
        assert_eq!(tw.ongoing().map(|x| x.key), Some(t.key()));
        let run = tw.runs(TimeRange::new(0, u64::MAX), 0).last().unwrap();
        assert_eq!(run.end_ns, prof_core::OPEN);
        assert_eq!(tw.get(run.longest), tw.ongoing(), "идущее — представитель");
        // Отчёт: ожидание «идёт», держатель — этот поток.
        let s = report.iter().find(|s| s.key.lock == t.key().lock).unwrap();
        assert_eq!(s.ongoing_waits, 1);
        assert_eq!(s.contended, 0, "захвата не было");
        assert!(s.worst_wait.is_some_and(|w| w.is_ongoing()));
        assert_eq!(s.blockers.first().map(|b| b.0), Some(me));
    }
    drop(ga);
    drop(gb);
    t1.join().unwrap();
    t2.join().unwrap();
    c.ingest(&p.sync());
    for name in ["stuck-a", "stuck-b"] {
        let t = track(&c, name);
        assert!(
            t.ongoing_waits().is_empty(),
            "захвачено — ожидание кончилось"
        );
        assert_eq!(t.waits().len(), 1);
        assert_eq!(t.waits()[0].holder, Some(me));
    }
}

#[test]
fn pause_closes_holds_and_forgets_waits_open_at_it() {
    let (p, _serial) = profiler();
    let m = Arc::new(Mutex::named("live-paused", 0u32));
    let mut c = Capture::new();
    let g = m.lock().unwrap();
    let waiter = {
        let m = Arc::clone(&m);
        std::thread::Builder::new()
            .name("paused-waiter".into())
            .spawn(move || *m.lock().unwrap() += 1)
            .unwrap()
    };
    // «Ждёт» — до паузы.
    ingest_until(p, &mut c, "ожидание видно", |c| {
        tracks(c, "live-paused").any(|t| !t.ongoing_waits().is_empty())
    });
    // Пауза: держатель отпускает, ждавший захватывает — всё выброшено.
    drop(g);
    waiter.join().unwrap();
    assert!(c.ingest_paused(&p.sync()));
    let t = track(&c, "live-paused");
    assert!(t.ongoing_waits().is_empty(), "ожидание до паузы забыто");
    let holds = t.holds().to_vec();
    assert_eq!(holds.len(), 1, "{holds:?}");
    assert!(
        holds[0].lost_end && holds[0].end_ns != prof_core::OPEN,
        "удержание, открытое к паузе, не висит: {holds:?}"
    );
    // После паузы — обычный захват; ожидание до паузы не склеилось с ним.
    drop(m.lock().unwrap());
    c.ingest(&p.sync());
    let t = track(&c, "live-paused");
    assert!(t.waits().is_empty(), "{:?}", t.waits());
    assert_eq!(t.hold_count(), 2);
    assert!(t.holds().all(|h| h.end_ns != prof_core::OPEN));
    assert_eq!(c.integrity().lost_blocks, 0, "пауза — не потеря блоков");
}

// ── загрузка файла: держатели как у живого приёма ───────────────────────

mod reload {
    use prof_core::format::{BlockWriter, LockOp};
    use prof_core::{Capture, LocationId, Snapshot, WireBlock};

    const LOCK: LocationId = LocationId::from_raw(7);
    const SITE: LocationId = LocationId::from_raw(9);

    /// Слив из блоков потоков.
    fn batch(blocks: Vec<(u32, Vec<u8>)>) -> Snapshot {
        let mut s = Snapshot::new();
        s.blocks = blocks
            .into_iter()
            .map(|(stream_id, bytes)| WireBlock {
                stream_id,
                bytes,
                ..WireBlock::default()
            })
            .collect();
        s
    }

    fn blockers(c: &Capture) -> Vec<(u64, Option<u32>, u32)> {
        c.locks()
            .iter()
            .flat_map(|t| t.waits().iter())
            .map(|w| (w.start_ns, w.holder, w.holders))
            .collect()
    }

    #[test]
    fn save_and_load_give_the_same_blockers_as_live_ingest() {
        // Больше предела списка уточнения живого приёма (65 536).
        const WAITS: u64 = 70_000;
        const PER_BLOCK: u64 = 500;
        let mut live = Capture::new();
        let mut w = BlockWriter::new();
        // Поток 3: одно удержание в начале — и тишина.
        w.begin(Vec::new(), 3, 0, 0);
        w.lock(LockOp::Obtain { shared: false }, 1, LOCK, 1);
        w.lock(LockOp::Release, 2, LOCK, 1);
        live.ingest(&batch(vec![(3, w.finish())]));
        for k in 0..WAITS / PER_BLOCK {
            // Блок ждавшего (поток 1) приходит раньше блока держателя
            // (поток 2): держатель уточняется потом.
            w.begin(Vec::new(), 1, k, 0);
            for i in k * PER_BLOCK..(k + 1) * PER_BLOCK {
                let t = 1_000 + i * 100;
                w.lock(LockOp::Wait, t + 2, LOCK, 1);
                w.lock(LockOp::Mark { site: SITE }, t + 2, LOCK, 1);
                w.lock(LockOp::Obtain { shared: false }, t + 10, LOCK, 1);
                w.lock(LockOp::Release, t + 15, LOCK, 1);
            }
            let waiter = w.finish();
            w.begin(Vec::new(), 2, k, 0);
            for i in k * PER_BLOCK..(k + 1) * PER_BLOCK {
                let t = 1_000 + i * 100;
                w.lock(LockOp::Obtain { shared: false }, t, LOCK, 1);
                w.lock(LockOp::Release, t + 10, LOCK, 1);
            }
            let holder = w.finish();
            live.ingest(&batch(vec![(1, waiter), (2, holder)]));
        }
        let want = blockers(&live);
        assert_eq!(want.len(), WAITS as usize);
        assert!(
            want.iter().all(|&(_, h, n)| (h, n) == (Some(2), 1)),
            "живой приём: держатель — поток 2"
        );
        let mut bytes = Vec::new();
        prof_core::export::save_capture(&live, &mut bytes).unwrap();
        let loaded = prof_core::export::load_capture(&bytes).unwrap();
        assert_eq!(
            blockers(&loaded),
            want,
            "загрузка: держатели — как у живого приёма"
        );
    }
}

// ── Паритет трейтов с `std::sync` ───────────────────────────────────────

/// Структура с замками — `#[derive(Debug, Default)]`, как с `std::sync`.
#[derive(Debug, Default)]
struct Slots {
    queue: Mutex<Vec<u32>>,
    map: RwLock<Vec<u8>>,
    ready: prof_core::sync::Condvar,
}

#[derive(Debug, Default)]
struct StdSlots {
    queue: std::sync::Mutex<Vec<u32>>,
    map: std::sync::RwLock<Vec<u8>>,
    ready: std::sync::Condvar,
}

#[test]
fn debug_default_and_from_match_std() {
    fn send_sync<T: Send + Sync>() {}
    fn unwind<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
    fn sync_only<T: Sync>() {}
    send_sync::<Mutex<Vec<u8>>>();
    send_sync::<RwLock<Vec<u8>>>();
    send_sync::<prof_core::sync::Condvar>();
    // `Mutex<T: Send>` — `Sync` и без `T: Sync`, как у `std`.
    send_sync::<Mutex<std::cell::Cell<u8>>>();
    unwind::<Mutex<Vec<u8>>>();
    unwind::<RwLock<Vec<u8>>>();
    unwind::<prof_core::sync::Condvar>();
    sync_only::<prof_core::sync::MutexGuard<'static, u8>>();
    sync_only::<prof_core::sync::RwLockReadGuard<'static, u8>>();

    let ours = Slots::default();
    let std = StdSlots::default();
    ours.queue.lock().unwrap().push(7);
    std.queue.lock().unwrap().push(7);
    assert_eq!(
        format!("{ours:?}").replace("Slots", "S"),
        format!("{std:?}").replace("StdSlots", "S")
    );
    assert_eq!(
        format!("{:#?}", ours.map),
        format!("{:#?}", std.map),
        "многострочный вид — тоже"
    );
    // Захвачен — `<locked>`, как у `std`.
    let (g, sg) = (ours.queue.lock().unwrap(), std.queue.lock().unwrap());
    assert_eq!(format!("{:?}", ours.queue), format!("{:?}", std.queue));
    assert_eq!(format!("{g:?}"), format!("{sg:?}"));
    drop((g, sg));
    let w = ours.map.write().unwrap();
    assert!(format!("{:?}", ours.map).contains("<locked>"));
    drop(w);
    ours.ready.notify_all();
    std.ready.notify_all();
    let n: Mutex<u8> = 5.into();
    let r = RwLock::from(String::from("x"));
    assert_eq!(*n.lock().unwrap(), 5);
    assert_eq!(format!("{}", r.read().unwrap()), "x");
    assert_eq!(format!("{}", n.lock().unwrap()), "5");
}

#[test]
fn debug_does_not_record_events() {
    let (p, _serial) = profiler();
    let m = Mutex::named("debug-quiet", 1u32);
    let rw = RwLock::named("debug-quiet-rw", 2u32);
    // Свободен: только форматирование.
    let _ = format!("{m:?} {rw:?}");
    {
        // Держится этим же потоком — `try_lock` внутри `Debug` не ждёт и
        // не пишет ни ожидания, ни удержания.
        let _g = m.lock().unwrap();
        let _w = rw.write().unwrap();
        assert!(format!("{m:?} {rw:?}").contains("<locked>"));
    }
    let c = capture(p);
    let t = track(&c, "debug-quiet");
    assert_eq!((t.holds().len(), t.waits().len()), (1, 0));
    let t = track(&c, "debug-quiet-rw");
    assert_eq!((t.holds().len(), t.waits().len()), (1, 0));
}
