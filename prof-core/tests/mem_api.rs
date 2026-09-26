//! API учёта памяти `prof_core::mem` на установленном профайлере (свой
//! процесс: установка — одна на процесс): слово макросов с битом
//! памяти, вход хука без рекурсии, пулы, семплинг по байтам, отметка
//! перезапуска. Тесты файла идут по одному (`SERIAL`).

use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use prof_core::mem::{self, CallstackId, Sample};
use prof_core::{Capture, Profiler};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

fn profiler() -> &'static Profiler {
    static P: OnceLock<Profiler> = OnceLock::new();
    P.get_or_init(|| {
        assert!(!mem::is_recording(), "до установки учёт не пишется");
        let p = Profiler::manual();
        p.set_enabled(true);
        prof_core::install(p).expect("установка")
    })
}

fn drain(p: &Profiler, c: &mut Capture) {
    c.ingest(&p.sync());
}

#[test]
fn switch_is_one_word_and_disabled_records_nothing() {
    let _s = serial();
    let p = profiler();
    let mut c = Capture::new();
    drain(p, &mut c);
    assert!(mem::is_recording());
    mem::set_enabled(false);
    assert!(!mem::is_recording(), "учёт выключен — слово без бита");
    assert!(p.is_enabled(), "запись профайлера включена");
    // Ручной пул при выключенном учёте не пишет.
    let pool = prof_core::pool!("api.off");
    assert!(!pool.record_alloc(0x100, 8));
    drain(p, &mut c);
    assert!(c.mem().events().is_empty(), "ни одного события");
    mem::set_enabled(true);
    assert!(mem::is_recording());
    p.set_enabled(false);
    assert!(!mem::is_recording(), "запись профайлера выключена");
    p.set_enabled(true);
}

#[test]
fn hook_entry_is_not_reentrant_and_pools_scope_allocations() {
    let _s = serial();
    let p = profiler();
    let mut c = Capture::new();
    drain(p, &mut c);
    let textures = prof_core::pool!("api.textures");
    {
        let e = mem::enter().expect("поток не тихий");
        assert!(mem::enter().is_none(), "рекурсия заблокирована");
        assert_eq!(e.pool(), mem::PoolId::GLOBAL);
        assert!(e.alloc(0x1000, 64, 8, CallstackId::NONE, Sample::Full));
    }
    {
        let _scope = textures.scope();
        let e = mem::enter().unwrap();
        assert_eq!(e.pool(), textures.id());
        assert!(e.alloc(0x2000, 128, 16, CallstackId(7), Sample::Full));
        let start = e.realloc_begin(0x2000);
        p.advance(5);
        assert!(e.realloc_end(start, 0x3000, 256, 16, CallstackId(7), Sample::Full));
    }
    {
        let e = mem::enter().unwrap();
        assert!(e.free(0x1000));
    }
    {
        let _quiet = mem::quiet();
        assert!(mem::enter().is_none(), "тихий участок");
    }
    drain(p, &mut c);
    let m = c.mem();
    let pool = m.pool(textures.id().raw()).expect("пул");
    assert_eq!(pool.live_bytes(), 256);
    assert_eq!(m.pool(0).map(|p| p.live_bytes()), Some(0));
    let realloc = m
        .events()
        .iter()
        .find(|e| e.kind == prof_core::MemEventKind::ReallocAlloc)
        .copied()
        .unwrap();
    assert_eq!(realloc.stack, 7);
    assert!(
        realloc.alloc_ns < realloc.time_ns,
        "освобождение — до вызова аллокатора"
    );
    let loc = c.location(prof_core::LocationId::from_raw(textures.id().raw()));
    assert_eq!(loc.map(|l| l.role), Some(prof_core::Role::Pool));
}

#[test]
fn byte_sampling_estimates_the_total_and_tracks_only_samples() {
    let _s = serial();
    let p = profiler();
    let mut c = Capture::new();
    drain(p, &mut c);
    mem::set_sample_bytes(4096);
    let n = 20_000u64;
    let mut sampled = Vec::new();
    for i in 0..n {
        let e = mem::enter().unwrap();
        let s = e.sample(64);
        let ptr = 0x10_0000 + usize::try_from(i).unwrap() * 64;
        if e.alloc(ptr, 64, 8, CallstackId::NONE, s) {
            sampled.push(ptr);
        }
        if i % 256 == 255 {
            drop(e);
            drain(p, &mut c);
        }
    }
    drain(p, &mut c);
    let m = c.mem();
    assert!(m.is_sampled());
    let est = m.live_bytes() as f64;
    let actual = (n * 64) as f64;
    assert!(
        (est - actual).abs() / actual < 0.15,
        "оценка {est} против {actual} (образцов {})",
        sampled.len()
    );
    assert!(
        sampled.len() < 1_000,
        "образцов ≈ n·64/4096 = 312: {}",
        sampled.len()
    );
    // Освобождения: записываются только образцы.
    let before = m.totals().frees;
    for i in 0..n {
        let e = mem::enter().unwrap();
        let ptr = 0x10_0000 + usize::try_from(i).unwrap() * 64;
        let _ = e.free(ptr);
    }
    drain(p, &mut c);
    let m = c.mem();
    assert_eq!(m.totals().frees - before, sampled.len() as u64);
    assert_eq!(m.live_bytes(), 0);
    let i = m.integrity();
    assert_eq!(i.unknown_frees + i.pre_start_frees, 0, "{i:?}");
    mem::set_sample_bytes(0);
    // Смена шага семплинга — перезапуск учёта.
    drain(p, &mut c);
    assert!(!c.mem().epochs().is_empty());
}
