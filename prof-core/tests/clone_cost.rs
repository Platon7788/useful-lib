//! Цена снимка истории (`Capture::clone`) — того, что `LiveCapture`
//! делает при каждой публикации, а панель — для фоновых задач.
//!
//! Гарантия (обычный тест, без замера времени): снимок и клон делят
//! память истории по указателям — элементы закрытых кусков снимка и
//! живой истории лежат по одним адресам и после новой партии, и после
//! удержания; дорожка без новых данных не копируется вовсе.
//!
//! Замер — только в release и по запросу:
//!
//! ```text
//! cargo test -p prof-core --release --test clone_cost -- --ignored --nocapture
//! ```
//!
//! История: 16 потоков × 30 глубин ≈ 10 млн зон, плюс сообщения, график,
//! кадры и блокировки. Меряется клон живой истории, снимок публикации
//! (`Capture::snapshot`, как у `LiveCapture`) — после небольшой партии во
//! все или в один поток, пока прежний снимок жив, — и клон опубликованного
//! снимка (фоновые задачи панели).

use std::time::{Duration, Instant};

use prof_core::format::{BlockWriter, Level, LockOp, MAX_BLOCK_BYTES};
use prof_core::{Capture, Lane, Location, LocationId, Retention};

const THREADS: u32 = 16;
const DEPTH: u32 = 30;

/// Колсайты: 1..=DEPTH — зоны глубин, дальше — сообщение, график, кадр,
/// блокировка.
const MSG: u32 = DEPTH + 1;
const PLOT: u32 = DEPTH + 2;
const FRAME: u32 = DEPTH + 3;
const LOCK: u32 = DEPTH + 4;

struct Gen {
    writers: Vec<(BlockWriter, u64)>,
    now: Vec<u64>,
    iter: u64,
}

impl Gen {
    fn new(cap: &mut Capture) -> Self {
        let mut sys = BlockWriter::new();
        sys.begin(Vec::new(), 0, 0, 0);
        for i in 1..=LOCK {
            let loc = Location::new("site", "clone_cost.rs", i, "bench");
            sys.def_callsite(LocationId::from_raw(i), &loc);
        }
        for t in 0..THREADS {
            sys.def_thread(t + 1, u64::from(t) + 100, &format!("worker {t}"));
        }
        cap.ingest_block(&sys.finish());
        Self {
            writers: (0..THREADS).map(|_| (BlockWriter::new(), 0)).collect(),
            now: vec![1_000_000; THREADS as usize],
            iter: 0,
        }
    }

    /// `iters` итераций (по `DEPTH` вложенных зон) в потоках `threads`.
    fn run(&mut self, cap: &mut Capture, threads: std::ops::Range<u32>, iters: u64) {
        let id = LocationId::from_raw;
        for t in threads {
            let (w, seq) = &mut self.writers[t as usize];
            let mut now = self.now[t as usize];
            w.begin(Vec::new(), t + 1, *seq, 0);
            for k in 0..iters {
                let i = self.iter + k;
                for d in 1..=DEPTH {
                    w.zone_begin(now, id(d));
                    now += 20 + u64::from(d);
                }
                for _ in 1..=DEPTH {
                    now += 30;
                    w.zone_end(now, false);
                }
                if i.is_multiple_of(50) {
                    w.message(now, Level::Info, None, id(MSG), "сообщение потока");
                }
                if t == 0 {
                    w.plot(now, id(PLOT), (i % 97) as f64, false);
                    if i.is_multiple_of(100) {
                        w.frame_mark(now, id(FRAME));
                    }
                }
                if i.is_multiple_of(10) {
                    w.lock(LockOp::Obtain { shared: false }, now, id(LOCK), t % 4);
                    now += 15;
                    w.lock(LockOp::Release, now, id(LOCK), t % 4);
                }
                now += 100;
                if w.len() > MAX_BLOCK_BYTES - 8192 {
                    cap.ingest_block(&w.finish());
                    *seq += 1;
                    w.begin(Vec::new(), t + 1, *seq, 0);
                }
            }
            cap.ingest_block(&w.finish());
            *seq += 1;
            self.now[t as usize] = now;
        }
        self.iter += iters;
    }
}

