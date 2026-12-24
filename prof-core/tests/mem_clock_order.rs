//! Время событий памяти не противоречит причинному порядку потоков:
//! выделение блока → освобождение его другим потоком → повторное
//! выделение того же адреса. Нарушение превращается у приёма в ложные
//! `unknown_frees`, `missed_frees` и утечки.
//!
//! Тест статистический: процессор вправе прочитать неупорядоченный `rdtsc`
//! раньше чтения, принёсшего адрес из канала, но делает это редко, и
//! частота зависит от процессора и размещения потоков. С упорядоченными
//! часами нарушений нет при любом размещении, если TSC ядер синхронны
//! (условие самих часов TSC, SPEC §4.5). На одном ядре тест проходит.
//!
//! Свой процесс: учёт памяти пишет только установленный профайлер.
#![cfg(feature = "enabled")]

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use prof_core::format::{BlockReader, Record};
use prof_core::{ChannelSink, Profiler, install};

/// Раундов. На Ryzen 9 9950X3D неупорядоченные часы нарушают порядок в
/// первых же раундах release; в debug нарушение не наблюдалось, а вне x86-64
/// часы — `Instant`: там тест проверяет только сам сценарий.
const ROUNDS: usize = if cfg!(debug_assertions) || cfg!(not(target_arch = "x86_64")) {
    4
} else {
    150
};
/// Новые раунды не начинаются после этого срока: на одном ядре передача
/// блока — переключение потоков, и все раунды заняли бы минуты.
const TIME_LIMIT: Duration = Duration::from_secs(8);
const PAIRS: usize = 4;
const BLOCKS: usize = 50_000;
/// Адресов на пару: чем меньше, тем скорее адрес возвращается.
const DEPTHS: [usize; 2] = [256, 4];

#[test]
#[cfg_attr(miri, ignore = "миллионы событий")]
fn memory_ticks_follow_the_handoff_between_threads() {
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
    let pool: &'static prof_core::mem::Pool = prof_core::pool!("order");

    let started = Instant::now();
    for round in 0..ROUNDS {
        if started.elapsed() > TIME_LIMIT {
            break;
        }
        let depth = DEPTHS[round % DEPTHS.len()];
        std::thread::scope(|s| {
            for pair in 0..PAIRS {
                let (tx, rx) = mpsc::sync_channel::<usize>(1024);
                let (back_tx, back_rx) = mpsc::channel::<usize>();
                s.spawn(move || {
                    while let Ok(ptr) = rx.recv() {
                        assert!(pool.record_free(ptr));
                        let _ = back_tx.send(ptr);
                    }
                });
                s.spawn(move || {
                    let base = 0x1000_0000 * (pair + 1);
                    let mut free: Vec<usize> = (0..depth).map(|k| base + k * 64).collect();
                    for _ in 0..BLOCKS {
                        let ptr = free.pop().unwrap_or_else(|| back_rx.recv().unwrap());
                        assert!(pool.record_alloc(ptr, 64));
                        tx.send(ptr).unwrap();
                        free.extend(back_rx.try_iter());
                    }
                });
            }
        });
        p.drain_now();

        // Адрес выделяет один поток и освобождает один: k-е освобождение —
        // k-го выделения, порядок внутри потока сохранён.
        let mut ticks: HashMap<u64, (Vec<u64>, Vec<u64>)> = HashMap::new();
        for snapshot in drained.try_iter() {
            assert_eq!(snapshot.dropped_events, 0);
            for block in snapshot.blocks.iter().filter(|b| b.stream_id != 0) {
                for record in BlockReader::new(&block.bytes).unwrap() {
                    match record.unwrap() {
                        Record::MemAlloc { tick, alloc } => {
                            ticks.entry(alloc.ptr).or_default().0.push(tick);
                        }
                        Record::MemFree { tick, ptr, .. } => {
                            ticks.entry(ptr).or_default().1.push(tick);
                        }
                        _ => {}
                    }
                }
            }
        }
        let recorded: usize = ticks.values().map(|(a, _)| a.len()).sum();
        assert_eq!(recorded, PAIRS * BLOCKS);
        for (ptr, (allocs, frees)) in &ticks {
            assert_eq!(allocs.len(), frees.len());
            for (k, (alloc, free)) in allocs.iter().zip(frees).enumerate() {
                assert!(
                    alloc <= free,
                    "раунд {round}, {ptr:#x}, блок {k}: освобождён в {free}, выделен в {alloc}; часы не упорядочены или TSC ядер не синхронен"
                );
                if let Some(next) = allocs.get(k + 1) {
                    assert!(
                        free <= next,
                        "раунд {round}, {ptr:#x}, блок {k}: освобождён в {free}, адрес выделен снова в {next}"
                    );
                }
            }
        }
    }
}
