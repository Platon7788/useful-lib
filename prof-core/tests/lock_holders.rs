//! Держатель ожидания в живом приёме — тот же, что по полной истории.
//!
//! Слив снимает кольца потоков в разные моменты, а блоки приходят поток за
//! потоком: «отпущена» одного потока и захват другого могут прийти позже
//! ожидания. Держатель, найденный по неполным данным, не должен
//! закрепляться. Эталон — перебор всех событий и та же история после
//! сохранения и загрузки.

use std::sync::Arc;

use prof_core::export::{Compression, RecorderOptions};
use prof_core::format::{BlockWriter, LockOp, Record, StreamInfo, kind};
use prof_core::{Capture, LocationId, Snapshot, WireBlock, export};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum E {
    Wait,
    Obtain { shared: bool },
    Release,
}

const LOCK: LocationId = LocationId::from_raw(1);

/// `(поток, начало, конец, держатель, удержаний в начале)`.
type Wait = (u32, u64, u64, Option<u32>, u32);

fn info() -> Arc<StreamInfo> {
    // Тик — наносекунда.
    Arc::new(StreamInfo {
        ns_per_tick: 1.0,
        epoch_ticks: 0,
        ..StreamInfo::default()
    })
}

fn block(stream: u32, seq: u64, events: &[(u64, u32, E)]) -> WireBlock {
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), stream, seq, 0);
    for &(t, instance, e) in events {
        match e {
            E::Wait => w.lock_wait(t, LOCK, instance, 0),
            E::Obtain { shared } => w.lock(LockOp::Obtain { shared }, t, LOCK, instance),
            E::Release => w.lock(LockOp::Release, t, LOCK, instance),
        }
    }
    WireBlock {
        stream_id: stream,
        bytes: w.finish(),
        ..WireBlock::default()
    }
}

fn waits(c: &Capture) -> Vec<(u32, Wait)> {
    let mut out: Vec<_> = c
        .locks()
        .iter()
        .flat_map(|t| {
            let instance = t.key().instance;
            t.waits().iter().map(move |w| {
                (
                    instance,
                    (w.thread_id, w.start_ns, w.end_ns, w.holder, w.holders),
                )
            })
        })
        .collect();
    out.sort_unstable();
    out
}

fn reloaded(c: &Capture) -> Capture {
    let mut file = Vec::new();
    export::save_capture(c, &mut file).unwrap();
    export::load_capture(&file).unwrap()
}

/// Слив застал поток 1 держателем (100), его «отпущена» (150) — в блоке
/// следующего слива, после блоков ждущего и настоящего держателя.
#[test]
fn hold_open_at_the_flush_is_not_pinned_as_the_holder() {
    for order in [[1, 2, 3], [2, 1, 3], [2, 3, 1], [3, 2, 1], [3, 1, 2]] {
        let mut c = Capture::new();
        type Flush<'a> = [&'a [(u64, u32, E)]; 3];
        let parts: [Flush<'_>; 2] = [
            [
                &[(100, 1, O)],
                &[(10, 1, O), (20, 1, E::Release)],
                &[(30, 1, O), (40, 1, E::Release)],
            ],
            [
                &[(150, 1, E::Release), (1_300, 1, O), (1_310, 1, E::Release)],
                &[(1_000, 1, E::Wait), (1_100, 1, O), (1_200, 1, E::Release)],
                &[(900, 1, O), (1_090, 1, E::Release)],
            ],
        ];
        for (seq, events) in parts.iter().enumerate() {
            let mut s = Snapshot::new();
            s.info = info();
            for th in order {
                s.blocks
                    .push(block(th, seq as u64, events[th as usize - 1]));
            }
            c.ingest(&s);
        }
        let want = vec![(1, (2, 1_000, 1_100, Some(3), 1))];
        assert_eq!(waits(&c), want, "порядок блоков {order:?}");
        assert_eq!(waits(&reloaded(&c)), want, "после загрузки, {order:?}");
    }
}

// ── случайные расписания ────────────────────────────────────────────────

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 8) % n
    }
}

const INSTANCES: usize = 2;

#[derive(Copy, Clone)]
enum State {
    Idle,
    Waiting,
    Holding { lock: usize },
}

/// Исполнение потоков на `RwLock`-ах: события каждого потока по времени.
/// Поток `i` появляется не раньше `born[i]`, поток 1 после первого цикла
/// молчит.
fn schedule(rng: &mut Rng, threads: usize, steps: u64) -> Vec<Vec<(u64, u32, E)>> {
    let mut log = vec![Vec::new(); threads];
    let mut state = vec![State::Idle; threads];
    // Держатели `(поток, разделяемое)` и очередь.
    let mut held: Vec<Vec<(usize, bool)>> = vec![Vec::new(); INSTANCES];
    let mut queue: Vec<std::collections::VecDeque<(usize, bool)>> =
        vec![std::collections::VecDeque::new(); INSTANCES];
    let mut t = 1_000u64;
    let quiet = steps / 10;
    let fits = |held: &[(usize, bool)], shared: bool| {
        held.is_empty() || (shared && held.iter().all(|h| h.1))
    };
    for step in 0.. {
        let closing = step >= steps;
        if closing && state.iter().all(|s| matches!(s, State::Idle)) {
            break;
        }
        let th = rng.below(threads as u64) as usize;
        t += 1 + rng.below(40);
        match state[th] {
            State::Waiting => {}
            State::Idle => {
                let born = th as u64 * steps / (2 * threads as u64);
                if closing || step < born || (th == 0 && step > quiet) {
                    continue;
                }
                let lock = rng.below(INSTANCES as u64) as usize;
                let shared = rng.below(3) == 0;
                let instance = lock as u32 + 1;
                if queue[lock].is_empty() && fits(&held[lock], shared) {
                    held[lock].push((th, shared));
                    log[th].push((t, instance, E::Obtain { shared }));
                    state[th] = State::Holding { lock };
                } else {
                    queue[lock].push_back((th, shared));
                    log[th].push((t, instance, E::Wait));
                    state[th] = State::Waiting;
                }
            }
            State::Holding { lock } => {
                let instance = lock as u32 + 1;
                held[lock].retain(|h| h.0 != th);
                log[th].push((t, instance, E::Release));
                state[th] = State::Idle;
                // Передача: иногда — в тот же момент.
                t += rng.below(3);
                while let Some(&(next, shared)) = queue[lock].front() {
                    if !fits(&held[lock], shared) {
                        break;
                    }
                    queue[lock].pop_front();
                    held[lock].push((next, shared));
                    log[next].push((t, instance, E::Obtain { shared }));
                    state[next] = State::Holding { lock };
                    t += 1 + rng.below(5);
                }
            }
        }
    }
    log
}

/// Держатели перебором по полной истории.
fn expected(log: &[Vec<(u64, u32, E)>]) -> Vec<(u32, Wait)> {
    let mut holds = Vec::new(); // (экземпляр, поток, начало, конец, разделяемое)
    let mut found = Vec::new(); // (экземпляр, поток, начало, конец)
    for (i, events) in log.iter().enumerate() {
        let th = i as u32 + 1;
        let (mut open, mut wait) = (None, None);
        for &(t, instance, e) in events {
            match e {
                E::Wait => wait = Some(t),
                E::Obtain { shared } => {
                    if let Some(start) = wait.take() {
                        found.push((instance, th, start, t));
                    }
                    open = Some((t, shared));
                }
                E::Release => {
                    let (start, shared) = open.take().unwrap();
                    holds.push((instance, th, start, t, shared));
                }
            }
        }
    }
    let mut out: Vec<_> = found
        .into_iter()
        .map(|(instance, th, start, end)| {
            let others = || holds.iter().filter(|h| h.0 == instance && h.1 != th);
            let covering: Vec<_> = others().filter(|h| h.2 <= start && h.3 > start).collect();
            let holder = covering
                .iter()
                .find(|h| !h.4)
                .or_else(|| covering.iter().max_by_key(|h| h.3))
                .copied()
                .or_else(|| {
                    others()
                        .filter(|h| h.2 > start && h.2 < end)
                        .min_by_key(|h| (h.2, h.3))
                });
            (
                instance,
                (th, start, end, holder.map(|h| h.1), covering.len() as u32),
            )
        })
        .collect();
    out.sort_unstable();
    out
}

#[derive(Copy, Clone, Debug)]
enum Delivery {
    /// Слив целиком.
    Whole,
    /// Слив порциями ([`Capture::ingest_part`]).
    Parts,
    /// Сообщения транспорта: слив — несколько снимков, целым помечен
    /// последний.
    Messages,
    /// Блоки с отмеченными границами сливов.
    Blocks,
}

