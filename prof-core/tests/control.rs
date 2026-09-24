//! Управление объёмом записи (SPEC §4.6): состояние колсайтов (вкл /
//! выкл / выборка), правила по маске имени, фильтр коротких зон,
//! авто-приглушение, режим «по требованию» и служебные записи потока.
//!
//! Состояние колсайтов — общее для процесса (как интернер), поэтому каждый
//! тест берёт свои колсайты с уникальными именами.

use std::time::Duration;

use prof_core::control::{ControlRecord, StateReason};
use prof_core::format::BlockReader;
use prof_core::{
    AutoMute, CallsiteState, Capture, ChannelSink, ClockSource, Location, LocationSlot, Profiler,
    Snapshot, StatsOrder, callsite_state, set_callsite_state, set_callsite_state_by_name,
};

fn manual() -> Profiler {
    Profiler::builder()
        .clock(ClockSource::Manual)
        .enabled(true)
        .build()
}

fn at(name: &'static str) -> Location {
    Location::new(name, file!(), line!(), "control")
}

/// Служебные записи §4.6 слива.
fn control_records(snap: &Snapshot) -> Vec<(u32, ControlRecord)> {
    let mut out = Vec::new();
    for b in &snap.blocks {
        for r in BlockReader::new(&b.bytes).unwrap() {
            if let Some(c) = ControlRecord::from_record(&r.unwrap()) {
                out.push((b.stream_id, c));
            }
        }
    }
    out
}

fn zone_count(snap: &Snapshot, name: &str) -> u64 {
    let mut c = Capture::new();
    c.ingest(snap);
    let stats = c.history_stats(StatsOrder::CountDesc);
    stats
        .iter()
        .find(|s| c.location(s.location).is_some_and(|l| l.name == name))
        .map_or(0, |s| s.count)
}

#[test]
fn off_callsite_records_nothing_and_the_change_is_in_the_stream() {
    let p = manual();
    let slot = LocationSlot::new();
    let id = slot.get_or_intern(|| at("ctl.off"));

    set_callsite_state(id, CallsiteState::Off);
    assert_eq!(callsite_state(id), CallsiteState::Off);
    for _ in 0..10 {
        let z = p.zone(&slot, at("ctl.off"));
        assert!(!z.is_active(), "выключенный колсайт не открывает зону");
    }
    let snap = p.sync();
    assert_eq!(zone_count(&snap, "ctl.off"), 0);
    let recs = control_records(&snap);
    assert!(
        recs.iter().any(|(stream, r)| *stream == 0
            && matches!(r, ControlRecord::CallsiteState { callsite, state: CallsiteState::Off, reason: StateReason::Api, .. } if *callsite == id)),
        "смена состояния — в системном потоке: {recs:?}"
    );

    set_callsite_state(id, CallsiteState::On);
    drop(p.zone(&slot, at("ctl.off")));
    assert_eq!(zone_count(&p.sync(), "ctl.off"), 1);
}

#[test]
fn sampled_callsite_keeps_about_one_in_n_and_pairs_stay_whole() {
    let p = manual();
    let slot = LocationSlot::new();
    let id = slot.get_or_intern(|| at("ctl.sampled"));
    set_callsite_state(id, CallsiteState::Sampled(10));
    let outer = LocationSlot::new();
    for _ in 0..5000 {
        let _o = p.zone(&outer, at("ctl.sampled.outer"));
        let _z = p.zone(&slot, at("ctl.sampled"));
        p.advance(1);
    }
    let snap = p.sync();
    let n = zone_count(&snap, "ctl.sampled");
    assert!((300..=700).contains(&n), "≈500 из 5000, получено {n}");
    assert_eq!(zone_count(&snap, "ctl.sampled.outer"), 5000);
    let mut c = Capture::new();
    c.ingest(&snap);
    let integrity = c.integrity();
    assert_eq!(
        (integrity.orphan_zones, integrity.unmatched_ends),
        (0, 0),
        "пары не рвутся"
    );
}

