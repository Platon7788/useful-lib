//! Учёт памяти в истории (фаза 6): `cargo bench -p prof-core --bench
//! memory`.
//!
//! Поток — 4 потока, 250 тыс. выделений каждый (размеры 16 Б–4 КиБ, 3/4
//! освобождаются другим потоком через несколько сливов, 1/4 живёт до
//! конца), блоки по сливам (партиями, как у коллектора): ≈ 1,75 млн
//! событий. Замеры: приём партиями (живая история) и файлом (одной
//! партией), отчёт по всей истории, огибающая ряда, шаг живой истории
//! (партия и снимок).
//! В конце — байт на событие (`Capture::memory().allocations`).

use std::sync::OnceLock;

use divan::{Bencher, black_box};
use prof_core::analysis::{MemoryQuery, memory_report};
use prof_core::format::{AllocRecord, BlockWriter};
use prof_core::{Capture, Snapshot, TimeRange, WireBlock};

fn main() {
    divan::main();
    let c = live();
    let m = c.mem();
    let events = m.events().len();
    let bytes = c.memory().allocations;
    eprintln!(
        "событий {events}, живых {}, память учёта {} МиБ — {:.1} Б/событие",
        m.live_len(),
        bytes >> 20,
        bytes as f64 / events.max(1) as f64
    );
}

const THREADS: u32 = 4;
const PER_THREAD: u64 = 250_000;
const BATCH: u64 = 2_000;

/// Партии слива: блоки потоков, по одному на поток на партию.
fn batches() -> &'static Vec<Snapshot> {
    static B: OnceLock<Vec<Snapshot>> = OnceLock::new();
    B.get_or_init(|| {
        let mut out = Vec::new();
        let mut t = 1_000u64;
        let mut x = 0x1234_5678_9ABC_DEF0u64;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        // Освободить позже: (адрес, поток-освободитель, партия).
        let mut pending: Vec<(u64, u32, u64)> = Vec::new();
        let mut seq = [0u64; THREADS as usize];
        for batch in 0..PER_THREAD / BATCH {
            let mut snap = Snapshot::new();
            for th in 0..THREADS {
                let mut w = BlockWriter::new();
                w.begin(Vec::new(), th + 1, seq[th as usize], 0);
                seq[th as usize] += 1;
                for k in 0..BATCH {
                    t += 7;
                    let ptr = 0x1000_0000
                        + ((batch * BATCH + k) * u64::from(THREADS) + u64::from(th)) * 64;
                    let size = 16 << (rnd() % 9);
                    w.mem_alloc(
                        t,
                        &AllocRecord {
                            ptr,
                            size,
                            align: 8,
                            callstack: (rnd() % 64) as u32 + 1,
                            ..AllocRecord::default()
                        },
                    );
                    if rnd() % 4 != 0 {
                        pending.push((ptr, ((th + 1) % THREADS) + 1, batch + 1 + rnd() % 3));
                    }
                }
                // Освобождения, созревшие к этой партии, — этим потоком.
                let mut i = 0;
                while i < pending.len() {
                    let (ptr, owner, when) = pending[i];
                    if owner == th + 1 && when <= batch {
                        t += 7;
                        w.mem_free(t, ptr, 0, 0);
                        pending.swap_remove(i);
                    } else {
                        i += 1;
                    }
                }
                snap.blocks.push(WireBlock {
                    stream_id: th + 1,
                    bytes: w.finish(),
                    ..WireBlock::default()
                });
            }
            out.push(snap);
        }
        out
    })
}

fn live() -> &'static Capture {
    static C: OnceLock<Capture> = OnceLock::new();
    C.get_or_init(|| {
        let mut c = Capture::new();
        for s in batches() {
            c.ingest(s);
        }
        c
    })
}

/// Приём партиями (живая история: сортировка партии, сироты и повторы
/// до рубежа).
#[divan::bench(sample_count = 5, sample_size = 1)]
fn ingest_batches() -> usize {
    let mut c = Capture::new();
    for s in batches() {
        c.ingest(s);
    }
    c.mem().events().len()
}

/// Приём тех же блоков одним файлом (одна партия на весь поток).
#[divan::bench(sample_count = 5, sample_size = 1)]
fn ingest_file(b: Bencher) {
    let mut bytes = Vec::new();
    for s in batches() {
        s.write_frames(&mut bytes);
    }
    b.bench(|| {
        let mut c = Capture::new();
        c.ingest_stream(black_box(&bytes)).unwrap();
        c.mem().live_len()
    });
}

/// Отчёт по всей истории (сводка, колсайты, пулы, утечки, кадров нет).
#[divan::bench(sample_count = 10)]
fn report_all(b: Bencher) {
    let c = live();
    b.bench(|| {
        memory_report(c, &MemoryQuery::new(TimeRange::all()))
            .leaks
            .len()
    });
}

/// Огибающая ряда занятой памяти на 1000 корзин по всей истории.
#[divan::bench]
fn envelope_1000(b: Bencher) {
    let c = live();
    let r = c.time_range();
    b.bench(|| c.mem().total().envelope(black_box(r), 1000).len());
}

/// Шагов живой истории в замере.
const STEPS: usize = 20;

/// Шаг живой истории: приём очередной партии (8 тыс. событий) поверх
/// истории в ≈ 1,7 млн событий и снимок для читателя — как у коллектора
/// (история принимает, снимки уходят интерфейсу).
#[divan::bench(sample_count = 20, sample_size = 1)]
fn batch_and_snapshot(b: Bencher) {
    let all = batches();
    let (head, tail) = all.split_at(all.len() - STEPS);
    let mut c = Capture::new();
    for s in head {
        c.ingest(s);
    }
    let mut snap = c.snapshot();
    let mut step = 0;
    b.bench_local(|| {
        // Прогонов может быть больше шагов: лишние — только снимок.
        if let Some(s) = tail.get(step) {
            c.ingest(s);
        }
        step += 1;
        snap = c.snapshot();
        snap.generation()
    });
}