fn deliver(rng: &mut Rng, log: &[Vec<(u64, u32, E)>], how: Delivery) -> Capture {
    let end = log.iter().flatten().map(|e| e.0).max().unwrap();
    let mut c = Capture::new();
    let mut head = Snapshot::new();
    head.info = info();
    c.ingest(&head);
    let mut taken = vec![0usize; log.len()];
    let mut seq = vec![0u64; log.len()];
    let mut now = 1_000;
    let jitter = end / 300;
    while taken.iter().zip(log).any(|(&n, l)| n < l.len()) {
        now += 1 + rng.below(end / 12);
        // Кольца снимаются по одному: у каждого потока свой момент.
        let mut blocks = Vec::new();
        for (i, events) in log.iter().enumerate() {
            now += rng.below(jitter);
            let to = events.partition_point(|e| e.0 <= now);
            if to > taken[i] {
                blocks.push(block(i as u32 + 1, seq[i], &events[taken[i]..to]));
                seq[i] += 1;
                taken[i] = to;
            }
        }
        for i in (1..blocks.len()).rev() {
            blocks.swap(i, rng.below(i as u64 + 1) as usize);
        }
        let mut s = Snapshot::new();
        s.info = info();
        match how {
            Delivery::Whole => {
                s.blocks = blocks;
                c.ingest(&s);
            }
            Delivery::Parts => {
                s.blocks = blocks;
                for i in 0..s.blocks.len() {
                    c.ingest_part(&s, i..i + 1);
                }
            }
            Delivery::Messages => {
                let n = blocks.len();
                for (i, b) in blocks.into_iter().enumerate() {
                    s.blocks = vec![b];
                    s.whole_flush = i + 1 == n;
                    c.ingest(&s);
                }
            }
            Delivery::Blocks => {
                c.begin_batch();
                for b in &blocks {
                    c.ingest_block(&b.bytes);
                }
            }
        }
    }
    if matches!(how, Delivery::Blocks) {
        // Последний слив закончен.
        c.begin_batch();
    }
    c
}

#[test]
fn live_holders_match_the_full_history_on_random_schedules() {
    let mut compared = 0;
    for seed in 1..=60u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let threads = 3 + rng.below(4) as usize;
        let mut log = schedule(&mut rng, threads, 1_500);
        if seed % 3 == 0 {
            // Слив длиннее окна `settle_ns` (2 с).
            log.iter_mut().flatten().for_each(|e| e.0 *= 1_000_000);
        }
        let want = expected(&log);
        compared += want.len();
        for how in [
            Delivery::Whole,
            Delivery::Parts,
            Delivery::Messages,
            Delivery::Blocks,
        ] {
            let c = deliver(&mut rng, &log, how);
            let got = waits(&c);
            assert_eq!(got.len(), want.len(), "зерно {seed}, {how:?}");
            let wrong: Vec<_> = got.iter().zip(&want).filter(|(g, w)| g != w).collect();
            assert!(
                wrong.is_empty(),
                "зерно {seed}, {how:?}: неверных {} из {}, первый (есть, надо) {:?}",
                wrong.len(),
                want.len(),
                wrong[0]
            );
            assert_eq!(waits(&reloaded(&c)), want, "загрузка, зерно {seed}");
        }
    }
    assert!(compared > 5_000, "ожиданий {compared}");
}

/// Блоки одного слива, `rounds` кругов `threads` потоков: каждый блок —
/// ожидание, захват и «отпущена»; потоки идут один за другим.
fn long_flush(threads: u32, rounds: u64) -> Snapshot {
    let mut s = Snapshot::new();
    s.info = info();
    for th in 1..=threads {
        for r in 0..rounds {
            let t = 1_000 + r * 1_000 + u64::from(th) * 10;
            s.blocks.push(block(
                th,
                r,
                &[
                    (t, 0, E::Wait),
                    (t + 4, 0, E::Obtain { shared: false }),
                    (t + 8, 0, E::Release),
                ],
            ));
        }
    }
    s
}

/// Слив оборвался или ещё идёт: снимок и сохранённый файл видят всё
/// принятое, а не только влитое.
#[test]
fn snapshot_and_file_in_the_middle_of_a_flush_have_every_wait() {
    let s = long_flush(8, 600);
    let mut c = Capture::new();
    let mut hidden = false;
    for i in 0..s.blocks.len() - 1 {
        c.ingest_part(&s, i..i + 1);
        hidden |= waits(&c).len() < i + 1;
        if i % 997 == 0 || i + 2 == s.blocks.len() {
            assert_eq!(waits(&reloaded(&c)).len(), i + 1, "файл, блоков {i}");
            assert_eq!(waits(&c.clone().snapshot()).len(), i + 1, "снимок");
        }
    }
    assert!(hidden, "иначе проверять здесь нечего");
}

/// Транспорт без границ сливов: принятое видно почти сразу, сколько бы
/// блоков ни пришло.
#[test]
fn blocks_without_flush_boundaries_do_not_stay_hidden() {
    let s = long_flush(16, 1_500);
    let mut c = Capture::new();
    let mut head = Snapshot::new();
    head.info = info();
    head.whole_flush = false;
    c.ingest(&head);
    for (i, b) in s.blocks.iter().enumerate() {
        c.ingest_block(&b.bytes);
        if i % 501 == 0 || i + 1 == s.blocks.len() {
            let hidden = i + 1 - waits(&c).len();
            assert!(hidden <= 64 + i / 8, "блок {i}: не видно {hidden}");
        }
    }
}

/// Ожиданий в сливе больше предела списка уточнения, а держатель — в
/// последних блоках: порезанный слив называет тех же, что и целый.
#[test]
fn long_flush_in_pieces_keeps_every_holder() {
    const WAITS: u64 = 70_000;
    let (mut waiter, mut holder) = (Vec::new(), Vec::new());
    for r in 0..WAITS {
        let t = 1_000 + r * 100;
        waiter.extend([
            (t + 10, 1, E::Wait),
            (t + 51, 1, E::Obtain { shared: false }),
            (t + 60, 1, E::Release),
        ]);
        holder.extend([(t, 1, E::Obtain { shared: false }), (t + 50, 1, E::Release)]);
    }
    let mut s = Snapshot::new();
    s.info = info();
    for (stream, events) in [(1, waiter), (2, holder)] {
        for (seq, part) in (0..).zip(events.chunks(600)) {
            s.blocks.push(block(stream, seq, part));
        }
    }
    for pieces in [true, false] {
        let mut c = Capture::new();
        let mut head = Snapshot::new();
        head.info = info();
        c.ingest(&head);
        if pieces {
            for i in 0..s.blocks.len() {
                c.ingest_part(&s, i..i + 1);
            }
        } else {
            for b in &s.blocks {
                c.ingest_block(&b.bytes);
            }
            c.begin_batch();
        }
        let found = waits(&c);
        assert_eq!(found.len() as u64, WAITS);
        let wrong = found.iter().filter(|w| w.1.3 != Some(2)).count();
        assert_eq!(wrong, 0, "порциями: {pieces}");
    }
}

/// Два ожидания потока, начатые в одном тике (грубые часы): держатель есть
/// у каждого.
#[test]
fn waits_of_one_tick_do_not_share_a_holder_slot() {
    let mut s = Snapshot::new();
    s.info = info();
    let one = [
        (100, 1, E::Wait),
        (100, 1, O),
        (100, 1, E::Release),
        (100, 1, E::Wait),
        (170, 1, O),
        (180, 1, E::Release),
    ];
    s.blocks.push(block(1, 0, &one));
    s.blocks
        .push(block(2, 0, &[(100, 1, O), (170, 1, E::Release)]));
    let mut c = Capture::new();
    c.ingest(&s);
    for c in [&c, &reloaded(&c)] {
        let got: Vec<_> = waits(c).iter().map(|w| (w.1.2, w.1.3)).collect();
        assert_eq!(got, [(100, Some(2)), (170, Some(2))]);
    }
}

/// Срез истории посреди слива: держатель идущего ожидания уже принят.
#[test]
fn retention_in_the_middle_of_a_flush_keeps_the_holder() {
    let part = |blocks, whole| {
        let mut s = Snapshot::new();
        s.info = info();
        s.blocks = blocks;
        s.whole_flush = whole;
        s
    };
    // Длинный хвост: принятое следующим вливается не сразу.
    let tail: Vec<_> = (0..20_000u64)
        .flat_map(|r| [(10_000 + r * 10, 1, O), (10_005 + r * 10, 1, E::Release)])
        .collect();
    let tail = (0..).zip(tail.chunks(500)).map(|(i, x)| block(1, i, x));
    let mut c = Capture::new();
    c.ingest(&part(vec![block(2, 0, &[(9_000, 2, O)])], true));
    c.ingest(&part(tail.collect(), true));
    let late = [(9_990, 1, O), (9_995, 1, E::Release), (10_012, 1, E::Wait)];
    c.ingest(&part(vec![block(3, 0, &late)], false));
    c.retain_since(10_013);
    let track = c.locks().iter().find(|t| t.key().instance == 1).unwrap();
    assert_eq!(track.ongoing_waits()[0].holder, Some(1));
}

// ── неизвестный держатель ───────────────────────────────────────────────

const O: E = E::Obtain { shared: false };

/// Блок с потерей `[from, to]` (запись `Gap`) перед событиями.
fn block_after_gap(stream: u32, seq: u64, gap: (u64, u64), events: &[(u64, u32, E)]) -> WireBlock {
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), stream, seq, 0);
    w.gap(stream, gap.0, gap.1, 2, 0);
    for &(t, instance, e) in events {
        match e {
            E::Wait => w.lock_wait(t, LOCK, instance, 0),
            E::Obtain { shared } => w.lock(LockOp::Obtain { shared }, t, LOCK, instance),
            E::Release => w.lock(LockOp::Release, t, LOCK, instance),
        }
    }
    WireBlock {
        stream_id: stream,
        bytes: w.finish(),
        ..WireBlock::default()
    }
}

type Holders = Vec<Option<u32>>;

