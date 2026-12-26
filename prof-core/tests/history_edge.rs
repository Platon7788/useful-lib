//! Последнее событие истории входит в неё: момент, которым она кончается,
//! принадлежит [`Capture::time_range`], и отчёт за всю историю его считает.

use std::sync::{LazyLock, MutexGuard, PoisonError};

use prof_core::analysis::{
    MemoryQuery, lock_report, memory_report, message_stacks, thread_usage, zone_stacks,
};
use prof_core::sync::Mutex;
use prof_core::{
    Capture, Level, Location, LocationId, Profiler, TimeRange, export, install, intern,
};

fn capture(p: &Profiler) -> Capture {
    let mut c = Capture::new();
    c.ingest(&p.sync());
    c
}

fn id(name: &'static str) -> LocationId {
    intern(Location::new(name, file!(), line!(), "history_edge"))
}

/// Тот же захват живьём и из файла.
fn both(c: Capture) -> [Capture; 2] {
    let mut file = Vec::new();
    export::save_capture(&c, &mut file).unwrap();
    let loaded = export::load_capture(&file).unwrap();
    [c, loaded]
}

/// Замок и память пишут в установленный профайлер, он один на процесс:
/// такие тесты идут по очереди, часы у них общие. Момент — после прежних.
fn installed() -> (&'static Profiler, MutexGuard<'static, ()>, u64) {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static P: LazyLock<Profiler> = LazyLock::new(|| {
        let p = install(Profiler::manual()).expect("установка");
        p.set_enabled(true);
        p
    });
    let serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = P.sync(); // события прежнего теста — прочь
    P.advance(1_000);
    (&P, serial, P.now_ticks())
}

#[test]
fn a_lock_taken_at_the_end_is_counted() {
    let (p, _serial, t) = installed();
    let m = Mutex::named("edge", ());
    drop(m.lock());
    p.advance(500);
    drop(m.lock());
    for c in both(capture(p)) {
        let starts: Vec<_> = c.locks()[0].holds().map(|h| h.start_ns).collect();
        assert_eq!(starts, [t, t + 500]);
        assert_eq!(c.end_ns(), t + 500, "последний захват — конец истории");
        assert_eq!(lock_report(&c, c.time_range(), true)[0].acquisitions, 2);
        // Выбранное окно полуоткрыто: его конец — уже не оно.
        let chosen = TimeRange::new(t, t + 500);
        assert_eq!(lock_report(&c, chosen, true)[0].acquisitions, 1);
    }
}

#[test]
fn an_allocation_at_the_end_is_counted() {
    let (p, _serial, t) = installed();
    let pool = prof_core::pool!("edge.pool");
    assert!(pool.record_alloc(0x100, 8));
    p.advance(500);
    assert!(pool.record_alloc(0x200, 32));
    for c in both(capture(p)) {
        assert_eq!(c.end_ns(), t + 500);
        assert_eq!(c.mem().events_in(c.time_range()).len(), 2);
        let s = memory_report(&c, &MemoryQuery::new(c.time_range())).summary;
        assert_eq!((s.allocs, s.live_end), (2, 40));
    }
}

#[test]
fn zones_messages_and_plots_at_the_end_are_counted() {
    let p = Profiler::manual();
    p.set_enabled(true);
    let (zone, note, plot) = (id("edge.zone"), id("edge.note"), id("edge.plot"));
    let step = || {
        drop(p.zone_id(zone));
        p.message(note, Level::Info, "точка");
        p.plot(plot, 1.0);
    };
    p.advance(1_000);
    step();
    // Вся история — один момент: и он не пуст.
    let c = capture(&p);
    assert_eq!(c.stats(c.time_range())[0].count, 1);
    let mut c = c;
    p.advance(500);
    step();
    c.ingest(&p.sync());
    for c in both(c) {
        let all = c.time_range();
        assert_eq!((c.start_ns(), c.end_ns()), (1_000, 1_500));
        assert_eq!(c.stats(all)[0].count, 2);
        assert_eq!(zone_stacks(&c, zone, all).total, 2);
        assert_eq!(message_stacks(&c, all, Level::Info, None).total, 2);
        let lane = c.lanes().next().unwrap();
        assert_eq!(lane.zones_in(0, all).len(), 2);
        assert_eq!(lane.messages_in(all).len(), 2);
        assert_eq!(c.series()[0].points_in(all).len(), 2);
        // Длительность истории — между её краями, без лишней наносекунды.
        assert_eq!(thread_usage(&c, all)[0].window_ns, 500);
    }
}

#[test]
fn empty_history_has_an_empty_range() {
    assert!(Capture::new().time_range().is_empty());
}
