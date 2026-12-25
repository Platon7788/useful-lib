//! Время событий блокировки не противоречит порядку передачи: «отпущена»
//! держателя не позже «захвачена» следующего, и удержания в истории не
//! накладываются.
//!
//! Тест статистический: процессор вправе прочитать неупорядоченный `rdtsc`
//! раньше, чем захват состоялся, но делает это редко, и частота зависит от
//! процессора и размещения потоков. С упорядоченными часами
//! нарушений нет при любом размещении, если TSC ядер синхронны (условие
//! самих часов TSC, SPEC §4.5). На одном ядре тест проходит.
//!
//! Свой процесс: события блокировок пишет только установленный профайлер.
#![cfg(feature = "enabled")]

use std::collections::HashMap;
use std::sync::Barrier;
use std::time::{Duration, Instant};

use prof_core::format::{BlockReader, Record};
use prof_core::sync::Mutex;
use prof_core::{Capture, ChannelSink, Profiler, current_thread_id, install};

/// Раундов. На Ryzen 9 9950X3D неупорядоченные часы нарушают порядок в
/// первых же раундах release; в debug нарушение не наблюдалось, а вне x86-64
/// часы — `Instant`: там тест проверяет только сам сценарий.
const ROUNDS: usize = if cfg!(debug_assertions) || cfg!(not(target_arch = "x86_64")) {
    4
} else {
    60
};
/// Новые раунды не начинаются после этого срока (одно ядро).
const TIME_LIMIT: Duration = Duration::from_secs(8);
const THREADS: usize = 2;
const LOCKS: usize = 50_000;
/// Пауз под мьютексом: без работы и с короткой работой передачи идут
/// по-разному.
const WORK: [u32; 2] = [0, 50];

#[test]
#[cfg_attr(miri, ignore = "миллионы событий")]
fn lock_ticks_follow_the_handoff_between_threads() {
    let p = install(
        Profiler::builder()
            .enabled(true)
            .ring_bytes(8 << 20)
            .memory_budget(512 << 20)
            .build(),
    )
    .unwrap();
    let (sink, drained) = ChannelSink::new();
    p.add_sink(Box::new(sink));

    let started = Instant::now();
    for round in 0..ROUNDS {
        if started.elapsed() > TIME_LIMIT {
            break;
        }
        let work = WORK[round % WORK.len()];
        // Настоящий порядок держателей пишется под самим мьютексом.
        let lock = Mutex::named("handoff", Vec::with_capacity(THREADS * LOCKS));
        let start = Barrier::new(THREADS);
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    let me = current_thread_id();
                    start.wait();
                    for _ in 0..LOCKS {
                        let mut order = lock.lock().unwrap();
                        order.push(me);
                        for _ in 0..work {
                            std::hint::spin_loop();
                        }
                    }
                });
            }
        });
        let order = lock.into_inner().unwrap();
        p.drain_now();

        // Сырые тики: k-й захват потока — k-е его вхождение в `order`.
        let mut ticks: HashMap<u32, (Vec<u64>, Vec<u64>)> = HashMap::new();
        let mut capture = Capture::new();
        for snapshot in drained.try_iter() {
            assert_eq!(snapshot.dropped_events, 0);
            for block in snapshot.blocks.iter().filter(|b| b.stream_id != 0) {
                let (obtained, released) = ticks.entry(block.stream_id).or_default();
                for record in BlockReader::new(&block.bytes).unwrap() {
                    match record.unwrap() {
                        Record::LockObtain { tick, .. } => obtained.push(tick),
                        Record::LockRelease { tick, .. } => released.push(tick),
                        _ => {}
                    }
                }
            }
            capture.ingest(&snapshot);
        }
        let mut next: HashMap<u32, usize> = HashMap::new();
        let mut released_at = 0;
        for (k, thread) in order.iter().enumerate() {
            let i = next.entry(*thread).or_default();
            let (obtained, released) = &ticks[thread];
            let (from, to) = (obtained[*i], released[*i]);
            *i += 1;
            assert!(
                released_at <= from && from <= to,
                "раунд {round}, захват {k}: удержание [{from}, {to}], прошлое отпущено в {released_at}; часы не упорядочены или TSC ядер не синхронен"
            );
            released_at = to;
        }

        // История: удержания не накладываются. Начавшиеся в одну
        // наносекунду (часы `Instant`) порядка между собой не имеют.
        let [track] = capture.locks() else {
            panic!("одна блокировка: {}", capture.locks().len());
        };
        assert_eq!(track.hold_count(), order.len());
        let mut holds = track.holds().to_vec();
        holds.sort_by_key(|h| (h.start_ns, h.end_ns));
        for pair in holds.windows(2) {
            assert!(
                pair[0].end_ns <= pair[1].start_ns,
                "раунд {round}, удержания накладываются: {pair:?}"
            );
        }
    }
}
