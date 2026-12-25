//! Сохранение неполноты не должно превращать источник в полный файл.
use prof_core::format::{BlockMeta, BlockWriter};
use prof_core::{Capture, Location, LocationId, Snapshot, WireBlock};

fn incomplete_capture() -> Capture {
    let mut snapshot = Snapshot::new();
    snapshot.locations =
        std::sync::Arc::from([Location::new("saved loss", file!(), line!(), "test")]);
    snapshot.malformed_blocks = 3;
    snapshot.transport_dropped_blocks = 4;
    let mut writer = BlockWriter::new();
    writer.begin(Vec::new(), 7, 0, 5);
    writer.zone_end(10, false); // unmatched
    writer.zone_begin(11, LocationId::from_raw(1));
    writer.zone_end(20, true); // orphan
    let first = writer.finish();
    writer.begin(Vec::new(), 7, 3, 0); // seq gap
    writer.zone_begin(21, LocationId::from_raw(1));
    writer.zone_end(30, false);
    let second = writer.finish();
    snapshot.blocks = [first, second]
        .into_iter()
        .map(|bytes| WireBlock {
            stream_id: 7,
            bytes,
            meta: BlockMeta::default(),
        })
        .collect();
    let mut capture = Capture::new();
    capture.ingest(&snapshot);
    capture
}

#[test]
fn all_integrity_counters_survive_repeated_save_load_without_double_counting() {
    let mut capture = incomplete_capture();
    let expected = capture.integrity();
    assert_eq!(expected.dropped_events, 5);
    assert_eq!(expected.orphan_zones, 1);
    assert_eq!(expected.unmatched_ends, 1);
    assert_eq!(expected.lost_blocks, 2);
    assert_eq!(expected.malformed_records, 3);
    assert_eq!(expected.transport_dropped_blocks, 4);
    for _ in 0..3 {
        let mut file = Vec::new();
        prof_core::export::save_capture(&capture, &mut file).unwrap();
        capture = prof_core::export::load_capture_with(
            &file,
            prof_core::export::LoadLimits::UNLIMITED,
            |_| true,
        )
        .unwrap();
        assert_eq!(capture.integrity(), expected);
        assert!(!capture.integrity().is_complete());
        assert_eq!(capture.zone_count(), 2);
    }
}

#[test]
fn loaded_integrity_keeps_new_losses_and_clear_resets_it() {
    let mut file = Vec::new();
    prof_core::export::save_capture(&incomplete_capture(), &mut file).unwrap();
    let mut capture = prof_core::export::load_capture(&file).unwrap();
    let mut next = Snapshot::new();
    next.malformed_blocks = 2;
    next.transport_dropped_blocks = 3;
    capture.ingest(&next);
    assert_eq!(capture.integrity().malformed_records, 5);
    assert_eq!(capture.integrity().transport_dropped_blocks, 7);
    capture.clear();
    assert_eq!(capture.integrity(), Default::default());
}

#[test]
fn integrity_record_is_untimed_and_unknown_service_does_not_shift_dt() {
    use prof_core::format::{BlockReader, Record, SavedIntegrity, kind};
    let totals = SavedIntegrity {
        malformed_records: u64::MAX,
        ..Default::default()
    };
    let mut writer = BlockWriter::new();
    writer.begin(Vec::new(), 7, 0, 0);
    writer.zone_begin(100, LocationId::from_raw(1));
    writer.capture_integrity(totals);
    // Неизвестная служебная запись использует то же правило старого
    // читателя: пропуск payload по len без сдвига временной цепочки.
    writer.raw(0x6B, &[0x80, 0x80, 0x80]);
    writer.zone_end(200, false);
    let bytes = writer.finish();
    let records: Vec<_> = BlockReader::new(&bytes)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(matches!(records[1], Record::CaptureIntegrity { totals: t } if t == totals));
    assert!(matches!(records[2], Record::Unknown { kind: 0x6B, .. }));
    assert!(matches!(records[3], Record::ZoneEnd { tick: 200, .. }));
    assert!(!kind::is_timed_core(kind::CAPTURE_INTEGRITY));
    assert!(!kind::is_extension(kind::CAPTURE_INTEGRITY));
}

#[test]
fn truncated_integrity_payload_reports_malformed_instead_of_complete() {
    let mut writer = BlockWriter::new();
    writer.begin(Vec::new(), 0, 0, 0);
    writer.raw(prof_core::format::kind::CAPTURE_INTEGRITY, &[1, 2]);
    let mut snapshot = Snapshot::new();
    snapshot.blocks.push(WireBlock {
        stream_id: 0,
        bytes: writer.finish(),
        meta: BlockMeta::default(),
    });
    let mut capture = Capture::new();
    capture.ingest(&snapshot);
    assert_eq!(capture.integrity().malformed_records, 1);
    assert!(!capture.integrity().is_complete());
}