#[test]
fn name_rules_apply_to_existing_and_future_callsites() {
    let p = manual();
    let old = LocationSlot::new();
    let old_id = old.get_or_intern(|| at("ctlrule.alloc.small"));
    let matched = set_callsite_state_by_name("ctlrule.alloc.*", CallsiteState::Off);
    assert_eq!(matched, 1);
    assert_eq!(callsite_state(old_id), CallsiteState::Off);
    // Колсайт, появившийся после правила, получает состояние при
    // интернировании — первая же зона не пишется.
    let fresh = LocationSlot::new();
    assert!(!p.zone(&fresh, at("ctlrule.alloc.big")).is_active());
    let other = LocationSlot::new();
    assert!(p.zone(&other, at("ctlrule.parse")).is_active());
    let snap = p.sync();
    assert_eq!(zone_count(&snap, "ctlrule.alloc.big"), 0);
    assert_eq!(zone_count(&snap, "ctlrule.parse"), 1);
    let rules = control_records(&snap)
        .into_iter()
        .filter(|(_, r)| {
            matches!(
                r,
                ControlRecord::CallsiteState {
                    reason: StateReason::Rule,
                    ..
                }
            )
        })
        .count();
    assert_eq!(rules, 2, "оба применения правила — в потоке");
    prof_core::clear_callsite_rules();
}

#[test]
fn min_zone_filter_drops_short_leaves_and_reports_them() {
    let p = Profiler::builder()
        .clock(ClockSource::Manual)
        .min_zone_ns(100)
        .enabled(true)
        .build();
    let (root, leaf, long) = (
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
    );
    {
        let _r = p.zone(&root, at("ctlmin.root"));
        for _ in 0..50 {
            let _l = p.zone(&leaf, at("ctlmin.leaf"));
            p.advance(10);
        }
        let _long = p.zone(&long, at("ctlmin.long"));
        p.advance(500);
    }
    let snap = p.sync();
    assert_eq!(
        zone_count(&snap, "ctlmin.leaf"),
        0,
        "короткие листья выброшены"
    );
    assert_eq!(zone_count(&snap, "ctlmin.long"), 1);
    assert_eq!(zone_count(&snap, "ctlmin.root"), 1, "у корня были дети");
    let recs = control_records(&snap);
    let leaf_id = leaf.get().unwrap();
    let filtered: Vec<_> = recs
        .iter()
        .filter_map(|(stream, r)| match r {
            ControlRecord::FilteredZones {
                callsite,
                count,
                total_ticks,
                max_ticks,
            } if *callsite == leaf_id => Some((*stream, *count, *total_ticks, *max_ticks)),
            _ => None,
        })
        .collect();
    assert_eq!(filtered.len(), 1);
    let (stream, count, total, max) = filtered[0];
    assert_ne!(stream, 0, "агрегат — в потоке своего потока ОС");
    assert_eq!((count, total, max), (50, 500, 10));
    assert_eq!(p.recorder_stats().filtered_zones, 50);
    assert!(
        recs.iter().any(|(_, r)| matches!(
            r,
            ControlRecord::RecordingConfig {
                min_zone_ns: 100,
                ..
            }
        )),
        "настройки фильтра — в потоке"
    );
    // Выключили фильтр — листья снова пишутся.
    p.set_min_zone_ns(0);
    let _ = p.sync();
    drop(p.zone(&leaf, at("ctlmin.leaf")));
    assert_eq!(zone_count(&p.sync(), "ctlmin.leaf"), 1);
}

