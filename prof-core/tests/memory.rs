//! Учёт памяти (фаза 6): запись через API профайлера, приём в
//! `Capture` (приписка к зонам, живое множество, пулы, ряды, перезапуск
//! учёта), фильтр коротких зон, сохранение и загрузка `.prof`, свойство
//! «сумма выделений − освобождений = живая память на каждом шаге».

use std::collections::HashMap;

use prof_core::export::{load_capture, save_capture};
use prof_core::format::{AllocRecord, BlockWriter, ReallocRecord};
use prof_core::{
    Capture, ClockSource, Location, LocationId, LocationSlot, MemEventKind, Profiler, TimeRange,
};
use proptest::prelude::*;

fn callsite(name: &'static str) -> Location {
    Location::new(name, file!(), line!(), "memory")
}

fn manual() -> Profiler {
    let p = Profiler::manual();
    p.set_enabled(true);
    p
}

fn alloc(ptr: u64, size: u64) -> AllocRecord {
    AllocRecord {
        ptr,
        size,
        align: 8,
        ..AllocRecord::default()
    }
}

fn name(c: &Capture, id: LocationId) -> String {
    c.location(id)
        .map_or_else(|| "-".into(), |l| l.name.to_string())
}

#[test]
fn allocations_are_attributed_to_the_innermost_open_zone() {
    let p = manual();
    let (load, parse) = (LocationSlot::new(), LocationSlot::new());
    {
        let _l = p.zone(&load, callsite("mem.load"));
        p.advance(10);
        assert!(p.record_mem_alloc(&alloc(0x1000, 100)));
        {
            let _z = p.zone(&parse, callsite("mem.parse"));
            p.advance(10);
            assert!(p.record_mem_alloc(&alloc(0x2000, 30)));
            assert!(p.record_mem_alloc(&alloc(0x3000, 20)));
            p.advance(10);
            assert!(p.record_mem_free(0x3000, 0));
        }
        p.advance(10);
        assert!(p.record_mem_realloc(&ReallocRecord {
            old_ptr: 0x1000,
            new_ptr: 0x4000,
            new_size: 200,
            align: 8,
            ..ReallocRecord::default()
        }));
    }
    p.advance(10);
    assert!(p.record_mem_free(0x2000, 0));
    let mut c = Capture::new();
    c.ingest(&p.sync());
    let m = c.mem();
    let by_name: HashMap<String, _> = m.callsites().map(|(id, s)| (name(&c, id), s)).collect();
    let parse = by_name["mem.parse"];
    assert_eq!(
        (
            parse.allocs,
            parse.alloc_bytes,
            parse.frees,
            parse.free_bytes
        ),
        (2, 50, 1, 20)
    );
    assert_eq!(parse.net(), 30);
    let load = by_name["mem.load"];
    // 100 выделено, перевыделение: освобождено 100, выделено 200.
    assert_eq!(
        (load.allocs, load.alloc_bytes, load.frees, load.free_bytes),
        (2, 300, 1, 100)
    );
    let outside = by_name["-"];
    assert_eq!((outside.frees, outside.free_bytes), (1, 30));
    // Освобождение вне зон помнит зону выделения.
    let last = m.events().last().copied().unwrap();
    assert_eq!(name(&c, last.alloc_callsite), "mem.parse");
    // Живое: только новый блок перевыделения.
    let live: Vec<_> = m.live().map(|a| (a.ptr, a.size)).collect();
    assert_eq!(live, [(0x4000, 200)]);
    assert_eq!(m.live_bytes(), 200);
    assert_eq!(m.total().last(), 200);
    // Пик: 100 + 30 + 20 = 150 до освобождения, потом 100 + 30 → 30 + 200.
    assert_eq!(m.total().peak().map(|p| p.0), Some(230));
    let kinds: Vec<_> = m.events().iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            MemEventKind::Alloc,
            MemEventKind::Alloc,
            MemEventKind::Alloc,
            MemEventKind::Free,
            MemEventKind::ReallocFree,
            MemEventKind::ReallocAlloc,
            MemEventKind::Free
        ]
    );
    assert_eq!(m.totals().reallocs, 1);
    assert_eq!(m.sizes().total(), 4);
}

#[test]
fn manual_pools_have_their_own_address_space() {
    let p = manual();
    let pool = LocationSlot::new();
    let id = pool
        .get_or_intern(|| callsite("mem.arena").with_role(prof_core::Role::Pool))
        .raw();
    // Блок кучи и блок арены с тем же адресом.
    assert!(p.record_mem_alloc(&alloc(0x5000, 4096)));
    assert!(p.record_mem_alloc(&AllocRecord {
        pool: id,
        space: id,
        ..alloc(0x5000, 64)
    }));
    assert!(p.record_mem_free(0x5000, id));
    let mut c = Capture::new();
    c.ingest(&p.sync());
    let m = c.mem();
    let live: Vec<_> = m.live().map(|a| (a.space, a.size)).collect();
    assert_eq!(live, [(0, 4096)], "освобождён блок арены, куча цела");
    assert_eq!(m.pool(id).map(|p| p.live_bytes()), Some(0));
    assert_eq!(m.pool(0).map(|p| p.live_bytes()), Some(4096));
    assert_eq!(
        m.pool(id).and_then(|p| p.series().peak()).map(|x| x.0),
        Some(64)
    );
}

#[test]
fn pause_and_resume_restart_accounting() {
    let p = manual();
    assert!(p.record_mem_alloc(&alloc(0x10, 100)));
    p.advance(10);
    let mut c = Capture::new();
    c.ingest(&p.sync());
    assert_eq!(c.mem().live_bytes(), 100);
    // Пауза: освобождение не записано.
    p.set_enabled(false);
    assert!(!p.record_mem_free(0x10, 0));
    p.advance(10);
    p.set_enabled(true);
    p.advance(10);
    assert!(p.record_mem_alloc(&alloc(0x20, 7)));
    c.ingest(&p.sync());
    let m = c.mem();
    assert_eq!(m.epochs().len(), 1, "отметка перезапуска");
    assert_eq!(m.uncertain(), (1, 100));
    assert_eq!(m.live_bytes(), 7);
    assert!(m.live().any(|a| a.ptr == 0x10 && m.is_uncertain(a)));
}