/// Держатель каждого ожидания живьём и после загрузки — при любом порядке
/// блоков слива.
fn holders_in_any_order(blocks: &[WireBlock]) -> Vec<(Holders, Holders)> {
    let holders = |c: &Capture| waits(c).iter().map(|w| w.1.3).collect::<Vec<_>>();
    let orders = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    orders
        .map(|order| {
            let mut s = Snapshot::new();
            s.info = info();
            s.blocks = order.map(|i| blocks[i].clone()).to_vec();
            let mut c = Capture::new();
            c.ingest(&s);
            (holders(&c), holders(&reloaded(&c)))
        })
        .to_vec()
}

/// Захват держателя потерян: первый захвативший после — не он.
#[test]
fn lost_obtain_makes_the_holder_unknown() {
    let blocks = [
        // Захват на 900 потерян, видна только «отпущена».
        block_after_gap(1, 0, (800, 950), &[(1_050, 1, E::Release)]),
        block(
            2,
            0,
            &[(1_000, 1, E::Wait), (1_100, 1, O), (1_200, 1, E::Release)],
        ),
        block(3, 0, &[(1_055, 1, O), (1_090, 1, E::Release)]),
    ];
    for (live, _) in holders_in_any_order(&blocks) {
        assert_eq!(live, [None]);
    }
}

/// Потеряны и захват, и «отпущена»: о держателе говорит только сама потеря.
#[test]
fn loss_during_the_wait_makes_the_holder_unknown() {
    let blocks = [
        block_after_gap(1, 0, (800, 1_050), &[(2_000, 1, O), (2_010, 1, E::Release)]),
        block(
            2,
            0,
            &[
                (1_000, 1, E::Wait),
                (1_100, 1, O),
                (1_200, 1, E::Release),
                // Вне потери догадка остаётся.
                (1_300, 1, E::Wait),
                (1_400, 1, O),
                (1_500, 1, E::Release),
            ],
        ),
        block(
            3,
            0,
            &[
                (1_055, 1, O),
                (1_090, 1, E::Release),
                (1_310, 1, O),
                (1_390, 1, E::Release),
            ],
        ),
    ];
    for (live, _) in holders_in_any_order(&blocks) {
        assert_eq!(live, [None, Some(3)]);
    }
}

/// Поток терял события, пока числился держателем: мог отпустить и взять
/// снова. Ожидание до потери и чужое удержание — по-прежнему известны.
#[test]
fn holder_that_lost_events_is_unknown() {
    let lossy = block_after_gap(1, 1, (300, 500), &[(900, 1, E::Release)]);
    let first = block(1, 0, &[(100, 1, O)]);
    let waiter = block(
        2,
        0,
        &[
            (600, 1, E::Wait),
            (910, 1, O),
            (920, 1, E::Release),
            (950, 1, E::Wait),
            (990, 1, O),
            (995, 1, E::Release),
        ],
    );
    let other = block(
        3,
        0,
        &[(200, 1, E::Wait), (915, 1, O), (980, 1, E::Release)],
    );
    let mut c = Capture::new();
    let mut s = Snapshot::new();
    s.info = info();
    s.blocks = vec![waiter, first, lossy, other];
    c.ingest(&s);
    let got: Vec<_> = waits(&c).iter().map(|w| (w.1.1, w.1.3)).collect();
    assert_eq!(got, [(600, None), (950, Some(3)), (200, Some(1))]);
    assert_eq!(waits(&reloaded(&c)), waits(&c), "из файла — так же");
}

/// Запись началась посреди удержания: «отпущена» без захвата. Держатель
/// неизвестен — живьём и из файла.
#[test]
fn release_without_obtain_makes_the_holder_unknown() {
    let blocks = [
        block(1, 0, &[(1_050, 1, E::Release)]),
        block(
            2,
            0,
            &[(1_000, 1, E::Wait), (1_100, 1, O), (1_200, 1, E::Release)],
        ),
        block(3, 0, &[(1_055, 1, O), (1_090, 1, E::Release)]),
    ];
    for (live, file) in holders_in_any_order(&blocks) {
        assert_eq!(live, [None]);
        assert_eq!(file, [None]);
    }
}

/// Запись `LockLosses` с одним промежутком — байт в байт.
fn lost_record(stream: u8, from: u64, to: u64) -> Vec<u8> {
    let mut out = vec![kind::LOCK_LOSSES, 17, stream];
    out.extend(from.to_le_bytes());
    out.extend(to.to_le_bytes());
    out
}

/// Тот же файл глазами читателя, который записей `records` не знает (вид —
/// незнакомый): так новый файл видит старая программа, а новая — старый
/// файл, где их нет.
fn without_records(c: &Capture, records: &[Vec<u8>]) -> Capture {
    let mut file = Vec::new();
    let options = RecorderOptions {
        compression: Compression::None,
        ..RecorderOptions::default()
    };
    export::save_capture_with(c, &mut file, options).unwrap();
    for record in records {
        let found = file.windows(record.len()).enumerate();
        let at: Vec<_> = found.filter(|(_, w)| w == record).map(|x| x.0).collect();
        assert_eq!(at.len(), 1, "запись {record:?} — ровно одна");
        file[at[0]] = 0x6B;
    }
    export::load_capture(&file).unwrap()
}

/// Файл хранит места потерь: держатели вне их — как живьём. Без этих
/// записей (старый файл) история с потерями не гадает вовсе; остальное
/// читается одинаково.
#[test]
fn file_keeps_the_places_of_losses() {
    let mut lossy = BlockWriter::new();
    lossy.begin(Vec::new(), 1, 0, 3);
    lossy.lock(LockOp::Obtain { shared: false }, 100, LOCK, 2);
    let blocks = [
        WireBlock {
            stream_id: 1,
            bytes: lossy.finish(),
            ..WireBlock::default()
        },
        block(
            2,
            0,
            &[
                (1_000, 1, E::Wait),
                (1_100, 1, O),
                (1_200, 1, E::Release),
                (1_300, 2, E::Wait),
            ],
        ),
        block(
            3,
            0,
            &[
                // Захват после потери: с него всё известно.
                (950, 1, O),
                (960, 1, E::Release),
                (1_055, 1, O),
                (1_090, 1, E::Release),
                (1_110, 1, E::Wait),
                (1_210, 1, O),
            ],
        ),
    ];
    for (live, file) in holders_in_any_order(&blocks) {
        assert_eq!(live, [Some(3), Some(2)]);
        assert_eq!(file, live);
    }
    let mut c = Capture::new();
    c.ingest(&flush(blocks.to_vec()));
    let records = [lost_record(0, 0, 100), lost_record(1, 0, 100)];
    let old = without_records(&c, &records);
    let holders: Vec<_> = waits(&old).iter().map(|w| w.1.3).collect();
    assert_eq!(holders, [None, Some(2)]);
    // Места без отметки истории (файл прежнего вида) не читаются.
    let unmarked = without_records(&c, &[vec![0x6D, 2, 0, 0]]);
    assert_eq!(waits(&unmarked), waits(&old));
    let new = reloaded(&c);
    assert_eq!(old.integrity(), new.integrity());
    assert_eq!(
        (old.start_ns(), old.end_ns()),
        (new.start_ns(), new.end_ns())
    );
    let holds = |c: &Capture| {
        let tracks = c.locks().iter();
        let mut out: Vec<_> = tracks.map(|t| (t.key(), t.holds().to_vec())).collect();
        out.sort_unstable_by_key(|t| t.0);
        out
    };
    assert_eq!(holds(&old), holds(&new));
    // Повторное сохранение мест не теряет, старый файл — не выдумывает.
    assert_eq!(waits(&reloaded(&new)), waits(&c));
    assert_eq!(waits(&reloaded(&old)), waits(&old));
}

/// Потери ушли за срез истории, а после них виден исключительный захват:
/// файл, как и живой приём, гадает.
#[test]
fn file_after_the_losses_are_cut_off_still_guesses() {
    let mut lossy = BlockWriter::new();
    lossy.begin(Vec::new(), 1, 1, 3);
    lossy.lock(LockOp::Obtain { shared: false }, 500, LOCK, 2);
    lossy.lock(LockOp::Release, 510, LOCK, 2);
    let lossy = WireBlock {
        stream_id: 1,
        bytes: lossy.finish(),
        ..WireBlock::default()
    };
    let mut c = Capture::new();
    c.ingest(&flush(vec![
        block(1, 0, &[(100, 2, O), (110, 2, E::Release)]),
        lossy,
    ]));
    c.ingest(&flush(vec![
        block(1, 2, &[(6_000, 2, O), (6_010, 2, E::Release)]),
        block(2, 0, &[(1_000, 1, E::Wait), (1_100, 1, O)]),
        block(
            3,
            0,
            &[
                (950, 1, O),
                (960, 1, E::Release),
                (1_055, 1, O),
                (1_090, 1, E::Release),
            ],
        ),
    ]));
    c.retain_since(900);
    assert_eq!(c.integrity().dropped_events, 3);
    assert_eq!(waits(&c)[0].1.3, Some(3));
    assert_eq!(waits(&reloaded(&c)), waits(&c));
}

