//! Пропускная способность слива фонового коллектора (SPEC §4.2, §14
//! «Параллельный слив»): `cargo bench -p prof-core --bench drain`.
//!
//! Не divan: замер — не цена вызова, а сколько событий в секунду коллектор
//! успевает забрать из колец, пока N потоков пишут. Два режима:
//!
//! * **насыщение** — писатели пишут без пауз; «слито/с» — предел слива
//!   (всё сверх него теряется: кольцо полно), «потери» — доля потерянного;
//! * **темп** (`PROF_DRAIN_RATE` — суммарно млн событий/с) — писатели
//!   пишут пачками по 64 итерации с заданным суммарным темпом (темп —
//!   предел: вытесненный поток не нагоняет график залпом); приёмка —
//!   потери 0.
//!
//! «Записано» — все попытки записи (и потерянные), «слито» — записи блоков
//! потоков, дошедшие до синка-счётчика (единственный синк: другие — своя
//! цена, её меряют их бенчи). Потерянное начало зоны уносит и её конец —
//! потери считаются как «записано − слито». Замер начинается, когда
//! калибровка часов позади и коллектор уснул.
//!
//! Нагрузка: `zones` — пара зон (2 события), `mem` — пара зон, выделение и
//! освобождение внутри (4 события; кольцо потока растёт под учёт памяти,
//! §4.3).
//!
//! Переменные окружения: `PROF_DRAIN_SECS` (по умолчанию 2),
//! `PROF_DRAIN_THREADS` (`1,8,32`), `PROF_DRAIN_WORKERS` (потоки
//! коллектора, `0` — по умолчанию по числу ядер, помечается `*`;
//! `1,0`), `PROF_DRAIN_MODES` (`zones,mem`), `PROF_DRAIN_RATE` (млн
//! событий/с; без неё — насыщение), `PROF_DRAIN_RING_KB` (кольцо потока,
//! КиБ; по умолчанию 256), `PROF_DRAIN_BUDGET_MB` (бюджет памяти колец,
//! МиБ; по умолчанию 4096 — кольца учёта памяти растут у всех потоков).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use prof_core::format::AllocRecord;
use prof_core::{Location, LocationSlot, Profiler, Sink, Snapshot};

/// Считает записи блоков потоков (без системных): «слито» — это они.
/// `GAP` на серию потерь тоже запись — их ничтожно мало.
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

fn env_list(name: &str, default: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_else(|_| default.into())
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn main() {
    // `cargo bench` передаёт `--bench`; фильтров нет.
    let secs: f64 = std::env::var("PROF_DRAIN_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2.0);
    let rate: Option<f64> = std::env::var("PROF_DRAIN_RATE")
        .ok()
        .and_then(|s| s.parse().ok());
    let threads: Vec<usize> = env_list("PROF_DRAIN_THREADS", "1,8,32")
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    let workers: Vec<usize> = env_list("PROF_DRAIN_WORKERS", "1,0")
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    let modes = env_list("PROF_DRAIN_MODES", "zones,mem");
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    eprintln!(
        "ядер: {cores}; {secs} с на замер; {}",
        rate.map_or("насыщение".into(), |r| format!(
            "темп {r} млн событий/с"
        ))
    );
    eprintln!(
        "{:<6} {:>7} {:>8} {:>14} {:>14} {:>10}",
        "режим", "потоков", "слива", "записано млн/с", "слито млн/с", "потери"
    );
    for mode in &modes {
        let mem = mode == "mem";
        for &t in &threads {
            for &w in &workers {
                let r = run(t, w, mem, secs, rate);
                eprintln!(
                    "{:<6} {:>7} {:>8} {:>14.1} {:>14.1} {:>9.3}%  ({} потеряно)",
                    mode,
                    t,
                    if w == 0 {
                        format!("{}*", r.workers)
                    } else {
                        r.workers.to_string()
                    },
                    r.attempted as f64 / secs / 1e6,
                    (r.attempted - r.dropped) as f64 / secs / 1e6,
                    100.0 * r.dropped as f64 / r.attempted.max(1) as f64,
                    r.dropped,
                );
            }
        }
    }
}

struct Run {
    attempted: u64,
    dropped: u64,
    workers: usize,
}

fn run(threads: usize, workers: usize, mem: bool, secs: f64, rate: Option<f64>) -> Run {
    let mut builder = Profiler::builder();
    if let Some(kb) = std::env::var("PROF_DRAIN_RING_KB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
    {
        builder = builder.ring_bytes(kb << 10);
    }
    let budget_mb = std::env::var("PROF_DRAIN_BUDGET_MB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(4096);
    let p = builder
        .memory_budget(budget_mb << 20)
        .collector_threads(workers)
        .background_collector()
        .enabled(true)
        .build();
    let drained = Arc::new(AtomicU64::new(0));
    p.add_sink(Box::new(Count(Arc::clone(&drained))));
    // Калибровка TSC (окно 50 мс) — до замера: первый слив с синком ждёт
    // её, и писатель, начавший раньше, терял бы события старта.
    let _ = p.stream_info();
    // Коллектор уснул (слив преамбулы синка позади): первая запись
    // разбудит его сразу, а не после контрольного интервала.
    let asleep_by = Instant::now() + Duration::from_millis(200);
    while !p.recorder_stats().collector_asleep && Instant::now() < asleep_by {
        std::thread::sleep(Duration::from_millis(1));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let attempted = Arc::new(AtomicU64::new(0));
    let per_iter = if mem { 4u64 } else { 2 };
    // Темп одного писателя, итераций в секунду.
    let iter_rate = rate.map(|r| r * 1e6 / threads as f64 / per_iter as f64);
    let handles: Vec<_> = (0..threads)
        .map(|i| {
            let (p, stop, attempted) = (p.clone(), stop.clone(), attempted.clone());
            std::thread::spawn(move || {
                static SLOT: LocationSlot = LocationSlot::new();
                let id = SLOT.get_or_intern(|| Location::new("drain", file!(), line!(), "bench"));
                let mut n = 0u64;
                let base = (i as u64 + 1) << 40;
                // Срок следующей пачки (темп — предел, а не среднее: поток,
                // вытесненный планировщиком, не нагоняет график залпом).
                let mut due = Instant::now();
                loop {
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
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(r) = iter_rate {
                        // Пачка вперёд графика — подождать на месте (без
                        // сна и без уступки кванта: квант таймера ОС
                        // грубее пачки, а уступка — системный вызов).
                        let burst = Duration::from_secs_f64(64.0 / r);
                        due = (due + burst).max(Instant::now() - burst * 4);
                        while Instant::now() < due && !stop.load(Ordering::Relaxed) {
                            for _ in 0..64 {
                                std::hint::spin_loop();
                            }
                        }
                    }
                }
                attempted.fetch_add(n * per_iter, Ordering::Relaxed);
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs_f64(secs));
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        let _ = h.join();
    }
    p.stop_collector();
    p.drain_now();
    let attempted = attempted.load(Ordering::Relaxed);
    Run {
        attempted,
        // Потерянное начало зоны уносит и её конец (пары не рвутся):
        // потери — всё записанное и не слитое.
        dropped: attempted.saturating_sub(drained.load(Ordering::Relaxed)),
        workers: p.collector_threads(),
    }
}
