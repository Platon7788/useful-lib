//! Адаптер `tracing`: спаны → зоны, поля → текст, события → сообщения.
#![cfg(feature = "tracing")]

use prof_core::tracing::ProfLayer;
use prof_core::{Capture, Level, Profiler, TimeRange};
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn repeated_fields_replace_the_previous_value() {
    let p = Profiler::manual();
    let subscriber = tracing_subscriber::registry().with(ProfLayer::new(p.clone()));
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!("updated", size = 1u64);
        for n in 2..10_000u64 {
            span.record("size", n);
        }
        // Обновления во время выключенной записи должны остаться актуальными.
        p.set_enabled(true);
        let _entered = span.enter();
        p.advance(1);
    });
    let mut capture = Capture::new();
    capture.ingest(&p.sync());
    let lane = capture.lanes().next().unwrap();
    assert_eq!(lane.arg(&lane.zones(0)[0]), Some("size=9999"));
}

#[test]
fn disabled_recursive_enter_does_not_close_an_active_outer_zone() {
    let p = Profiler::manual();
    p.set_enabled(true);
    let subscriber = tracing_subscriber::registry().with(ProfLayer::new(p.clone()));
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!("paused recursion");
        let outer = span.enter();
        p.advance(2);
        p.set_enabled(false);
        {
            let _inner = span.enter();
            p.advance(3);
        }
        p.set_enabled(true);
        p.advance(4);
        drop(outer);
    });
    let mut capture = Capture::new();
    capture.ingest(&p.sync());
    let lane = capture.lanes().next().unwrap();
    assert_eq!(lane.zones(0)[0].duration_or(capture.end_ns()), 9);
    assert_eq!(capture.integrity().unmatched_ends, 0);
}

#[test]
fn two_layers_have_independent_span_state_and_tokens() {
    let a = Profiler::manual();
    let b = Profiler::manual();
    a.set_enabled(true);
    b.set_enabled(true);
    let subscriber = tracing_subscriber::registry()
        .with(ProfLayer::new(a.clone()))
        .with(ProfLayer::new(b.clone()));
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!("two layers", value = 7);
        let _outer = span.enter();
        {
            let _inner = span.enter();
            a.advance(2);
            b.advance(3);
        }
        a.advance(4);
        b.advance(5);
    });
    for (p, expected) in [(&a, 6), (&b, 8)] {
        let mut capture = Capture::new();
        capture.ingest(&p.sync());
        let lane = capture.lanes().next().unwrap();
        assert_eq!(lane.zones(0)[0].duration_or(capture.end_ns()), expected);
        assert_eq!(lane.arg(&lane.zones(0)[0]), Some("value=7"));
        assert!(capture.integrity().is_complete());
    }
}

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