#[test]
fn auto_mute_samples_a_noisy_cheap_callsite_and_says_so() {
    let p = Profiler::builder()
        .clock(ClockSource::Manual)
        .auto_mute(AutoMute {
            max_rate: 1_000,
            max_mean_ns: Some(50.0),
            target_rate: 100,
            off: false,
            window: Duration::from_millis(50),
        })
        .enabled(true)
        .build();
    let (noisy, slow) = (LocationSlot::new(), LocationSlot::new());
    let noisy_id = noisy.get_or_intern(|| at("ctlmute.noisy"));
    let _ = p.sync(); // окно переписи начинается
    for _ in 0..20_000 {
        drop(p.zone(&noisy, at("ctlmute.noisy")));
    }
    for _ in 0..20_000 {
        let _s = p.zone(&slow, at("ctlmute.slow"));
        p.advance(1_000);
    }
    let _ = p.sync(); // перепись собрана
    std::thread::sleep(Duration::from_millis(60));
    let snap = p.sync(); // окно закрыто — решение и запись
    let state = callsite_state(noisy_id);
    assert!(
        matches!(state, CallsiteState::Sampled(n) if n >= 2),
        "шумный колсайт приглушён: {state:?}"
    );
    assert_eq!(
        callsite_state(slow.get().unwrap()),
        CallsiteState::On,
        "дорогие зоны не трогаем"
    );
    let muted = p.muted_callsites();
    let m = muted
        .iter()
        .find(|m| m.callsite == noisy_id)
        .expect("в списке приглушённых");
    assert!(m.rate > 1_000.0 && m.mean_ns < 50.0);
    assert!(p.recorder_stats().muted_callsites >= 1);
    assert!(
        control_records(&snap).iter().any(|(_, r)| matches!(r,
            ControlRecord::CallsiteState { callsite, reason: StateReason::AutoMute, rate: Some(_), mean_ns: Some(_), .. }
            if *callsite == noisy_id)),
        "решение — в потоке, с частотой и средней"
    );
    // Явно заданное состояние закрепляет колсайт.
    set_callsite_state(noisy_id, CallsiteState::On);
    assert!(p.muted_callsites().iter().all(|m| m.callsite != noisy_id));
}

#[test]
fn on_demand_records_only_while_a_sink_is_attached() {
    let p = Profiler::builder()
        .clock(ClockSource::Manual)
        .on_demand(true)
        .enabled(true)
        .build();
    assert!(p.is_enabled_requested());
    assert!(!p.is_enabled(), "синков нет — не пишем");
    let slot = LocationSlot::new();
    assert!(!p.zone(&slot, at("ctldemand")).is_active());

    let (sink, rx) = ChannelSink::new();
    let id = p.add_sink(Box::new(sink));
    assert!(p.is_enabled(), "синк подключён — пишем");
    drop(p.zone(&slot, at("ctldemand")));
    p.drain_now();
    let mut got = Snapshot::new();
    while let Ok(s) = rx.try_recv() {
        got.append_copy(&s);
    }
    assert_eq!(zone_count(&got, "ctldemand"), 1);
    assert!(
        control_records(&got).iter().any(|(_, r)| matches!(
            r,
            ControlRecord::RecordingConfig {
                on_demand: true,
                ..
            }
        )),
        "режим — в преамбуле синка"
    );

    assert!(p.remove_sink(id));
    assert!(!p.is_enabled(), "синк ушёл — снова не пишем");
    p.set_on_demand(false);
    assert!(p.is_enabled());
}

#[test]
fn late_sink_prelude_carries_current_states() {
    let p = manual();
    let slot = LocationSlot::new();
    let id = slot.get_or_intern(|| at("ctlprelude"));
    set_callsite_state(id, CallsiteState::Sampled(3));
    let _ = p.sync();
    let (sink, rx) = ChannelSink::new();
    p.add_sink(Box::new(sink));
    p.drain_now();
    let prelude = rx.try_recv().expect("преамбула");
    assert!(
        control_records(&prelude).iter().any(|(_, r)| matches!(r,
            ControlRecord::CallsiteState { callsite, state: CallsiteState::Sampled(3), reason: StateReason::Snapshot, .. }
            if *callsite == id)),
        "поздний синк знает текущие состояния"
    );
    set_callsite_state(id, CallsiteState::On);
}
