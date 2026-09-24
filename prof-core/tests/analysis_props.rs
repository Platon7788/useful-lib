//! Свойства анализа (proptest): Σself = покрытие корнями, перцентили
//! гистограммы в пределах 4.5 % от точных и монотонны, сравнение
//! антисимметрично, таблица «на кадр» сохраняет суммы.

use proptest::prelude::*;

use prof_core::analysis::synth::{SynthConfig, synth_capture};
use prof_core::analysis::{
    CompareOptions, FrameTable, Verdict, compare, quantile_exact, quantiles_exact, thread_usage,
};
use prof_core::format::{BlockWriter, StreamInfo, put_block_frame};
use prof_core::{Capture, Histogram, Location, LocationId, StatsOrder, TimeRange};

#[derive(Clone, Debug)]
enum Op {
    Begin(u32),
    End,
    Advance(u64),
    Frame,
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(
        prop_oneof![
            4 => (1u32..5).prop_map(Op::Begin),
            4 => Just(Op::End),
            3 => (0u64..500).prop_map(Op::Advance),
            1 => Just(Op::Frame),
        ],
        0..300,
    )
}

/// Захват из операций одного потока (поток 1), кадры — колсайт 5.
fn build(ops: &[Op]) -> Capture {
    let mut out = Vec::new();
    StreamInfo::default().encode(&mut out);
    let mut sys = BlockWriter::new();
    sys.begin(Vec::new(), 0, 0, 0);
    for (i, name) in ["a", "b", "c", "d", "frame"].iter().enumerate() {
        sys.def_callsite(
            LocationId::from_raw(i as u32 + 1),
            &Location::new(name, "p.rs", i as u32, "p"),
        );
    }
    sys.def_thread(1, 1, "t");
    put_block_frame(&mut out, &sys.finish());
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 1, 0, 0);
    let (mut t, mut open) = (1u64, 0usize);
    for op in ops {
        match op {
            Op::Begin(i) => {
                w.zone_begin(t, LocationId::from_raw(*i));
                open += 1;
            }
            Op::End if open > 0 => {
                w.zone_end(t, false);
                open -= 1;
            }
            Op::End => {}
            Op::Advance(d) => t += d,
            Op::Frame => w.frame_mark(t, LocationId::from_raw(5)),
        }
    }
    while open > 0 {
        w.zone_end(t, false);
        open -= 1;
    }
    put_block_frame(&mut out, &w.finish());
    let mut c = Capture::new();
    c.ingest_stream(&out).unwrap();
    c
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Сумма собственного времени всех колсайтов = покрытие потока
    /// корневыми зонами (= busy из `thread_usage`), а статистика окна всей
    /// истории совпадает с инкрементальной.
    #[test]
    fn self_time_sums_to_root_coverage(ops in ops()) {
        let c = build(&ops);
        let stats = c.history_stats(StatsOrder::Location);
        let self_sum: u64 = stats.iter().map(|s| s.self_ns).sum();
        let roots: u64 = c
            .lanes()
            .flat_map(|l| l.zones(0).iter())
            .map(|z| z.end_ns - z.start_ns)
            .sum();
        prop_assert_eq!(self_sum, roots);
        let busy: u64 = thread_usage(&c, TimeRange::all()).iter().map(|u| u.busy_ns).sum();
        prop_assert_eq!(busy, roots);
        let window = c.stats(TimeRange::all());
        for s in &stats {
            let w = window.iter().find(|x| x.location == s.location).unwrap();
            prop_assert_eq!(w.count, s.count);
            prop_assert_eq!(w.self_ns, s.self_ns);
            prop_assert_eq!(w.stddev_ns, s.stddev_ns);
        }
    }

    /// Таблица «колсайт × кадр» не теряет и не удваивает время: сумма
    /// инклюзивного времени по кадрам = пересечение зон с кадрами.
    #[test]
    fn frame_table_preserves_time(ops in ops()) {
        let c = build(&ops);
        let Some(set) = c.main_frames() else { return Ok(()) };
        let table = FrameTable::build(&c, set);
        let span = match (set.frame(0), set.len().checked_sub(1).and_then(|i| set.frame(i))) {
            (Some(a), Some(b)) => TimeRange::new(a.start_ns, b.end_ns),
            _ => return Ok(()),
        };
        for loc in table.callsites() {
            let got: u64 = table.cells(loc).iter().map(|x| x.total_ns).sum();
            let mut want = 0u64;
            for lane in c.lanes() {
                for d in 0..lane.depth_count() {
                    for z in lane.zones(d) {
                        if z.location == loc && !z.is_recursive() {
                            let a = z.start_ns.max(span.start_ns);
                            let b = z.end_ns.min(span.end_ns);
                            want += b.saturating_sub(a);
                        }
                    }
                }
            }
            prop_assert_eq!(got, want);
            let own: u64 = table.cells(loc).iter().map(|x| x.self_ns).sum();
            prop_assert!(own <= c.history_stats_for(loc).unwrap().self_ns);
        }
    }

    /// Перцентили лог-гистограммы — в пределах 4.5 % от точных (SPEC §5.2)
    /// и монотонны по `q`; точные — тоже монотонны.
    #[test]
    fn histogram_percentiles_within_spec(
        values in prop::collection::vec(1u64..10_000_000_000, 1..2_000),
        qs in prop::collection::vec(0.0f64..=1.0, 1..8),
    ) {
        let mut h = Histogram::new();
        for &v in &values {
            h.add(v);
        }
        let mut sorted = values.clone();
        let mut qs = qs;
        qs.sort_by(f64::total_cmp);
        let approx = h.quantiles(&qs);
        let exact = quantiles_exact(&mut sorted, &qs);
        for ((&q, &a), &e) in qs.iter().zip(&approx).zip(&exact) {
            let err = (a as f64 - e as f64).abs() / e as f64;
            prop_assert!(err <= 0.045, "q={} approx={} exact={} err={}", q, a, e, err);
            let mut v = values.clone();
            prop_assert_eq!(quantile_exact(&mut v, q), e);
        }
        prop_assert!(approx.windows(2).all(|w| w[0] <= w[1]));
        prop_assert!(exact.windows(2).all(|w| w[0] <= w[1]));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(12))]

    /// `compare(a, b)` и `compare(b, a)`: Δ с противоположным знаком, те
    /// же значимые строки, регрессия ↔ улучшение.
    #[test]
    fn compare_is_antisymmetric(
        seed_a in 0u64..1000,
        seed_b in 0u64..1000,
        factor in 0.5f64..2.0,
        which in 0usize..4,
        frames in 20u32..80,
    ) {
        let name = ["draw", "ai", "cull", "decode"][which];
        let cfg = |seed, slow: Vec<(String, f64)>| SynthConfig {
            seed,
            frames,
            tiny_per_frame: 5,
            slow,
            ..SynthConfig::default()
        };
        let a = synth_capture(&cfg(seed_a, Vec::new()));
        let b = synth_capture(&cfg(seed_b, vec![(name.to_owned(), factor)]));
        let o = CompareOptions::default();
        let ab = compare(&a, &b, &o);
        let ba = compare(&b, &a, &o);
        prop_assert_eq!(ab.rows.len(), ba.rows.len());
        for r in &ab.rows {
            let s = ba.rows.iter().find(|x| x.key == r.key).unwrap();
            prop_assert!((r.delta + s.delta).abs() <= 1e-6 * r.delta.abs().max(1.0));
            prop_assert_eq!(r.significant, s.significant);
            let flip = match r.verdict {
                Verdict::Regression => Verdict::Improvement,
                Verdict::Improvement => Verdict::Regression,
                Verdict::Added => Verdict::Removed,
                Verdict::Removed => Verdict::Added,
                Verdict::Unchanged => Verdict::Unchanged,
            };
            prop_assert_eq!(s.verdict, flip);
        }
    }
}