#[test]
fn short_filtered_zone_gives_its_memory_to_the_parent() {
    let p = Profiler::builder()
        .clock(ClockSource::Manual)
        .min_zone_ns(1_000)
        .enabled(true)
        .build();
    let (outer, inner) = (LocationSlot::new(), LocationSlot::new());
    {
        let _o = p.zone(&outer, callsite("mem.outer"));
        p.advance(10);
        {
            let _i = p.zone(&inner, callsite("mem.inner"));
            p.advance(1);
            assert!(p.record_mem_alloc(&alloc(0x100, 8)));
            p.advance(1);
        }
        p.advance(5_000);
    }
    let mut c = Capture::new();
    c.ingest(&p.sync());
    let owners: Vec<_> = c
        .mem()
        .events()
        .iter()
        .map(|e| name(&c, e.callsite))
        .collect();
    assert_eq!(owners, ["mem.outer"], "короткая зона отброшена фильтром");
    assert_eq!(c.zone_count(), 1);
}

/// История с памятью, стеками, модулями, перезапуском и срезом начала.
fn rich_capture() -> Capture {
    let id = LocationId::from_raw;
    let mut w = BlockWriter::new();
    let mut c = Capture::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.def_callsite(id(1), &Location::new("work", "src/w.rs", 1, "w"));
    w.def_callsite(
        id(2),
        &Location::new("arena", "src/a.rs", 2, "a").with_role(prof_core::Role::Pool),
    );
    w.def_thread(1, 11, "main");
    w.def_module(1, 0x7000_0000, 0x10_0000, r"C:\app\app.exe");
    w.def_callstack(1, &[0x7000_1000, 0x7000_2000]);
    c.ingest_block(&w.finish());
    w.begin(Vec::new(), 1, 0, 0);
    // Старое живое выделение (переживёт срез начала).
    w.mem_alloc(
        100,
        &AllocRecord {
            callstack: 1,
            ..alloc(0xA, 1000)
        },
    );
    w.zone_begin(200, id(1));
    w.mem_alloc(210, &alloc(0xB, 10));
    w.mem_alloc(
        220,
        &AllocRecord {
            pool: 2,
            space: 2,
            weight: 500,
            ..alloc(0xC, 5)
        },
    );
    w.mem_realloc(
        240,
        &ReallocRecord {
            old_ptr: 0xB,
            new_ptr: 0xD,
            new_size: 40,
            align: 8,
            free_tick: 230,
            ..ReallocRecord::default()
        },
    );
    w.zone_end(300, false);
    w.mem_free(310, 0xC, 2, 0);
    w.mem_free(320, 0xFFFF, 0, 0); // блок, выделенный до начала учёта
    c.ingest_block(&w.finish());
    w.begin(Vec::new(), 0, 1, 0);
    w.mem_sample_mark(350, 0);
    c.ingest_block(&w.finish());
    w.begin(Vec::new(), 1, 1, 0);
    w.zone_begin(400, id(1));
    w.mem_alloc(410, &alloc(0xE, 3));
    w.zone_end(500, false);
    c.ingest_block(&w.finish());
    // Граница целых сливов: сирота окончательна.
    c.begin_batch();
    c.retain_since(150);
    c
}

