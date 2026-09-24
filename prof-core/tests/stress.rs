//! Приёмка Фазы 1 (SPEC §12): 16 потоков × 5 млн зон/с — потери
//! посчитаны точно и видны в потоке (`Gap`), память колец в бюджете.
//!
//! Долгий тест, по умолчанию выключен:
//!
//! ```text
//! cargo test -p prof-core --release --test stress -- --ignored --nocapture
//! PROF_STRESS_SECS=10 PROF_STRESS_THREADS=16 PROF_STRESS_RATE=5000000 cargo test …
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use prof_core::format::{BlockReader, Cursor, kind};
use prof_core::{Location, LocationSlot, Profiler, Sink, Snapshot};

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Считает записи потоков ОС: события зон, `Gap`, `ThreadExit` — по
/// заголовкам записей, без полного разбора.
#[derive(Default)]
struct Counts {
    events: AtomicU64,
    gaps: AtomicU64,
    gap_events: AtomicU64,
    blocks: AtomicU64,
}

struct CountingSink(Arc<Counts>);

impl Sink for CountingSink {
    fn on_snapshot(&mut self, snapshot: &Snapshot) {
        for b in &snapshot.blocks {
            if b.stream_id == 0 {
                continue;
            }
            self.0.blocks.fetch_add(1, Ordering::Relaxed);
            let Ok(reader) = BlockReader::new(&b.bytes) else {
                continue;
            };
            let _ = reader.header();
            // Заголовок блока: stream_id, seq, base_tick, dropped_before.
            let mut c = Cursor::new(&b.bytes);
            let _ = c.varint();
            let _ = c.varint();
            let _ = c.u64_le();
            let _ = c.varint();
            let mut events = 0;
            while c.has_more() {
                let Ok(k) = c.u8() else { break };
                let Ok(len) = c.read_len() else { break };
                let Ok(payload) = c.bytes(len) else { break };
                match k {
                    kind::ZONE_BEGIN | kind::ZONE_END => events += 1,
                    kind::GAP => {
                        self.0.gaps.fetch_add(1, Ordering::Relaxed);
                        // stream_id varint, from u64, to u64, events varint.
                        let mut p = Cursor::new(payload);
                        let _ = p.varint();
                        let _ = p.u64_le();
                        let _ = p.u64_le();
                        if let Ok(n) = p.varint() {
                            self.0.gap_events.fetch_add(n, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                }
            }
            self.0.events.fetch_add(events, Ordering::Relaxed);
        }
    }
}

#[test]
#[ignore = "долгий: cargo test --release --test stress -- --ignored --nocapture"]
fn sixteen_threads_at_five_million_zones_per_second() {
    let secs = env("PROF_STRESS_SECS", 10);
    let threads = env("PROF_STRESS_THREADS", 16);
    let rate = env("PROF_STRESS_RATE", 5_000_000);
    let p = Profiler::builder()
        .memory_budget(prof_core::DEFAULT_MEMORY_BUDGET)
        .background_collector()
        .enabled(true)
        .build();
    let counts = Arc::new(Counts::default());
    p.add_sink(Box::new(CountingSink(Arc::clone(&counts))));
    let stop = Arc::new(AtomicBool::new(false));
    let attempted = Arc::new(AtomicU64::new(0));
    let zones_total = Arc::new(AtomicU64::new(0));
    static SLOT: LocationSlot = LocationSlot::new();
    let mut workers = Vec::new();
    for _ in 0..threads {
        let (p, stop, attempted, zones_total) = (
            p.clone(),
            Arc::clone(&stop),
            Arc::clone(&attempted),
            Arc::clone(&zones_total),
        );
        workers.push(std::thread::spawn(move || {
            let per_ms = rate / 1000;
            let start = Instant::now();
            let (mut zones, mut tries) = (0u64, 0u64);
            let mut ms = 0u64;
            while !stop.load(Ordering::Relaxed) {
                for _ in 0..per_ms {
                    let g = p.zone(&SLOT, Location::new("stress", file!(), line!(), "stress"));
                    // Начало записано — будет попытка записать и конец.
                    tries += 1 + u64::from(g.is_active());
                    drop(g);
                }
                zones += per_ms;
                ms += 1;
                // Темп: не быстрее `rate` зон/с.
                while start.elapsed() < Duration::from_millis(ms) {
                    std::hint::spin_loop();
                }
            }
            attempted.fetch_add(tries, Ordering::Relaxed);
            zones_total.fetch_add(zones, Ordering::Relaxed);
        }));
    }
    let budget = p.recorder_stats().memory_budget;
    let min_ring = prof_core::MIN_RING_BYTES;
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut peak = 0usize;
    while Instant::now() < deadline {
        let s = p.recorder_stats();
        peak = peak.max(s.memory_used);
        assert!(
            s.memory_used <= budget + s.overcommitted_rings * min_ring,
            "память вне бюджета: {s:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::Relaxed);
    for w in workers {
        w.join().unwrap();
    }
    p.shutdown();
    let stats = p.recorder_stats();
    let attempted = attempted.load(Ordering::Relaxed);
    let recorded = counts.events.load(Ordering::Relaxed);
    let zones = zones_total.load(Ordering::Relaxed);
    let secs_f = secs as f64;
    eprintln!(
        "потоков {threads}, цель {rate} зон/с на поток, {secs} с\n\
         зон записано производителями: {zones} ({:.1} млн/с всего)\n\
         событий попытано: {attempted}, в потоке: {recorded}, потеряно: {} ({:.2} %)\n\
         записей Gap: {} (событий в них: {}), блоков: {}\n\
         пик памяти колец: {:.1} МиБ из {:.1} МиБ",
        zones as f64 / secs_f / 1e6,
        stats.dropped_events,
        100.0 * stats.dropped_events as f64 / attempted.max(1) as f64,
        counts.gaps.load(Ordering::Relaxed),
        counts.gap_events.load(Ordering::Relaxed),
        counts.blocks.load(Ordering::Relaxed),
        peak as f64 / 1048576.0,
        budget as f64 / 1048576.0,
    );
    // Потери посчитаны точно: каждое попытанное событие либо в потоке,
    // либо в счётчике потерь.
    assert_eq!(recorded + stats.dropped_events, attempted);
    // И видны: каждая серия потерь, после которой поток писал дальше,
    // отмечена `Gap` с числом событий (хвостовая серия — только в
    // счётчике и `dropped_before`).
    let gap_events = counts.gap_events.load(Ordering::Relaxed);
    assert!(gap_events <= stats.dropped_events);
    if stats.dropped_events > 0 {
        assert!(counts.gaps.load(Ordering::Relaxed) > 0, "потери видны");
    }
    assert_eq!(stats.memory_used, 0, "кольца освобождены");
}
