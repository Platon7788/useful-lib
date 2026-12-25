//! Приёмка фазы 6 (SPEC §12): синтетическая утечка найдена с правильным
//! стеком — адреса стека указывают в функцию утечки (граница функции по
//! таблицам раскрутки и «модуль + смещение»), приписка к зоне, пулы,
//! перевыделение со стеком, отчёт и правило `alloc.leak`. На цели без
//! стеков (x86) — та же полнота учёта, и стека нет нигде.
//!
//! Свой процесс: глобальный аллокатор и установленный профайлер — одни на
//! процесс; тесты файла идут по одному.

use std::alloc::System;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use prof_alloc::{Config, ProfAlloc};
use prof_core::analysis::{MemoryQuery, callstack_text, memory_report};
use prof_core::{Collector, Location, LocationSlot, Profiler, TimeRange};

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 16,
        sample_bytes: 0,
    },
);

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

fn profiler() -> &'static Profiler {
    static P: OnceLock<Profiler> = OnceLock::new();
    P.get_or_init(|| {
        let p = Profiler::builder().enabled(true).build();
        prof_core::install(p).expect("установка")
    })
}

/// Живая история теста: синк профайлера (новому синку — преамбула со
/// всеми определениями, в том числе стеками и модулями).
fn collector() -> Collector {
    let mut col = Collector::new(profiler().clone());
    col.set_retention(prof_core::Retention {
        max_age_ns: None,
        max_zones: None,
    });
    col.update();
    col
}

/// Всё записанное — в историю: слив, и ещё один — хвосты коллектора
/// (определения стеков приходят системным блоком следующего слива).
fn drain(col: &mut Collector) {
    col.update();
    col.update();
}

/// Утечка: `n` блоков по 4 КиБ, никогда не освобождаются. Возвращает
/// стек этой функции (первый кадр — адрес внутри неё).
#[inline(never)]
fn leak_here(n: usize) -> prof_core::mem::CallstackId {
    // Число итераций скрыто: развёрнутый цикл — разные места вызова.
    for _ in 0..std::hint::black_box(n) {
        let block = Box::new([7u8; 4096]);
        std::hint::black_box(Box::leak(block));
    }
    prof_alloc::callstack(1)
}

/// Перевыделение в известной функции: `Vec` растёт, последний блок
/// утекает.
#[inline(never)]
fn grow_here() -> prof_core::mem::CallstackId {
    let mut v: Vec<u64> = Vec::with_capacity(4);
    for i in 0..10_000u64 {
        v.push(i);
    }
    std::hint::black_box(&v);
    std::mem::forget(v);
    prof_alloc::callstack(1)
}

#[test]
fn synthetic_leak_is_found_with_a_stack_pointing_into_the_leaking_function() {
    let _s = serial();
    let stacks = prof_alloc::callstacks_supported();
    assert_eq!(
        stacks,
        cfg!(all(
            windows,
            any(target_arch = "x86_64", target_arch = "aarch64")
        )),
        "стеки — на Windows x86-64 и AArch64"
    );
    let p = profiler();
    let mut col = collector();
    static ZONE: LocationSlot = LocationSlot::new();
    let here = {
        let _z = p.zone(&ZONE, Location::new("leak.zone", file!(), line!(), "leak"));
        leak_here(25)
    };
    drain(&mut col);
    let c = col.capture();
    let m = c.mem();
    let r = memory_report(c, &MemoryQuery::new(TimeRange::all()));
    let group = r
        .leaks
        .iter()
        .find(|g| g.count == 25 && g.bytes == 25 * 4096)
        .unwrap_or_else(|| panic!("группа утечки: {:#?}", &r.leaks[..r.leaks.len().min(8)]));
    assert_eq!(
        c.location(group.callsite).map(|l| l.name.to_string()),
        Some("leak.zone".into()),
        "приписка к открытой зоне"
    );
    if !stacks {
        assert_eq!((group.stack, here.raw()), (0, 0), "стеков нет");
        assert_eq!(
            prof_alloc::function_start(leak_here as *const () as u64),
            None
        );
        return;
    }
    assert_ne!(group.stack, 0, "у утечки есть стек");
    let marker = m.callstack(here.raw()).expect("стек-маркер функции утечки")[0];
    let leak_fn = prof_alloc::function_start(marker).expect("функция по таблицам раскрутки");
    let frames = m.callstack(group.stack).unwrap();
    // Первый кадр стека — функция утечки (машинерия аллокатора —
    // `__rust_alloc`, `GlobalAlloc`, хук — пропущена калибровкой) или
    // `Box::new` / `alloc` крейта, встроенные в неё; не дальше второго.
    let hit = frames
        .iter()
        .position(|&f| prof_alloc::function_start(f) == Some(leak_fn))
        .unwrap_or_else(|| {
            panic!(
                "кадра функции утечки нет: {}",
                callstack_text(c, group.stack, 16)
            )
        });
    assert!(
        hit <= 1,
        "функция утечки — кадр {hit}: {}",
        callstack_text(c, group.stack, 16)
    );
    // Модуль + смещение: адрес — внутри образа теста, путь — сам тест.
    let (module, offset) = m.module_of(frames[hit]).expect("модуль адреса");
    let exe = std::env::current_exe().unwrap();
    assert_eq!(
        module.file_name().to_ascii_lowercase(),
        exe.file_name()
            .unwrap()
            .to_string_lossy()
            .to_ascii_lowercase()
    );
    assert!(offset < module.size);
    assert!(
        prof_alloc::stats().calibration_skip.is_some(),
        "калибровка выполнена"
    );
}

