//! Поведение записи и анализа через публичный API. Сценарии аудитора
//! (`pc_check`) — тесты с именами-инвариантами.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;

use prof_core::format::{BlockReader, Record};
use prof_core::{
    CallTree, Capture, Collector, Level, Location, LocationId, LocationSlot, Profiler,
    ProfilerConfig, Retention, ScopeStats, StatsOrder, StatsQuery, StatsScratch, TimeRange,
    TreeQuery, export,
};

fn callsite(name: &'static str) -> Location {
    Location::new(name, file!(), line!(), "test")
}

fn manual() -> Profiler {
    let p = Profiler::manual();
    p.set_enabled(true);
    p
}

/// Ручные часы с кольцом `bytes` (для всплесков без слива).
fn manual_ring(bytes: usize) -> Profiler {
    Profiler::builder()
        .clock(prof_core::ClockSource::Manual)
        .ring_bytes(bytes)
        .memory_budget(bytes * 4)
        .enabled(true)
        .build()
}

fn capture_of(p: &Profiler) -> Capture {
    let mut c = Capture::new();
    c.ingest(&p.sync());
    c
}

fn row<'a>(capture: &Capture, stats: &'a [ScopeStats], name: &str) -> &'a ScopeStats {
    stats
        .iter()
        .find(|s| capture.location(s.location).is_some_and(|l| l.name == name))
        .unwrap_or_else(|| panic!("нет статистики для {name}"))
}

fn names(capture: &Capture, stats: &[ScopeStats]) -> Vec<String> {
    stats
        .iter()
        .filter_map(|s| capture.location(s.location).map(|l| l.name.to_string()))
        .collect()
}

#[test]
fn disabled_profiler_records_nothing_and_does_not_format() {
    static HITS: AtomicUsize = AtomicUsize::new(0);
    struct Hits;
    impl std::fmt::Display for Hits {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            HITS.fetch_add(1, Ordering::Relaxed);
            f.write_str("hit")
        }
    }
    let p = Profiler::manual();
    let slot = LocationSlot::new();
    drop(p.zone_arg(&slot, callsite("hidden"), Hits));
    p.message(LocationId::NONE, Level::Info, Hits);
    assert_eq!(HITS.load(Ordering::Relaxed), 0);
    assert!(p.sync().blocks.iter().all(|b| b.stream_id == 0));
}

#[test]
fn nested_zones_split_self_time_and_clip_to_the_window() {
    let p = manual();
    let (ps, cs) = (LocationSlot::new(), LocationSlot::new());
    let parent = p.zone(&ps, callsite("parent"));
    let child = p.zone(&cs, callsite("child"));
    assert!(p.advance(80));
    drop(child);
    assert!(p.advance(20));
    drop(parent);
    let c = capture_of(&p);

    let full = c.stats(TimeRange::all());
    assert_eq!(row(&c, &full, "parent").total_ns, 100);
    assert_eq!(row(&c, &full, "parent").self_ns, 20);
    assert_eq!(row(&c, &full, "child").total_ns, 80);
    assert_eq!(row(&c, &full, "parent").mean_ns(), 100);

    let window = c.stats(TimeRange::new(50, 100));
    assert_eq!(row(&c, &window, "child").total_ns, 30);
    assert_eq!(row(&c, &window, "parent").total_ns, 50);
    assert_eq!(row(&c, &window, "parent").self_ns, 20);
    // Полные длительности — для min/max/перцентилей.
    assert_eq!(row(&c, &window, "child").max_ns, 80);
}

#[test]
fn zero_length_zone_counts_without_adding_time() {
    let p = manual();
    drop(p.zone(&LocationSlot::new(), callsite("point")));
    let c = capture_of(&p);
    let stats = c.stats(TimeRange::all());
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].count, 1);
    assert_eq!(stats[0].total_ns, 0);
}

#[test]
fn argument_is_stored_on_the_zone_and_does_not_split_stats() {
    let p = manual();
    let slot = LocationSlot::new();
    drop(p.zone_arg(&slot, callsite("load"), "a"));
    assert!(p.advance(3));
    drop(p.zone_arg(&slot, callsite("load"), format_args!("row {}", 7)));
    let long = "ж".repeat(2000);
    drop(p.zone_arg(&slot, callsite("load"), &long));
    let c = capture_of(&p);
    let lane = c.lanes().next().unwrap();
    let args: Vec<&str> = lane.zones(0).iter().filter_map(|z| lane.arg(z)).collect();
    assert_eq!(args[0], "a");
    assert_eq!(args[1], "row 7");
    // Обрезано по границе символа до лимита.
    assert!(args[2].len() <= prof_core::format::MAX_ARG_BYTES);
    assert!(args[2].chars().all(|ch| ch == 'ж'));
    let stats = c.stats(TimeRange::all());
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].count, 3);
}

