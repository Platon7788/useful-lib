//! Свойства на случайных деревьях зон (proptest).

use proptest::prelude::*;

use prof_core::{Capture, Location, LocationSlot, Profiler, TimeRange, export};

#[derive(Clone, Debug)]
enum Op {
    Begin(usize),
    End,
    Advance(u64),
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(
        prop_oneof![
            3 => (0usize..4).prop_map(Op::Begin),
            3 => Just(Op::End),
            2 => (0u64..40).prop_map(Op::Advance),
        ],
        0..200,
    )
}

static SLOTS: [LocationSlot; 4] = [
    LocationSlot::new(),
    LocationSlot::new(),
    LocationSlot::new(),
    LocationSlot::new(),
];
const NAMES: [&str; 4] = ["a", "b", "c", "d"];

/// Прогнать операции; вернуть захват и интервалы корневых зон.
fn run(ops: &[Op]) -> (Capture, Vec<(u64, u64)>) {
    let p = Profiler::manual();
    p.set_enabled(true);
    let mut guards = Vec::new();
    let mut roots = Vec::new();
    let mut root_start = 0;
    for op in ops {
        match op {
            Op::Begin(i) => {
                if guards.is_empty() {
                    root_start = p.now_ns();
                }
                guards.push(p.zone(
                    &SLOTS[*i],
                    Location::new(NAMES[*i], file!(), line!(), "prop"),
                ));
            }
            Op::End => {
                if let Some(g) = guards.pop() {
                    drop(g);
                    if guards.is_empty() {
                        roots.push((root_start, p.now_ns()));
                    }
                }
            }
            Op::Advance(d) => {
                p.advance(*d);
            }
        }
    }
    while let Some(g) = guards.pop() {
        drop(g);
        if guards.is_empty() {
            roots.push((root_start, p.now_ns()));
        }
    }
    let mut c = Capture::new();
    c.ingest(&p.sync());
    (c, roots)
}

fn clip(a: u64, b: u64, r: TimeRange) -> u64 {
    b.min(r.end_ns).saturating_sub(a.max(r.start_ns))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn self_never_exceeds_total_and_sums_to_root_coverage(ops in ops(), w0 in 0u64..2000, wl in 1u64..4000) {
        let (c, roots) = run(&ops);
        for range in [TimeRange::all(), TimeRange::new(w0, w0 + wl)] {
            let stats = c.stats(range);
            for s in &stats {
                prop_assert!(s.self_ns <= s.total_ns, "{s:?}");
                prop_assert!(s.min_ns <= s.p50_ns && s.p50_ns <= s.max_ns);
            }
            let self_sum: u64 = stats.iter().map(|s| s.self_ns).sum();
            let covered: u64 = roots.iter().map(|&(a, b)| clip(a, b, range)).sum();
            prop_assert_eq!(self_sum, covered);
        }
        prop_assert_eq!(c.integrity().orphan_zones, 0);
        prop_assert_eq!(c.integrity().unmatched_ends, 0);
    }

    #[test]
    fn retain_keeps_everything_after_the_cut(ops in ops(), cut in 0u64..3000) {
        let (mut c, _) = run(&ops);
        let after = TimeRange::new(cut, u64::MAX);
        let before = c.stats(after);
        let total_before = c.zone_count();
        c.retain_since(cut);
        prop_assert_eq!(c.stats(after), before);
        prop_assert!(c.zone_count() <= total_before);
        let hist: u64 = c.history_stats(Default::default()).iter().map(|s| s.count).sum();
        prop_assert_eq!(hist, c.zone_count() as u64);
    }

    #[test]
    fn save_load_is_identity_for_stats(ops in ops()) {
        let (c, _) = run(&ops);
        let mut file = Vec::new();
        export::save_capture(&c, &mut file).unwrap();
        let back = export::load_capture(&file).unwrap();
        prop_assert_eq!(back.zone_count(), c.zone_count());
        prop_assert_eq!(back.stats(TimeRange::all()), c.stats(TimeRange::all()));
    }

    #[test]
    fn decoder_never_panics_on_garbage(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
        let mut c = Capture::new();
        let _ = c.ingest_stream(&bytes);
        c.ingest_block(&bytes);
        let _ = export::load_capture(&bytes);
    }
}

