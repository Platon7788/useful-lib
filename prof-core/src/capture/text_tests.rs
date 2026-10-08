//! Отказы хранения и native roundtrip не смешивают отсутствующий/пустой текст.
use super::*;
use crate::format::{BlockWriter, Level, TextStatus};
fn incomplete_text_capture() -> Capture {
    let mut cap = Capture::new();
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.def_callsite(
        LocationId::from_raw(1),
        &Location::new("zone", "file", 1, "fn"),
    );
    w.def_callsite(
        LocationId::from_raw(2),
        &Location::new("message", "file", 2, "fn"),
    );
    w.def_thread(1, 1, "worker");
    cap.ingest_block(&w.finish());
    let index = cap.lane_of[&1];
    let l = cap.lanes[index].get_mut();
    l.text = lane::TextArena::with_max_pages(1);
    l.message_text = lane::TextArena::with_max_pages(0);
    w.begin(Vec::new(), 1, 0, 0);
    w.zone_begin_text(1, LocationId::from_raw(1), &"p".repeat(4096));
    w.zone_text("lost suffix");
    w.zone_end(2, false);
    w.message_stacked(
        3,
        Level::Warn,
        Some(0x123456),
        LocationId::from_raw(2),
        "lost message",
        9,
    );
    w.message(4, Level::Info, None, LocationId::from_raw(2), "");
    w.zone_begin_stacked(5, LocationId::from_raw(1), None, None, None, 9);
    w.zone_end(6, false);
    w.zone_begin_text(7, LocationId::from_raw(1), "");
    w.zone_end(8, false);
    w.zone_begin_text(9, LocationId::from_raw(1), "lost argument");
    w.zone_end(10, false);
    cap.ingest_block(&w.finish());
    cap
}
fn assert_text_states(cap: &Capture) {
    let lane = cap.lane(1).unwrap();
    let zones = lane.zones(0);
    let messages = lane.messages();
    assert_eq!(lane.arg_status(&zones[0]), Some(TextStatus::Incomplete));
    assert_eq!(lane.arg(&zones[0]), Some("p".repeat(4096).as_str()));
    assert_eq!(lane.arg_status(&zones[1]), None);
    assert_eq!(lane.arg(&zones[1]), None);
    assert_eq!(lane.arg_status(&zones[2]), Some(TextStatus::Available));
    assert_eq!(lane.arg(&zones[2]), Some(""));
    assert_eq!(lane.arg_status(&zones[3]), Some(TextStatus::Unavailable));
    assert_eq!(lane.arg(&zones[3]), None);
    assert_eq!(
        lane.message_text_status(&messages[0]),
        TextStatus::Unavailable
    );
    assert_eq!(messages[0].time_ns, 3);
    assert_eq!(messages[0].callstack.raw(), 9);
    assert_eq!(messages[0].color, Some(0x123456));
    assert_eq!(
        lane.message_text_status(&messages[1]),
        TextStatus::Available
    );
    assert_eq!(lane.message_text(&messages[1]), "");
    assert_eq!(cap.integrity().text_storage_losses, 3);
    assert!(!cap.integrity().is_complete());
}
#[test]
fn native_text_status_roundtrip_preserves_events_prior_argument_and_loss_totals() {
    let mut cap = incomplete_text_capture();
    for _ in 0..3 {
        assert_text_states(&cap);
        let mut bytes = Vec::new();
        crate::export::save_capture(&cap, &mut bytes).unwrap();
        cap = crate::export::load_capture(&bytes).unwrap();
    }
    assert_text_states(&cap);
}
#[test]
fn message_projection_keeps_missing_status_and_releases_entire_source_lane() {
    let mut cap = incomplete_text_capture();
    let full = cap.snapshot();
    let weak = match &full.lanes[0] {
        cow::CowCell::Shared(arc) => Arc::downgrade(arc),
        _ => panic!("снимок общий"),
    };
    let snap = full.message_snapshot_while(|| true).unwrap();
    drop(full);
    drop(cap);
    assert!(weak.upgrade().is_none());
    let lane = snap.lane(1).unwrap();
    let messages = lane.messages();
    assert_eq!(
        lane.message_text_status(&messages[0]),
        TextStatus::Unavailable
    );
    assert_eq!(
        lane.message_text_status(&messages[1]),
        TextStatus::Available
    );
}
#[test]
fn actual_thread_renames_change_projection_revision_only_once() {
    let mut cap = incomplete_text_capture();
    let old = cap.lane(1).unwrap().messages_revision();
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 0, 1, 0);
    w.def_thread(1, 1, "renamed");
    cap.ingest_block(&w.finish());
    let renamed = cap.lane(1).unwrap().messages_revision();
    assert_ne!(old, renamed);
    w.begin(Vec::new(), 0, 2, 0);
    w.def_thread(1, 1, "renamed");
    cap.ingest_block(&w.finish());
    assert_eq!(renamed, cap.lane(1).unwrap().messages_revision());
    let snap = cap.message_snapshot_while(|| true).unwrap();
    assert_eq!(snap.lane(1).unwrap().name(), "renamed");
    w.begin(Vec::new(), 0, 3, 0);
    w.thread_rename(1, "renamed again");
    cap.ingest_block(&w.finish());
    assert_ne!(renamed, cap.lane(1).unwrap().messages_revision());
}

#[test]
fn imported_max_text_loss_counter_saturates_on_new_missing_event() {
    let mut c = Capture::new();
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 1, 0, 0);
    w.capture_integrity(crate::format::SavedIntegrity {
        text_storage_losses: u64::MAX,
        ..Default::default()
    });
    w.message_stacked_status(
        1,
        Level::Info,
        None,
        LocationId::NONE,
        "",
        0,
        TextStatus::Unavailable,
    )
    .unwrap();
    c.ingest_block(&w.finish());
    assert_eq!(c.integrity().text_storage_losses, u64::MAX);
    assert_eq!(c.lane(1).unwrap().messages().len(), 1);
}