/// Транспорт выбросил блоки, но чьи и где — неизвестно: файл говорит то же,
/// что живой приём, а не «ненадёжна вся история».
#[test]
fn file_of_transport_drops_names_the_same_holders() {
    let shared = E::Obtain { shared: true };
    let mut s = flush(vec![
        block(2, 0, &[(1_000, 1, E::Wait), (1_100, 1, O)]),
        block(3, 0, &[(1_055, 1, shared), (1_090, 1, E::Release)]),
    ]);
    s.transport_dropped_blocks = 4;
    let mut c = Capture::new();
    c.ingest(&s);
    assert_eq!(waits(&c)[0].1.3, Some(3));
    let file = reloaded(&c);
    assert_eq!(file.integrity().transport_dropped_blocks, 4);
    assert_eq!(waits(&file), waits(&c));
}

/// «Отпущена» без захвата после потери, ушедшей за срез: когда удержание
/// началось, файл не знает, и держатель до неё — неизвестен, как живьём.
#[test]
fn hidden_hold_after_a_cut_off_loss_stays_unknown_in_the_file() {
    let shared = E::Obtain { shared: true };
    let mut lossy = BlockWriter::new();
    lossy.begin(Vec::new(), 1, 1, 3);
    lossy.lock(LockOp::Obtain { shared: false }, 500, LOCK, 2);
    lossy.lock(LockOp::Release, 510, LOCK, 2);
    let lossy = WireBlock {
        stream_id: 1,
        bytes: lossy.finish(),
        ..WireBlock::default()
    };
    let mut c = Capture::new();
    c.ingest(&flush(vec![
        block(1, 0, &[(100, 2, O), (110, 2, E::Release)]),
        lossy,
    ]));
    c.ingest(&flush(vec![
        block(1, 2, &[(1_050, 1, E::Release)]),
        block(2, 0, &[(1_000, 1, E::Wait), (1_040, 1, shared)]),
        block(3, 0, &[(1_010, 1, shared), (1_030, 1, E::Release)]),
    ]));
    c.retain_since(900);
    assert_eq!(waits(&c)[0].1.3, None);
    assert_eq!(waits(&reloaded(&c)), waits(&c));
}

/// Промежутков больше, чем помещается в запись.
#[test]
fn many_losses_survive_the_file() {
    let mut events = Vec::new();
    let mut lossy = Vec::new();
    for k in 0..1_000u64 {
        let t = 10_000 + k * 1_000;
        events.extend([
            (t, 1, E::Wait),
            (t + 100, 1, O),
            (t + 110, 1, E::Release),
            (t + 500, 1, E::Wait),
            (t + 600, 1, O),
            (t + 610, 1, E::Release),
        ]);
        lossy.push(block_after_gap(
            3,
            k,
            (t + 20, t + 40),
            &[
                (t + 50, 1, O),
                (t + 90, 1, E::Release),
                (t + 550, 1, O),
                (t + 590, 1, E::Release),
            ],
        ));
    }
    let mut blocks: Vec<_> = (0..)
        .zip(events.chunks(600))
        .map(|(seq, part)| block(2, seq, part))
        .collect();
    blocks.extend(lossy);
    let mut c = Capture::new();
    c.ingest(&flush(blocks));
    let live = waits(&c);
    assert_eq!(live.len(), 2_000);
    for pair in live.chunks(2) {
        assert_eq!((pair[0].1.3, pair[1].1.3), (None, Some(3)));
    }
    assert_eq!(waits(&reloaded(&c)), live);
}

/// Пауза закрывает удержание потока последним известным моментом: идущее
/// ожидание, начатое позже, на нём больше не висит.
#[test]
fn pause_reviews_the_holder_of_an_ongoing_wait() {
    let mut s = Snapshot::new();
    s.info = info();
    s.blocks = vec![
        block(2, 0, &[(50, 1, O)]),
        block(1, 0, &[(100, 1, E::Wait)]),
    ];
    let mut c = Capture::new();
    c.ingest(&s);
    let holder = |c: &Capture| c.locks()[0].ongoing_waits()[0].holder;
    assert_eq!(holder(&c), Some(2));
    s.blocks = vec![block(2, 1, &[(150, 1, E::Release)])];
    c.ingest_paused(&s);
    assert_eq!(holder(&c), None);
}

/// Первый блок потока потерян: о нём говорит только номер следующего.
#[test]
fn missing_first_block_makes_the_holder_unknown() {
    for (seq, want) in [(0, Some(3)), (1, None)] {
        let mut s = Snapshot::new();
        s.info = info();
        s.blocks = vec![
            block(1, seq, &[(1_300, 2, O)]),
            block(2, 0, &[(1_000, 1, E::Wait), (1_100, 1, O)]),
            block(3, 0, &[(1_055, 1, O), (1_090, 1, E::Release)]),
        ];
        let mut c = Capture::new();
        c.ingest(&s);
        assert_eq!(waits(&c)[0].1.3, want, "первый номер {seq}");
    }
}

/// Потерянный блок (разрыв `seq`) и блоки, пропущенные паузой, — такие же
/// потери: кто держал в это время, неизвестно.
#[test]
fn missing_and_paused_blocks_make_the_holder_unknown() {
    for paused in [false, true] {
        let part = |blocks| {
            let mut s = Snapshot::new();
            s.info = info();
            s.blocks = blocks;
            s
        };
        let mut c = Capture::new();
        let first = [(10, 2, O), (20, 2, E::Release)];
        c.ingest(&part(vec![block(1, 0, &first)]));
        let seq = if paused {
            c.ingest_paused(&part(vec![block(1, 1, &[(900, 1, O)])]));
            2
        } else {
            3
        };
        let waiter = [(1_000, 1, E::Wait), (1_100, 1, O), (1_200, 1, E::Release)];
        c.ingest(&part(vec![
            block(1, seq, &[(1_300, 2, O)]),
            block(2, 0, &waiter),
            block(3, 0, &[(1_055, 1, O), (1_090, 1, E::Release)]),
        ]));
        assert_eq!(waits(&c)[0].1.3, None, "пауза: {paused}");
    }
}

fn flush(blocks: Vec<WireBlock>) -> Snapshot {
    let mut s = Snapshot::new();
    s.info = info();
    s.blocks = blocks;
    s
}

/// О потерянном блоке говорит номер следующего, а поток молчал много
/// сливов: держатель, ставший за это время окончательным, пересматривается.
#[test]
fn loss_found_many_flushes_later_makes_the_holder_unknown() {
    let mut c = Capture::new();
    c.ingest(&flush(vec![
        block(1, 0, &[(10, 2, O), (20, 2, E::Release)]),
        block(
            2,
            0,
            &[(1_000, 1, E::Wait), (1_100, 1, O), (1_200, 1, E::Release)],
        ),
        block(3, 0, &[(1_055, 1, O), (1_090, 1, E::Release)]),
    ]));
    for seq in 1..6 {
        let t = 2_000 * seq;
        c.ingest(&flush(vec![block(
            3,
            seq,
            &[(t, 2, O), (t + 10, 2, E::Release)],
        )]));
    }
    assert_eq!(waits(&c)[0].1.3, Some(3), "потеря ещё не видна");
    // Блок 1 потока 1 потерян: там могли быть захват и «отпущена».
    c.ingest(&flush(vec![block(1, 2, &[(20_000, 2, O)])]));
    assert_eq!(waits(&c)[0].1.3, None);
}

/// Рубеж — конец истории **два** целых слива назад: «отпущена» читателя,
/// взявшая время до ожидания, приходит через слив после него. `prof_core::
/// sync` так не опаздывает — он кладёт «отпущена» в кольцо до настоящего
/// отпускания, и ждавший захватывает позже; но формат этого не требует, а
/// чужой производитель вправе писать событие после отпускания.
#[test]
fn release_two_flushes_late_still_corrects_the_holder() {
    let shared = E::Obtain { shared: true };
    let mut c = Capture::new();
    c.ingest(&flush(vec![
        block(1, 0, &[(100, 1, shared)]),
        block(
            2,
            0,
            &[(1_000, 1, E::Wait), (1_100, 1, O), (1_200, 1, E::Release)],
        ),
        block(3, 0, &[(900, 1, shared), (1_090, 1, E::Release)]),
    ]));
    let other = |seq, t| flush(vec![block(3, seq, &[(t, 2, O), (t + 10, 2, E::Release)])]);
    c.ingest(&other(1, 2_000));
    assert_eq!(waits(&c)[0].1.3, None, "«отпущена» потока 1 не пришла");
    let mut late = other(2, 3_000);
    late.blocks.push(block(1, 1, &[(150, 1, E::Release)]));
    c.ingest(&late);
    assert_eq!(waits(&c)[0].1, (2, 1_000, 1_100, Some(3), 1));
}

// ── оборванный файл ─────────────────────────────────────────────────────

fn saved(c: &Capture, compression: Compression) -> Vec<u8> {
    let mut file = Vec::new();
    let options = RecorderOptions {
        compression,
        ..RecorderOptions::default()
    };
    export::save_capture_with(c, &mut file, options).unwrap();
    file
}

/// Ожиданий с держателем в `c`; он обязан совпасть с полной историей
/// `full`.
fn known(c: &Capture, full: &[(u32, Wait)], what: &str) -> usize {
    let mut n = 0;
    for (instance, w) in waits(c) {
        let Some(holder) = w.3 else { continue };
        let same = |f: &&(u32, Wait)| f.0 == instance && (f.1.0, f.1.1, f.1.2) == (w.0, w.1, w.2);
        let truth = full.iter().find(same).unwrap();
        assert_eq!(Some(holder), truth.1.3, "{what}: ожидание {w:?}");
        n += 1;
    }
    n
}

