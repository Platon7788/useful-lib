//! Фаза 1: кольца с бюджетом, коллектор и синки, файл `.prof` (lz4,
//! индекс, восстановление без футера, `kill -9`), кадры/графики на своих
//! потоках, текст/число/цвет зон, разрывные кадры, аннотации, калибровка,
//! запросы анализа (`duration_sum`, `stats_for`, дерево всей истории).

use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use prof_core::format::{self, BlockReader, FrameEvent, Record};
use prof_core::{
    CallTree, Capture, ChannelSink, ClockKind, ClockSource, Collector, Level, Location, LocationId,
    LocationSlot, PlotDef, PlotFormat, Profiler, Role, SeriesKind, Snapshot, StatsOrder, TimeRange,
    TreeQuery, ZoneValue, export,
};

fn callsite(name: &'static str) -> Location {
    Location::new(name, file!(), line!(), "recording")
}

fn manual() -> Profiler {
    Profiler::builder()
        .clock(ClockSource::Manual)
        .enabled(true)
        .build()
}

fn capture_of(p: &Profiler) -> Capture {
    let mut c = Capture::new();
    c.ingest(&p.sync());
    c
}

fn temp_file(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "prof-core-{tag}-{}-{nanos}.prof",
        std::process::id()
    ))
}

#[test]
fn every_thread_gets_a_ring_even_when_the_budget_is_exhausted() {
    // Бюджет на полтора минимальных кольца, желаемое кольцо — 8 минимумов.
    let p = Profiler::builder()
        .clock(ClockSource::Manual)
        .ring_bytes(256 << 10)
        .min_ring_bytes(32 << 10)
        .memory_budget(48 << 10)
        .enabled(true)
        .build();
    let (go, wait) = mpsc::channel::<()>();
    let wait = std::sync::Arc::new(std::sync::Mutex::new(wait));
    let mut workers = Vec::new();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    for _ in 0..4 {
        let (p, wait, ready) = (p.clone(), std::sync::Arc::clone(&wait), ready_tx.clone());
        workers.push(thread::spawn(move || {
            drop(p.zone(&LocationSlot::new(), callsite("w")));
            ready.send(()).unwrap();
            let _ = wait.lock().unwrap().recv();
        }));
    }
    for _ in 0..4 {
        ready_rx.recv().unwrap();
    }
    let stats = p.recorder_stats();
    assert_eq!(stats.threads, 4);
    assert!(stats.reduced_rings >= 3, "{stats:?}");
    assert!(
        stats.overcommitted_rings >= 2,
        "минимум выдан сверх бюджета"
    );
    let c = capture_of(&p);
    assert_eq!(c.lanes().len(), 4, "ни один поток не остался без кольца");
    assert_eq!(c.zone_count(), 4);
    for _ in 0..4 {
        go.send(()).unwrap();
    }
    for w in workers {
        w.join().unwrap();
    }
    let _ = p.sync();
    assert_eq!(p.recorder_stats().memory_used, 0, "кольца вернули память");
}

