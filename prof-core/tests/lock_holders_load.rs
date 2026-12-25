//! Держатели ожиданий под нагрузкой: живой приём и та же история после
//! сохранения и загрузки называют одних и тех же.

use std::sync::atomic::{AtomicBool, Ordering};

use prof_core::sync::Mutex;
use prof_core::{Capture, ChannelSink, Profiler, export};

/// `(поток, начало, конец, держатель, удержаний в начале)`.
type Wait = (u32, u64, u64, Option<u32>, u32);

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

/// Настоящие потоки и сливы посреди работы: держатели живого приёма — как
/// у той же истории после сохранения и загрузки.
#[test]
fn live_holders_match_the_reloaded_history_under_load() {
    let p = Profiler::builder()
        .enabled(true)
        .ring_bytes(8 << 20)
        .memory_budget(256 << 20)
        .build();
    let p = prof_core::install(p).expect("установка");
    let (sink, rx) = ChannelSink::new();
    p.add_sink(Box::new(sink));
    let (mut total, mut wrong) = (0usize, 0usize);
    for _ in 0..12 {
        let m = Mutex::named("holders", 0u64);
        let running = AtomicBool::new(true);
        let mut live = Capture::new();
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..3)
                .map(|_| {
                    s.spawn(|| {
                        for _ in 0..20_000 {
                            let mut g = m.lock().unwrap();
                            *g += 1;
                            for _ in 0..200 {
                                std::hint::spin_loop();
                            }
                            drop(g);
                            for _ in 0..20 {
                                std::hint::spin_loop();
                            }
                        }
                    })
                })
                .collect();
            s.spawn(|| {
                while running.load(Ordering::Relaxed) {
                    p.drain_now();
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            });
            for w in workers {
                w.join().unwrap();
            }
            running.store(false, Ordering::Relaxed);
        });
        p.drain_now();
        while let Ok(snapshot) = rx.try_recv() {
            assert_eq!(snapshot.dropped_events, 0);
            live.ingest(&snapshot);
        }
        let holders = |c: &Capture| -> Vec<_> {
            let of = |(_, (thread, _, _, holder, holders))| (thread, holder, holders);
            waits(c).into_iter().map(of).collect()
        };
        let (got, want) = (holders(&live), holders(&reloaded(&live)));
        assert_eq!(got.len(), want.len());
        total += got.len();
        wrong += got.iter().zip(&want).filter(|(g, w)| g != w).count();
    }
    eprintln!("ожиданий {total}, неверных держателей {wrong}");
    assert_eq!(wrong, 0, "неверных держателей из {total}");
}