// ── Формат: кодек и устойчивость декодера ───────────────────────────────

use prof_core::format::{BlockReader, BlockWriter, Level, Record, ZoneValue};

#[derive(Clone, Debug)]
enum Rec {
    Begin(u32, Option<String>, Option<i64>, Option<u32>),
    End(bool),
    Text(String),
    Plot(u32, f64, bool),
    Message(u8, Option<u32>, String),
    Frame(u32, u8),
    Unknown(u8, Vec<u8>),
}

fn recs() -> impl Strategy<Value = Vec<(i32, Rec)>> {
    let rec = prop_oneof![
        (
            1u32..1000,
            prop::option::of("[a-zа-я0-9 ]{0,12}"),
            prop::option::of(any::<i64>()),
            prop::option::of(0u32..0x0100_0000)
        )
            .prop_map(|(c, t, v, col)| Rec::Begin(c, t, v, col)),
        any::<bool>().prop_map(Rec::End),
        "[a-z]{0,8}".prop_map(Rec::Text),
        (1u32..100, -1e9f64..1e9, any::<bool>()).prop_map(|(i, v, c)| Rec::Plot(i, v, c)),
        (0u8..5, prop::option::of(0u32..0x0100_0000), "[a-z ]{0,20}")
            .prop_map(|(l, c, t)| Rec::Message(l, c, t)),
        (1u32..50, 0u8..3).prop_map(|(s, k)| Rec::Frame(s, k)),
        (0xE0u8..=0xFE, prop::collection::vec(any::<u8>(), 0..16))
            .prop_map(|(k, p)| Rec::Unknown(k, p)),
    ];
    prop::collection::vec((-1000i32..1000, rec), 0..60)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// encode → decode = тождество (тики — сквозные, со знаковыми дельтами).
    #[test]
    fn block_codec_round_trips(list in recs(), base in any::<u32>()) {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 7, 3, 0);
        let mut tick = u64::from(base);
        let mut ticks = Vec::new();
        for (dt, r) in &list {
            tick = tick.wrapping_add_signed(i64::from(*dt));
            ticks.push(tick);
            let id = prof_core::LocationId::from_raw;
            match r {
                Rec::Begin(c, t, v, col) => {
                    w.zone_begin_ex(tick, id(*c), t.as_deref(), v.map(ZoneValue::I64), *col);
                }
                Rec::End(u) => w.zone_end(tick, *u),
                Rec::Text(t) => w.zone_text(t),
                Rec::Plot(i, v, c) => w.plot(tick, id(*i), *v, *c),
                Rec::Message(l, c, t) => w.message(tick, Level::from_u8(*l), *c, id(1), t),
                Rec::Frame(s, 0) => w.frame_mark(tick, id(*s)),
                Rec::Frame(s, 1) => w.frame_start(tick, id(*s)),
                Rec::Frame(s, _) => w.frame_end(tick, id(*s)),
                Rec::Unknown(k, p) => w.raw(*k, p),
            }
        }
        let block = w.finish();
        let decoded: Vec<Record<'_>> = BlockReader::new(&block).unwrap().collect::<Result<_, _>>().unwrap();
        prop_assert_eq!(decoded.len(), list.len());
        for (((_, r), d), &t) in list.iter().zip(&decoded).zip(&ticks) {
            match (r, d) {
                (Rec::Begin(c, txt, v, col), Record::ZoneBegin { tick, callsite, text, value, color, .. }) => {
                    prop_assert_eq!(*tick, t);
                    prop_assert_eq!(callsite.raw(), *c);
                    prop_assert_eq!(text.map(str::to_owned), txt.clone());
                    prop_assert_eq!(*value, v.map(ZoneValue::I64));
                    prop_assert_eq!(*color, *col);
                }
                (Rec::End(u), Record::ZoneEnd { tick, unterminated }) => {
                    prop_assert_eq!((*tick, *unterminated), (t, *u));
                }
                (Rec::Text(a), Record::ZoneText { text }) => prop_assert_eq!(a.as_str(), *text),
                (Rec::Plot(i, v, c), Record::Plot { tick, plot, value, counter }) => {
                    prop_assert_eq!((*tick, plot.raw(), *counter), (t, *i, *c));
                    prop_assert_eq!(value.to_bits(), v.to_bits());
                }
                (Rec::Message(l, c, txt), Record::Message { tick, level, color, text, .. }) => {
                    prop_assert_eq!((*tick, *level as u8, *color), (t, *l, *c));
                    prop_assert_eq!(txt.as_str(), *text);
                }
                (Rec::Frame(s, _), Record::FrameMark { tick, frame_set }
                    | Record::FrameStart { tick, frame_set }
                    | Record::FrameEnd { tick, frame_set }) => {
                    prop_assert_eq!((*tick, frame_set.raw()), (t, *s));
                }
                (Rec::Unknown(k, p), Record::Unknown { kind, payload }) => {
                    prop_assert_eq!((*k, p.as_slice()), (*kind, *payload));
                }
                (r, d) => prop_assert!(false, "{r:?} → {d:?}"),
            }
        }
    }

    /// Порча валидного файла (сжатого) — ни паники, ни зависания.
    #[test]
    fn corrupted_files_never_panic(ops in ops(), flips in prop::collection::vec((any::<usize>(), any::<u8>()), 1..8), cut in any::<usize>()) {
        let (c, _) = run(&ops);
        let mut file = Vec::new();
        export::save_capture(&c, &mut file).unwrap();
        let mut bad = file.clone();
        for (at, x) in flips {
            let i = at % bad.len();
            bad[i] ^= x | 1;
        }
        let _ = export::load_capture(&bad);
        let _ = export::file_index(&bad);
        let _ = prof_core::format::dump(&bad);
        let cut = cut % (file.len() + 1);
        let _ = export::load_capture(&file[..cut]);
        let _ = prof_core::format::dump(&file[..cut]);
    }

    /// Случайная потеря блоков транспорта: декодер не паникует, разрывы
    /// `seq` посчитаны, статистика согласована, открытых «висящих» зон нет
    /// там, где поток продолжился.
    #[test]
    fn random_block_loss_is_detected(ops in ops(), keep in prop::collection::vec(any::<bool>(), 64)) {
        let p = Profiler::manual();
        p.set_enabled(true);
        let mut snaps = Vec::new();
        let mut guards = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            match op {
                Op::Begin(k) => guards.push(p.zone(&SLOTS[*k], Location::new(NAMES[*k], file!(), line!(), "prop"))),
                Op::End => drop(guards.pop()),
                Op::Advance(d) => {
                    p.advance(*d);
                }
            }
            if i % 7 == 6 {
                snaps.push(p.sync());
            }
        }
        while let Some(g) = guards.pop() {
            drop(g);
        }
        snaps.push(p.sync());
        let mut c = Capture::new();
        let mut lost = 0u64;
        let mut pending = 0u64;
        let mut seen = false;
        let mut k = 0usize;
        for snap in &snaps {
            for b in &snap.blocks {
                let keep_it = b.stream_id == 0 || keep[k % keep.len()];
                k += 1;
                if keep_it {
                    if b.stream_id != 0 {
                        // Разрыв виден только после первого принятого блока
                        // потока (раньше `seq` сравнивать не с чем).
                        if seen {
                            lost += pending;
                        }
                        seen = true;
                        pending = 0;
                    }
                    c.ingest_block(&b.bytes);
                } else {
                    pending += 1;
                }
            }
        }
        prop_assert_eq!(c.integrity().lost_blocks, lost);
        // `self ≤ total` — когда внешние вхождения рекурсии закрыты (при
        // потерянном хвосте они остаются открытыми и в статистику закрытых
        // зон не входят).
        if c.open_zones().count() == 0 {
            for s in c.stats(TimeRange::all()) {
                prop_assert!(s.self_ns <= s.total_ns);
            }
        }
        let hist: u64 = c.history_stats(Default::default()).iter().map(|s| s.count).sum();
        prop_assert!(hist <= c.zone_count() as u64);
    }
}
