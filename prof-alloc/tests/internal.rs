//! Внутренние потоки расширений и вьюеров
//! (`prof_core::mem::register_internal_thread`): поток с объявленным
//! именем «тих» с первого же выделения — и стартовых выделений `std`
//! (имя потока ОС, TLS) до первой строки его кода, — в истории нет ни его
//! событий памяти, ни его дорожки. Потоки программы учитываются как
//! прежде.

use std::alloc::System;

use prof_alloc::{Config, ProfAlloc};
use prof_core::{Collector, Profiler, install};

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 0,
        sample_bytes: 0,
    },
);

#[test]
fn registered_internal_thread_is_quiet_from_its_first_allocation() {
    let p = Profiler::new();
    p.set_enabled(true);
    let p = install(p).expect("install");
    let mut c = Collector::new(p.clone());
    let _ = c.update();
    prof_core::mem::register_internal_thread("viewer-worker");
    prof_core::mem::register_internal_thread("viewer-worker");
    let spawn = |name: &str, f: fn()| {
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(f)
            .expect("поток")
            .join()
            .expect("без паники");
    };
    spawn("viewer-worker", || {
        std::hint::black_box(vec![1u8; 1000]);
    });
    spawn("app-worker", || {
        std::hint::black_box(Box::leak(Box::new([0u8; 64])));
    });
    let _ = c.update();
    let cap = c.capture();
    let names: Vec<&str> = cap.lanes().map(prof_core::Lane::name).collect();
    assert!(
        !names.contains(&"viewer-worker"),
        "дорожки внутреннего потока нет: {names:?}"
    );
    let app = cap
        .lanes()
        .find(|l| l.name() == "app-worker")
        .map(prof_core::Lane::thread_id)
        .unwrap_or_else(|| panic!("поток программы записан: {names:?}"));
    let m = cap.mem();
    assert!(
        m.events()
            .iter()
            .any(|e| e.thread == app && e.is_alloc() && e.size == 64),
        "выделение программы учтено"
    );
    assert!(m.events().iter().all(|e| {
        cap.lane(e.thread)
            .is_none_or(|l| l.name() != "viewer-worker")
    }));
}