#[test]
fn saved_history_keeps_memory() {
    let c = rich_capture();
    let m = c.mem();
    assert_eq!(m.integrity().pre_start_frees, 1);
    assert_eq!(m.integrity().unknown_frees, 0);
    assert_eq!(m.live_len(), 3, "A (старое), D, E");
    assert_eq!(m.uncertain().1, 1000 + 40, "живые до перезапуска");
    let mut bytes = Vec::new();
    save_capture(&c, &mut bytes).unwrap();
    let r = load_capture(&bytes).unwrap();
    let rm = r.mem();
    let key = |m: &prof_core::MemTrack| {
        let mut v: Vec<_> = m
            .live()
            .map(|a| {
                (
                    a.ptr, a.space, a.time_ns, a.size, a.bytes, a.pool, a.stack, a.callsite,
                )
            })
            .collect();
        v.sort_unstable();
        v
    };
    assert_eq!(key(m), key(rm));
    assert_eq!(rm.live_bytes(), m.live_bytes());
    assert_eq!(rm.uncertain(), m.uncertain());
    assert_eq!(rm.epochs(), m.epochs());
    let events = |m: &prof_core::MemTrack| {
        m.events()
            .iter()
            .map(|e| {
                (
                    e.time_ns,
                    e.kind,
                    e.ptr,
                    e.bytes,
                    e.callsite,
                    e.alloc_callsite,
                    e.pool,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(events(m), events(rm));
    assert_eq!(rm.callstack(1), Some(&[0x7000_1000, 0x7000_2000][..]));
    assert_eq!(
        rm.module_of(0x7000_1000).map(|(m, off)| (m.id, off)),
        Some((1, 0x1000))
    );
    assert_eq!(
        rm.total().max_in(TimeRange::new(150, 600)),
        m.total().max_in(TimeRange::new(150, 600))
    );
    let mut a: Vec<_> = m.callsites().collect();
    let mut b: Vec<_> = rm.callsites().collect();
    a.sort_by_key(|x| x.0.raw());
    b.sort_by_key(|x| x.0.raw());
    assert_eq!(a, b);
}

// ── Свойство: сумма выделений − освобождений = живая память ────────────

#[derive(Clone, Debug)]
enum Op {
    /// Поток, слот адреса, размер, вес.
    Alloc(u8, u8, u16, u16),
    /// Поток, слот адреса.
    Free(u8, u8),
    /// Поток, старый слот, новый слот, размер.
    Realloc(u8, u8, u8, u16),
    /// Слив: блоки потоков — в перемешанном порядке.
    Drain(u8),
    /// Срез начала истории.
    Retain,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..3u8, 0..24u8, 1..512u16, 0..3u16).prop_map(|(t, s, z, w)| Op::Alloc(t, s, z, w)),
        3 => (0..3u8, 0..24u8).prop_map(|(t, s)| Op::Free(t, s)),
        2 => (0..3u8, 0..24u8, 0..24u8, 1..512u16).prop_map(|(t, a, b, z)| Op::Realloc(t, a, b, z)),
        1 => any::<u8>().prop_map(Op::Drain),
        1 => Just(Op::Retain),
    ]
}

/// Поток записи для модели: блок потока строится по ходу.
struct Stream {
    writer: BlockWriter,
    seq: u64,
    open: bool,
}

proptest! {
    #![proptest_config(ProptestConfig { cases: if cfg!(miri) { 4 } else { 96 }, ..ProptestConfig::default() })]

    #[test]
    fn allocated_minus_freed_is_live_at_every_step(ops in prop::collection::vec(op(), 1..160)) {
        let mut c = Capture::new();
        // Та же запись, принятая по блоку на пакет (без границ сливов;
        // потоки объявлены заранее, как у продюсера): после границы — то
        // же живое.
        let mut by_block = Capture::new();
        {
            let mut sys = BlockWriter::new();
            sys.begin(Vec::new(), 0, 0, 0);
            for i in 1..=3 {
                sys.def_thread(i, u64::from(100 + i), "worker");
            }
            by_block.ingest_block(&sys.finish());
        }
        let mut streams: Vec<Stream> = (0..3)
            .map(|_| Stream { writer: BlockWriter::new(), seq: 0, open: false })
            .collect();
        // Модель: слот → (адрес, вес); живое только в модели.
        let mut live: HashMap<u8, (u64, u64)> = HashMap::new();
        let next_ptr = 0x1000u64;
        let mut t = 1_000u64;
        let mut freed_in_history = false;
        let write = |streams: &mut Vec<Stream>, thread: u8| -> usize {
            let s = &mut streams[thread as usize];
            if !s.open {
                s.writer.begin(Vec::new(), u32::from(thread) + 1, s.seq, 0);
                s.seq += 1;
                s.open = true;
            }
            thread as usize
        };
        for op in ops {
            t += 10;
            match op {
                Op::Alloc(th, slot, size, w) => {
                    if live.contains_key(&slot) {
                        continue;
                    }
                    // Адреса переиспользуются (после освобождения).
                    let ptr = next_ptr + u64::from(slot) * 0x100;
                    let weight = u64::from(size) * (1 + u64::from(w));
                    let i = write(&mut streams, th);
                    streams[i].writer.mem_alloc(t, &AllocRecord {
                        weight,
                        ..alloc(ptr, u64::from(size))
                    });
                    live.insert(slot, (ptr, weight));
                }
                Op::Free(th, slot) => {
                    let Some((ptr, _)) = live.remove(&slot) else { continue };
                    let i = write(&mut streams, th);
                    streams[i].writer.mem_free(t, ptr, 0, 0);
                }
                Op::Realloc(th, a, b, size) => {
                    if a != b && live.contains_key(&b) {
                        continue;
                    }
                    let Some((old, _)) = live.remove(&a) else { continue };
                    let new = next_ptr + 0x10_0000 + u64::from(b) * 0x100;
                    let i = write(&mut streams, th);
                    streams[i].writer.mem_realloc(t, &ReallocRecord {
                        old_ptr: old,
                        new_ptr: new,
                        new_size: u64::from(size),
                        align: 8,
                        free_tick: t - 3,
                        ..ReallocRecord::default()
                    });
                    live.insert(b, (new, u64::from(size)));
                }
                Op::Drain(order) => {
                    let mut blocks: Vec<(u32, Vec<u8>)> = streams
                        .iter_mut()
                        .enumerate()
                        .filter(|(_, s)| s.open)
                        .map(|(i, s)| {
                            s.open = false;
                            (u32::try_from(i).unwrap() + 1, s.writer.finish())
                        })
                        .collect();
                    let n = blocks.len().max(1);
                    blocks.rotate_left(usize::from(order) % n);
                    if order % 2 == 1 {
                        blocks.reverse();
                    }
                    for (_, b) in &blocks {
                        by_block.ingest_block(b);
                    }
                    let mut snap = prof_core::Snapshot::new();
                    snap.blocks = blocks
                        .into_iter()
                        .map(|(stream_id, bytes)| prof_core::WireBlock {
                            stream_id,
                            bytes,
                            ..prof_core::WireBlock::default()
                        })
                        .collect();
                    c.ingest(&snap);
                    let m = c.mem();
                    let want: u64 = live.values().map(|v| v.1).sum();
                    prop_assert_eq!(m.live_bytes(), want);
                    prop_assert_eq!(m.live_count(), live.len() as u64);
                    prop_assert_eq!(m.total().last(), want);
                    prop_assert_eq!(m.integrity().unknown_frees + m.integrity().missed_frees, 0);
                    if !freed_in_history {
                        let tot = m.totals();
                        prop_assert_eq!(tot.alloc_bytes - tot.free_bytes, want);
                    }
                }
                Op::Retain => {
                    c.retain_since(t.saturating_sub(200));
                    freed_in_history = true;
                }
            }
        }
        by_block.begin_batch();
        {
            let m = by_block.mem();
            let want: u64 = live.values().map(|v| v.1).sum();
            let drained_all = !streams.iter().any(|s| s.open);
            if drained_all {
                prop_assert_eq!(m.live_bytes(), want);
                prop_assert_eq!(m.live_count(), live.len() as u64);
                prop_assert_eq!(m.total().last(), want);
                let tot = m.totals();
                prop_assert_eq!(tot.alloc_bytes - tot.free_bytes, want);
            }
            prop_assert_eq!(m.integrity().unknown_frees + m.integrity().missed_frees, 0);
            prop_assert_eq!(m.pending_len(), 0);
        }
        // Сохранение и загрузка — то же живое.
        let mut bytes = Vec::new();
        save_capture(&c, &mut bytes).unwrap();
        let r = load_capture(&bytes).unwrap();
        prop_assert_eq!(r.mem().live_bytes(), c.mem().live_bytes());
        prop_assert_eq!(r.mem().live_len(), c.mem().live_len());
    }
}

// ── Приём частями: водяной знак, рубеж по целым сливам, потери ─────────

/// Нагрузка приёма: `flushes` сливов по `threads` потоков, в каждом блоке
/// потока `per` событий. Время общее (событие — следующему потоку по
/// кругу, шаг 100 нс); выделения и освобождения вперемешку, освобождает
/// чаще другой поток, адреса переиспользуются (как у аллокатора), к концу
/// всё освобождено. Блоки слива — в обратном порядке потоков: освобождение
/// приходит раньше своего выделения. Первый слив начинается системным
/// блоком с `DefThread` всех потоков — как у продюсера (новые потоки
/// объявляются в сливе раньше своих блоков).
fn workload(flushes: u64, threads: u32, per: u64) -> Vec<Vec<(u32, Vec<u8>)>> {
    let mut rng = 0x2545_F491_4F6C_DD1Du64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut live: Vec<(u64, u64)> = Vec::new();
    let mut spare: Vec<u64> = Vec::new();
    let mut fresh = 0x1_0000u64;
    let mut t = 1_000u64;
    let mut out = Vec::new();
    for f in 0..flushes {
        let mut writers: Vec<BlockWriter> = (0..threads)
            .map(|i| {
                let mut w = BlockWriter::new();
                w.begin(Vec::new(), i + 1, f, 0);
                w
            })
            .collect();
        let last = f + 1 == flushes;
        let n = u64::from(threads) * per;
        let mut k = 0u64;
        while k < n || (last && !live.is_empty()) {
            let w = &mut writers[(k % u64::from(threads)) as usize];
            t += 100;
            let r = next();
            let drain = k >= n;
            if !drain && (live.len() < 64 || r % 2 == 0) {
                let ptr = spare.pop().unwrap_or_else(|| {
                    fresh += 0x40;
                    fresh
                });
                let size = 16 + (r >> 8) % 512;
                w.mem_alloc(t, &alloc(ptr, size));
                live.push((ptr, size));
            } else {
                let i = ((r >> 16) % live.len() as u64) as usize;
                let (ptr, _) = live.swap_remove(i);
                w.mem_free(t, ptr, 0, 0);
                spare.push(ptr);
            }
            k += 1;
        }
        let mut blocks: Vec<(u32, Vec<u8>)> = writers
            .iter_mut()
            .enumerate()
            .map(|(i, w)| (u32::try_from(i).unwrap() + 1, w.finish()))
            .collect();
        blocks.reverse();
        if f == 0 {
            let mut sys = BlockWriter::new();
            sys.begin(Vec::new(), 0, 0, 0);
            for i in 1..=threads {
                sys.def_thread(i, u64::from(100 + i), "worker");
            }
            blocks.insert(0, (0, sys.finish()));
        }
        out.push(blocks);
    }
    out
}

fn snapshot_of(blocks: &[(u32, Vec<u8>)], whole: bool) -> prof_core::Snapshot {
    let mut snap = prof_core::Snapshot::new();
    snap.whole_flush = whole;
    snap.blocks = blocks
        .iter()
        .map(|(stream_id, bytes)| prof_core::WireBlock {
            stream_id: *stream_id,
            bytes: bytes.clone(),
            ..prof_core::WireBlock::default()
        })
        .collect();
    snap
}

/// Всё освобождено: живых нет, сирот и потерянных освобождений нет.
fn assert_clean(c: &Capture, events: usize, what: &str) {
    let m = c.mem();
    let i = m.integrity();
    assert_eq!(m.live_len(), 0, "{what}: ложные утечки");
    assert_eq!(m.live_bytes(), 0, "{what}");
    assert_eq!(m.total().last(), 0, "{what}");
    assert_eq!(
        (
            i.unknown_frees,
            i.pre_start_frees,
            i.missed_frees,
            i.lost_frees
        ),
        (0, 0, 0, 0),
        "{what}"
    );
    assert_eq!(m.events().len(), events, "{what}");
    assert_eq!(m.pending_len(), 0, "{what}");
    let tot = m.totals();
    assert_eq!(tot.alloc_bytes, tot.free_bytes, "{what}");
}

#[test]
fn block_per_packet_ingest_matches_whole_flushes() {
    let (flushes, per) = if cfg!(miri) { (6, 20) } else { (200, 100) };
    let data = workload(flushes, 4, per);
    let mut whole = Capture::new();
    for f in &data {
        whole.ingest(&snapshot_of(f, true));
    }
    let n = whole.mem().events().len();
    assert_clean(&whole, n, "целыми сливами");

    // Блок на пакет: `ingest_block` и слив-часть (`whole_flush = false`).
    let mut blocks = Capture::new();
    let mut parts = Capture::new();
    for f in &data {
        for (_, b) in f {
            blocks.ingest_block(b);
            parts.ingest(&snapshot_of(&[(0, b.clone())][..], false));
        }
    }
    // Хвост ждёт отстающие потоки до границы слива.
    assert!(blocks.mem().pending_len() > 0);
    assert_eq!(blocks.mem().integrity().unknown_frees, 0);
    blocks.begin_batch();
    parts.ingest(&prof_core::Snapshot::new());
    assert_clean(&blocks, n, "по блоку");
    assert_clean(&parts, n, "частями");
    // Та же история, что и целыми сливами.
    let key = |c: &Capture| -> Vec<(u64, u64, bool)> {
        c.mem()
            .events()
            .iter()
            .map(|e| (e.time_ns, e.ptr, e.is_alloc()))
            .collect()
    };
    assert_eq!(key(&blocks), key(&whole));
    assert_eq!(key(&parts), key(&whole));
    assert_eq!(
        blocks.mem().total().peak(),
        whole.mem().total().peak(),
        "ряд тот же"
    );
    // Почти по времени: запоздавших — единицы на слив, не хвосты.
    assert!(
        blocks.mem().integrity().late_events <= flushes,
        "{}",
        blocks.mem().integrity().late_events
    );
}

/// Приём 1 млн событий по блоку на пакет — не дороже целых сливов больше
/// чем в 1,5 раза (release; в debug — только корректность, меньше).
#[test]
fn block_per_packet_ingest_costs_about_the_same_as_whole_flushes() {
    if cfg!(debug_assertions) || cfg!(miri) {
        return;
    }
    let data = workload(250, 4, 1_000);
    let run = |whole: bool| {
        let mut best = std::time::Duration::MAX;
        let mut events = 0;
        for _ in 0..3 {
            let mut c = Capture::new();
            let started = std::time::Instant::now();
            for f in &data {
                if whole {
                    c.ingest(&snapshot_of(f, true));
                } else {
                    for (_, b) in f {
                        c.ingest_block(b);
                    }
                }
            }
            c.begin_batch();
            best = best.min(started.elapsed());
            events = c.mem().events().len();
            assert_eq!(c.mem().live_len(), 0, "ложные утечки");
        }
        (best, events)
    };
    let (whole, n) = run(true);
    let (blocks, m) = run(false);
    assert_eq!(n, m);
    assert!(n >= 1_000_000, "{n}");
    eprintln!("приём {n} событий: целыми сливами {whole:?}, по блоку {blocks:?}");
    assert!(
        blocks.as_secs_f64() <= whole.as_secs_f64() * 1.5,
        "по блоку {blocks:?} против {whole:?}"
    );
}

#[test]
fn silent_thread_does_not_freeze_the_memory_frontier() {
    // Поток 2 выделил и замолчал; поток 1 пишет дальше блоками. Сирота
    // (освобождение блока, выделенного до начала учёта) окончательна
    // через `settle_ns`, а не держится вечно; отложенных событий — не
    // больше окна.
    let mut c = Capture::new();
    c.set_settle_ns(1_000_000);
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 2, 0, 0);
    w.mem_alloc(1_000, &alloc(0x10, 8));
    c.ingest_block(&w.finish());
    for s in 0..100u64 {
        let t0 = 2_000 + s * 100_000;
        w.begin(Vec::new(), 1, s, 0);
        w.mem_free(t0, 0xDEAD_0000 + s, 0, 0);
        w.mem_alloc(t0 + 10, &alloc(0x1000 + s * 0x40, 8));
        w.mem_free(t0 + 20, 0x1000 + s * 0x40, 0, 0);
        c.ingest_block(&w.finish());
    }
    let m = c.mem();
    // Конец истории ≈ 9,9 мс, окно 1 мс: сироты старше 8,9 мс — окончательны.
    assert!(m.integrity().pre_start_frees >= 85, "{:?}", m.integrity());
    assert_eq!(
        m.integrity().unknown_frees,
        0,
        "адреса сирот не встречались"
    );
    assert_eq!(m.pending_len(), 0, "знак — последний момент потока 1");
    assert_eq!(m.live_len(), 1, "блок молчащего потока жив");
}

#[test]
fn transport_loss_marks_the_threads_blocks_fate_unknown() {
    let mut c = Capture::new();
    let mut w = BlockWriter::new();
    // Поток 1: два блока живы; поток 2: один.
    w.begin(Vec::new(), 1, 0, 0);
    w.mem_alloc(100, &alloc(0x10, 100));
    w.mem_alloc(110, &alloc(0x20, 50));
    c.ingest_block(&w.finish());
    w.begin(Vec::new(), 2, 0, 0);
    w.mem_alloc(120, &alloc(0x30, 7));
    c.ingest_block(&w.finish());
    // Блок 1 потока 1 потерян (разрыв seq): в нём освобождён 0x10 и
    // выделен 0x40, освобождённый в блоке 2.
    w.begin(Vec::new(), 1, 2, 0);
    w.mem_free(300, 0x40, 0, 0);
    w.mem_alloc(310, &alloc(0x50, 1));
    c.ingest_block(&w.finish());
    // Рубеж — конец истории: сирота окончательна.
    c.set_settle_ns(0);
    c.begin_batch();
    let m = c.mem();
    assert_eq!(c.integrity().lost_blocks, 1);
    assert_eq!(m.lost(), (2, 150), "блоки потока 1 до потери");
    assert_eq!(m.live_bytes(), 7 + 1, "известной судьбы — поток 2 и новый");
    assert!(m.live().filter(|a| m.is_lost(a)).all(|a| a.thread == 1));
    let i = m.integrity();
    assert_eq!(
        (i.unknown_frees, i.lost_frees),
        (0, 1),
        "сирота потока с потерей"
    );
    // Утечки — без блоков неизвестной судьбы.
    let r = prof_core::analysis::memory_report(
        &c,
        &prof_core::analysis::MemoryQuery::new(TimeRange::all()),
    );
    assert_eq!(r.leak_bytes_total, 8, "{:?}", r.leaks);
}

#[test]
fn realloc_without_old_block_is_a_new_allocation() {
    let mut c = Capture::new();
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 1, 0, 0);
    w.mem_realloc(
        100,
        &ReallocRecord {
            old_ptr: 0,
            new_ptr: 0x100,
            new_size: 64,
            align: 8,
            free_tick: 100,
            ..ReallocRecord::default()
        },
    );
    c.ingest_block(&w.finish());
    c.begin_batch();
    let m = c.mem();
    assert_eq!(m.integrity().unknown_frees, 0);
    assert_eq!(m.live_bytes(), 64);
    assert_eq!(m.totals().reallocs, 1);
    // Сохранение пишет `old_ptr = 0` — перечитанная история та же.
    let mut bytes = Vec::new();
    save_capture(&c, &mut bytes).unwrap();
    let r = load_capture(&bytes).unwrap();
    assert_eq!(r.mem().integrity().unknown_frees, 0);
    assert_eq!(r.mem().live_bytes(), 64);
}