/// Сохранённая история идёт поток за потоком: в оборванном файле нет
/// событий целых потоков. Где бы он ни кончился — и на границе кадров, —
/// он неполон, а названный держатель верен. То же после повторного
/// сохранения.
#[test]
fn cut_file_is_incomplete_and_names_no_wrong_holder() {
    let mut named = 0;
    for seed in 1..=4u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let log = schedule(&mut rng, 5, 600);
        let full = expected(&log);
        let c = deliver(&mut rng, &log, Delivery::Whole);
        for compression in [Compression::None, RecorderOptions::default().compression] {
            let file = saved(&c, compression);
            let whole = export::load_capture(&file).unwrap();
            assert!(whole.integrity().is_complete());
            assert_eq!(waits(&whole), full);
            let header = StreamInfo::decode(&file).unwrap().1;
            // Обрыв сразу за заголовком от пустой записи не отличить.
            for cut in (header + 1..file.len()).step_by(13) {
                let what = format!("зерно {seed}, {compression:?}, {cut} из {}", file.len());
                let part = export::load_capture(&file[..cut]).unwrap();
                assert!(!part.integrity().is_complete(), "{what}");
                named += known(&part, &full, &what);
                let again = reloaded(&part);
                assert!(!again.integrity().is_complete(), "{what}, повторно");
                assert_eq!(waits(&again), waits(&part), "{what}, повторно");
                for c in [&part, &again] {
                    let mut ongoing = c.locks().iter().flat_map(|t| t.ongoing_waits());
                    assert!(ongoing.all(|w| w.holder.is_none()), "{what}, идущие");
                }
            }
        }
    }
    assert!(named > 1_000, "бесспорные держатели остались: {named}");
}

/// Обрыв на каждом байте файла с потерями, на обоих входах загрузки:
/// видимый держатель, терявший события, и догадка — неизвестны.
#[test]
fn cut_file_with_losses_names_no_wrong_holder() {
    let mut c = Capture::new();
    c.ingest(&flush(vec![
        // Поток 4 держал в начале ожидания, но мог и отпустить.
        block_after_gap(4, 0, (850, 870), &[(880, 2, O), (890, 2, E::Release)]),
        block(
            2,
            0,
            &[(900, 1, E::Wait), (1_000, 1, O), (1_010, 1, E::Release)],
        ),
        block(3, 0, &[(920, 1, O), (930, 1, E::Release)]),
        block(5, 0, &[(800, 3, O), (1_000, 3, E::Release)]),
        block(6, 0, &[(900, 3, E::Wait), (1_005, 3, O)]),
    ]));
    let full = waits(&c);
    let file = saved(&c, Compression::None);
    let limits = export::LoadLimits::UNLIMITED;
    let mut named = 0;
    for cut in StreamInfo::decode(&file).unwrap().1 + 1..file.len() {
        let part = export::load_capture(&file[..cut]).unwrap();
        assert!(!part.integrity().is_complete(), "{cut}");
        named += known(&part, &full, &format!("{cut} из {}", file.len()));
        let limited = export::load_capture_with(&file[..cut], limits, |_| true).unwrap();
        assert_eq!(limited.integrity(), part.integrity(), "{cut}");
        assert_eq!(waits(&limited), waits(&part), "{cut}");
    }
    assert!(named > 0);
}

/// Чего обрыв не касается: файл без отметки (старый) и запись как есть
/// читаются без футера как раньше. Остановка потребителем на сохранённой
/// истории — тот же обрыв.
#[test]
fn only_a_saved_history_needs_the_footer() {
    let c = {
        let mut c = Capture::new();
        c.ingest(&flush(vec![
            block(2, 0, &[(1_000, 1, E::Wait), (1_100, 1, O)]),
            block(3, 0, &[(1_055, 1, O), (1_090, 1, E::Release)]),
        ]));
        c
    };
    let mut file = saved(&c, Compression::None);
    let end = prof_core::format::read_footer(&file).unwrap().index_offset;
    let holder = |c: &Capture| (waits(c)[0].1.3, c.integrity().is_complete());
    assert_eq!(
        holder(&export::load_capture(&file).unwrap()),
        (Some(3), true)
    );
    let cut = export::load_capture(&file[..end]).unwrap();
    assert_eq!(holder(&cut), (None, false));

    let mut stopped = Capture::new();
    let mut blocks = 0;
    let more = |_: &Capture| {
        blocks += 1;
        blocks < 2
    };
    // Футер цел — остановились сами.
    assert_eq!(stopped.ingest_stream_while(&file, more), Ok(false));
    assert_eq!(holder(&stopped), (None, false));

    // Кадр индекса цел, испорчен или оборван только футер: события все.
    for keep in [file.len() - 1, file.len() - 32] {
        let no_footer = export::load_capture(&file[..keep]).unwrap();
        assert_eq!(holder(&no_footer), (Some(3), false), "{keep}");
        assert_eq!(holder(&reloaded(&no_footer)), (Some(3), false), "{keep}");
    }

    let mark = [0x6D, 2, 0, 0];
    let at = file.windows(4).position(|w| w == mark).unwrap();
    file[at] = 0x6B;
    let old = export::load_capture(&file[..end]).unwrap();
    assert_eq!(holder(&old), (Some(3), true));

    let mut rec = export::StreamRecorder::in_memory(&info(), RecorderOptions::default());
    rec.push(&flush(vec![
        block(2, 0, &[(1_000, 1, E::Wait), (1_100, 1, O)]),
        block(3, 0, &[(1_055, 1, O), (1_090, 1, E::Release)]),
    ]));
    rec.flush().unwrap();
    let raw = export::load_capture(rec.bytes()).unwrap();
    assert_eq!(holder(&raw), (Some(3), true));
    // И после сохранённой истории в той же: отметка — о своём файле.
    let mut both = Capture::new();
    both.ingest_stream(&saved(&c, Compression::None)).unwrap();
    both.ingest_stream(rec.bytes()).unwrap();
    assert!(both.integrity().is_complete());
    // Обрыв посреди кадра виден и у неё — на обоих входах загрузки.
    let torn = &rec.bytes()[..rec.bytes().len() - 1];
    let limits = export::LoadLimits::UNLIMITED;
    assert!(
        !export::load_capture(torn)
            .unwrap()
            .integrity()
            .is_complete()
    );
    let torn = export::load_capture_with(torn, limits, |_| true).unwrap();
    assert_eq!(torn.integrity().malformed_records, 1);
}

/// Записи блоков файла, какими их видит загрузка: до первой нечитаемой в
/// блоке. Ключ — поток и запись со временем.
fn readable(file: &[u8]) -> std::collections::HashSet<String> {
    let from = StreamInfo::decode(file).unwrap().1;
    let to = prof_core::format::read_footer(file).map_or(file.len(), |f| f.index_offset);
    let (mut out, mut scratch) = (std::collections::HashSet::new(), Vec::new());
    let _ = prof_core::format::scan_stream_while(&file[from..to], &mut scratch, |item| {
        if let prof_core::format::StreamItem::Block { bytes, .. } = item
            && let Ok(reader) = prof_core::format::BlockReader::new(bytes)
        {
            let header = reader.header();
            out.insert(format!("{header:?}"));
            for r in reader.map_while(Result::ok) {
                out.insert(format!("{} {r:?}", header.stream_id));
            }
        }
        true
    });
    out
}

/// Порча без обрыва: футер цел, а середина файла не читается. Каждый
/// названный держатель верен, и файл неполон — в кадрах и сегментах.
///
/// Контрольной суммы у блоков нет, и порченый байт бывает правдоподобен:
/// запись читается, но с другим временем или потоком. Это уже другая
/// история, и её держатель верен для неё. Такие случаи отличает сверка
/// самих записей: проверяются все файлы, где каждая прочитанная запись —
/// из целого.
#[test]
fn damaged_file_with_a_footer_names_no_wrong_holder() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let log = schedule(&mut rng, 5, 600);
    let full = expected(&log);
    let c = deliver(&mut rng, &log, Delivery::Whole);
    for compression in [Compression::None, RecorderOptions::default().compression] {
        let mut file = saved(&c, compression);
        let from = StreamInfo::decode(&file).unwrap().1;
        let to = prof_core::format::read_footer(&file).unwrap().index_offset;
        let whole = readable(&file);
        let (mut damaged, mut forged, mut silent) = (0, 0, 0);
        for at in (from..to).step_by(7) {
            // Вид записи или длина — на такой, какого не бывает.
            let old = std::mem::replace(&mut file[at], 0xFF);
            let part = export::load_capture(&file).ok();
            // Незнакомый вид записи пропускается по длине — так новый файл
            // читают старые программы; контрольной суммы у блока нет, и
            // такая порча не видна (SPEC, §3.5).
            silent += usize::from(
                part.as_ref()
                    .is_some_and(|p| p.integrity().malformed_records == 0),
            );
            if let Some(part) = part
                && part.integrity().malformed_records > 0
            {
                assert!(!reloaded(&part).integrity().is_complete());
                if !readable(&file).is_subset(&whole) {
                    forged += 1;
                    file[at] = old;
                    continue;
                }
                damaged += 1;
                for (instance, w) in waits(&part) {
                    let same = |f: &&(u32, Wait)| {
                        f.0 == instance && (f.1.0, f.1.1, f.1.2) == (w.0, w.1, w.2)
                    };
                    let Some(holder) = w.3 else { continue };
                    let truth = full.iter().find(same).unwrap();
                    assert_eq!(Some(holder), truth.1.3, "{compression:?} {at}: {w:?}");
                }
            }
            file[at] = old;
        }
        println!("{compression:?}: порчи {damaged}, подделок {forged}, незамечено {silent}");
        assert!(
            damaged > 10,
            "{compression:?}: {damaged}, подделок {forged}"
        );
    }
}