#[test]
fn background_collector_feeds_the_collector_sink() {
    let p = Profiler::builder()
        .clock(ClockSource::Manual)
        .enabled(true)
        .collector_interval(Duration::from_millis(1))
        .build();
    assert!(p.collector_running());
    let mut col = Collector::new(p.clone());
    let slot = LocationSlot::new();
    for _ in 0..100 {
        drop(p.zone(&slot, callsite("bg")));
        p.advance(3);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while col.capture().zone_count() < 100 && Instant::now() < deadline {
        col.update();
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(col.capture().zone_count(), 100);
    p.stop_collector();
    assert!(!p.collector_running());
}

#[test]
fn late_sink_gets_a_prelude_with_all_definitions() {
    let p = manual();
    let worker = {
        let p = p.clone();
        thread::Builder::new()
            .name("early-worker".into())
            .spawn(move || {
                drop(p.zone(&LocationSlot::new(), callsite("early")));
                prof_core::current_thread_id()
            })
            .unwrap()
    };
    let _worker_id = worker.join().unwrap();
    let plot = LocationSlot::new().get_or_intern(|| callsite("rss").with_role(Role::Plot));
    p.define_plot(plot, PlotDef::new(PlotFormat::Memory).integer());
    let _zone = p.zone(&LocationSlot::new(), callsite("held"));
    // Всё уже слито до синка: ему нужны старые определения.
    let _ = p.sync();
    let (sink, rx) = ChannelSink::new();
    p.add_sink(Box::new(sink));
    p.plot(plot, 1024.0);
    p.drain_now();
    // Только блоки (без таблиц снимка): как транспорт без `Snapshot`.
    let mut c = Capture::new();
    let mut defs = 0;
    for snap in rx.try_iter() {
        for b in &snap.blocks {
            defs += BlockReader::new(&b.bytes)
                .unwrap()
                .flatten()
                .filter(|r| matches!(r, Record::DefThread { .. } | Record::DefCallsite { .. }))
                .count();
            c.ingest_block(&b.bytes);
        }
    }
    assert!(defs >= 3, "преамбула: колсайты и потоки");
    assert!(
        c.location(plot)
            .is_some_and(|l| l.name == "rss" && l.role == Role::Plot)
    );
    assert_eq!(c.plot_def(plot).map(|d| d.format), Some(PlotFormat::Memory));
    let main_id = prof_core::current_thread_id();
    assert!(
        c.lane(main_id)
            .is_some_and(|l| !l.name().starts_with("thread ")),
        "имя живого потока пришло в преамбуле"
    );
}

#[test]
fn file_sink_round_trips_every_record_kind() {
    let p = manual();
    let path = temp_file("roundtrip");
    let id = p.record_to_file(&path).unwrap();
    let (z, f, pl, ct, m, d) = (
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
    );
    let frame = f.get_or_intern(|| callsite("frame").with_role(Role::Frame));
    let load = d.get_or_intern(|| callsite("load").with_role(Role::Frame));
    let rss = pl.get_or_intern(|| callsite("rss").with_role(Role::Plot));
    let bytes = ct.get_or_intern(|| callsite("bytes").with_role(Role::Plot));
    let msg = m.get_or_intern(|| callsite("msg").with_role(Role::Message));
    p.define_plot(rss, PlotDef::new(PlotFormat::Memory));
    for i in 0..3u64 {
        p.frame(frame);
        let zone = p.zone(&z, callsite("work"));
        zone.text(format_args!("step {i}"));
        zone.value(i * 10);
        zone.color(0x00_11_22);
        p.zone_text("second line");
        p.advance(10);
        drop(zone);
        let _load = p.frame_scope(load);
        p.plot(rss, 1000.0 + i as f64);
        p.counter(bytes, 5.0);
        p.message_colored(msg, Level::Warn, Some(0xFF0000), format_args!("m{i}"));
        p.advance(5);
    }
    p.frame(frame);
    let from = p.now_ticks();
    p.advance(7);
    p.annotate(from, p.now_ticks(), Some(0x0000FF), "note");
    // Много данных: несколько сегментов lz4.
    let bulk = LocationSlot::new();
    for _ in 0..30_000 {
        drop(p.zone(&bulk, callsite("bulk")));
        p.advance(1);
        if p.now_ticks().is_multiple_of(4096) {
            p.drain_now();
        }
    }
    assert!(p.remove_sink(id));
    let file = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);

    let footer = format::read_footer(&file).expect("футер");
    assert_eq!(
        footer.flags & format::FOOTER_COMPRESSED != 0,
        cfg!(feature = "compress"),
        "lz4 по умолчанию"
    );
    let index = export::file_index(&file).unwrap();
    assert!(!index.blocks.is_empty());
    let marks = index
        .frames
        .iter()
        .filter(|f| f.event == FrameEvent::Mark)
        .count();
    assert_eq!(marks, 4);
    assert_eq!(
        index
            .frames
            .iter()
            .filter(|f| f.event == FrameEvent::Start)
            .count(),
        3
    );

    let c = export::load_capture(&file).unwrap();
    assert_eq!(c.integrity().malformed_records, 0);
    assert_eq!(c.zone_count(), 30_003);
    let lane = c.lanes().next().unwrap();
    let work = lane.zones(0)[0];
    assert_eq!(lane.arg(&work), Some("step 0\nsecond line"));
    assert_eq!(lane.zone_value(&work), Some(ZoneValue::U64(0)));
    assert_eq!(lane.zone_color(&work), Some(0x001122));
    assert_eq!(lane.messages().len(), 3);
    assert_eq!(lane.messages()[0].color, Some(0xFF0000));
    assert_eq!(lane.message_text(&lane.messages()[2]), "m2");
    let main = c.main_frames().unwrap();
    assert!(!main.is_discontinuous());
    assert_eq!(main.len(), 3);
    let load_set = c.frames(load).unwrap();
    assert!(load_set.is_discontinuous());
    assert_eq!(load_set.len(), 3);
    assert_eq!(load_set.duration(0), Some(5));
    assert_eq!(c.plot_def(rss).map(|d| d.format), Some(PlotFormat::Memory));
    let counter = c
        .series()
        .iter()
        .find(|s| s.kind() == SeriesKind::Counter)
        .unwrap();
    assert_eq!(counter.points().last().unwrap().1, 15.0);
    assert_eq!(c.annotations().len(), 1);
    assert_eq!(c.annotations()[0].text, "note");
    assert_eq!(c.annotations()[0].end_ns - c.annotations()[0].start_ns, 7);
}

#[test]
fn frames_and_plots_are_recorded_on_their_os_thread() {
    let p = manual();
    let (f, pl) = (LocationSlot::new(), LocationSlot::new());
    let frame = f.get_or_intern(|| callsite("worker_frame").with_role(Role::Frame));
    let plot = pl.get_or_intern(|| callsite("worker_plot").with_role(Role::Plot));
    let worker = {
        let p = p.clone();
        thread::spawn(move || {
            p.frame(frame);
            p.plot(plot, 1.0);
            p.advance(10);
            p.frame(frame);
            prof_core::current_thread_id()
        })
    };
    let worker = worker.join().unwrap();
    let snap = p.sync();
    for b in &snap.blocks {
        for r in BlockReader::new(&b.bytes).unwrap().flatten() {
            if matches!(r, Record::FrameMark { .. } | Record::Plot { .. }) {
                assert_eq!(b.stream_id, worker, "в потоке своего потока ОС");
            }
        }
    }
    let mut c = Capture::new();
    c.ingest(&snap);
    let series = &c.series()[0];
    assert_eq!(series.thread_of(0), Some(worker));
    // Сохранение кладёт их туда же.
    let mut file = Vec::new();
    export::save_capture(&c, &mut file).unwrap();
    let back = export::load_capture(&file).unwrap();
    assert_eq!(back.series()[0].thread_of(0), Some(worker));
    assert_eq!(back.main_frames().unwrap().len(), 1);
    let mut scratch = Vec::new();
    let (_, header) = prof_core::StreamInfo::decode(&file).unwrap();
    let footer = format::read_footer(&file).unwrap();
    format::scan_stream(&file[header..footer.index_offset], &mut scratch, |item| {
        if let format::StreamItem::Block { bytes, .. } = item {
            let r = BlockReader::new(bytes).unwrap();
            let stream = r.header().stream_id;
            for rec in r.flatten() {
                if matches!(rec, Record::FrameMark { .. }) {
                    assert_eq!(stream, worker);
                }
            }
        }
    })
    .unwrap();
}

#[test]
fn discontinuous_frames_and_frame_scope() {
    let p = manual();
    let s = LocationSlot::new();
    let set = s.get_or_intern(|| callsite("load").with_role(Role::Frame));
    for gap in [5u64, 20, 1] {
        p.frame_start(set);
        p.advance(gap * 10);
        p.frame_end(set);
        p.advance(100);
    }
    {
        let _f = p.frame_scope(set);
        p.advance(3);
    }
    p.frame_start(set); // незаконченный
    let c = capture_of(&p);
    let fs = c.frames(set).unwrap();
    assert!(fs.is_discontinuous());
    assert_eq!(fs.durations().collect::<Vec<_>>(), [50, 200, 10, 3]);
    assert_eq!(fs.worst(1), [1]);
    assert!(fs.open_frame().is_some());
    assert_eq!(fs.index_at(160), Some(1));
    assert_eq!(fs.index_at(100), None, "пауза между кадрами");
    assert_eq!(fs.range_in(TimeRange::new(0, 160)), 0..2);
    assert!(fs.marks().is_empty());
}

#[test]
fn guard_extras_apply_only_to_the_innermost_zone() {
    let p = manual();
    let (a, b) = (LocationSlot::new(), LocationSlot::new());
    let outer = p.zone(&a, callsite("outer"));
    let inner = p.zone(&b, callsite("inner"));
    outer.value(1i64); // не самая внутренняя — игнорируется
    inner.value(-2i64);
    p.zone_color(0xABCDEF); // к самой внутренней
    drop(inner);
    outer.text("outer text");
    drop(outer);
    p.zone_text("нет открытой зоны — ничего");
    let c = capture_of(&p);
    let lane = c.lanes().next().unwrap();
    let (o, i) = (lane.zones(0)[0], lane.zones(1)[0]);
    assert_eq!(lane.zone_value(&o), None);
    assert_eq!(lane.arg(&o), Some("outer text"));
    assert_eq!(lane.zone_value(&i), Some(ZoneValue::I64(-2)));
    assert_eq!(lane.zone_color(&i), Some(0xABCDEF));
}

#[test]
fn tsc_clock_writes_calibration_pairs_or_falls_back_to_instant() {
    let p = Profiler::builder().enabled(true).build();
    let info = p.stream_info().clone();
    drop(p.zone(&LocationSlot::new(), callsite("t")));
    let c = capture_of(&p);
    match info.clock {
        ClockKind::Tsc => {
            assert!(info.invariant_tsc);
            assert!(info.ns_per_tick > 0.0 && info.ns_per_tick < 10.0);
            assert_eq!(c.clock_calibration().len(), 1, "ClockCalib в первом сливе");
        }
        ClockKind::Instant => {
            assert_eq!(info.ns_per_tick, 1.0);
            assert!(c.clock_calibration().is_empty());
        }
        ClockKind::Manual => unreachable!(),
    }
}

#[test]
fn builder_fills_the_header_and_calibrates_overhead() {
    let p = Profiler::builder()
        .clock(ClockSource::Instant)
        .app_name("demo")
        .app_version("1.2.3")
        .app_info("level=forest")
        .calibrate_overhead(true)
        .build();
    let info = p.stream_info();
    assert_eq!(
        (
            info.app_name.as_ref(),
            info.app_version.as_ref(),
            info.app_info.as_ref()
        ),
        ("demo", "1.2.3", "level=forest")
    );
    assert!(info.zone_pair_ns > 0.0 && info.zone_pair_ns < 100_000.0);
    assert!(info.pid > 0 && !info.os.is_empty());
    let mut bytes = Vec::new();
    info.encode(&mut bytes);
    assert_eq!(prof_core::StreamInfo::decode(&bytes).unwrap().0, *info);
    p.add_app_info("runtime note");
    drop(p.zone_id(LocationId::NONE));
    let c = capture_of(&p);
    assert_eq!(c.app_info(), ["runtime note"]);
}

#[test]
fn analysis_requests_duration_sum_stats_for_and_history_tree() {
    let p = manual();
    let (a, b, c_) = (
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
    );
    for i in 0..500u64 {
        let za = p.zone(&a, callsite("a"));
        let zb = p.zone(&b, callsite("b"));
        p.advance(1 + i % 7);
        drop(zb);
        let zc = p.zone(&c_, callsite("c"));
        p.advance(2);
        drop(zc);
        drop(za);
        p.advance(1);
    }
    let mut cap = capture_of(&p);
    let lane = cap.lanes().next().unwrap();
    let naive = |d: usize, r: std::ops::Range<usize>| -> u64 {
        lane.zones(d)
            .slice(r)
            .iter()
            .map(|z| z.end_ns - z.start_ns)
            .sum()
    };
    for r in [0..500, 3..4, 63..130, 100..900] {
        let r = r.start.min(1000)..r.end.min(1000);
        let d1 = r.start.min(500)..r.end.min(500);
        assert_eq!(lane.duration_sum(0, d1.clone(), 0), naive(0, d1));
        assert_eq!(lane.duration_sum(1, r.clone(), 0), naive(1, r));
    }
    let b_id = b.get().unwrap();
    let window = TimeRange::new(1000, 3000);
    let row = cap
        .stats(window)
        .into_iter()
        .find(|s| s.location == b_id)
        .unwrap();
    assert_eq!(cap.stats_for(b_id, window), Some(row));
    assert_eq!(cap.stats_for(b_id, TimeRange::new(0, 0)), None);

    // Дерево всей истории = дерево окна «вся ось» по закрытым зонам.
    let mut hist = CallTree::new();
    cap.history_tree_into(&mut hist);
    let mut win = CallTree::new();
    let mut q = TreeQuery::new(TimeRange::all(), cap.end_ns());
    q.include_open = false;
    cap.call_tree_into(&q, &mut win);
    let flat = |t: &CallTree| {
        let mut v: Vec<_> = t
            .nodes()
            .iter()
            .map(|n| (t.path_names(n), n.count, n.total_ns, n.self_ns))
            .collect();
        v.sort();
        v
    };
    assert_eq!(flat(&hist), flat(&win));
    // После удержания дерево вычитает удалённые зоны.
    let cut = cap.start_ns() + (cap.end_ns() - cap.start_ns()) / 2;
    cap.retain_since(cut);
    cap.history_tree_into(&mut hist);
    let counted: u64 = hist.nodes().iter().map(|n| n.count).sum();
    let stats: u64 = cap
        .history_stats(StatsOrder::Location)
        .iter()
        .map(|s| s.count)
        .sum();
    assert_eq!(counted, stats);
    assert_eq!(counted, cap.zone_count() as u64);
}

/// Путь узла именами — для сравнения деревьев с разной нумерацией.
trait PathNames {
    fn path_names(&self, node: &prof_core::CallNode) -> Vec<u32>;
}

impl PathNames for CallTree {
    fn path_names(&self, node: &prof_core::CallNode) -> Vec<u32> {
        let mut out = vec![node.location.raw()];
        let mut parent = node.parent;
        while let Some(p) = self.node(parent) {
            out.push(p.location.raw());
            parent = p.parent;
        }
        out.reverse();
        out
    }
}

#[test]
fn collector_backlog_drops_oldest_and_capture_sees_the_hole() {
    // Кольцо — минимум (32 КиБ), на бэклог остаётся ~8 КиБ бюджета.
    let p = Profiler::builder()
        .clock(ClockSource::Manual)
        .ring_bytes(32 << 10)
        .min_ring_bytes(32 << 10)
        .memory_budget(40 << 10)
        .enabled(true)
        .build();
    let mut col = Collector::new(p.clone());
    let s = LocationSlot::new();
    let outer = p.zone(&LocationSlot::new(), callsite("outer"));
    col.update();
    for _ in 0..20 {
        for _ in 0..500 {
            drop(p.zone(&s, callsite("z")));
            p.advance(1);
        }
        p.drain_now(); // UI не зовёт update — бэклог растёт
    }
    drop(outer);
    col.update();
    assert!(col.stats().backlog_dropped_blocks > 0);
    let c = col.capture();
    assert!(c.integrity().lost_blocks > 0, "{:?}", c.integrity());
    assert_eq!(c.open_zones().count(), 0, "оборванная зона закрыта");
    assert!(p.recorder_stats().memory_used <= 40 << 10);
}

#[test]
fn ring_overflow_is_counted_and_marked_with_a_gap() {
    let p = Profiler::builder()
        .clock(ClockSource::Manual)
        .ring_bytes(4096)
        .min_ring_bytes(4096)
        .enabled(true)
        .build();
    let s = LocationSlot::new();
    let outer = p.zone(&LocationSlot::new(), callsite("outer"));
    for _ in 0..1000 {
        drop(p.zone(&s, callsite("x")));
        p.advance(1);
    }
    let dropped = p.recorder_stats().dropped_events;
    assert!(dropped > 0);
    let mut c = Capture::new();
    c.ingest(&p.sync());
    drop(p.zone(&s, callsite("x")));
    drop(outer);
    c.ingest(&p.sync());
    assert_eq!(c.integrity().dropped_events, dropped);
    assert_eq!(p.recorder_stats().dropped_events, dropped);
    let lane = c.lanes().next().unwrap();
    assert!(
        lane.zones(0)[0].crossed_gap(),
        "внешняя зона пересекла потерю"
    );
    assert_eq!(c.open_zones().count(), 0);
}

/// Дочерний процесс для `file_survives_kill_9`: пишет в файл, пока его не
/// убьют. Без переменной окружения — пустой тест.
#[test]
fn kill_9_child_writer() {
    let Ok(path) = std::env::var("PROF_CORE_KILL_CHILD") else {
        return;
    };
    let p = Profiler::builder()
        .clock(ClockSource::Instant)
        .enabled(true)
        .background_collector()
        .build();
    let _sink = p.record_to_file(&path).unwrap();
    let s = LocationSlot::new();
    let frame = LocationSlot::new().get_or_intern(|| callsite("frame").with_role(Role::Frame));
    loop {
        p.frame(frame);
        for _ in 0..1000 {
            drop(p.zone(&s, callsite("child_zone")));
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn file_survives_kill_9() {
    if std::env::var("PROF_CORE_KILL_CHILD").is_ok() {
        return;
    }
    let path = temp_file("kill9");
    let exe = std::env::current_exe().unwrap();
    let mut child = std::process::Command::new(exe)
        .args([
            "kill_9_child_writer",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("PROF_CORE_KILL_CHILD", &path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::fs::metadata(&path).map_or(0, |m| m.len()) < 64 << 10 {
        assert!(
            Instant::now() < deadline,
            "дочерний процесс ничего не пишет"
        );
        thread::sleep(Duration::from_millis(20));
    }
    child.kill().unwrap(); // TerminateProcess / SIGKILL
    let _ = child.wait();
    let file = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(format::read_footer(&file).is_none(), "футера нет — крах");
    let c = export::load_capture(&file).unwrap();
    assert!(c.zone_count() > 1000, "zones = {}", c.zone_count());
    assert!(c.main_frames().is_some_and(|f| !f.is_empty()));
    let index = export::file_index(&file).unwrap();
    assert!(
        !index.blocks.is_empty(),
        "индекс восстановлен сканированием"
    );
    assert!(index.frames.iter().any(|f| f.event == FrameEvent::Mark));
}

#[test]
fn snapshot_tables_are_complete_for_late_consumers() {
    let p = manual();
    let slot = LocationSlot::new();
    drop(p.zone(&slot, callsite("first")));
    let _ = p.sync();
    drop(p.zone(&slot, callsite("first")));
    let snap: Snapshot = p.sync();
    let id = slot.get().unwrap();
    assert_eq!(snap.location(id).map(|l| l.name.as_ref()), Some("first"));
    assert!(
        snap.threads
            .iter()
            .any(|t| t.stream_id == prof_core::current_thread_id() && t.os_tid != 0)
    );
    // Потребитель, пропустивший первый слив, всё равно знает колсайт.
    let mut c = Capture::new();
    c.ingest(&snap);
    assert_eq!(c.stats(TimeRange::all()).len(), 1);
    assert!(c.lanes().next().unwrap().os_tid() != 0);
}

/// Регрессия фаззера: мусорный id колсайта (1 205 449) раздувал плотные
/// таблицы статистики до гигабайт. Теперь такие id игнорируются.
#[test]
fn garbage_callsite_ids_do_not_blow_up_tables() {
    let mut w = format::BlockWriter::new();
    w.begin(Vec::new(), 4, 0, 0);
    for raw in [1_205_449u32, u32::MAX, 70_000] {
        w.zone_begin(10, LocationId::from_raw(raw));
        w.zone_end(20, false);
    }
    let block = w.finish();
    let mut c = Capture::new();
    let started = Instant::now();
    c.ingest_block(&block);
    assert_eq!(c.zone_count(), 3);
    assert!(c.history_stats(StatsOrder::SelfDesc).is_empty());
    // Окно — разреженный накопитель: id в пределах 2^20 учитывается.
    assert!(c.stats(TimeRange::all()).len() <= 1);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn background_collector_sleeps_while_recording_is_off_and_wakes_on_enable() {
    use std::time::{Duration, Instant};
    let p = Profiler::builder().clock(ClockSource::Manual).build();
    assert!(!p.is_enabled());
    assert!(p.start_collector(Duration::from_millis(1)));
    // Дождаться сна (наблюдаемого: `collector_asleep`), без угадывания
    // времени: перед сном коллектор делает пустые сливы и барьер процесса.
    // Раньше «парковкой» считались 100 мс без пробуждений — под нагрузкой
    // поток коллектора за них мог ещё не стартовать.
    let parked = wait_asleep(&p, 0);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        p.recorder_stats().collector_wakeups == parked,
        "без записи коллектор не просыпается (было {parked}, стало {})",
        p.recorder_stats().collector_wakeups
    );
    // Включение будит его сразу, запись сливается без ручного drain.
    let (sink, rx) = prof_core::ChannelSink::new();
    p.add_sink(Box::new(sink));
    p.set_enabled(true);
    let slot = prof_core::LocationSlot::new();
    {
        let _z = p.zone(
            &slot,
            prof_core::Location::new("wake", file!(), line!(), "t"),
        );
        p.advance(10);
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut zones = 0;
    while zones == 0 {
        assert!(Instant::now() < deadline, "коллектор не проснулся");
        if let Ok(s) = rx.recv_timeout(Duration::from_millis(50)) {
            let mut c = prof_core::Capture::new();
            c.ingest(&s);
            zones += c.zone_count();
        }
    }
    p.stop_collector();
}

/// Ждать сна коллектора без таймера (`RecorderStats::collector_asleep`)
/// после пробуждения номер `since` (действие, будившее коллектор, —
/// раньше; 0 — после старта). Возвращает число пробуждений в момент сна.
fn wait_asleep(p: &Profiler, since: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = p.recorder_stats();
        if s.collector_asleep && s.collector_wakeups > since {
            return s.collector_wakeups;
        }
        assert!(Instant::now() < deadline, "коллектор не уснул: {s:?}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// Поток завершается при выключенной записи: коллектор запаркован без
/// таймаута, но деструктор привязки будит его — кольцо сливается
/// (`ThreadExit`) и освобождается вместе с бюджетом, запись не
/// включается, после этого — снова ни одного пробуждения.
#[test]
fn thread_exit_while_recording_off_frees_ring() {
    static SLOT: LocationSlot = LocationSlot::new();
    let p = manual();
    assert!(p.start_collector(Duration::from_millis(1)));
    let base = p.recorder_stats();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let worker = {
        let p = p.clone();
        thread::spawn(move || {
            {
                let _z = p.zone(&SLOT, callsite("exit_while_off"));
                p.advance(10);
            }
            ready_tx.send(()).unwrap();
            let _ = go_rx.recv();
        })
    };
    ready_rx.recv().unwrap();
    let with_ring = p.recorder_stats();
    assert_eq!(with_ring.threads, base.threads + 1);
    assert!(with_ring.memory_used > base.memory_used);

    // Сначала — сон: `unpark` от выключения, попавший в короткий
    // `thread::sleep` между сливами, остался бы неиспользованным и дал бы
    // лишнее пробуждение уже после `parked`.
    let before = wait_asleep(&p, 0);
    p.set_enabled(false);
    let parked = wait_asleep(&p, before);
    let still = p.recorder_stats();
    assert_eq!(
        still.threads, with_ring.threads,
        "кольцо живого потока на месте"
    );

    go_tx.send(()).unwrap();
    worker.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = p.recorder_stats();
        if s.threads == base.threads && s.memory_used < still.memory_used {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "кольцо завершённого потока не освобождено: {s:?}"
        );
        thread::sleep(Duration::from_millis(2));
    }
    assert!(!p.is_enabled(), "запись не включалась");
    let settled = wait_asleep(&p, parked);
    assert!(
        settled - parked <= 3,
        "выход потока — не больше трёх пробуждений (было {parked}, стало {settled})"
    );
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        p.recorder_stats().collector_wakeups,
        settled,
        "в простое после выхода потока коллектор не просыпается"
    );
    p.stop_collector();
}

/// `ThreadExit` в блоке, выброшенном на паузе живой истории
/// (`Capture::ingest_paused`): дорожка помечается завершённой, открытые
/// зоны и удержания блокировок закрываются последним известным моментом
/// (удержание — с пометкой `lost_end`), диапазон истории не растёт.
#[test]
fn thread_exit_in_paused_block_marks_lane_exited() {
    use prof_core::format::LockOp;
    let lock = LocationId::from_raw(1);
    let zone = LocationId::from_raw(2);
    let mut w = format::BlockWriter::new();
    w.begin(Vec::new(), 5, 0, 0);
    w.zone_begin(100, zone);
    w.lock(LockOp::Obtain { shared: false }, 200, lock, 1);
    let mut c = Capture::new();
    c.ingest_block(&w.finish());
    assert!(!c.lane(5).unwrap().is_exited());
    let end = c.end_ns();

    w.begin(Vec::new(), 5, 1, 0);
    w.lock(LockOp::Release, 300, lock, 1);
    w.zone_end(400, false);
    w.thread_exit(5);
    let mut snap = Snapshot::new();
    snap.blocks.push(prof_core::WireBlock {
        stream_id: 5,
        bytes: w.finish(),
        meta: format::BlockMeta::default(),
    });
    assert!(c.ingest_paused(&snap));
    let lane = c.lane(5).unwrap();
    assert!(lane.is_exited(), "дорожка завершена");
    assert_eq!(c.end_ns(), end, "пауза не растягивает историю");
    let last = lane.last_ns();
    let z = lane.zones(0)[0];
    assert_eq!(z.end_ns, last, "зона закрыта последним известным моментом");
    let h = c.locks()[0].holds()[0];
    assert!(h.lost_end, "удержание закрыто потерей");
    assert_eq!(h.end_ns, last);

    // Повтор (или блок без выхода) ничего не меняет.
    w.begin(Vec::new(), 5, 2, 0);
    w.thread_exit(5);
    let mut again = Snapshot::new();
    again.blocks.push(prof_core::WireBlock {
        stream_id: 5,
        bytes: w.finish(),
        meta: format::BlockMeta::default(),
    });
    assert!(!c.ingest_paused(&again));
}

/// Стек, заведённый между сбором определений слива и чтением колец (его
/// событие слито этим же сливом), получает определение в том же сливе —
/// вторым проходом источников после колец. Раньше стек последнего
/// события перед `shutdown` оставался в `.prof` без `DefCallstack`:
/// следующего слива нет (аудит 5b).
#[test]
fn definitions_created_during_the_drain_land_in_the_same_drain() {
    use prof_core::CallstackId;
    use prof_core::mem::{DefSource, Definition};
    use std::sync::Mutex;

    /// Поток теста и число вызовов с начала журнала: первый вызов (первый
    /// проход слива) — стека ещё нет, дальше — есть.
    static ARMED: Mutex<Option<(thread::ThreadId, u32)>> = Mutex::new(None);
    struct Late;
    impl DefSource for Late {
        fn definitions(&self, from: u64, emit: &mut dyn FnMut(Definition<'_>)) -> u64 {
            let mut armed = ARMED.lock().unwrap();
            let Some((owner, calls)) = armed.as_mut() else {
                return from;
            };
            if *owner != thread::current().id() || from != 0 {
                return from;
            }
            *calls += 1;
            if *calls == 1 {
                return 0;
            }
            emit(Definition::Callstack {
                id: 777,
                frames: &[0x1234, 0x5678],
            });
            1
        }
    }
    static LATE: Late = Late;
    prof_core::mem::register_definitions(&LATE);

    let p = manual();
    let (sink, rx) = ChannelSink::new();
    p.add_sink(Box::new(sink));
    // Преамбула синка — до взвода: она читает определения с начала.
    p.drain_now();
    *ARMED.lock().unwrap() = Some((thread::current().id(), 0));
    p.shutdown();
    let calls = ARMED.lock().unwrap().take().map(|(_, n)| n);
    let mut c = Capture::new();
    for snap in rx.try_iter() {
        c.ingest(&snap);
    }
    assert_eq!(calls, Some(2), "два прохода источников за слив");
    assert_eq!(
        c.callstack(CallstackId(777)),
        Some(&[0x1234, 0x5678][..]),
        "определение второго прохода — в файле"
    );
}

/// Кольцо, заведённое потоком уже во время слива (после приёма новых
/// колец), дочитывается в тот же слив. Иначе слив «целый» лишь для
/// известных потоков: освобождение в уже прочитанном кольце приходит без
/// выделения в новом, и вьюер, принявший слив как целый, считает его
/// освобождением неизвестного адреса (флак `prof-shm/tests/memory.rs`:
/// `unknown_frees` у пары, чей выделяющий поток завёл кольцо посреди
/// слива; аудит 5b).
#[test]
fn ring_registered_during_the_drain_is_drained_in_it() {
    use prof_core::format::AllocRecord;
    use prof_core::mem::{DefSource, Definition};
    use std::sync::Mutex;

    /// Взведённый крючок: поток слива и профайлер. Источник определений
    /// зовётся сливом после приёма новых колец и до чтения колец —
    /// ровно то окно, в котором новый поток заводит кольцо.
    static HOOK: Mutex<Option<(thread::ThreadId, Profiler)>> = Mutex::new(None);
    struct Hook;
    impl DefSource for Hook {
        fn definitions(&self, from: u64, _emit: &mut dyn FnMut(Definition<'_>)) -> u64 {
            let mut hook = HOOK.lock().unwrap();
            if hook
                .as_ref()
                .is_none_or(|(owner, _)| *owner != thread::current().id())
            {
                return from;
            }
            let (_, p) = hook.take().unwrap();
            // Новый поток: первое событие заводит кольцо.
            let q = p.clone();
            thread::spawn(move || {
                assert!(q.record_mem_alloc(&AllocRecord {
                    ptr: 0xABC0_0000,
                    size: 64,
                    align: 8,
                    ..AllocRecord::default()
                }));
            })
            .join()
            .unwrap();
            // Освобождение — в кольце потока слива (уже известном).
            assert!(p.record_mem_free(0xABC0_0000, 0));
            from
        }
    }
    static HOOKED: Hook = Hook;
    prof_core::mem::register_definitions(&HOOKED);

    let p = manual();
    let (sink, rx) = ChannelSink::new();
    p.add_sink(Box::new(sink));
    // Кольцо потока теста — заведено и принято до проверяемого слива.
    assert!(p.record_mem_alloc(&AllocRecord {
        ptr: 0x1000,
        size: 8,
        align: 8,
        ..AllocRecord::default()
    }));
    p.drain_now();
    while rx.try_recv().is_ok() {}
    *HOOK.lock().unwrap() = Some((thread::current().id(), p.clone()));
    p.drain_now();
    assert!(HOOK.lock().unwrap().is_none(), "крючок сработал в сливе");
    // Ровно этот слив — целый: выделение нового потока в нём же.
    let snap = rx.try_recv().expect("слив");
    assert!(snap.whole_flush);
    let mut c = Capture::new();
    c.ingest(&snap);
    let m = c.mem();
    assert_eq!(
        m.totals().allocs,
        1,
        "выделение нового потока — в этом сливе"
    );
    assert_eq!(m.totals().frees, 1);
    assert_eq!(m.integrity().unknown_frees, 0, "{:?}", m.integrity());
    assert_eq!(m.integrity().pre_start_frees, 0, "{:?}", m.integrity());
}