#[test]
fn memory_events_have_their_own_retention_limit() {
    let mut c = Capture::new();
    let mut w = BlockWriter::new();
    for s in 0..10u64 {
        w.begin(Vec::new(), 1, s, 0);
        for k in 0..100u64 {
            let t = 1_000 + s * 10_000 + k * 10;
            let p = 0x1000 + (s * 100 + k) * 0x40;
            w.mem_alloc(t, &alloc(p, 8));
            w.mem_free(t + 5, p, 0, 0);
            // Зона на каждую пару: зоны в историю не входят в предел памяти.
            w.zone_begin(t, LocationId::from_raw(1));
            w.zone_end(t + 6, false);
        }
        c.ingest_block(&w.finish());
    }
    c.begin_batch();
    let events = c.mem().events().len();
    assert_eq!(events, 2_000);
    let zones = c.zone_count();
    assert_eq!(zones, 1_000);
    // Предел зон памятью не задет (даже крошечный по событиям памяти).
    let cut = c.enforce(&prof_core::Retention {
        max_age_ns: None,
        max_zones: Some(zones),
    });
    assert!(cut.is_none(), "события памяти в предел зон не входят");
    assert_eq!(c.mem().events().len(), events);
    // Свой предел событий памяти: срез только памяти, до 95 %.
    c.set_mem_max_events(Some(1_000));
    let cut = c.enforce(&prof_core::Retention {
        max_age_ns: None,
        max_zones: None,
    });
    assert!(cut.is_some());
    let kept = c.mem().events().len();
    assert!((900..=1_000).contains(&kept), "{kept}");
    assert_eq!(c.zone_count(), zones, "зоны целы");
    // Оценка памяти видит и состояние приёма.
    assert!(c.memory().allocations > 0);
}