#[test]
fn zones_that_wrap_the_ring_still_pair() {
    // Маленькое кольцо (512 слов) и слив каждые 100 пар: запись много раз
    // оборачивается через конец кольца.
    let p = Profiler::builder()
        .clock(prof_core::ClockSource::Manual)
        .ring_bytes(4096)
        .min_ring_bytes(4096)
        .enabled(true)
        .build();
    let (ps, cs) = (LocationSlot::new(), LocationSlot::new());
    let mut c = Capture::new();
    let parent = p.zone(&ps, callsite("parent"));
    let n = 10_000u64;
    for i in 0..n {
        let child = p.zone(&cs, callsite("child"));
        assert!(p.advance(1));
        drop(child);
        if i % 100 == 99 {
            c.ingest(&p.sync());
        }
    }
    drop(parent);
    c.ingest(&p.sync());
    assert_eq!(p.recorder_stats().dropped_events, 0);
    let stats = c.stats(TimeRange::all());
    assert_eq!(row(&c, &stats, "child").count, n);
    assert_eq!(row(&c, &stats, "parent").total_ns, n);
    assert_eq!(row(&c, &stats, "parent").self_ns, 0);
    assert_eq!(c.integrity().orphan_zones, 0);
}

#[test]
fn marks_round_trip_and_open_zones_count_only_on_request() {
    let p = manual();
    let (z, f, pl, ct, m) = (p_slot(), p_slot(), p_slot(), p_slot(), p_slot());
    let open = p.zone_arg(&z, callsite("held"), "still");
    assert!(p.advance(30));
    p.frame(f.get_or_intern(|| callsite("frame")));
    p.plot(pl.get_or_intern(|| callsite("rss")), 12.5);
    p.counter(ct.get_or_intern(|| callsite("bytes")), 4096.0);
    p.message(m.get_or_intern(|| callsite("msg")), Level::Warn, "hello");

    let mut c = capture_of(&p);
    assert_eq!(c.frame_sets().len(), 1);
    assert_eq!(c.series().len(), 2);
    let lane = c.lanes().next().unwrap();
    assert_eq!(lane.messages().len(), 1);
    assert_eq!(lane.message_text(&lane.messages()[0]), "hello");
    assert_eq!(lane.messages()[0].level, Level::Warn);

    assert!(c.stats(TimeRange::all()).is_empty());
    let (_, depth, zone) = c.open_zones().next().unwrap();
    assert_eq!((depth, zone.start_ns), (0, 0));
    let mut q = StatsQuery::new(TimeRange::all());
    q.include_open = true;
    q.now_ns = 30;
    let mut out = Vec::new();
    c.stats_into(&q, &mut StatsScratch::new(), &mut out);
    assert_eq!(out[0].total_ns, 30);

    drop(open);
    c.ingest(&p.sync());
    assert_eq!(c.open_zones().count(), 0);
    assert_eq!(c.stats(TimeRange::all())[0].total_ns, 30);
}

fn p_slot() -> LocationSlot {
    LocationSlot::new()
}

#[test]
fn retain_with_open_outer_zone_frees_memory_and_keeps_self_time() {
    let p = manual_ring(8 << 20); // 100k пар зон без слива
    let (o, ch) = (LocationSlot::new(), LocationSlot::new());
    let outer = p.zone(&o, callsite("main_loop"));
    for _ in 0..100_000 {
        let child = p.zone(&ch, callsite("c"));
        assert!(p.advance(10));
        drop(child);
        assert!(p.advance(10));
    }
    let mut c = capture_of(&p);
    assert_eq!(c.zone_count(), 100_001);
    c.retain_since(1_800_000);
    // 90 % детей ушли, внешняя зона осталась.
    assert!(c.zone_count() <= 10_002, "осталось {}", c.zone_count());
    let (_, _, main) = c.open_zones().next().unwrap();
    assert_eq!(main.child_ns, 1_000_000, "время всех детей учтено");
    assert_eq!(main.self_ns(2_000_000), 1_000_000);
    drop(outer);
    c.ingest(&p.sync());
    let stats = c.history_stats(StatsOrder::SelfDesc);
    let main = row(&c, &stats, "main_loop");
    assert_eq!(main.total_ns, 2_000_000);
    assert_eq!(main.self_ns, 1_000_000);
    assert_eq!(row(&c, &stats, "c").count, 10_000);
}