/// Места потерь блокировок (`0x6C`): без времени, оборванный промежуток —
/// повреждение, пустая запись — «потери были, мест в истории нет».
#[test]
fn lock_losses_record_is_untimed_and_checked() {
    use prof_core::format::{BlockReader, Record, kind};
    let spans = [(5, 7), (u64::MAX - 1, u64::MAX)];
    let mut writer = BlockWriter::new();
    writer.begin(Vec::new(), 7, 0, 0);
    writer.zone_begin(100, LocationId::from_raw(1));
    writer.lock_losses(300, spans);
    writer.lock_losses(0, []);
    writer.zone_end(200, false);
    let bytes = writer.finish();
    let records: Vec<_> = BlockReader::new(&bytes)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let read = |r: &Record<'_>| match r {
        Record::LockLosses { stream_id, spans } => (*stream_id, spans.iter().collect::<Vec<_>>()),
        other => panic!("{other:?}"),
    };
    assert_eq!(read(&records[1]), (300, spans.to_vec()));
    assert_eq!(read(&records[2]), (0, Vec::new()));
    assert!(matches!(records[3], Record::ZoneEnd { tick: 200, .. }));
    assert!(!kind::is_timed_core(kind::LOCK_LOSSES));
    assert!(!kind::is_extension(kind::LOCK_LOSSES));

    writer.begin(Vec::new(), 7, 1, 0);
    writer.raw(kind::LOCK_LOSSES, &[1, 2, 3]);
    let bytes = writer.finish();
    assert!(BlockReader::new(&bytes).unwrap().next().unwrap().is_err());
}

#[test]
fn untrusted_maximum_totals_saturate_when_more_losses_follow() {
    use prof_core::format::SavedIntegrity;
    let mut writer = BlockWriter::new();
    writer.begin(Vec::new(), 7, 0, 0);
    writer.capture_integrity(SavedIntegrity {
        dropped_events: u64::MAX,
        orphan_zones: u64::MAX,
        unmatched_ends: u64::MAX,
        malformed_records: u64::MAX,
        lost_blocks: u64::MAX,
        transport_dropped_blocks: u64::MAX,
        text_storage_losses: u64::MAX,
    });
    writer.zone_end(10, false);
    writer.zone_begin(11, LocationId::from_raw(1));
    writer.zone_end(20, true);
    let first = writer.finish();
    writer.begin(Vec::new(), 7, 3, 1);
    writer.zone_end(30, false);
    let second = writer.finish();
    let mut snapshot = Snapshot::new();
    snapshot.blocks = [first, second, Vec::new()]
        .into_iter()
        .map(|bytes| WireBlock {
            stream_id: 7,
            bytes,
            meta: BlockMeta::default(),
        })
        .collect();
    let mut capture = Capture::new();
    capture.ingest(&snapshot);
    let integrity = capture.integrity();
    assert_eq!(integrity.malformed_records, u64::MAX);
    assert_eq!(integrity.orphan_zones, u64::MAX);
    assert_eq!(integrity.unmatched_ends, u64::MAX);
    assert_eq!(integrity.lost_blocks, u64::MAX);
    assert_eq!(integrity.dropped_events, u64::MAX);
    assert_eq!(integrity.text_storage_losses, u64::MAX);
    assert!(!integrity.is_complete());
}

/// Смещения футера записи в память — от начала файла, как у любой другой.
#[test]
fn in_memory_recording_has_a_readable_footer() {
    use prof_core::export::{RecorderOptions, StreamRecorder};
    let info = prof_core::format::StreamInfo::default();
    let mut rec = StreamRecorder::in_memory(&info, RecorderOptions::default());
    let mut w = prof_core::format::BlockWriter::new();
    w.begin(Vec::new(), 1, 0, 10);
    w.gap(1, 10, 20, 1, 0);
    let mut s = prof_core::Snapshot::new();
    s.blocks = vec![prof_core::WireBlock {
        stream_id: 1,
        bytes: w.finish(),
        ..prof_core::WireBlock::default()
    }];
    rec.push(&s);
    let file = rec.finish().unwrap();
    let footer = prof_core::format::read_footer(&file).unwrap();
    assert!(footer.index_offset + footer.index_len < file.len());
}