/// Срез памяти по пределу, который ничего не убирает (все события в один
/// момент), «изменением» не считается — иначе приём крутил бы перерисовку;
/// `Some(0)` — не хранить событий памяти.
#[test]
fn mem_limit_reports_changes_only_when_events_are_removed() {
    let mut c = Capture::new();
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 1, 0, 0);
    for k in 0..100u64 {
        w.mem_alloc(1_000, &alloc(0x1000 + k * 0x40, 8));
    }
    c.ingest_block(&w.finish());
    c.begin_batch();
    assert_eq!(c.mem().events().len(), 100);
    let none = prof_core::Retention {
        max_age_ns: None,
        max_zones: None,
    };
    c.set_mem_max_events(Some(10));
    let generation = c.generation();
    for _ in 0..3 {
        assert_eq!(c.enforce(&none), None, "срез ничего бы не убрал");
    }
    assert_eq!(c.generation(), generation, "и поколение не растёт");
    assert_eq!(c.mem().events().len(), 100);

    // Не хранить событий памяти: срез сразу за последним.
    c.set_mem_max_events(Some(0));
    assert!(c.enforce(&none).is_some());
    assert_eq!(c.mem().events().len(), 0);
    assert_eq!(c.enforce(&none), None, "повтор ничего не меняет");
}

