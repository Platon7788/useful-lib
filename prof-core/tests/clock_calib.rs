//! Отложенная калибровка TSC (SPEC §4.5): создание профайлера не ждёт её, а
//! времена зон, записанных ещё до её конца, после калибровки согласованы с
//! `Instant`. Отдельный бинарь: калибровка одна на процесс, и первый
//! профайлер процесса должен быть здесь.

use std::time::{Duration, Instant};

use prof_core::{
    CALIBRATION_WINDOW, Capture, ClockKind, Location, LocationSlot, Profiler, clock_calibrated,
};

fn callsite(name: &'static str) -> Location {
    Location::new(name, file!(), line!(), "clock_calib")
}

/// Длительность единственной зоны колсайта `name`, нс.
fn zone_ns(c: &Capture, name: &str) -> u64 {
    let lane = c.lanes().next().expect("поток записан");
    let zone = (0..lane.depth_count())
        .flat_map(|d| lane.zones(d).iter())
        .find(|z| c.location(z.location).is_some_and(|l| l.name == name))
        .unwrap_or_else(|| panic!("нет зоны {name}"));
    zone.end_ns - zone.start_ns
}

#[test]
fn build_does_not_wait_and_zone_times_agree_with_instant() {
    // Первый профайлер процесса: прежде `quanta` калибровался здесь до
    // 200 мс.
    let t = Instant::now();
    let p = Profiler::builder().enabled(true).build();
    let build = t.elapsed();
    // Доказательство «не ждало» — флаг калибровки ниже (при TSC). Порог по
    // настенному времени — окно калибровки: ожидание заняло бы не меньше
    // него, а жёсткий порог (было 5 мс) падал на загруженной машине.
    assert!(build < CALIBRATION_WINDOW, "создание ждало: {build:?}");
    if p.clock_kind() == ClockKind::Tsc {
        assert!(
            !p.is_clock_calibrated() && !clock_calibrated(),
            "калибровка отложена ({CALIBRATION_WINDOW:?})"
        );
    }

    // Зона целиком до конца калибровки и зона после: обе — против
    // `Instant`, снятого вокруг них.
    static WARM: LocationSlot = LocationSlot::new();
    static EARLY: LocationSlot = LocationSlot::new();
    static LATE: LocationSlot = LocationSlot::new();
    // Кольцо потока заводится первой записью — не внутри замера.
    drop(p.zone(&WARM, callsite("warm")));
    let measure = |slot: &'static LocationSlot, name: &'static str, sleep: Duration| {
        let before = Instant::now();
        let zone = p.zone(slot, callsite(name));
        std::thread::sleep(sleep);
        drop(zone);
        before.elapsed()
    };
    let early = measure(&EARLY, "early", Duration::from_millis(20));
    let info = p.stream_info().clone();
    assert!(p.is_clock_calibrated() && clock_calibrated());
    let late = measure(&LATE, "late", Duration::from_millis(100));

    let mut c = Capture::new();
    c.ingest(&p.sync());
    match info.clock {
        ClockKind::Tsc => assert!(info.ns_per_tick > 0.0 && info.ns_per_tick < 10.0),
        ClockKind::Instant => assert_eq!(info.ns_per_tick, 1.0),
        ClockKind::Manual => unreachable!(),
    }
    for (name, instant) in [("early", early), ("late", late)] {
        let zone = zone_ns(&c, name) as f64;
        let instant = instant.as_nanos() as f64;
        eprintln!(
            "{name}: зона {zone} нс, Instant {instant} нс, создание {build:?}, часы {:?}",
            info.clock
        );
        // Зона — внутри замера `Instant`: короче его на накладные расходы
        // (микросекунды), длиннее — только на ошибку калибровки (≈ 1 ppm;
        // допуск 0,05 %).
        assert!(
            zone <= instant * 1.0005 && zone >= instant - 500_000.0,
            "{name}: зона {zone} нс против Instant {instant} нс"
        );
    }
}
