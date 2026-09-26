//! Макросы на установленном профайлере. Отдельный бинарь: `install` один
//! на процесс, поэтому всё — в одном тесте по шагам.
#![cfg(feature = "enabled")]

use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use prof_core::{
    Capture, Level, PlotDef, PlotFormat, Profiler, Role, SeriesKind, StatsOrder, TimeRange,
    ZoneValue, frame_end, frame_mark, frame_scope, frame_start, install, is_armed, profile_counter,
    profile_frame, profile_function, profile_message, profile_plot, profile_scope, scope,
    zone_color, zone_text, zone_value,
};

static CALLS: AtomicUsize = AtomicUsize::new(0);

fn side_effect() -> &'static str {
    CALLS.fetch_add(1, Ordering::Relaxed);
    "arg"
}

fn named_work() {
    let _zone = profile_function!();
}

/// Именованные параметры в любом порядке вместе с текстом зоны.
fn combined(entry: u64) {
    let _a = profile_scope!("db::high", category = "db", "{:#x}", entry);
    let _b = profile_scope!("db::color", color = 0x40A0FF, category = "db", entry);
    let _c = profile_scope!("db::stack", callstack, category = "db", "{} rows", 3,);
    let _d = profile_scope!(
        "db::depth",
        category = "db",
        callstack = 8,
        color = 0x102030
    );
    let _e = scope!("db::trail", category = "db",);
}

fn function_combined(entry: u64) {
    let _zone = profile_function!(color = 0x00AA00, category = "fn", "{:#x}", entry);
}

fn function_text(entry: u64) {
    let _zone = profile_function!(entry);
}

#[cfg(feature = "macros")]
#[prof_core::profile(arg = format_args!("{:#x}", entry), category = "attr")]
fn attributed_arg(entry: u64) -> u64 {
    entry
}

#[cfg(feature = "macros")]
#[prof_core::profile(callstack, name = "attr_stack", arg = entry)]
fn attributed_stack_arg(entry: u64) -> u64 {
    entry
}

#[cfg(feature = "macros")]
#[prof_core::profile]
fn attributed(n: u32) -> u32 {
    n + 1
}

#[cfg(feature = "macros")]
#[prof_core::profile(name = "async_load", category = "io")]
async fn async_work(x: u32) -> u32 {
    Yield(false).await;
    x * 2
}

/// Future, один раз отдающий `Pending`.
struct Yield(bool);