// ── Правила alloc.* ─────────────────────────────────────────────────────

/// `frames` кадров по 1 мс: в каждом `churn` коротких выделений в зоне 2 и
/// утечка `leak` байт в зоне 3 со стеком 1; в конце поток выходит.
fn leaky(frames: u64, churn: u64, leak: u64, exit: bool) -> Capture {
    let id = LocationId::from_raw;
    let mut c = Capture::new();
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.def_callsite(
        id(1),
        &Location::new("frame", "src/main.rs", 1, "main").with_role(prof_core::Role::Frame),
    );
    w.def_callsite(id(2), &Location::new("churn", "src/a.rs", 2, "a"));
    w.def_callsite(id(3), &Location::new("leaky", "src/b.rs", 3, "b"));
    w.def_module(1, 0x7000_0000, 0x1_0000, r"C:\app\app.exe");
    w.def_callstack(1, &[0x7000_1234, 0x7000_5678]);
    c.ingest_block(&w.finish());
    for f in 0..frames {
        let t0 = f * 1_000_000;
        w.begin(Vec::new(), 1, f, 0);
        w.frame_mark(t0, id(1));
        w.zone_begin(t0 + 1, id(2));
        for k in 0..churn {
            let p = 0x10_0000 + k * 64;
            w.mem_alloc(t0 + 10 + k * 20, &alloc(p, 48));
            w.mem_free(t0 + 20 + k * 20, p, 0, 0);
        }
        w.zone_end(t0 + 500_000, false);
        w.zone_begin(t0 + 600_000, id(3));
        w.mem_alloc(
            t0 + 600_001,
            &AllocRecord {
                callstack: 1,
                ..alloc(0x1000_0000 + f * 0x1_0000, leak)
            },
        );
        w.zone_end(t0 + 700_000, false);
        if f + 1 == frames {
            w.frame_mark(t0 + 1_000_000, id(1));
            if exit {
                w.thread_exit(1);
            }
        }
        c.ingest_block(&w.finish());
    }
    c
}

#[test]
fn alloc_rules_find_churn_growth_and_exit_leaks_with_stacks() {
    use prof_core::insights::{self, AllocBudget, Budgets, Evidence, InsightKind, Severity};
    let c = leaky(150, 1_100, 16 << 10, true);
    let report = insights::run(&c, &Budgets::default(), None);
    let of = |k| report.of_kind(k).collect::<Vec<_>>();
    let churn = of(InsightKind::AllocChurn);
    assert_eq!(churn.len(), 1, "{churn:#?}");
    assert_eq!(churn[0].severity, Severity::Warn);
    assert!(
        churn[0]
            .evidence
            .iter()
            .any(|e| matches!(e, Evidence::Frame { .. }))
    );
    assert!(
        churn[0]
            .evidence
            .iter()
            .any(|e| matches!(e, Evidence::Callsite { name, .. } if name == "churn"))
    );
    let leaks = of(InsightKind::AllocLeak);
    let growth = leaks
        .iter()
        .find(|i| i.key().subject == "growth")
        .expect("рост");
    assert_eq!(growth.severity, Severity::Warn);
    assert!(growth.metric >= (100 * (16 << 10)) as f64);
    let stack = growth
        .evidence
        .iter()
        .find_map(|e| match e {
            Evidence::Callstack { id, text } => Some((*id, text.clone())),
            _ => None,
        })
        .expect("стек утечки");
    assert_eq!(stack, (1, "app.exe+0x1234 ← app.exe+0x5678".to_owned()));
    assert!(
        growth
            .evidence
            .iter()
            .any(|e| matches!(e, Evidence::Callsite { name, .. } if name == "leaky"))
    );
    let exit = leaks
        .iter()
        .find(|i| i.key().subject == "exit")
        .expect("живые на выходе");
    assert_eq!(exit.metric, (150 * (16 << 10)) as f64);

    // С бюджетом — Error; ключи устойчивы.
    let b = Budgets {
        alloc: Some(AllocBudget {
            per_frame_max: Some(100),
            leak_min_bytes: Some(1 << 20),
            live_at_exit_max_bytes: Some(0),
            ..AllocBudget::default()
        }),
        ..Budgets::default()
    };
    let strict = insights::run(&c, &b, None);
    assert!(strict.has_errors());
    let keys: Vec<String> = strict
        .insights
        .iter()
        .filter(|i| matches!(i.kind, InsightKind::AllocChurn | InsightKind::AllocLeak))
        .map(|i| i.key().to_string())
        .collect();
    assert_eq!(
        keys,
        [
            "alloc.churn[churn:count]",
            "alloc.leak[exit]",
            "alloc.leak[growth]"
        ],
        "{keys:?}"
    );

    // Без утечки и churn — тихо.
    let clean = insights::run(&leaky(150, 10, 0, true), &Budgets::default(), None);
    assert_eq!(
        clean
            .insights
            .iter()
            .filter(|i| matches!(i.kind, InsightKind::AllocChurn | InsightKind::AllocLeak))
            .count(),
        0,
        "{:#?}",
        clean.insights
    );
}