#[test]
fn two_threads_keep_separate_lanes_with_names() {
    let p = Arc::new(manual());
    let worker = {
        let p = Arc::clone(&p);
        thread::Builder::new()
            .name("os-worker".into())
            .spawn(move || {
                prof_core::set_thread_name("decode");
                let zone = p.zone(&LocationSlot::new(), callsite("job"));
                assert!(p.advance(25));
                drop(zone);
            })
            .unwrap()
    };
    drop(p.zone(&LocationSlot::new(), callsite("main")));
    worker.join().unwrap();
    let c = capture_of(&p);
    assert_eq!(c.lanes().len(), 2);
    assert!(c.threads().any(|(_, name)| name == "decode"));
    let stats = c.stats(TimeRange::all());
    assert_eq!(row(&c, &stats, "job").count, 1);
}

#[test]
fn thread_exit_without_flush_delivers_tail() {
    let p = manual();
    let _ = p.sync();
    let p2 = p.clone();
    thread::spawn(move || drop(p2.zone(&LocationSlot::new(), callsite("w"))))
        .join()
        .unwrap();
    let c = capture_of(&p);
    assert_eq!(c.zone_count(), 1);
    assert!(c.lanes().next().unwrap().is_exited());
    // Приёмник завершённого потока удалён после слива.
    assert_eq!(p.recorder_stats().threads, 0);
}

