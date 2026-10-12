//! Прореживание памяти (`strip_memory_records`) касается только учёта
//! памяти: блокировка, удерживаемая через прореженный блок, цела, целостность
//! зон и блокировок полная, неполна лишь память (`MemIntegrity::thinned_events`).

use prof_core::format::{AllocRecord, BlockWriter, LockOp, strip_memory_records};
use prof_core::{Capture, LocationId};

fn alloc(ptr: u64) -> AllocRecord {
    AllocRecord {
        ptr,
        size: 32,
        align: 8,
        weight: 32,
        ..AllocRecord::default()
    }
}

fn blocks() -> (Vec<u8>, Vec<u8>) {
    let lock = LocationId::from_raw(7);
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 1, 0, 0);
    w.mem_alloc(90, &alloc(0x10));
    w.lock(LockOp::Obtain { shared: false }, 100, lock, 1);
    let first = w.finish();
    w.begin(Vec::new(), 1, 1, 0);
    for k in 0..20u64 {
        w.mem_alloc(150 + k * 10, &alloc(0x1000 + k * 0x40));
        w.mem_free(155 + k * 10, 0x1000 + k * 0x40, 0, 0);
    }
    w.zone_begin(160, LocationId::from_raw(1));
    w.zone_end(170, false);
    w.lock(LockOp::Release, 400, lock, 1);
    (first, w.finish())
}

#[test]
fn thinned_block_keeps_locks_and_zones_intact() {
    let (first, second) = blocks();
    let mut thin = Vec::new();
    let removed = strip_memory_records(&second, &mut thin).expect("есть что убирать");
    assert_eq!(removed, 40);
    assert!(thin.len() < second.len());

    let mut c = Capture::new();
    c.ingest_block(&first);
    c.ingest_block(&thin);
    c.begin_batch();

    // Блокировка: захват 100 → отпускание 400, конец известен.
    let holds: Vec<_> = c.locks().iter().flat_map(|l| l.holds()).collect();
    assert_eq!(holds.len(), 1, "{holds:?}");
    assert_eq!((holds[0].start_ns, holds[0].end_ns), (100, 400));
    assert!(!holds[0].lost_end, "удержание не оборвано прореживанием");
    // Зоны и общая целостность — полные; потеря только в учёте памяти.
    assert_eq!(c.zone_count(), 1);
    assert!(c.integrity().is_complete(), "{:?}", c.integrity());
    assert_eq!(c.integrity().dropped_events, 0);
    let mem = c.mem().integrity();
    assert_eq!(mem.thinned_events, 40);
    assert_eq!((mem.dropped_events, mem.lost_blocks), (0, 0));
    assert!(!mem.is_complete());
}