impl Future for Yield {
    type Output = ();
    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

#[test]
fn macros_record_only_while_armed() {
    assert!(!is_armed());
    let profiler = Profiler::manual();
    let profiler = install(profiler).expect("первая установка");
    assert!(!is_armed());

    // Выключено: аргументы не вычисляются.
    let zone = profile_scope!("skipped", side_effect());
    drop(zone);
    drop(profile_scope!(
        "skipped2",
        category = "x",
        "{}",
        side_effect()
    ));
    drop(profile_function!(color = 1, side_effect()));
    profile_plot!("rss", side_effect().len() as f64);
    profile_message!("loaded {}", side_effect());
    zone_text!("{}", side_effect());
    zone_value!(side_effect().len());
    let _f = frame_scope!("load");
    assert_eq!(CALLS.load(Ordering::Relaxed), 0);

    profiler.set_enabled(true);
    assert!(is_armed());
    frame_mark!();
    {
        let _outer = profile_scope!("outer");
        assert!(profiler.advance(10));
        let _inner = profile_scope!("inner", side_effect());
        let _io = profile_scope!("io", category = "disk", color = 0x00FF00);
        let _fmt = scope!("fmt", "row {}", 7);
        assert!(profiler.advance(4));
    }
    named_work();
    profile_frame!("analysis");
    profile_frame!();
    profile_plot!("rss", 3.0);
    profile_counter!("bytes", 100);
    profile_counter!("bytes", 50);
    profile_message!("hello");
    profile_message!(warn: "value {}", 7);
    profile_message!(color = 0xFF8800, error: "цветное {}", 1);
    {
        let _extras = profile_scope!("extras");
        zone_text!("n = {}", 3);
        zone_value!(3u32);
        zone_color!(0x00FF00);
        profiler.advance(1);
    }
    frame_start!("load");
    profiler.advance(5);
    frame_end!("load");
    {
        let _f = frame_scope!("load");
        profiler.advance(2);
    }
    profile_plot!("heap", 4096.0, PlotDef::new(PlotFormat::Memory));
    #[cfg(feature = "macros")]
    {
        assert_eq!(attributed(1), 2);
        assert_eq!(block_on(async_work(4)), 8);
        assert_eq!(attributed_arg(0xBEEF), 0xBEEF);
        assert_eq!(attributed_stack_arg(9), 9);
    }
    combined(0x1F00);
    function_combined(0xAB);
    function_text(77);

    assert!(install(Profiler::manual()).is_err());

    let mut c = Capture::new();
    c.ingest(&profiler.sync());
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    let stats = c.history_stats(StatsOrder::SelfDesc);
    let find = |name: &str| {
        stats
            .iter()
            .find(|s| {
                c.location(s.location)
                    .is_some_and(|l| l.name.contains(name))
            })
            .unwrap_or_else(|| panic!("нет {name}"))
    };
    assert_eq!(find("outer").total_ns, 14);
    assert_eq!(find("inner").total_ns, 4);
    assert_eq!(find("named_work").count, 1);
    let io = c.location(find("io").location).unwrap();
    assert_eq!((io.category.as_ref(), io.color), ("disk", Some(0x00FF00)));
    let lane = c.lanes().next().unwrap();
    let texts: Vec<&str> = lane
        .messages()
        .iter()
        .map(|m| lane.message_text(m))
        .collect();
    assert_eq!(texts, ["hello", "value 7", "цветное 1"]);
    assert_eq!(lane.messages()[1].level, Level::Warn);
    assert_eq!(lane.messages()[2].color, Some(0xFF8800));
    let extras = (0..lane.depth_count())
        .flat_map(|d| lane.zones(d).iter())
        .find(|z| c.location(z.location).is_some_and(|l| l.name == "extras"))
        .unwrap();
    assert_eq!(lane.arg(extras), Some("n = 3"));
    assert_eq!(lane.zone_value(extras), Some(ZoneValue::U64(3)));
    assert_eq!(lane.zone_color(extras), Some(0x00FF00));
    let load = c
        .frame_sets()
        .iter()
        .find(|f| f.is_discontinuous())
        .unwrap();
    assert_eq!(load.durations().collect::<Vec<_>>(), [5, 2]);
    assert_eq!(c.location(load.location()).unwrap().role, Role::Frame);
    let heap = c
        .series()
        .iter()
        .find(|s| c.location(s.location()).is_some_and(|l| l.name == "heap"))
        .unwrap();
    assert_eq!(
        c.plot_def(heap.location()).map(|d| d.format),
        Some(PlotFormat::Memory)
    );
    let args: Vec<&str> = (0..lane.depth_count())
        .flat_map(|d| lane.zones(d).iter())
        .filter_map(|z| lane.arg(z))
        .collect();
    assert!(args.contains(&"arg") && args.contains(&"row 7"));
    assert_eq!(c.frame_sets().len(), 3, "frame, analysis, load");
    let counter = c
        .series()
        .iter()
        .find(|s| s.kind() == SeriesKind::Counter)
        .unwrap();
    assert_eq!(counter.points().last().unwrap().1, 150.0);
    #[cfg(feature = "macros")]
    {
        assert_eq!(find("attributed").count, 1);
        // Асинхронная функция: зона на каждый poll (два опроса).
        let a = find("async_load");
        assert_eq!(a.count, 2);
        assert_eq!(c.location(a.location).unwrap().category, "io");
    }
    assert!(!c.stats(TimeRange::all()).is_empty());

    // Категория, цвет и текст одной зоны — из любых сочетаний форм.
    let zone_of = |name: &str| {
        let lane = c.lanes().next().unwrap();
        let z = (0..lane.depth_count())
            .flat_map(|d| lane.zones(d).iter())
            .find(|z| {
                c.location(z.location)
                    .is_some_and(|l| l.name == name || l.name.ends_with(&format!("::{name}")))
            })
            .unwrap_or_else(|| panic!("нет зоны {name}"));
        let loc = c.location(z.location).unwrap();
        (
            loc.category.to_string(),
            loc.color,
            lane.arg(z).map(str::to_owned),
        )
    };
    assert_eq!(
        zone_of("db::high"),
        ("db".into(), None, Some("0x1f00".into()))
    );
    assert_eq!(
        zone_of("db::color"),
        ("db".into(), Some(0x40A0FF), Some("7936".into()))
    );
    assert_eq!(
        zone_of("db::stack"),
        ("db".into(), None, Some("3 rows".into()))
    );
    assert_eq!(zone_of("db::depth"), ("db".into(), Some(0x102030), None));
    assert_eq!(zone_of("db::trail"), ("db".into(), None, None));
    let f = stats
        .iter()
        .find(|s| {
            c.location(s.location)
                .is_some_and(|l| l.name.ends_with("function_combined"))
        })
        .expect("function_combined");
    let f = c.location(f.location).unwrap();
    assert_eq!((f.category.as_ref(), f.color), ("fn", Some(0x00AA00)));
    let lane = c.lanes().next().unwrap();
    let texts: Vec<&str> = (0..lane.depth_count())
        .flat_map(|d| lane.zones(d).iter())
        .filter_map(|z| lane.arg(z))
        .collect();
    assert!(
        texts.contains(&"0xab") && texts.contains(&"77"),
        "{texts:?}"
    );
    #[cfg(feature = "macros")]
    {
        assert_eq!(zone_of("attributed_arg").2.as_deref(), Some("0xbeef"));
        assert_eq!(zone_of("attributed_arg").0, "attr");
        assert_eq!(zone_of("attr_stack").2.as_deref(), Some("9"));
    }

    profiler.set_enabled(false);
    assert!(!is_armed());
}