/// Поток кадров 1 с утечками `leaks` групп (колсайты 10.., по `leak`
/// байт) и рабочий поток 2 с `churn` выделений на кадр; оба выходят.
fn frames_and_workers(frames: u64, leaks: u32, leak: u64, churn: u64) -> Capture {
    let id = LocationId::from_raw;
    let mut c = Capture::new();
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.def_callsite(
        id(1),
        &Location::new("frame", "src/main.rs", 1, "main").with_role(prof_core::Role::Frame),
    );
    w.def_callsite(id(2), &Location::new("job", "src/job.rs", 2, "job"));
    for k in 0..leaks {
        w.def_callsite(
            id(10 + k),
            &Location::new("keep", "src/keep.rs", 10 + k, "keep"),
        );
    }
    w.def_thread(1, 11, "main");
    w.def_thread(2, 12, "worker");
    c.ingest_block(&w.finish());
    for f in 0..frames {
        let t0 = f * 1_000_000;
        w.begin(Vec::new(), 1, f, 0);
        w.frame_mark(t0, id(1));
        for k in 0..10u64 {
            let p = 0x10_0000 + k * 64;
            w.mem_alloc(t0 + 10 + k * 20, &alloc(p, 32));
            w.mem_free(t0 + 20 + k * 20, p, 0, 0);
        }
        if let Ok(k) = u32::try_from(f)
            && k < leaks
        {
            w.zone_begin(t0 + 500, id(10 + k));
            w.mem_alloc(t0 + 510, &alloc(0x1000_0000 + f * 0x10_0000, leak));
            w.zone_end(t0 + 600, false);
        }
        if f + 1 == frames {
            w.frame_mark(t0 + 1_000_000, id(1));
            w.thread_exit(1);
        }
        c.ingest_block(&w.finish());
        w.begin(Vec::new(), 2, f, 0);
        w.zone_begin(t0 + 1_000, id(2));
        for k in 0..churn {
            let p = 0x20_0000 + k * 64;
            w.mem_alloc(t0 + 1_010 + k * 100, &alloc(p, 48));
            w.mem_free(t0 + 1_050 + k * 100, p, 0, 0);
        }
        w.zone_end(t0 + 900_000, false);
        if f + 1 == frames {
            w.thread_exit(2);
        }
        c.ingest_block(&w.finish());
    }
    c.begin_batch();
    c
}

#[test]
fn alloc_rules_count_every_leak_group_and_only_the_frame_thread_churn() {
    use prof_core::insights::{self, AllocBudget, Budgets, InsightKind, Severity};
    // 24 группы по 64 КиБ: итоги — по всем, не по 16 показанным.
    let c = frames_and_workers(100, 24, 64 << 10, 2_000);
    let report = insights::run(&c, &Budgets::default(), None);
    let exit = report
        .of_kind(InsightKind::AllocLeak)
        .find(|i| i.key().subject == "exit")
        .expect("живые на выходе");
    assert_eq!(exit.metric, f64::from(24 * (64 << 10)));
    assert_eq!(exit.severity, Severity::Warn, "≥ 1 МиБ");
    assert!(exit.title.contains("(24 blocks)"), "{}", exit.title);
    assert!(
        exit.detail.contains("top 5 of 24 groups"),
        "{}",
        exit.detail
    );
    // Рабочий поток выделяет 2000 раз за кадр — это не churn кадра.
    assert_eq!(
        report.of_kind(InsightKind::AllocChurn).count(),
        0,
        "{:#?}",
        report.of_kind(InsightKind::AllocChurn).collect::<Vec<_>>()
    );
    let strict = insights::run(
        &c,
        &Budgets {
            alloc: Some(AllocBudget {
                per_frame_max: Some(100),
                ..AllocBudget::default()
            }),
            ..Budgets::default()
        },
        None,
    );
    assert_eq!(strict.of_kind(InsightKind::AllocChurn).count(), 0);
    // Мелочь на выходе (статики, `OnceLock`) — к сведению; порог — из
    // бюджета `[alloc] leak_min_bytes`.
    let small = frames_and_workers(100, 3, 1 << 10, 0);
    let r = insights::run(&small, &Budgets::default(), None);
    let exit = r
        .of_kind(InsightKind::AllocLeak)
        .find(|i| i.key().subject == "exit")
        .expect("живые на выходе");
    assert_eq!(exit.severity, Severity::Info);
    let low = insights::run(
        &small,
        &Budgets {
            alloc: Some(AllocBudget {
                leak_min_bytes: Some(1 << 10),
                ..AllocBudget::default()
            }),
            ..Budgets::default()
        },
        None,
    );
    let exit = low
        .of_kind(InsightKind::AllocLeak)
        .find(|i| i.key().subject == "exit")
        .expect("живые на выходе");
    assert_eq!(exit.severity, Severity::Warn);
}