/// Блок потока выпал из сохранённой истории целиком: о нём говорит только
/// номер следующего, и места потерь, загруженные из файла, этого не
/// скрывают.
#[test]
fn hole_in_a_saved_history_is_damage() {
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.saved_history(false, 0);
    w.lock_losses(7, [(1, 2)]);
    let mut c = Capture::new();
    let mut rec = export::StreamRecorder::in_memory(&info(), RecorderOptions::default());
    rec.push(&flush(vec![
        WireBlock {
            stream_id: 0,
            bytes: w.finish(),
            ..WireBlock::default()
        },
        block(1, 0, &[(10, 2, O), (20, 2, E::Release)]),
        block(1, 2, &[(5_000, 2, O)]),
        block(2, 0, &[(1_000, 1, E::Wait), (1_100, 1, O)]),
        block(3, 0, &[(1_055, 1, O), (1_090, 1, E::Release)]),
    ]));
    let file = rec.finish().unwrap();
    // Футер записи в память читается: смещения — от начала файла.
    assert!(prof_core::format::read_footer(&file).is_some());
    assert_eq!(c.ingest_stream_while(&file, |_| true), Ok(true));
    assert_eq!(waits(&c)[0].1.3, None);
    assert!(c.integrity().malformed_records > 0);
    assert!(reloaded(&c).integrity().malformed_records > 0);
}

/// Оборванная история остаётся такой и после пересохранения: держатель,
/// чья «отпущена» не дошла, не назван и там, хотя обрыв его закрыл.
#[test]
fn damage_is_remembered_by_the_next_file() {
    let mut c = Capture::new();
    c.ingest(&flush(vec![
        block(2, 0, &[(1_000, 1, E::Wait), (1_100, 1, O)]),
        block(3, 0, &[(900, 1, O)]),
        block(6, 0, &[(950, 2, O)]),
        block(5, 0, &[(1_000, 2, E::Wait)]),
    ]));
    // Идущее: открытого держателя обрыв мог лишить «отпущена».
    let ongoing = |c: &Capture| {
        let mut all = c.locks().iter().flat_map(|t| t.ongoing_waits());
        all.next().unwrap().holder
    };
    assert_eq!(ongoing(&c), Some(6));
    let file = saved(&c, Compression::None);
    let end = prof_core::format::read_footer(&file).unwrap().index_offset;
    let part = export::load_capture(&file[..end]).unwrap();
    assert_eq!(waits(&part)[0].1.3, None);
    assert_eq!(waits(&reloaded(&part))[0].1.3, None);
    assert_eq!(ongoing(&part), None);
    assert_eq!(ongoing(&reloaded(&part)), None);
}

/// Пауза выбросила «отпущена» читателя, и больше его поток не писал —
/// только его выброшенный блок и говорит, что держал он дольше видимого.
/// Поток, появившийся и пропавший за время паузы, — тоже.
#[test]
fn paused_block_is_a_loss_even_if_it_is_the_last_one() {
    let shared = E::Obtain { shared: true };
    let exit = |stream, seq, events: &[(u64, bool)]| {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), stream, seq, 0);
        for &(t, obtain) in events {
            let op = if obtain {
                LockOp::Obtain { shared: true }
            } else {
                LockOp::Release
            };
            w.lock(op, t, LOCK, 1);
        }
        w.thread_exit(stream);
        WireBlock {
            stream_id: stream,
            bytes: w.finish(),
            ..WireBlock::default()
        }
    };
    let mut c = Capture::new();
    c.ingest(&flush(vec![
        block(4, 0, &[(50, 1, shared)]),
        block(3, 0, &[(80, 1, shared), (200, 1, E::Release)]),
        block(2, 0, &[(100, 1, E::Wait)]),
    ]));
    c.ingest_paused(&flush(vec![exit(4, 1, &[(490, false)])]));
    c.ingest(&flush(vec![block(2, 1, &[(500, 1, O)])]));
    assert_eq!(waits(&c)[0].1.3, None);
    assert_eq!(waits(&reloaded(&c))[0].1.3, None);

    // Держал с до подключения: о захвате не говорит ничто, об «отпущена» —
    // выброшенный блок. А взятое за паузу прежних ожиданий не касается.
    for (paused, want) in [
        (vec![(490, false)], None),
        (vec![(700, true), (950, false)], Some(3)),
    ] {
        let mut c = Capture::new();
        c.ingest(&flush(vec![
            block(4, 0, &[(400, 2, O), (410, 2, E::Release)]),
            block(3, 0, &[(80, 1, shared), (200, 1, E::Release)]),
            block(
                2,
                0,
                &[(100, 1, E::Wait), (500, 1, shared), (510, 1, E::Release)],
            ),
        ]));
        c.ingest_paused(&flush(vec![exit(4, 1, &paused)]));
        c.ingest(&flush(vec![block(3, 1, &[(2_000, 2, O)])]));
        assert_eq!(waits(&c)[0].1.3, want);
        assert_eq!(waits(&reloaded(&c))[0].1.3, want);
    }

    // За паузу взял ещё раз и отпустил дважды: вторая «отпущена» — о том,
    // что держал с до подключения.
    let mut c = Capture::new();
    c.ingest(&flush(vec![
        block(4, 0, &[(400, 2, O), (410, 2, E::Release)]),
        block(3, 0, &[(80, 1, shared), (200, 1, E::Release)]),
        block(2, 0, &[(100, 1, E::Wait)]),
    ]));
    let twice = [(700, true), (750, false), (950, false)];
    c.ingest_paused(&flush(vec![exit(4, 1, &twice)]));
    c.ingest(&flush(vec![block(2, 1, &[(1_000, 1, O)])]));
    assert_eq!(waits(&c)[0].1.3, None);

    // Поток появился за паузу и продолжил после неё: до паузы он ничего не
    // терял.
    let mut c = Capture::new();
    let mut first = BlockWriter::new();
    first.begin(Vec::new(), 4, 0, 0);
    first.lock(LockOp::Obtain { shared: true }, 600, LOCK, 1);
    c.ingest_paused(&flush(vec![WireBlock {
        stream_id: 4,
        bytes: first.finish(),
        ..WireBlock::default()
    }]));
    c.ingest(&flush(vec![
        block(3, 0, &[(300, 1, shared), (310, 1, E::Release)]),
        block(
            2,
            0,
            &[(200, 1, E::Wait), (500, 1, O), (510, 1, E::Release)],
        ),
        block(4, 1, &[(2_000, 2, O)]),
    ]));
    assert_eq!(waits(&c)[0].1.3, Some(3));

    // Первые блоки потока потеряны, а принятый выброшен паузой.
    for (seq, want) in [(0, Some(3)), (2, None)] {
        let mut c = Capture::new();
        c.ingest_paused(&flush(vec![exit(4, seq, &[(600, true)])]));
        c.ingest(&flush(vec![
            block(3, 0, &[(300, 1, shared), (310, 1, E::Release)]),
            block(2, 0, &[(200, 1, E::Wait), (500, 1, O)]),
        ]));
        assert_eq!(waits(&c)[0].1.3, want);
    }

    // Два выброшенных блока: держал и между ними.
    for blocks in [
        vec![exit(4, 0, &[(90, true), (490, false)])],
        vec![exit(4, 0, &[(90, true)]), exit(4, 1, &[(490, false)])],
    ] {
        let mut c = Capture::new();
        c.ingest(&flush(vec![block(3, 0, &[(10, 2, O)])]));
        c.ingest_paused(&flush(blocks));
        c.ingest(&flush(vec![
            block(3, 1, &[(300, 1, shared), (310, 1, E::Release)]),
            block(2, 0, &[(200, 1, E::Wait), (500, 1, O)]),
        ]));
        assert_eq!(waits(&c)[0].1.3, None);
    }
}

