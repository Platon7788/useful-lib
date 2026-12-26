//! `Profiler::annotate`: интервал задаёт вызвавший, и на время остальных
//! событий он не влияет.

use prof_core::sync::Mutex;
use prof_core::{Capture, Location, LocationSlot, Profiler, Retention, TimeRange, export, install};

fn capture(p: &Profiler) -> Capture {
    let mut c = Capture::new();
    c.ingest(&p.sync());
    c
}

fn annotations(c: &Capture) -> Vec<(u64, u64, &str)> {
    c.annotations()
        .iter()
        .map(|a| (a.start_ns, a.end_ns, a.text.as_str()))
        .collect()
}

#[test]
fn annotation_interval_moves_the_range_but_not_the_lane() {
    let p = install(Profiler::manual()).expect("установка");
    p.set_enabled(true);
    p.advance(1_000);
    let m = Mutex::named("annotated", ());
    static ZONE: LocationSlot = LocationSlot::new();
    let zone = || p.zone(&ZONE, Location::new("zone", file!(), line!(), "annotate"));

    drop(zone());
    drop(m.lock());
    let now = p.now_ticks();
    p.annotate(now + 5_000, now + 6_000, None, "будущее");
    p.advance(10);
    drop(m.lock());
    p.advance(100);
    drop(m.lock());
    let held = zone();
    p.advance(300);
    drop(held);
    // Прошлый интервал, начало — до последних событий потока.
    let end = p.now_ticks();
    p.annotate(end - 300, end, None, "прошлое");

    let c = capture(&p);
    let check = |c: &Capture, when: &str| {
        let holds: Vec<_> = c.locks()[0].holds().map(|h| h.start_ns).collect();
        assert_eq!(holds, [1_000, 1_010, 1_110], "{when}: захваты");
        let zones: Vec<_> = c
            .lanes()
            .flat_map(|l| l.zones(0).iter().map(|z| (z.start_ns, z.end_ns)))
            .collect();
        assert_eq!(zones, [(1_000, 1_000), (1_110, 1_410)], "{when}: зоны");
        assert_eq!(
            annotations(c),
            [(1_110, 1_410, "прошлое"), (6_000, 7_000, "будущее")],
            "{when}"
        );
        assert_eq!((c.start_ns(), c.end_ns()), (1_000, 7_000), "{when}");
    };
    check(&c, "живой приём");
    let mut file = Vec::new();
    export::save_capture(&c, &mut file).unwrap();
    check(&export::load_capture(&file).unwrap(), "после загрузки");
}

/// Аннотация у края истории видна целиком: диапазон, по которому
/// просмотрщик ставит камеру, включает её — в живом приёме и из файла.
#[test]
fn annotation_at_the_edge_of_the_history_is_fully_visible() {
    let p = Profiler::manual();
    p.set_enabled(true);
    p.advance(1_000);
    static ZONE: LocationSlot = LocationSlot::new();
    drop(p.zone(&ZONE, Location::new("zone", file!(), line!(), "annotate")));
    p.advance(500);
    // Кончается «сейчас», позже последнего события; начало — до первого.
    p.annotate(900, p.now_ticks(), None, "вся");
    let c = capture(&p);
    let mut file = Vec::new();
    export::save_capture(&c, &mut file).unwrap();
    for c in [&c, &export::load_capture(&file).unwrap()] {
        assert_eq!(annotations(c), [(900, 1_500, "вся")]);
        assert_eq!((c.start_ns(), c.end_ns()), (900, 1_500));
        assert_eq!(c.time_range(), TimeRange::new(900, 1_501), "конец входит");
        let mut json = Vec::new();
        export::write_chrome_trace(c, &mut json).unwrap();
        let json = String::from_utf8(json).unwrap();
        for (ph, at) in [("b", "0.900"), ("e", "1.500")] {
            assert!(
                json.lines().any(|l| l.contains("вся")
                    && l.contains(&format!("\"ph\":\"{ph}\""))
                    && l.contains(at)),
                "{ph} {at}: {json}"
            );
        }
    }
}

/// Аннотация далеко в будущем не старит историю: срез по возрасту
/// считается от последнего события.
#[test]
fn future_annotation_does_not_age_the_history() {
    let p = Profiler::manual();
    p.set_enabled(true);
    static ZONE: LocationSlot = LocationSlot::new();
    for _ in 0..10 {
        p.advance(100);
        drop(p.zone(&ZONE, Location::new("zone", file!(), line!(), "annotate")));
    }
    let far = 3_600_000_000_000;
    p.annotate(far, far + 1, None, "через час");
    let mut c = capture(&p);
    let retention = Retention {
        max_age_ns: Some(1_000_000),
        max_zones: None,
    };
    assert_eq!(c.enforce(&retention), None);
    assert_eq!(c.zone_count(), 10);
    assert_eq!(c.end_ns(), far + 1);
}

#[test]
fn history_of_annotations_only_spans_them() {
    let p = Profiler::manual();
    p.set_enabled(true);
    p.advance(500);
    p.annotate(400, 450, None, "вторая");
    p.annotate(100, 200, None, "первая");
    let c = capture(&p);
    assert_eq!((c.start_ns(), c.end_ns()), (100, 450));
    static ZONE: LocationSlot = LocationSlot::new();
    drop(p.zone(&ZONE, Location::new("zone", file!(), line!(), "annotate")));
    let mut c = c;
    c.ingest(&p.sync());
    assert_eq!((c.start_ns(), c.end_ns()), (100, 500));
}

/// Аннотация далеко в будущем не удлиняет то, что ещё открыто.
#[test]
fn future_annotation_does_not_stretch_open_zones() {
    let p = Profiler::manual();
    p.set_enabled(true);
    p.advance(1_000);
    static ZONE: LocationSlot = LocationSlot::new();
    static LATER: LocationSlot = LocationSlot::new();
    let open = p.zone(&ZONE, Location::new("open", file!(), line!(), "annotate"));
    p.advance(500);
    drop(p.zone(&LATER, Location::new("later", file!(), line!(), "annotate")));
    p.annotate(3_600_000_000_000, 3_600_000_000_001, None, "через час");
    let c = capture(&p);
    let mut json = Vec::new();
    export::write_chrome_trace(&c, &mut json).unwrap();
    let json = String::from_utf8(json).unwrap();
    let line = json.lines().find(|l| l.contains("\"open\"")).unwrap();
    assert!(line.contains("\"dur\":0.500"), "{line}");
    drop(open);
}

/// Аннотация с началом в давнем прошлом не старит историю.
#[test]
fn past_annotation_does_not_age_the_history() {
    let p = Profiler::manual();
    p.set_enabled(true);
    static ZONE: LocationSlot = LocationSlot::new();
    let mut c = Capture::new();
    let retention = Retention {
        max_age_ns: Some(1_000),
        max_zones: None,
    };
    for _ in 0..20 {
        p.advance(100);
        drop(p.zone(&ZONE, Location::new("zone", file!(), line!(), "annotate")));
    }
    c.ingest(&p.sync());
    assert!(c.enforce(&retention).is_some());
    let zones = c.zone_count();
    p.annotate(0, p.now_ticks(), None, "с начала");
    c.ingest(&p.sync());
    assert_eq!(c.start_ns(), 0, "аннотация видна целиком");
    assert_eq!(c.enforce(&retention), None);
    assert_eq!(c.zone_count(), zones);
    // Кончившаяся до начала истории её не расширяет.
    c.retain_since(1_500);
    p.annotate(10, 20, None, "до начала");
    c.ingest(&p.sync());
    assert_eq!(c.start_ns(), 1_500);
}