#[test]
fn idle_thread_tail_is_visible_without_its_help() {
    let p = manual();
    let (go, wait) = mpsc::channel::<()>();
    let (done, recorded) = mpsc::channel::<()>();
    let p2 = p.clone();
    let worker = thread::spawn(move || {
        drop(p2.zone(&LocationSlot::new(), callsite("idle")));
        done.send(()).unwrap();
        wait.recv().unwrap(); // поток жив и больше ничего не пишет
    });
    recorded.recv().unwrap();
    let c = capture_of(&p);
    assert_eq!(c.zone_count(), 1);
    go.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn forgotten_inner_guard_is_closed_by_outer_end() {
    let p = manual();
    let (a, b) = (LocationSlot::new(), LocationSlot::new());
    let outer = p.zone(&a, callsite("outer"));
    assert!(p.advance(10));
    let inner = p.zone(&b, callsite("inner"));
    std::mem::forget(inner);
    assert!(p.advance(10));
    drop(outer);
    // Следующая зона снова на глубине 0.
    drop(p.zone(&a, callsite("outer")));
    let c = capture_of(&p);
    let stats = c.stats(TimeRange::all());
    assert_eq!(row(&c, &stats, "outer").count, 2);
    assert_eq!(row(&c, &stats, "outer").total_ns, 20);
    assert_eq!(row(&c, &stats, "outer").self_ns, 10);
    assert_eq!(row(&c, &stats, "inner").total_ns, 10);
    assert_eq!(c.open_zones().count(), 0);
    assert_eq!(c.integrity().orphan_zones, 1);
    let lane = c.lanes().next().unwrap();
    assert!(lane.zones(1)[0].is_orphan());
    assert_eq!(lane.zones(0).len(), 2);
}

#[test]
fn out_of_order_drop_keeps_nesting_consistent() {
    let p = manual();
    let (a, b, d) = (
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
    );
    let outer = p.zone(&a, callsite("outer"));
    let inner = p.zone(&b, callsite("inner"));
    assert!(p.advance(5));
    drop(outer); // внешний раньше внутреннего
    assert!(p.advance(5));
    drop(inner); // запоздавший конец отбрасывается
    drop(p.zone(&d, callsite("next")));
    let c = capture_of(&p);
    let lane = c.lanes().next().unwrap();
    assert_eq!(lane.zones(0).len(), 2, "next — снова корень");
    assert_eq!(c.integrity().unmatched_ends, 0);
    assert_eq!(c.open_zones().count(), 0);
}

#[test]
fn recursion_total_equals_wall_time() {
    let p = manual();
    let s = LocationSlot::new();
    let z1 = p.zone(&s, callsite("rec"));
    let z2 = p.zone(&s, callsite("rec"));
    let z3 = p.zone(&s, callsite("rec"));
    assert!(p.advance(100));
    drop(z3);
    drop(z2);
    drop(z1);
    let c = capture_of(&p);
    for stats in [
        c.stats(TimeRange::all()),
        c.history_stats(StatsOrder::SelfDesc),
    ] {
        assert_eq!(stats[0].count, 3);
        assert_eq!(stats[0].total_ns, 100);
        assert_eq!(stats[0].self_ns, 100);
        assert!(stats[0].self_ns <= stats[0].total_ns);
    }
}

#[test]
fn two_profilers_share_callsite_ids() {
    let pa = manual();
    let pb = manual();
    let (x, y) = (LocationSlot::new(), LocationSlot::new());
    drop(pa.zone(&x, callsite("a0")));
    drop(pa.zone(&y, callsite("a1")));
    let _ = pa.sync();
    drop(pb.zone(&y, callsite("b_only")));
    let c = capture_of(&pb);
    let stats = c.stats(TimeRange::all());
    // Ячейка `y` называет «a1» в обоих профайлерах.
    assert_eq!(names(&c, &stats), ["a1"]);
}

#[test]
fn switching_profilers_on_one_thread_loses_nothing() {
    let pa = manual();
    let pb = manual();
    let s = LocationSlot::new();
    let outer = pa.zone(&s, callsite("a"));
    drop(pb.zone(&s, callsite("a")));
    assert!(pa.advance(7));
    drop(outer);
    drop(pb.zone(&s, callsite("a")));
    let ca = capture_of(&pa);
    let cb = capture_of(&pb);
    assert_eq!(ca.zone_count(), 1);
    assert_eq!(ca.stats(TimeRange::all())[0].total_ns, 7);
    assert_eq!(cb.zone_count(), 2);
    assert_eq!(ca.integrity().orphan_zones + cb.integrity().orphan_zones, 0);
}

#[test]
fn bounded_buffer_drops_counts_and_keeps_pairs() {
    let p = Profiler::with_config(ProfilerConfig {
        clock: prof_core::ClockSource::Manual,
        ring_bytes: 4096, // 512 слов = 128 пар зон
        min_ring_bytes: 4096,
        enabled: true,
        ..ProfilerConfig::default()
    });
    let (o, s) = (LocationSlot::new(), LocationSlot::new());
    let outer = p.zone(&o, callsite("outer"));
    for _ in 0..1000 {
        drop(p.zone(&s, callsite("x")));
        assert!(p.advance(1));
    }
    let stats = p.recorder_stats();
    assert!(
        stats.dropped_events > 0,
        "без слива буфер должен переполниться"
    );
    let snap = p.sync();
    assert_eq!(snap.dropped_events, stats.dropped_events);
    let mut c = Capture::new();
    c.ingest(&snap);
    // После слива буфер снова доступен: запись возобновляется с `Gap`.
    drop(p.zone(&s, callsite("x")));
    drop(outer);
    let snap = p.sync();
    let gaps = snap
        .blocks
        .iter()
        .flat_map(|b| BlockReader::new(&b.bytes).unwrap())
        .filter(|r| matches!(r, Ok(Record::Gap { .. })))
        .count();
    assert_eq!(gaps, 1);
    c.ingest(&snap);
    assert_eq!(c.integrity().dropped_events, stats.dropped_events);
    assert_eq!(c.integrity().unmatched_ends, 0);
    assert_eq!(c.open_zones().count(), 0);
    assert_eq!(
        c.stats(TimeRange::all())
            .iter()
            .map(|s| s.count)
            .sum::<u64>(),
        c.zone_count() as u64
    );
}

#[test]
fn depth_limit_stops_nesting_without_breaking_pairs() {
    let p = Profiler::with_config(ProfilerConfig {
        clock: prof_core::ClockSource::Manual,
        ring_bytes: 4 << 20,
        memory_budget: 64 << 20,
        enabled: true,
        ..ProfilerConfig::default()
    });
    let s = LocationSlot::new();
    let mut guards = Vec::with_capacity(usize::from(u16::MAX));
    for _ in 0..u16::MAX {
        guards.push(p.zone(&s, callsite("deep")));
    }
    let over = p.zone(&s, callsite("deep"));
    assert!(!over.is_active(), "глубина u16::MAX — дальше не пишем");
    drop(over);
    while let Some(g) = guards.pop() {
        drop(g);
    }
    let c = capture_of(&p);
    assert_eq!(c.zone_count(), usize::from(u16::MAX));
    assert_eq!(c.open_zones().count(), 0);
    assert_eq!(c.integrity().orphan_zones, 0);
}

#[test]
fn real_clock_is_monotonic_and_rejects_advance() {
    let p = Profiler::new();
    assert!(!p.advance(1));
    p.set_enabled(true);
    let before = p.now_ns();
    drop(p.zone(&LocationSlot::new(), callsite("wall")));
    let c = capture_of(&p);
    let z = c.lanes().next().unwrap().zones(0)[0];
    assert!(z.start_ns >= before && z.end_ns >= z.start_ns);
}

#[test]
fn history_stats_follow_retention() {
    let p = manual();
    let s = LocationSlot::new();
    for d in 1..=4u64 {
        let z = p.zone(&s, callsite("step"));
        assert!(p.advance(d * 10));
        drop(z);
    }
    let mut c = capture_of(&p);
    assert_eq!(c.history_stats(StatsOrder::SelfDesc)[0].count, 4);
    c.retain_since(40); // первые две зоны кончились в 10 и 30
    let h = c.history_stats(StatsOrder::SelfDesc);
    assert_eq!(h[0].count, 2);
    assert_eq!(h[0].total_ns, 70);
    assert_eq!(c.stats(TimeRange::all())[0].total_ns, 70);
}

#[test]
fn enforce_limits_zone_count_with_headroom() {
    let p = manual();
    let s = LocationSlot::new();
    for _ in 0..1000 {
        drop(p.zone(&s, callsite("z")));
        assert!(p.advance(10));
    }
    let mut c = capture_of(&p);
    let cut = c.enforce(&Retention {
        max_age_ns: None,
        max_zones: Some(100),
    });
    assert!(cut.is_some());
    // Гистерезис: срез до 95 % предела — следующий приём удержание не
    // трогает.
    assert!((95..=100).contains(&c.zone_count()), "{}", c.zone_count());
    for _ in 0..3 {
        drop(p.zone(&s, callsite("z")));
        assert!(p.advance(10));
    }
    c.ingest(&p.sync());
    let n = c.zone_count();
    assert!(n <= 100);
    assert_eq!(
        c.enforce(&Retention {
            max_age_ns: None,
            max_zones: Some(100),
        }),
        None,
        "в пределах запаса — без среза"
    );
    assert_eq!(c.zone_count(), n);
}

#[test]
fn frames_give_durations_worst_and_per_frame_stats() {
    let p = manual();
    let (f, s) = (LocationSlot::new(), LocationSlot::new());
    let frame = f.get_or_intern(|| callsite("frame"));
    for (i, work) in [10u64, 50, 20].into_iter().enumerate() {
        p.frame(frame);
        let z = p.zone(&s, callsite("work"));
        assert!(p.advance(work));
        drop(z);
        assert!(p.advance(10 + i as u64));
    }
    p.frame(frame);
    let c = capture_of(&p);
    let set = c.main_frames().unwrap();
    assert_eq!(set.len(), 3);
    assert_eq!(set.durations().collect::<Vec<_>>(), [20, 61, 32]);
    assert_eq!(set.worst(1), [1]);
    let stats = c.stats(set.frame(1).unwrap());
    assert_eq!(stats[0].total_ns, 50);
    assert_eq!(set.index_at(25), Some(1));
    assert_eq!(set.range_in(TimeRange::new(25, 90)), 1..3);
}

#[test]
fn call_tree_merges_by_stack_and_inverts() {
    let p = manual();
    let (a, b, c_) = (
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
    );
    for _ in 0..2 {
        let za = p.zone(&a, callsite("a"));
        let zb = p.zone(&b, callsite("b"));
        assert!(p.advance(10));
        drop(zb);
        let zc = p.zone(&c_, callsite("c"));
        assert!(p.advance(5));
        drop(zc);
        drop(za);
    }
    let cap = capture_of(&p);
    let mut tree = CallTree::new();
    cap.call_tree_into(&TreeQuery::new(TimeRange::all(), cap.end_ns()), &mut tree);
    assert_eq!(tree.roots().len(), 1);
    let root = tree.node(tree.roots()[0]).unwrap();
    assert_eq!((root.count, root.total_ns, root.self_ns), (2, 30, 0));
    let kids = tree.children(tree.roots()[0]);
    assert_eq!(kids.len(), 2);
    assert_eq!(tree.node(kids[0]).unwrap().total_ns, 20);
    let mut inv = CallTree::new();
    inv.build_bottom_up(&tree);
    let top = inv.node(inv.roots()[0]).unwrap();
    assert_eq!(cap.location(top.location).unwrap().name, "b");
    assert_eq!(top.self_ns, 20);
    assert_eq!(tree.edges().len(), 2);
}

#[test]
fn collector_pause_drains_but_does_not_grow() {
    let p = manual();
    let mut col = Collector::new(p.clone());
    let s = LocationSlot::new();
    drop(p.zone(&s, callsite("z")));
    assert!(col.update());
    col.set_paused(true);
    for _ in 0..5_000 {
        drop(p.zone(&s, callsite("z")));
    }
    assert!(!col.update());
    assert_eq!(col.capture().zone_count(), 1);
    assert!(col.stats().discarded_bytes > 0);
    // Профайлер слит — буферы свободны, потерь нет.
    assert_eq!(p.recorder_stats().dropped_events, 0);
    col.set_paused(false);
    drop(p.zone(&s, callsite("z")));
    assert!(col.update());
    assert_eq!(col.capture().zone_count(), 2);
}

#[test]
fn save_and_load_round_trip_through_prof_file() {
    let p = manual();
    let (a, b, f, m) = (
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
    );
    p.frame(f.get_or_intern(|| callsite("frame")));
    let za = p.zone(&a, callsite("a").with_category("io").with_color(0x123456));
    let zb = p.zone_arg(&b, callsite("b"), "arg text");
    assert!(p.advance(10));
    p.message(m.get_or_intern(|| callsite("m")), Level::Error, "boom");
    drop(zb);
    assert!(p.advance(5));
    drop(za);
    let open = p.zone(&a, callsite("a"));
    assert!(p.advance(3));
    p.frame(f.get_or_intern(|| callsite("frame")));
    let original = capture_of(&p);
    drop(open);

    let mut file = Vec::new();
    export::save_capture(&original, &mut file).unwrap();
    let loaded = export::load_capture(&file).unwrap();
    assert_eq!(loaded.zone_count(), original.zone_count());
    assert_eq!(
        loaded.stats(TimeRange::all()),
        original.stats(TimeRange::all())
    );
    assert_eq!(loaded.open_zones().count(), 1);
    let lane = loaded.lanes().next().unwrap();
    assert_eq!(lane.arg(&lane.zones(1)[0]), Some("arg text"));
    assert_eq!(lane.message_text(&lane.messages()[0]), "boom");
    let loc = loaded.location(lane.zones(0)[0].location).unwrap();
    assert_eq!((loc.category.as_ref(), loc.color), ("io", Some(0x123456)));
    assert_eq!(loaded.main_frames().unwrap().len(), 1);

    // Без футера (оборванная запись) — читается до последнего целого кадра.
    let cut = &file[..file.len() - 40];
    let partial = export::load_capture(cut).unwrap();
    assert_eq!(partial.zone_count(), original.zone_count());
}

#[test]
fn stream_recorder_writes_the_live_stream() {
    let p = manual();
    let mut rec = export::StreamRecorder::new(p.stream_info());
    let s = LocationSlot::new();
    let mut col = Collector::new(p.clone());
    for _ in 0..3 {
        drop(p.zone(&s, callsite("z")));
        col.update_with(|snap| rec.push(snap));
    }
    let file = rec.finish().unwrap();
    let loaded = export::load_capture(&file).unwrap();
    assert_eq!(loaded.zone_count(), 3);
    assert_eq!(
        loaded.stats(TimeRange::all()),
        col.capture().stats(TimeRange::all())
    );
}

#[cfg(feature = "chrome")]
#[test]
fn chrome_trace_lists_every_zone() {
    let p = manual();
    let s = LocationSlot::new();
    drop(p.zone_arg(&s, callsite("q\"uote"), "a\nb"));
    let c = capture_of(&p);
    let mut out = Vec::new();
    export::write_chrome_trace(&c, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("{\"displayTimeUnit\""));
    assert_eq!(text.matches("\"ph\":\"X\"").count(), 1);
    assert!(text.contains("q\\\"uote"));
    assert!(text.contains("a\\nb"));
}

#[test]
fn lost_transport_block_closes_open_zones() {
    let p = manual();
    let s = LocationSlot::new();
    let z = p.zone(&s, callsite("long"));
    let first = p.sync();
    assert!(p.advance(5));
    drop(p.zone(&s, callsite("long")));
    let _lost = p.sync(); // этот слив «потерялся» в транспорте
    drop(z);
    let third = p.sync();
    let mut c = Capture::new();
    c.ingest(&first);
    c.ingest(&third);
    assert!(c.integrity().lost_blocks >= 1);
    assert_eq!(c.open_zones().count(), 0);
}

#[test]
fn window_queries_find_zones_by_binary_search() {
    let p = manual();
    let s = LocationSlot::new();
    for _ in 0..1000 {
        let z = p.zone(&s, callsite("z"));
        assert!(p.advance(10));
        drop(z);
        assert!(p.advance(10));
    }
    let c = capture_of(&p);
    let lane = c.lanes().next().unwrap();
    // Зоны [20i, 20i+10): окно [105, 145) задевает зоны 5, 6, 7.
    assert_eq!(lane.zone_range(0, TimeRange::new(105, 145)), 5..8);
    assert_eq!(lane.zone_range(0, TimeRange::new(110, 120)), 6..6);
    let skip = lane.skip_until(0, 0, 500);
    assert_eq!(lane.zones(0)[skip].end_ns, 510);
    assert_eq!(lane.zone_at(0, 205, c.end_ns()).map(|(i, _)| i), Some(10));
}

#[test]
fn percentiles_are_close_to_exact() {
    let p = manual();
    let s = LocationSlot::new();
    for d in 1..=1000u64 {
        let z = p.zone(&s, callsite("v"));
        assert!(p.advance(d * 100));
        drop(z);
    }
    let c = capture_of(&p);
    let st = &c.stats(TimeRange::all())[0];
    assert_eq!((st.min_ns, st.max_ns), (100, 100_000));
    let close = |got: u64, want: f64| (got as f64 / want - 1.0).abs() < 0.07;
    assert!(close(st.p50_ns, 50_000.0), "p50={}", st.p50_ns);
    assert!(close(st.p95_ns, 95_000.0), "p95={}", st.p95_ns);
    assert!(close(st.p99_ns, 99_000.0), "p99={}", st.p99_ns);
}

#[test]
fn per_thread_stats_filter_lanes() {
    let p = Arc::new(manual());
    let s = Arc::new(LocationSlot::new());
    let t = {
        let (p, s) = (Arc::clone(&p), Arc::clone(&s));
        thread::spawn(move || {
            drop(p.zone(&s, callsite("shared")));
            prof_core::current_thread_id()
        })
    };
    drop(p.zone(&s, callsite("shared")));
    let worker = t.join().unwrap();
    let c = capture_of(&p);
    let mut q = StatsQuery::new(TimeRange::all());
    q.thread = Some(worker);
    let mut out = Vec::new();
    c.stats_into(&q, &mut StatsScratch::new(), &mut out);
    assert_eq!(out[0].count, 1);
    assert_eq!(c.stats(TimeRange::all())[0].count, 2);
}

#[test]
fn extension_records_reach_the_wire_and_are_skipped_by_analysis() {
    let p = manual();
    assert!(
        !p.ext_record(0x10, true, b"core kind"),
        "ядро не расширение"
    );
    assert!(p.ext_record(0x85, true, b"alloc 64"));
    assert!(p.ext_record(0xE1, false, &[7; 9]));
    drop(p.zone(&LocationSlot::new(), callsite("after")));
    let snap = p.sync();
    let unknown: Vec<(u8, Vec<u8>)> = snap
        .blocks
        .iter()
        .flat_map(|b| BlockReader::new(&b.bytes).unwrap())
        .filter_map(|r| match r {
            Ok(Record::Unknown { kind, payload }) => Some((kind, payload.to_vec())),
            _ => None,
        })
        .collect();
    assert_eq!(unknown.len(), 2);
    assert_eq!(unknown[0].0, 0x85);
    assert!(unknown[0].1.ends_with(b"alloc 64"));
    assert_eq!(unknown[1], (0xE1, vec![7; 9]));
    let mut c = Capture::new();
    c.ingest(&snap);
    assert_eq!(c.zone_count(), 1);
    assert_eq!(c.integrity().malformed_records, 0);
}
