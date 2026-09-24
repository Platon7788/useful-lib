//! Адаптер `tracing`: спаны → зоны, поля → текст, события → сообщения.
#![cfg(feature = "tracing")]

use prof_core::tracing::ProfLayer;
use prof_core::{Capture, Level, Profiler, TimeRange};
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn spans_become_zones_and_events_become_messages() {
    let profiler = Profiler::manual();
    profiler.set_enabled(true);
    let subscriber = tracing_subscriber::registry().with(ProfLayer::new(profiler.clone()));
    tracing::subscriber::with_default(subscriber, || {
        let outer = tracing::info_span!("load", file = "a.bin");
        let _o = outer.enter();
        profiler.advance(10);
        {
            let inner = tracing::debug_span!("parse");
            let _i = inner.enter();
            profiler.advance(5);
            tracing::warn!(bytes = 12, "short read");
        }
        // Повторный вход в тот же спан — ещё одна зона (как poll у future).
        let again = tracing::info_span!("parse");
        for _ in 0..2 {
            let _g = again.enter();
            profiler.advance(1);
        }
    });
    let mut c = Capture::new();
    c.ingest(&profiler.sync());
    let stats = c.stats(TimeRange::all());
    let name = |s: &prof_core::ScopeStats| c.location(s.location).unwrap().name.to_string();
    let load = stats.iter().find(|s| name(s) == "load").unwrap();
    assert_eq!(load.total_ns, 17);
    let parse_count: u64 = stats
        .iter()
        .filter(|s| name(s) == "parse")
        .map(|s| s.count)
        .sum();
    assert_eq!(parse_count, 3);
    let lane = c.lanes().next().unwrap();
    assert_eq!(lane.arg(&lane.zones(0)[0]), Some("file=a.bin"));
    let msg = &lane.messages()[0];
    assert_eq!(msg.level, Level::Warn);
    assert_eq!(lane.message_text(msg), "short read bytes=12");
}