/// Случайный эталон через весь приём: подключение посреди удержаний, пауза
/// в случайные сливы, два экземпляра, поток с сотнями коротких чтений, срез
/// и файл — целый, оборванный и поверх него живой приём. Назван либо
/// настоящий держатель, либо никто; идущие ожидания — тоже.
#[test]
fn pause_attach_and_file_name_no_wrong_holder() {
    let rounds = std::env::var("PROF_HOLDER_ROUNDS").ok();
    let rounds = rounds.and_then(|r| r.parse().ok()).unwrap_or(300u64);
    // Режимы: [всё подряд, без пауз и подключений, ещё и без замолчавшего];
    // [живьём, файл, обрыв]: ожиданий, без держателя.
    let mut seen = [[[0u32; 2]; 3]; 3];
    for seed in 1..=rounds {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let threads = 3 + rng.below(3) as usize;
        let mode = (seed % 3) as usize;
        let mut log = schedule(&mut rng, threads, 300);
        // Время реже: между событиями помещаются короткие чтения.
        log.iter_mut().flatten().for_each(|e| e.0 *= 1_000);
        shorten_writers(&mut log);
        if seed % 2 == 0 {
            log.push(short_reads(&log));
        }
        let end = log.iter().flatten().map(|e| e.0).max().unwrap();
        let begin = 1_000_000 + if mode == 0 { rng.below(end / 8) } else { 0 };
        // Поток 1 рано замолкает; его последняя «отпущена» потеряна, и
        // сказать о том некому.
        let mut sent = log.clone();
        let mute = mode < 2 && seed % 2 == 0 && matches!(sent[0].last(), Some((_, _, E::Release)));
        if mute {
            sent[0].pop();
        }
        let mut taken: Vec<_> = (sent.iter())
            .map(|l| l.partition_point(|e| e.0 < begin))
            .collect();
        let mut c = Capture::new();
        let mut seq = vec![0u64; log.len()];
        let mut now = begin;
        let mut paused = false;
        let mut run = Run {
            log: &log,
            begin,
            mute,
            pauses: Vec::new(),
        };
        while now < end {
            let before = now;
            now += 1 + rng.below(end / 12);
            paused = mode == 0 && now < end && rng.below(4) == 0;
            let mut blocks = Vec::new();
            for (i, events) in sent.iter().enumerate() {
                let to = events.partition_point(|e| e.0 <= now);
                if to > taken[i] {
                    blocks.push(block(i as u32 + 1, seq[i], &events[taken[i]..to]));
                    seq[i] += 1;
                    taken[i] = to;
                }
            }
            for i in (1..blocks.len()).rev() {
                blocks.swap(i, rng.below(i as u64 + 1) as usize);
            }
            if paused {
                run.pauses.push((before, now));
                c.ingest_paused(&flush(blocks));
            } else {
                c.ingest(&flush(blocks));
            }
            if rng.below(4) == 0 {
                c.retain_since(now.saturating_sub(rng.below(end / 4)));
            }
            run.check(&c, now, &format!("зерно {seed}, {now}"));
        }
        assert!(!paused);
        for _ in 0..3 {
            c.ingest(&flush(Vec::new()));
        }
        let file = saved(&c, Compression::None);
        let from = StreamInfo::decode(&file).unwrap().1;
        let to = prof_core::format::read_footer(&file).unwrap().index_offset;
        let cut = from + rng.below((to - from) as u64) as usize;
        let mut histories = vec![(0, c), (1, export::load_capture(&file).unwrap())];
        if let Ok(part) = export::load_capture(&file[..cut]) {
            histories.push((2, part));
        }
        for (kind, c) in &histories {
            let what = format!("зерно {seed}, история {kind}");
            let [all, unknown] = run.check(c, now, &what);
            seen[mode][*kind][0] += all;
            seen[mode][*kind][1] += unknown;
        }
    }
    println!("[ожиданий, неизвестных] живьём, файл, обрыв: {seen:?}");
    // Ничего не потеряно — известны все, кто не ушёл за срез.
    assert_eq!(seen[2][0][1], 0, "{seen:?}");
    let [live, file, _] = seen[0];
    assert!(u64::from(live[0]) > rounds);
    assert!(
        live[1] * 4 < live[0] * 3 && file[1] * 4 < file[0] * 3,
        "{seen:?}"
    );
}

/// Расписание и то, что из него записано.
struct Run<'a> {
    log: &'a [Vec<(u64, u32, E)>],
    /// Начало записи.
    begin: u64,
    /// Поток 1 замолчал: его последняя «отпущена» потеряна молча.
    mute: bool,
    /// Паузы: от (не включая) и до.
    pauses: Vec<(u64, u64)>,
}

impl Run<'_> {
    /// Сверить держателей истории, принятой до `until`: `[ожиданий, без
    /// держателя]`.
    fn check(&self, c: &Capture, until: u64, what: &str) -> [u32; 2] {
        let mut seen = [0; 2];
        for track in c.locks() {
            let instance = track.key().instance;
            let holds = holds_of(self.log, instance);
            // Последнее удержание замолчавшего кончилось, но не на вид.
            let last = self.log[0].last().map(|e| e.0);
            let muted = |h: &(u32, u64, u64, bool)| {
                self.mute && h.0 == 1 && Some(h.2) == last && h.2 <= until
            };
            // Захвачено до начала записи, а «отпущена» не было: не видно
            // ничем, и верен ответ без такого удержания.
            let visible: Vec<_> = (holds.iter())
                .filter(|h| h.1 >= self.begin || h.2 <= until && !muted(h))
                .copied()
                .collect();
            let received = |t: u64| {
                t >= self.begin && t <= until && !self.pauses.iter().any(|p| p.0 < t && t <= p.1)
            };
            // Замолчавшего не сменил никто, о ком известно.
            let still = holds.iter().find(|h| muted(h)).is_some_and(|m| {
                let other = |h: &(u32, u64, u64, bool)| h.0 != 1 && !(h.3 && m.3) && h.1 > m.1;
                !holds.iter().any(|h| other(h) && received(h.1))
            });
            for w in track.waits().iter().chain(track.ongoing_waits()) {
                seen[0] += 1;
                let Some(holder) = w.holder else {
                    seen[1] += 1;
                    continue;
                };
                let end = if w.is_ongoing() { until + 1 } else { w.end_ns };
                let want = real_holders(&holds, w.thread_id, w.start_ns, end);
                let shown = real_holders(&visible, w.thread_id, w.start_ns, end);
                assert!(
                    want.contains(&holder)
                        || shown.contains(&holder)
                        || w.is_ongoing() && holder == 1 && still,
                    "{what}, {instance}: {w:?}, на деле {want:?}, видно {shown:?}"
                );
            }
        }
        seen
    }
}

/// Исключительные удержания, за которыми никто не ждал, — короче 128 нс,
/// как чтения: писатель оказывается за сотнями чтений своего класса.
fn shorten_writers(log: &mut [Vec<(u64, u32, E)>]) {
    let waits: Vec<_> = (log.iter().flatten())
        .filter(|e| matches!(e.2, E::Wait))
        .map(|e| (e.0, e.1))
        .collect();
    for events in log {
        for i in 1..events.len() {
            let (from, instance, e) = events[i - 1];
            let to = events[i].0;
            if matches!(e, E::Obtain { shared: false })
                && !(waits.iter()).any(|w| w.1 == instance && w.0 >= from && w.0 <= to)
            {
                events[i].0 = from + 60;
            }
        }
    }
}

/// Поток коротких чтений там, где экземпляр 1 читают или не держат, но не
/// ждут исключительно: сотни на одно длинное чтение.
fn short_reads(log: &[Vec<(u64, u32, E)>]) -> Vec<(u64, u32, E)> {
    let mut all: Vec<_> = log.iter().flatten().filter(|e| e.1 == 1).copied().collect();
    // Передача без паузы: сначала «отпущена», потом захват того же тика.
    all.sort_by_key(|e| (e.0, !matches!(e.2, E::Release)));
    let (mut readers, mut exclusive, mut waiting) = (0u32, false, 0u32);
    let mut out = Vec::new();
    for pair in all.windows(2) {
        match pair[0].2 {
            E::Wait => waiting += 1,
            E::Obtain { shared } => {
                exclusive = !shared;
                readers += u32::from(shared);
                waiting = waiting.saturating_sub(1);
            }
            E::Release if exclusive => exclusive = false,
            E::Release => readers -= 1,
        }
        if exclusive || (readers == 0 && waiting > 0) {
            continue;
        }
        let (from, to) = (pair[0].0 + 10, pair[1].0);
        for t in (from..to.saturating_sub(40)).step_by(50) {
            out.push((t, 1, E::Obtain { shared: true }));
            out.push((t + 30, 1, E::Release));
        }
    }
    out
}

/// Удержания `instance`: (поток, начало, конец, разделяемое).
fn holds_of(log: &[Vec<(u64, u32, E)>], instance: u32) -> Vec<(u32, u64, u64, bool)> {
    let mut holds = Vec::new();
    for (i, events) in log.iter().enumerate() {
        let mut open = None;
        for &(t, _, e) in events.iter().filter(|e| e.1 == instance) {
            match e {
                E::Wait => {}
                E::Obtain { shared } => open = Some((t, shared)),
                E::Release => {
                    let (from, shared) = open.take().unwrap();
                    holds.push((i as u32 + 1, from, t, shared));
                }
            }
        }
    }
    holds
}

/// Кто держал, пока поток ждал: исключительный держатель в начале;
/// отпустившие последними читатели; первый захвативший после.
fn real_holders(holds: &[(u32, u64, u64, bool)], waiter: u32, start: u64, end: u64) -> Vec<u32> {
    let others = || holds.iter().filter(|h| h.0 != waiter);
    let covering = || others().filter(|h| h.1 <= start && h.2 > start);
    if let Some(h) = covering().find(|h| !h.3) {
        return vec![h.0];
    }
    if let Some(last) = covering().map(|h| h.2.min(end)).max() {
        let last = covering().filter(|h| h.2.min(end) == last);
        return last.map(|h| h.0).collect();
    }
    let next = || others().filter(|h| h.1 > start && h.1 < end);
    let first = next().map(|h| h.1).min();
    next().filter(|h| Some(h.1) == first).map(|h| h.0).collect()
}

