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
    for pair in hs.windows(2) {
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