/// Адрес зоны `i` глубины `d` дорожки.
fn zone_at(lane: &Lane, d: usize, i: usize) -> *const prof_core::Zone {
    lane.zones(d)
        .get(i)
        .map_or(std::ptr::null(), std::ptr::from_ref)
}

/// Зоны `x[i + dx]` и `y[i + dy]` лежат по одному адресу для всех `i`,
/// кроме хвоста (открытые части, ≤ 1024 + 64, могут быть своими).
/// `from_end` — выравнивать по концу (у `y` срезано начало), иначе по
/// началу (у `y` дописан конец).
fn assert_shared(x: &Capture, y: &Capture, from_end: bool, what: &str) {
    for (lx, ly) in x.lanes().zip(y.lanes()) {
        for d in 0..lx.depth_count().min(ly.depth_count()) {
            let (nx, ny) = (lx.zones(d).len(), ly.zones(d).len());
            let n = nx.min(ny);
            let (dx, dy) = if from_end { (nx - n, ny - n) } else { (0, 0) };
            let tail = 1024 + 64 + (nx.max(ny) - n);
            for i in (0..n.saturating_sub(tail)).step_by(97) {
                assert!(
                    std::ptr::eq(zone_at(lx, d, i + dx), zone_at(ly, d, i + dy)),
                    "{what}: поток {}, глубина {d}, зона {i} скопирована",
                    lx.thread_id()
                );
            }
        }
    }
}

#[test]
fn snapshots_share_history_by_pointer() {
    let mut cap = Capture::new();
    let mut g = Gen::new(&mut cap);
    // 16 потоков × 30 глубин × 3000 ≈ 1,4 млн зон: по 2–3 полных куска на
    // глубину.
    g.run(&mut cap, 0..THREADS, 3_000);
    let a = cap.snapshot();
    // Клон опубликованного снимка (фоновые задачи) делит всё: каждая
    // зона — по тому же адресу.
    let job = a.clone();
    for (la, lj) in a.lanes().zip(job.lanes()) {
        for d in 0..la.depth_count() {
            let n = la.zones(d).len();
            for i in [0, n / 2, n - 1] {
                assert!(
                    std::ptr::eq(zone_at(la, d, i), zone_at(lj, d, i)),
                    "клон скопировал зону"
                );
            }
        }
        assert_eq!(la.messages().len(), lj.messages().len());
        if let (Some(x), Some(y)) = (la.messages().first(), lj.messages().first()) {
            assert!(std::ptr::eq(x, y), "клон скопировал сообщения");
        }
    }
    for (sa, sj) in a.series().iter().zip(job.series()) {
        assert!(std::ptr::eq(
            sa.points().get(0).unwrap(),
            sj.points().get(0).unwrap()
        ));
    }

    // Партия в один поток: остальные дорожки следующего снимка — те же
    // целиком (и последняя зона — по тому же адресу), у изменённой общие
    // все полные куски.
    g.run(&mut cap, 0..1, 50);
    let b = cap.snapshot();
    for (la, lb) in a.lanes().zip(b.lanes()) {
        let touched = la.thread_id() == 1;
        for d in 0..la.depth_count() {
            let n = la.zones(d).len();
            if touched {
                assert!(std::ptr::eq(zone_at(la, d, 0), zone_at(lb, d, 0)));
                assert_eq!(lb.zones(d).len(), n + 50);
            } else {
                assert!(
                    std::ptr::eq(zone_at(la, d, n - 1), zone_at(lb, d, n - 1)),
                    "дорожка без новых данных скопирована"
                );
            }
        }
    }
    assert_shared(&a, &b, false, "после партии");
    assert!(std::ptr::eq(
        a.series()[0].points().get(0).unwrap(),
        b.series()[0].points().get(0).unwrap()
    ));

    // Удержание срезает начало живой истории: прежние снимки целы,
    // оставшиеся куски — общие с ними.
    let before = a.zone_count();
    let keep = cap.zone_count() / 2;
    cap.enforce(&Retention {
        max_age_ns: None,
        max_zones: Some(keep),
    });
    let c = cap.snapshot();
    assert_eq!(a.zone_count(), before, "снимок не изменился удержанием");
    assert!(c.zone_count() < b.zone_count());
    for (lb, lc) in b.lanes().zip(c.lanes()) {
        for d in 0..lb.depth_count() {
            let (nb, nc) = (lb.zones(d).len(), lc.zones(d).len());
            if nc > 0 {
                // Последняя зона живой истории — та же, что в `b`.
                assert_eq!(lb.zones(d).get(nb - 1), lc.zones(d).get(nc - 1));
            }
        }
    }
    assert_shared(&b, &c, true, "после удержания");
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort_unstable();
    v[v.len() / 2]
}

