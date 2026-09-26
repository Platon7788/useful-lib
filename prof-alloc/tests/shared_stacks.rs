//! Одна таблица стеков на процесс (фаза 5b): стеки выделений
//! (`prof-alloc`) и стеки зон, сообщений и ожиданий (`prof-core`, фича
//! `callstack`) дедуплицируются вместе — один стек — один id, откуда бы
//! его ни захватили, и определения идут одним журналом: в истории у
//! выделения и у зоны из одного места — стеки с общей частью, модули —
//! одни.
//!
//! Свой процесс: глобальный аллокатор и установленный профайлер — одни на
//! процесс.

#![cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]

use std::alloc::System;
use std::hint::black_box;

use prof_alloc::{Config, ProfAlloc};
use prof_core::{CallstackId, Collector, Profiler, profile_scope};

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 12,
        sample_bytes: 0,
    },
);

/// Захват глубины 1 через один и тот же вызов: кадр — возврат в эту
/// функцию из одного места, чем бы ни захватывали.
#[inline(never)]
fn same_place(f: fn(usize) -> CallstackId) -> CallstackId {
    black_box(black_box(f)(1))
}

/// Выделение и зона со стеком из одной функции.
#[inline(never)]
fn zone_with_allocation() -> Box<[u8; 64]> {
    let _z = profile_scope!("shared_zone", callstack);
    black_box(Box::new([7u8; 64]))
}

#[test]
fn memory_and_zones_share_one_stack_table_and_journal() {
    let p = Profiler::builder().enabled(true).build();
    let p = prof_core::install(p).expect("установка");
    let mut col = Collector::new(p.clone());
    col.update();

    // Один стек — один id у `prof-alloc` и у `prof-core`.
    let from_alloc = same_place(prof_alloc::callstack);
    let from_core = same_place(prof_core::callstack::capture);
    assert_ne!(from_alloc, CallstackId::NONE);
    assert_eq!(from_alloc, from_core, "таблица стеков одна на процесс");

    let before = prof_alloc::stats().stacks;
    assert_eq!(before, prof_core::callstack::stats().stacks);
    let kept = black_box(zone_with_allocation());
    col.update();
    col.update();
    let after = prof_alloc::stats().stacks;
    assert!(
        after >= before + 2,
        "стек зоны и стек выделения: {before} → {after}"
    );
    assert_eq!(after, prof_core::callstack::stats().stacks);

    let c = col.capture();
    // Стек зоны и стек её выделения — в одной истории, модули общие.
    let zone_stack = c
        .lanes()
        .flat_map(|l| {
            (0..l.depth_count()).flat_map(move |d| l.zones(d).iter().map(move |z| (l, *z)))
        })
        .find(|(_, z)| {
            c.location(z.location)
                .is_some_and(|l| l.name == "shared_zone")
        })
        .and_then(|(l, z)| l.zone_callstack(&z))
        .expect("зона со стеком");
    let zone_frames = c.callstack(zone_stack).expect("определение стека зоны");
    let alloc = c
        .mem()
        .events()
        .iter()
        .find(|e| e.size == 64 && e.stack != 0)
        .expect("выделение со стеком");
    let alloc_frames = c
        .callstack(CallstackId(alloc.stack))
        .expect("определение стека выделения");
    assert_ne!(zone_stack.raw(), alloc.stack);
    // Общая часть наружу от функции: кадр возврата из неё — один.
    let outer = zone_frames[1];
    assert!(
        alloc_frames.contains(&outer),
        "стек выделения проходит через тот же кадр\nзона {zone_frames:x?}\nвыделение {alloc_frames:x?}"
    );
    let (m1, _) = c.module_of(zone_frames[0]).expect("модуль кадра зоны");
    let (m2, _) = c.module_of(outer).expect("модуль кадра выделения");
    assert_eq!(m1.id, m2.id, "модули общие");
    drop(kept);
}
