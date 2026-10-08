//! Ключ сообщений меняется независимо от длины и первых/последних времён.

use prof_core::{Capture, Level, Location, Profiler};

#[test]
fn message_revision_tracks_append_retention_snapshot_and_clear() {
    let p = Profiler::manual();
    p.set_enabled(true);
    let id = prof_core::intern(Location::new(
        "messages revision",
        file!(),
        line!(),
        "messages",
    ));
    p.message(id, Level::Info, "first");
    p.advance(10);
    p.message(id, Level::Info, "second");
    let mut capture = Capture::new();
    capture.ingest(&p.sync());
    let first = capture.lanes().next().unwrap().messages_revision();
    let snapshot = capture.snapshot();
    assert_eq!(snapshot.lanes().next().unwrap().messages_revision(), first);
    capture.retain_since(5);
    let retained = capture.lanes().next().unwrap().messages_revision();
    assert_eq!(retained.0, first.0);
    assert!(retained.1 > first.1);
    p.message(id, Level::Info, "replacement at same timestamp");
    capture.ingest(&p.sync());
    let replaced = capture.lanes().next().unwrap().messages_revision();
    assert!(replaced.1 > retained.1);
    assert_eq!(snapshot.lanes().next().unwrap().messages_revision(), first);
    capture.clear();
    p.message(id, Level::Info, "new lane at same timestamp");
    capture.ingest(&p.sync());
    assert_ne!(
        capture.lanes().next().unwrap().messages_revision().0,
        first.0
    );
}