#[test]
fn reallocation_carries_the_growing_function_stack() {
    let _s = serial();
    let mut col = collector();
    let here = grow_here();
    drain(&mut col);
    let c = col.capture();
    let m = c.mem();
    if !prof_alloc::callstacks_supported() {
        // Стеков нет — рост вектора виден по его последнему блоку: от 4 до
        // 16 384 элементов, каждое перевыделение — вдвое.
        let sizes: Vec<_> = m
            .events()
            .iter()
            .filter(|e| e.kind == prof_core::MemEventKind::ReallocAlloc)
            .map(|e| {
                assert_eq!(e.stack, 0, "стеков нет");
                e.size
            })
            .collect();
        for elements in (3..=14).map(|k| 1u64 << k) {
            assert!(sizes.contains(&(elements * 8)), "{elements}: {sizes:?}");
        }
        assert_eq!(here.raw(), 0);
        return;
    }
    let marker = m.callstack(here.raw()).expect("стек-маркер")[0];
    let grow_fn = prof_alloc::function_start(marker).unwrap();
    let reallocs: Vec<_> = m
        .events()
        .iter()
        .filter(|e| e.kind == prof_core::MemEventKind::ReallocAlloc && e.stack != 0)
        .filter(|e| {
            m.callstack(e.stack).is_some_and(|f| {
                f.iter()
                    .take(8)
                    .any(|&a| prof_alloc::function_start(a) == Some(grow_fn))
            })
        })
        .collect();
    assert!(
        reallocs.len() >= 5,
        "рост вектора 4 → 10 000: ≥ 5 перевыделений со стеком функции ({})",
        reallocs.len()
    );
}

#[test]
fn pools_scope_heap_allocations() {
    let _s = serial();
    let mut col = collector();
    let textures = prof_alloc::pool!("leak.textures");
    let kept = {
        let _in = textures.scope();
        vec![0u8; 1 << 20]
    };
    drain(&mut col);
    let pool = col.capture().mem().pool(textures.id().raw()).expect("пул");
    assert!(pool.live_bytes() >= 1 << 20, "{}", pool.live_bytes());
    drop(kept);
    drain(&mut col);
    assert!(
        col.capture()
            .mem()
            .pool(textures.id().raw())
            .unwrap()
            .live_bytes()
            < 1 << 20,
        "освобождение — в пуле выделения"
    );
}

#[test]
fn leak_rule_reports_growth_with_the_stack() {
    let _s = serial();
    let p = profiler();
    let mut col = collector();
    static FRAME: LocationSlot = LocationSlot::new();
    let frame = FRAME.get_or_intern(|| {
        Location::new("leak.frame", file!(), line!(), "leak").with_role(prof_core::Role::Frame)
    });
    for _ in 0..40 {
        p.frame(frame);
        let _ = leak_here(8); // 32 КиБ на кадр
        // Кадр длится: пол памяти кадра — после утечки.
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    p.frame(frame);
    drain(&mut col);
    let budgets = prof_core::insights::Budgets {
        alloc: Some(prof_core::insights::AllocBudget {
            leak_frames: Some(32),
            leak_min_bytes: Some(512 << 10),
            ..Default::default()
        }),
        ..Default::default()
    };
    let report = prof_core::insights::run(col.capture(), &budgets, None);
    let growth = report
        .of_kind(prof_core::insights::InsightKind::AllocLeak)
        .find(|i| i.key().subject == "growth")
        .unwrap_or_else(|| panic!("alloc.leak[growth]: {:#?}", report.insights));
    assert_eq!(growth.severity, prof_core::insights::Severity::Error);
    let stack = growth.evidence.iter().find_map(|e| match e {
        prof_core::insights::Evidence::Callstack { id, .. } => Some(*id),
        _ => None,
    });
    if !prof_alloc::callstacks_supported() {
        assert!(stack.is_none(), "стека нет: {:?}", growth.evidence);
        return;
    }
    let stack = stack.expect("доказательство — стек");
    let leak_fn = {
        let here = leak_here(0);
        drain(&mut col);
        prof_alloc::function_start(col.capture().mem().callstack(here.raw()).unwrap()[0]).unwrap()
    };
    let c = col.capture();
    assert!(
        c.mem()
            .callstack(stack)
            .unwrap()
            .iter()
            .any(|&f| prof_alloc::function_start(f) == Some(leak_fn)),
        "стек доказательства — в функции утечки: {}",
        callstack_text(c, stack, 16)
    );
}
