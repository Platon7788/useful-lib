//! Параллельный слив (SPEC §4.2 «Параллельный слив»): рабочие потоки
//! коллектора делят кольца, а поток остаётся тем же — блоки каждого потока
//! по порядку и без пропусков `seq`, события — все и по порядку; в
//! простое рабочие не просыпаются.
//!
//! Приёмка пропускной способности (долгая, в release):
//!
//! ```text
//! cargo test -p prof-core --release --test parallel_drain -- --ignored --nocapture
//! PROF_ACCEPT_RATE=100 PROF_ACCEPT_SECS=5 cargo test … -- --ignored
//! ```
//!
//! Таблица до/после — `cargo bench -p prof-core --bench drain`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use prof_core::format::{AllocRecord, Record};
use prof_core::{ChannelSink, Location, LocationSlot, Profiler, Sink, Snapshot};

/// Тесты файла — по одному: тяжёлая запись не мешает замеру простоя.
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn plot_id() -> prof_core::LocationId {
    static SLOT: LocationSlot = LocationSlot::new();
    SLOT.get_or_intern(|| Location::new("parallel.value", file!(), line!(), "test"))
}

/// Дождаться сна коллектора без таймера после пробуждения `since`.
fn settle_after(p: &Profiler, since: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = p.recorder_stats();
        if s.collector_asleep && s.collector_wakeups > since {
            return s.collector_wakeups;
        }
        assert!(Instant::now() < deadline, "коллектор не уснул: {s:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// 8 потоков пишут отсчёты `номер потока << 32 | i`: первая половина —
/// до запуска коллектора (первый же слив находит 8 полных колец и делит
/// их), вторая — при работающем коллекторе. Кольца вмещают всё (потерь
/// нет и в отладочной сборке): проверяется слив, а не предел.
#[test]
fn parallel_drain_keeps_every_thread_whole_and_in_order() {
    let _serial = serial();
    const THREADS: u64 = 8;
    const HALF: u64 = 100_000;
    let p = Profiler::builder()
        .memory_budget(1 << 30)
        .ring_bytes(16 << 20)
        .collector_threads(4)
        .enabled(true)
        .build();
    assert_eq!(p.collector_threads(), 4);
    let (sink, rx) = ChannelSink::new();
    let _ = p.add_sink(Box::new(sink));
    // Преамбула синка — синхронно, до записи.
    p.drain_now();
    let id = plot_id();
    let started = Arc::new(std::sync::Barrier::new(THREADS as usize + 1));
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let (p, started) = (p.clone(), Arc::clone(&started));
            std::thread::spawn(move || {
                for i in 0..HALF {
                    p.plot(id, ((t << 32) | i) as f64);
                }
                started.wait();
                started.wait();
                for i in HALF..2 * HALF {
                    p.plot(id, ((t << 32) | i) as f64);
                }
                2 * HALF
            })
        })
        .collect();
    // Все записали первую половину — запустить коллектор.
    started.wait();
    assert!(p.start_collector(Duration::from_millis(1)));
    started.wait();
    let written: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    p.stop_collector();
    p.drain_now();
    let stats = p.recorder_stats();
    assert!(
        stats.parallel_drains > 0,
        "слив ни разу не поделился: {stats:?}"
    );
    assert_eq!(stats.dropped_events, 0, "кольца велики — потерь нет");

    // Поток → (следующий seq, следующий i, номер потока).
    let mut streams: HashMap<u32, (u64, Option<(u64, u64)>)> = HashMap::new();
    let mut total = 0u64;
    for snap in rx.try_iter() {
        for b in snap.blocks.iter().filter(|b| b.stream_id != 0) {
            let reader = b.reader().expect("блок");
            let header = reader.header();
            let entry = streams.entry(b.stream_id).or_insert((0, None));
            assert_eq!(
                header.seq, entry.0,
                "seq потока {} без пропусков",
                b.stream_id
            );
            entry.0 += 1;
            for rec in reader {
                let Ok(Record::Plot { value, .. }) = rec else {
                    continue;
                };
                let v = value as u64;
                let (t, i) = (v >> 32, v & 0xFFFF_FFFF);
                match &mut entry.1 {
                    None => {
                        assert_eq!(i, 0, "поток {t} начинается с первого отсчёта");
                        entry.1 = Some((t, 1));
                    }
                    Some((owner, next)) => {
                        assert_eq!(*owner, t, "отсчёты одного потока — в одном потоке");
                        assert_eq!(i, *next, "отсчёты потока {t} по порядку");
                        *next += 1;
                    }
                }
                total += 1;
            }
        }
    }
    let got: HashMap<u64, u64> = streams.values().filter_map(|(_, s)| *s).collect();
    for (t, &n) in written.iter().enumerate() {
        assert_eq!(got.get(&(t as u64)), Some(&n), "поток {t}: всё записанное");
    }
    assert_eq!(total, written.iter().sum::<u64>());
}