// ── Освобождения без выделения: до начала учёта или аномалия ────────────

/// Сценарий классификации сирот (SPEC §5.6): блоки потоков 1 и 2 и
/// отметка перезапуска учёта (поток 0) в `350`.
fn orphan_blocks() -> Vec<(u32, Vec<u8>)> {
    let mut w = BlockWriter::new();
    let mut out = Vec::new();
    w.begin(Vec::new(), 1, 0, 0);
    // Блок, выделенный до начала учёта: освобождение — первое касание
    // адреса. Адрес сразу переиспользован (кучи отдают его снова) — сирота
    // окончательна позже касаний после неё, это не делает её аномалией.
    w.mem_free(100, 0xA000, 0, 0);
    w.mem_alloc(110, &alloc(0xA000, 8));
    w.mem_free(120, 0xA000, 0, 0);
    // Аномалия: адрес уже встречался с начала учёта (выделен и
    // освобождён), второе освобождение — без выделения.
    w.mem_alloc(130, &alloc(0xB000, 16));
    w.mem_free(140, 0xB000, 0, 0);
    w.mem_free(150, 0xB000, 0, 0);
    // Освобождение блока потока 2, чьё выделение придёт позже (блоки
    // потоков сливаются друг за другом) — не сирота.
    w.mem_free(180, 0xE000, 0, 0);
    // Своё пространство пула: то же правило по паре (пространство, адрес).
    w.mem_free(190, 0xB000, 7, 0);
    // Перед паузой: блок выделен и освобождён.
    w.mem_alloc(200, &alloc(0xF000, 4));
    w.mem_free(210, 0xF000, 0, 0);
    out.push((1, w.finish()));
    w.begin(Vec::new(), 2, 0, 0);
    w.mem_alloc(170, &alloc(0xE000, 32));
    w.mem_alloc(300, &alloc(0xC000, 64));
    out.push((2, w.finish()));
    // Пауза учёта (220..350): адрес 0xF000 выделен снова без записи.
    w.begin(Vec::new(), 0, 0, 0);
    w.mem_sample_mark(350, 0);
    out.push((0, w.finish()));
    w.begin(Vec::new(), 1, 1, 0);
    // После перезапуска: блок, выделенный в паузе, — как до начала учёта,
    // хотя адрес встречался до перезапуска.
    w.mem_free(400, 0xF000, 0, 0);
    // После перезапуска: аномалия.
    w.mem_alloc(410, &alloc(0x1_0000, 8));
    w.mem_free(420, 0x1_0000, 0, 0);
    w.mem_free(430, 0x1_0000, 0, 0);
    out.push((1, w.finish()));
    // Хвост истории позже всех сирот: рубеж «конец истории» их проходит.
    w.begin(Vec::new(), 2, 1, 0);
    w.mem_alloc(1_000, &alloc(0x9_0000, 1));
    w.mem_free(1_010, 0x9_0000, 0, 0);
    out.push((2, w.finish()));
    out
}

/// Живой приём блок за блоком (потоки сливаются друг за другом), затем
/// граница целого слива с рубежом «конец истории».
fn ingest_live(c: &mut Capture, blocks: &[(u32, Vec<u8>)]) {
    for (_, b) in blocks {
        c.ingest_block(b);
    }
    c.set_settle_ns(0);
    c.begin_batch();
}

/// Ожидаемые счётчики сценария: `(unknown, pre_start, lost, missed)`.
const ORPHANS: (u64, u64, u64, u64) = (2, 3, 0, 0);

fn orphan_counts(c: &Capture) -> (u64, u64, u64, u64) {
    let i = c.mem().integrity();
    (
        i.unknown_frees,
        i.pre_start_frees,
        i.lost_frees,
        i.missed_frees,
    )
}

#[test]
fn orphan_frees_split_into_pre_start_and_anomalies() {
    let mut c = Capture::new();
    ingest_live(&mut c, &orphan_blocks());
    assert_eq!(orphan_counts(&c), ORPHANS, "{:?}", c.mem().integrity());
    let m = c.mem();
    assert_eq!(m.pending_len(), 0);
    // Живой — только 0xC000 (0xE000 сопоставлен с освобождением, пришедшим
    // раньше выделения).
    let live: Vec<u64> = m.live().map(|a| a.ptr).collect();
    assert_eq!(live, [0xC000]);

    // Загрузка файла (одной партией) — те же счётчики.
    let mut file = Vec::new();
    prof_core::format::StreamInfo::default().encode(&mut file);
    for (_, b) in orphan_blocks() {
        prof_core::format::put_block_frame(&mut file, &b);
    }
    let loaded = load_capture(&file).unwrap();
    assert_eq!(orphan_counts(&loaded), ORPHANS);
}

#[test]
fn ingesting_clone_rebuilds_first_touches_from_history() {
    // Снимок получает индекс первых касаний «устаревшим» (без копии); клон,
    // продолжающий приём, перестраивает его по хранимой истории — и видит
    // аномалию по адресу, встречавшемуся до клонирования.
    let blocks = orphan_blocks();
    let mut c = Capture::new();
    ingest_live(&mut c, &blocks[..3]);
    let mut clone = c.snapshot();
    ingest_live(&mut c, &blocks[3..]);
    ingest_live(&mut clone, &blocks[3..]);
    assert_eq!(orphan_counts(&c), ORPHANS);
    assert_eq!(orphan_counts(&clone), ORPHANS);
}

#[test]
fn orphan_of_a_thread_with_losses_is_neither_anomaly_nor_pre_start() {
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 1, 0, 0);
    w.mem_alloc(100, &alloc(0x10, 8));
    w.mem_free(110, 0x10, 0, 0);
    let first = w.finish();
    // Разрыв seq: блок 1 потерян.
    w.begin(Vec::new(), 1, 2, 0);
    w.mem_free(300, 0x10, 0, 0);
    w.mem_free(310, 0x20, 0, 0);
    w.mem_alloc(400, &alloc(0x30, 1));
    let second = w.finish();
    let mut c = Capture::new();
    ingest_live(&mut c, &[(1, first), (1, second)]);
    assert_eq!(orphan_counts(&c), (0, 0, 2, 0));
}