/// Каждая «отпущена» без захвата переживает файл: он называет тех же, что
/// и живой приём, а слитые — скрывают в нём не меньше.
#[test]
fn file_keeps_every_hidden_release() {
    for hidden in [2, 40] {
        let mut c = Capture::new();
        let (mut a, mut b, mut d) = (Vec::new(), Vec::new(), Vec::new());
        for k in 0..200u64 {
            let t = 1_000 + k * 1_000;
            b.extend([(t, 1, E::Obtain { shared: true }), (t + 100, 1, E::Release)]);
            a.extend([
                (t + 10, 1, E::Wait),
                (t + 110, 1, O),
                (t + 200, 1, E::Release),
            ]);
            if k % (200 / hidden) == 0 {
                d.push((t + 105, 1, E::Release));
            }
        }
        c.ingest(&flush(vec![
            block(1, 0, &a),
            block(3, 0, &b),
            block(4, 0, &d),
        ]));
        let live = waits(&c);
        let file = waits(&reloaded(&c));
        let known = |w: &[(u32, Wait)]| w.iter().filter(|w| w.1.3.is_some()).count();
        assert_eq!(live.len(), 200);
        assert!(
            known(&live) >= if hidden == 2 { 198 } else { 60 },
            "{hidden}: {}",
            known(&live)
        );
        assert_eq!(file, live, "{hidden}");
        assert_eq!(waits(&reloaded(&reloaded(&c))), file, "{hidden}, повторно");
    }
}

/// Служебные записи сохранения действуют только в системном потоке файла:
/// в живом приёме и в чужом потоке они ничего не значат.
#[test]
fn saved_records_outside_a_file_are_ignored() {
    for stream in [0, 9] {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), stream, 0, 0);
        w.saved_history(true, 5_000);
        w.lock_losses(3, [(0, 10_000)]);
        let mark = WireBlock {
            stream_id: stream,
            bytes: w.finish(),
            ..WireBlock::default()
        };
        let events = [
            block(2, 0, &[(1_000, 1, E::Wait), (1_100, 1, O)]),
            block(3, 0, &[(1_055, 1, O), (1_090, 1, E::Release)]),
        ];
        let mut blocks = vec![mark];
        blocks.extend(events);
        let mut live = Capture::new();
        live.ingest(&flush(blocks.clone()));
        assert_eq!(waits(&live)[0].1.3, Some(3), "живьём, поток {stream}");
        assert!(live.integrity().is_complete());
        if stream != 0 {
            let options = RecorderOptions::default();
            let mut rec = export::StreamRecorder::in_memory(&info(), options);
            rec.push(&flush(blocks));
            let raw = export::load_capture(&rec.finish().unwrap()).unwrap();
            assert_eq!(waits(&raw)[0].1.3, Some(3), "из файла, поток {stream}");
        }
    }
}

/// Замолчавший поток, чья «отпущена» потеряна, не воскресает ни срезом, ни
/// сохранением.
#[test]
fn file_of_a_cut_history_does_not_revive_a_replaced_hold() {
    for shared in [false, true] {
        let mut c = Capture::new();
        c.ingest(&flush(vec![
            block(4, 0, &[(10, 1, E::Obtain { shared })]),
            block(3, 0, &[(50, 1, O), (60, 1, E::Release)]),
            block(5, 0, &[(90, 1, O), (150, 1, E::Release)]),
            block(1, 0, &[(80, 1, E::Wait)]),
            block(2, 0, &[(120, 1, E::Wait)]),
        ]));
        c.retain_since(100);
        c.ingest(&flush(vec![
            block(1, 1, &[(200, 1, O), (210, 1, E::Release)]),
            block(2, 1, &[(220, 1, O)]),
        ]));
        let holders = |c: &Capture| waits(c).iter().map(|w| w.1.3).collect::<Vec<_>>();
        assert_eq!(holders(&c), [Some(5), Some(5)]);
        assert_eq!(holders(&reloaded(&c)), [None, Some(5)]);
    }
}

/// Держатель ушёл за срез: живой приём его помнит, а файл — нет, и не
/// выдаёт за него первого захватившего после.
#[test]
fn file_of_a_cut_history_does_not_guess_across_the_cut() {
    let mut c = Capture::new();
    let shared = E::Obtain { shared: true };
    c.ingest(&flush(vec![
        block(4, 0, &[(900, 1, shared), (1_020, 1, E::Release)]),
        block(2, 0, &[(1_000, 1, E::Wait), (1_100, 1, O)]),
        block(3, 0, &[(1_055, 1, shared), (1_090, 1, E::Release)]),
    ]));
    for seq in 1..4 {
        c.ingest(&flush(vec![block(3, seq, &[(2_000 * seq, 2, O)])]));
    }
    c.retain_since(1_050);
    assert_eq!(waits(&c)[0].1.3, Some(4));
    assert_eq!(waits(&reloaded(&c))[0].1.3, None);
}

/// Отметка истории и места потерь — в первом же блоке, до событий: обрыв
/// файла их не отрежет.
#[test]
fn marks_of_a_saved_history_come_first() {
    let mut c = Capture::new();
    c.ingest(&flush(vec![block_after_gap(
        4,
        0,
        (850, 870),
        &[(880, 2, O), (890, 2, E::Release)],
    )]));
    let file = saved(&c, Compression::None);
    let from = StreamInfo::decode(&file).unwrap().1;
    let mut first = Vec::new();
    let mut scratch = Vec::new();
    prof_core::format::scan_stream_while(&file[from..], &mut scratch, |item| {
        if let prof_core::format::StreamItem::Block { bytes, .. } = item {
            first = bytes.to_vec();
        }
        false
    })
    .unwrap();
    let reader = prof_core::format::BlockReader::new(&first).unwrap();
    assert_eq!(reader.header().stream_id, 0);
    let records: Vec<_> = reader.map(|r| r.unwrap()).collect();
    assert!(matches!(records[0], Record::SavedHistory { .. }));
    assert!(matches!(records[1], Record::LockLosses { .. }));
}

/// Ожидание и удержание ещё идут: окна выводов кончаются концом истории, а
/// не служебным «ещё не кончилось».
#[test]
fn insights_about_ongoing_locks_point_inside_the_history() {
    use prof_core::insights::{self, Budgets, InsightKind};
    const MS: u64 = 1_000_000;
    let mut c = Capture::new();
    c.ingest(&flush(vec![
        block(2, 0, &[(MS / 2, 1, O)]),
        block(1, 0, &[(MS, 1, E::Wait)]),
        block(3, 0, &[(2 * MS, 2, O), (100 * MS, 2, E::Release)]),
    ]));
    let report = insights::run(&c, &Budgets::default(), None);
    let ranges = |kind| {
        let found = report.of_kind(kind).flat_map(|i| &i.evidence);
        found.filter_map(|e| e.time_range()).collect::<Vec<_>>()
    };
    let range = prof_core::TimeRange::new;
    assert_eq!(
        ranges(InsightKind::LockHotspot),
        [range(MS, 100 * MS)],
        "ожидание"
    );
    assert_eq!(
        ranges(InsightKind::LockLongHold),
        [range(MS / 2, 100 * MS)],
        "удержание"
    );
    for insight in &report.insights {
        for r in insight.evidence.iter().filter_map(|e| e.time_range()) {
            assert!(r.end_ns <= c.end_ns(), "{insight:?}");
        }
    }
}

/// Срезанная история сохраняется устойчиво: повторное сохранение — те же
/// байты, а ожидание, начатое ровно на срезе, держателя не теряет. Тик —
/// и наносекунда, и не целое их число.
#[test]
fn cut_of_a_saved_history_does_not_drift() {
    let shared = E::Obtain { shared: true };
    for ns_per_tick in [1.0, 0.3, 2.7] {
        let mut s = flush(vec![
            block(4, 0, &[(900, 1, shared), (1_060, 1, E::Release)]),
            block(2, 0, &[(1_050, 1, E::Wait), (1_100, 1, O)]),
        ]);
        s.info = Arc::new(StreamInfo {
            ns_per_tick,
            ..(*info()).clone()
        });
        let mut c = Capture::new();
        c.ingest(&s);
        let start = c.locks()[0].waits()[0].start_ns;
        c.retain_since(start);
        assert_eq!(waits(&c)[0].1.3, Some(4), "живьём, тик {ns_per_tick}");
        let first = saved(&c, Compression::None);
        let mut file = first.clone();
        for round in 0..3 {
            let back = export::load_capture(&file).unwrap();
            assert_eq!(waits(&back), waits(&c), "тик {ns_per_tick}, круг {round}");
            file = saved(&back, Compression::None);
            assert_eq!(file, first, "тик {ns_per_tick}, круг {round}");
        }
    }
}

/// Биты и поля, которых этот читатель не знает, записи не портят.
#[test]
fn unknown_flags_and_tail_of_the_mark_are_skipped() {
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 0, 0, 0);
    // Флаги 0b110 (бит порчи снят), срез 1 050, лишние байты.
    w.raw(kind::SAVED_HISTORY, &[6, 0x9A, 0x08, 0xFF, 0x01]);
    let bytes = w.finish();
    let mut reader = prof_core::format::BlockReader::new(&bytes).unwrap();
    assert_eq!(
        reader.next().unwrap().unwrap(),
        Record::SavedHistory {
            cut: false,
            since_tick: 1_050
        }
    );
    assert!(reader.next().is_none());
}
