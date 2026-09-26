//! Внутренние блоки и освобождения (дефект аудита фазы 6, п. 2 хвост а):
//! освобождения пишутся всегда — на внутреннем потоке профайлера и на
//! «тихом» участке, — а выделения там не пишутся, а попадают во
//! внутренние блоки, освобождение которых где угодно молчит. Итог: ни
//! «освобождений без выделения», ни потерянных освобождений, ни ложных
//! утечек (объект программы, освобождённый внутренним потоком или на
//! «тихом» участке, не остаётся живым). Поток, созданный
//! `mem::spawn_internal`, не оставляет живых служебных блоков запуска.
//! Свой процесс.

use std::alloc::System;
use std::collections::HashSet;
use std::hint::black_box;

use prof_alloc::{Config, ProfAlloc};
use prof_core::{Collector, Profiler, mem};

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 0,
        sample_bytes: 0,
    },
);

#[test]
fn frees_are_written_everywhere_and_internal_blocks_stay_silent() {
    let p = prof_core::install(Profiler::builder().enabled(true).build()).unwrap();
    let mut col = Collector::new(p.clone());
    col.set_retention(prof_core::Retention {
        max_age_ns: None,
        max_zones: None,
    });
    col.update();
    col.update();
    let me = prof_core::current_thread_id();
    // Снимок живого — «тихо» (его собственные выделения — не сценарий);
    // счётчики целостности — после ещё двух сливов: освобождения блоков,
    // выделенных до установки профайлера, засчитываются с задержкой
    // (рубеж приёма).
    let live_before: HashSet<u64> = {
        let _q = mem::quiet();
        col.capture().mem().live().map(|a| a.ptr).collect()
    };
    col.update();
    col.update();
    // Освобождения без выделения — оба вида: блоки сценария выделены
    // после начала учёта, и сирота с новым адресом (записанное
    // освобождение внутреннего блока) попала бы в `pre_start_frees`.
    let (unknown_before, missed_before) = {
        let i = col.capture().mem().integrity();
        (i.unknown_frees + i.pre_start_frees, i.missed_frees)
    };

    // 1. Блок программы освобождает внутренний поток.
    let app = Box::new([1u8; 777]);
    let app_ptr = std::ptr::from_ref(&*app) as u64;
    let worker = mem::spawn_internal(
        std::thread::Builder::new().name("int-worker".into()),
        move || {
            let tmp = vec![0u8; 5000];
            black_box(&tmp);
            drop(app);
        },
    )
    .unwrap();
    worker.join().unwrap();

    // 2. Блок программы освобождён на «тихом» участке; выделение там —
    // внутреннее, его освобождение вне участка молчит.
    let app2 = Box::new([2u8; 555]);
    let app2_ptr = std::ptr::from_ref(&*app2) as u64;
    let internal = {
        let _q = mem::quiet();
        drop(app2);
        vec![7u8; 3333]
    };
    drop(black_box(internal));

    // 3. Перевыделение блока программы на «тихом» участке: освобождение
    // прежнего, новый — внутренний (его освобождение молчит).
    let mut v: Vec<u8> = Vec::with_capacity(100);
    v.push(1);
    let v_old = v.as_ptr() as u64;
    {
        let _q = mem::quiet();
        v.reserve(10_000);
    }
    drop(black_box(v));

    // 4. Внутренний блок, перевыделенный потоком программы вне участка,
    // остаётся внутренним.
    let mut w: Vec<u8> = {
        let _q = mem::quiet();
        Vec::with_capacity(64)
    };
    w.extend_from_slice(&[5u8; 4000]);
    drop(black_box(w));

    col.update();
    col.update();
    let cap = col.capture();
    let m = cap.mem();
    let integrity = m.integrity();
    assert_eq!(
        integrity.unknown_frees + integrity.pre_start_frees - unknown_before,
        0,
        "освобождений без выделения нет: {integrity:?}"
    );
    assert_eq!(integrity.missed_frees - missed_before, 0, "{integrity:?}");
    let live_now: Vec<_> = m
        .live()
        .filter(|a| !live_before.contains(&a.ptr))
        .map(|a| (a.ptr, a.size, a.thread))
        .collect();
    for ptr in [app_ptr, app2_ptr, v_old] {
        assert!(
            !live_now.iter().any(|a| a.0 == ptr),
            "блок программы {ptr:#x} освобождён, а не утёк: {live_now:x?}"
        );
    }
    assert!(
        live_now.iter().all(|a| a.2 != me),
        "поток теста не оставил живых блоков (служебные блоки запуска \
         внутреннего потока — внутренние): {live_now:x?}"
    );
    for size in [5000, 3333, 10_000, 4000] {
        assert!(
            !m.events()
                .iter()
                .any(|e| e.is_alloc() && e.size >= size && e.size < size + 200),
            "внутреннее выделение {size} не записано"
        );
    }
    // Освобождения ИМЕННО этого блока: адрес после него может получить
    // другое выделение (куча переиспользует адреса) — его освобождение не
    // считается. Блок опознаётся по записи выделения (адрес + размер), его
    // освобождения — по моменту выделения (`alloc_ns`).
    let frees_of = |ptr: u64, size: u64| {
        let allocs: Vec<u64> = m
            .events()
            .iter()
            .filter(|e| e.is_alloc() && e.ptr == ptr && e.size == size)
            .map(|e| e.time_ns)
            .collect();
        assert_eq!(
            allocs.len(),
            1,
            "выделение {ptr:#x}/{size} записано один раз"
        );
        m.events()
            .iter()
            .filter(|e| e.ptr == ptr && !e.is_alloc() && e.alloc_ns == allocs[0])
            .count()
    };
    assert_eq!(
        frees_of(app_ptr, 777),
        1,
        "освобождение внутренним потоком записано"
    );
    assert_eq!(
        frees_of(app2_ptr, 555),
        1,
        "освобождение на тихом участке записано"
    );
    assert_eq!(
        frees_of(v_old, 100),
        1,
        "прежний блок перевыделения освобождён"
    );
}
