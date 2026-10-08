//! Линейное владение detached-зоной и независимость профайлеров.

use prof_core::{Capture, Location, Profiler};

fn location() -> prof_core::LocationId {
    prof_core::intern(Location::new("detached", file!(), line!(), "detached"))
}

#[test]
fn dropped_detached_token_closes_its_zone() {
    let p = Profiler::manual();
    p.set_enabled(true);
    let token = p.begin_detached(location(), None).unwrap();
    p.advance(7);
    drop(token);
    let mut capture = Capture::new();
    capture.ingest(&p.sync());
    assert_eq!(
        capture.lanes().next().unwrap().zones(0)[0].duration_or(capture.end_ns()),
        7
    );
    assert_eq!(capture.integrity().orphan_zones, 0);
}

#[test]
fn ending_through_another_profiler_never_closes_its_zone() {
    let a = Profiler::manual();
    let b = Profiler::manual();
    a.set_enabled(true);
    b.set_enabled(true);
    let token = a.begin_detached(location(), None).unwrap();
    let outer = b.zone_id(location());
    a.advance(7);
    b.advance(11);
    b.end_detached(token);
    b.advance(6);
    drop(outer);
    for (p, duration) in [(&a, 7), (&b, 17)] {
        let mut capture = Capture::new();
        capture.ingest(&p.sync());
        assert_eq!(
            capture.lanes().next().unwrap().zones(0)[0].duration_or(capture.end_ns()),
            duration
        );
        assert_eq!(capture.integrity().orphan_zones, 0);
    }
}