/// В простое рабочие слива не будятся: после залпа коллектор засыпает, и
/// ни пробуждений, ни поделённых сливов больше нет.
#[test]
fn drain_helpers_stay_asleep_when_idle() {
    let _serial = serial();
    let p = Profiler::builder()
        .collector_threads(4)
        .background_collector()
        .enabled(true)
        .build();
    let (sink, _rx) = ChannelSink::new();
    let _ = p.add_sink(Box::new(sink));
    let id = plot_id();
    let before = p.recorder_stats().collector_wakeups;
    std::thread::scope(|s| {
        for t in 0..4u64 {
            let p = &p;
            s.spawn(move || {
                for i in 0..20_000u64 {
                    p.plot(id, ((t << 32) | i) as f64);
                }
            });
        }
    });
    let asleep = settle_after(&p, before);
    let stats = p.recorder_stats();
    std::thread::sleep(Duration::from_millis(200));
    let later = p.recorder_stats();
    assert_eq!(
        later.collector_wakeups, asleep,
        "простой — ноль пробуждений"
    );
    assert_eq!(
        later.parallel_drains, stats.parallel_drains,
        "простой — рабочие не будятся"
    );
    assert!(later.collector_asleep);
}

/// Число потоков коллектора: 0 — по умолчанию по числу ядер.
#[test]
fn collector_threads_default_follows_cores() {
    let p = Profiler::builder().build();
    assert_eq!(
        p.collector_threads(),
        prof_core::default_collector_threads()
    );
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    assert_eq!(p.collector_threads(), (cores / 2).clamp(1, 8));
    assert_eq!(
        Profiler::builder()
            .collector_threads(3)
            .build()
            .collector_threads(),
        3
    );
}

// ── Приёмка пропускной способности (release, `--ignored`) ───────────────

/// Считает записи блоков потоков.
struct Count(Arc<AtomicU64>);

impl Sink for Count {
    fn on_snapshot(&mut self, snapshot: &Snapshot) {
        let n: u64 = snapshot
            .blocks
            .iter()
            .filter(|b| b.stream_id != 0)
            .map(|b| u64::from(b.meta.records))
            .sum();
        self.0.fetch_add(n, Ordering::Relaxed);
    }
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// `threads` потоков пишут пары зон (и, с `mem`, выделение и освобождение
/// внутри) с суммарным темпом `rate` млн событий/с `secs` секунд.
/// Настройки профайлера — по умолчанию (кольцо 256 КиБ, коллектор по числу
/// ядер), кроме бюджета памяти: 256 МиБ — каждому из 32 потоков учёта
/// памяти по кольцу 4 МиБ (§4.3). При бюджете по умолчанию (64 МиБ)
/// кольца вырастают только у первых 18–25 потоков, а потоки, заведённые
/// после, получают минимальное кольцо 32 КиБ (сверх бюджета) — его
/// переполняет одна пачка вытесненного писателя, и это предел бюджета, а
/// не слива (SPEC §14 «Параллельный слив»). Возвращает (записано, слито).
fn run_at_rate(threads: u64, mem: bool, rate: f64, secs: f64) -> (u64, u64) {
    let p = Profiler::builder()
        .memory_budget(256 << 20)
        .background_collector()
        .enabled(true)
        .build();
    let drained = Arc::new(AtomicU64::new(0));
    let _ = p.add_sink(Box::new(Count(Arc::clone(&drained))));
    // Калибровка часов и преамбула синка — до замера.
    let _ = p.stream_info();
    settle_after(&p, 0);
    static SLOT: LocationSlot = LocationSlot::new();
    let id = SLOT.get_or_intern(|| Location::new("accept.zone", file!(), line!(), "test"));
    let per_iter: u32 = if mem { 4 } else { 2 };
    // Итераций в секунду на поток; пачка — 64 итерации.
    let iter_rate = rate * 1e6 / threads as f64 / f64::from(per_iter);
    let burst = Duration::from_secs_f64(64.0 / iter_rate);
    let stop = Arc::new(AtomicBool::new(false));
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let (p, stop) = (p.clone(), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut n = 0u64;
                let mut due = Instant::now();
                let base = (t + 1) << 40;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..64 {
                        let _z = p.zone_id(id);
                        if mem {
                            let ptr = base + (n << 4);
                            let _ = p.record_mem_alloc(&AllocRecord {
                                ptr,
                                size: 64,
                                align: 8,
                                ..AllocRecord::default()
                            });
                            let _ = p.record_mem_free(ptr, 0);
                        }
                        n += 1;
                    }
                    // Темп — предел: отставший поток не нагоняет залпом.
                    due = (due + burst).max(Instant::now() - burst * 4);
                    while Instant::now() < due && !stop.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                }
                n * u64::from(per_iter)
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs_f64(secs));
    stop.store(true, Ordering::Relaxed);
    let written: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
    p.stop_collector();
    p.drain_now();
    (written, drained.load(Ordering::Relaxed))
}

#[test]
#[ignore = "приёмка пропускной способности: release, --ignored"]
fn acceptance_no_loss_at_sustained_rate() {
    let _serial = serial();
    let rate = env_f64("PROF_ACCEPT_RATE", 50.0);
    let secs = env_f64("PROF_ACCEPT_SECS", 3.0);
    let mut failures = Vec::new();
    for threads in [8, 32] {
        for mem in [false, true] {
            let (written, drained) = run_at_rate(threads, mem, rate, secs);
            let lost = written.saturating_sub(drained);
            eprintln!(
                "{threads} потоков, {}: записано {:.1} млн/с, слито {:.1} млн/с, потеряно {lost}",
                if mem {
                    "зоны + память"
                } else {
                    "зоны"
                },
                written as f64 / secs / 1e6,
                drained as f64 / secs / 1e6,
            );
            if lost != 0 {
                failures.push((threads, mem, lost));
            }
        }
    }
    assert!(failures.is_empty(), "потери: {failures:?}");
}