#[test]
#[ignore = "замер: release, --ignored --nocapture"]
fn clone_cost_ten_million_zones_sixteen_threads_thirty_depths() {
    let mut cap = Capture::new();
    let mut g = Gen::new(&mut cap);
    let per_thread = 10_000_000 / u64::from(THREADS * DEPTH);
    let t = Instant::now();
    g.run(&mut cap, 0..THREADS, per_thread);
    let ingest = t.elapsed();
    let m = cap.memory();
    println!(
        "история: {} зон, приём {ingest:?}; память {:.1} Б/зону (зоны {:.1}, индексы {:.1}, LOD {:.2}, текст {:.2}, прочее {:.2})",
        cap.zone_count(),
        m.total() as f64 / cap.zone_count() as f64,
        m.zones as f64 / cap.zone_count() as f64,
        m.indexes as f64 / cap.zone_count() as f64,
        m.lod as f64 / cap.zone_count() as f64,
        m.text as f64 / cap.zone_count() as f64,
        m.other as f64 / cap.zone_count() as f64,
    );

    let full: Vec<Duration> = (0..7)
        .map(|_| {
            let t = Instant::now();
            let snap = cap.clone();
            let e = t.elapsed();
            drop(snap);
            e
        })
        .collect();
    println!("клон живой истории (clone): медиана {:?}", median(full));

    // Публикация `LiveCapture`: снимок после партии во все потоки,
    // прежний снимок жив. Приём партии включает копии при записи.
    let mut published = cap.snapshot();
    let (mut snaps, mut ingests) = (Vec::new(), Vec::new());
    for _ in 0..15 {
        let t = Instant::now();
        g.run(&mut cap, 0..THREADS, 20);
        ingests.push(t.elapsed());
        let t = Instant::now();
        let snap = cap.snapshot();
        snaps.push(t.elapsed());
        published = snap;
    }
    println!(
        "публикация (snapshot), партия {} зон во все потоки: медиана {:?} (макс {:?}), приём партии медиана {:?}",
        20 * DEPTH * THREADS,
        median(snaps.clone()),
        snaps.iter().max().unwrap(),
        median(ingests),
    );

    // Публикация: партия в один поток — остальные дорожки не менялись.
    let mut snaps = Vec::new();
    for _ in 0..15 {
        g.run(&mut cap, 0..1, 20);
        let t = Instant::now();
        let snap = cap.snapshot();
        snaps.push(t.elapsed());
        published = snap;
    }
    println!(
        "публикация (snapshot), партия в один поток: медиана {:?}",
        median(snaps)
    );

    // Фоновая задача панели: клон опубликованного снимка.
    let jobs: Vec<Duration> = (0..7)
        .map(|_| {
            let t = Instant::now();
            let job = published.clone();
            let e = t.elapsed();
            drop(job);
            e
        })
        .collect();
    println!("клон опубликованного снимка: медиана {:?}", median(jobs));
    assert!(published.zone_count() > 0);
}
