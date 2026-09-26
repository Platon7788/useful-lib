//! Цена учёта памяти: `cargo bench -p prof-alloc` (release; prof-core с
//! фичами `fast` и `tsc` — dev-зависимость).
//!
//! Хук вызывается напрямую (`ProfAlloc::alloc` / `dealloc` у `static`), а
//! не как глобальный аллокатор процесса: сам divan выделяет память, и его
//! выделения не должны попадать в замер. Внутренний аллокатор — `System`;
//! базовые замеры — тот же `System` без обёртки. Цена выделения (или
//! освобождения) = замер − база. Запись — в установленный профайлер с
//! фоновым коллектором; синков нет, кольцо — 64 МиБ (серия замеров
//! помещается без слива: замер — путь записи, а не путь потери; потери
//! печатаются в конце). Стеки: глубина 12 (быстрая раскрутка с кэшем
//! рецептов, откат — `RtlCaptureStackBackTrace`; дедупликация —
//! повторяющийся стек замера находится в таблице). Калибровка пропуска
//! кадров аллокатора здесь **не выходит** (и после нескольких попыток
//! больше не повторяется): она выделяет через глобальный аллокатор
//! процесса, а он в бенче — `System`, не обёртка; стеки замера начинаются
//! с кадров хука, цена захвата та же. Таблица блоков (внутренние и
//! образцы) заведена до замеров, как в программе с обёрткой глобальным
//! аллокатором: освобождение платит пробу таблицы (одна строка кэша);
//! `free_recorded_varied` — освобождения разных адресов (проба не из
//! кэша L1).
//!
//! # Пороги (SPEC §12, фаза 6; x86-64, release)
//!
//! | Замер | Порог |
//! |---|---|
//! | выделение без стека − база | ≤ 50 нс |
//! | выделение со стеком глубины 12 − база | ≤ 300 нс |
//! | учёт выключен − база | ≈ 0 (одна загрузка слова) |

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::OnceLock;

use divan::black_box;
use prof_alloc::{Config, ProfAlloc};
use prof_core::Profiler;

static PLAIN: ProfAlloc<System> = ProfAlloc::new(System, Config::DEFAULT);
static STACKS: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 12,
        sample_bytes: 0,
    },
);

const LAYOUT: Layout = match Layout::from_size_align(64, 8) {
    Ok(l) => l,
    Err(_) => panic!("макет"),
};

fn main() {
    let _ = profiler();
    divan::main();
    let p = profiler();
    p.shutdown();
    let stats = p.recorder_stats();
    eprintln!(
        "путь записи: {}; потеряно событий: {}; стеков: {}, пропуск кадров: {:?}",
        if stats.fast_path {
            "prof-fast"
        } else {
            "безопасный prof-core"
        },
        stats.dropped_events,
        prof_alloc::stats().stacks,
        prof_alloc::stats().calibration_skip
    );
}

fn profiler() -> &'static Profiler {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let p = Profiler::builder()
            .memory_budget(1 << 30)
            .ring_bytes(64 << 20)
            .background_collector()
            .enabled(true)
            .build();
        let _ = prof_core::install(p);
        // Таблица блоков — как в программе с обёрткой глобальным
        // аллокатором (там её заводит первое же «тихое» выделение).
        prof_core::mem::set_sample_bytes(0);
        // Прогрев: настройка обёрток (таблица стеков, калибровка) и кэш
        // рецептов раскрутки — вне замеров.
        for a in [&PLAIN, &STACKS] {
            for _ in 0..1_000 {
                // SAFETY: макет ненулевой; блок освобождается тем же
                // макетом.
                let p = unsafe { a.alloc(LAYOUT) };
                // SAFETY: `p` выделен выше.
                unsafe { a.dealloc(p, LAYOUT) };
            }
        }
    });
    prof_core::installed().expect("установлен")
}

/// Выделение и освобождение `System` (база).
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn base_system_pair() {
    // SAFETY: макет ненулевой; блок освобождается тем же макетом.
    let p = unsafe { System.alloc(LAYOUT) };
    // SAFETY: `p` выделен выше.
    unsafe { System.dealloc(black_box(p), LAYOUT) };
}

/// Учёт выключен (`set_enabled(false)`): одна загрузка слова на операцию.
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn pair_accounting_off(b: divan::Bencher<'_, '_>) {
    let _ = profiler();
    prof_alloc::set_enabled(false);
    b.bench(|| {
        // SAFETY: макет ненулевой; блок освобождается тем же макетом.
        let p = unsafe { PLAIN.alloc(LAYOUT) };
        // SAFETY: `p` выделен выше.
        unsafe { PLAIN.dealloc(black_box(p), LAYOUT) };
    });
    prof_alloc::set_enabled(true);
}

/// Записанное выделение без стека (освобождение — `System`, без учёта).
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn alloc_recorded(b: divan::Bencher<'_, '_>) {
    let _ = profiler();
    b.bench(|| {
        // SAFETY: макет ненулевой; блок освобождается тем же макетом
        // внутренним аллокатором (учёт видит только выделение).
        let p = unsafe { PLAIN.alloc(LAYOUT) };
        // SAFETY: `p` выделен `System` (внутренним аллокатором).
        unsafe { System.dealloc(black_box(p), LAYOUT) };
    });
}

/// Записанное выделение со стеком глубины 12.
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn alloc_recorded_stack12(b: divan::Bencher<'_, '_>) {
    let _ = profiler();
    b.bench(|| {
        // SAFETY: как у `alloc_recorded`.
        let p = unsafe { STACKS.alloc(LAYOUT) };
        // SAFETY: `p` выделен `System`.
        unsafe { System.dealloc(black_box(p), LAYOUT) };
    });
}

/// Записанное освобождение (выделение — `System`).
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn free_recorded(b: divan::Bencher<'_, '_>) {
    let _ = profiler();
    b.bench(|| {
        // SAFETY: макет ненулевой.
        let p = unsafe { System.alloc(LAYOUT) };
        // SAFETY: `p` выделен `System` — внутренним аллокатором обёртки.
        unsafe { PLAIN.dealloc(black_box(p), LAYOUT) };
    });
}

/// Записанное освобождение разных адресов (партия блоков `System`):
/// проба таблицы блоков — не из кэша L1.
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn free_recorded_varied(b: divan::Bencher<'_, '_>) {
    let _ = profiler();
    b.with_inputs(|| {
        // SAFETY: макет ненулевой.
        unsafe { System.alloc(LAYOUT) as usize }
    })
    .bench_values(|p| {
        // SAFETY: `p` выделен `System` — внутренним аллокатором обёртки.
        unsafe { PLAIN.dealloc(black_box(p as *mut u8), LAYOUT) };
    });
}

/// База для `free_recorded_varied`: освобождение `System`.
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn base_system_free_varied(b: divan::Bencher<'_, '_>) {
    b.with_inputs(|| {
        // SAFETY: макет ненулевой.
        unsafe { System.alloc(LAYOUT) as usize }
    })
    .bench_values(|p| {
        // SAFETY: `p` выделен `System`.
        unsafe { System.dealloc(black_box(p as *mut u8), LAYOUT) };
    });
}

/// Выделение и освобождение с учётом (без стеков).
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn pair_recorded(b: divan::Bencher<'_, '_>) {
    let _ = profiler();
    b.bench(|| {
        // SAFETY: макет ненулевой; блок освобождается тем же макетом.
        let p = unsafe { PLAIN.alloc(LAYOUT) };
        // SAFETY: `p` выделен выше.
        unsafe { PLAIN.dealloc(black_box(p), LAYOUT) };
    });
}

/// Перевыделение 64 → 128 → 64 с учётом.
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn realloc_recorded(b: divan::Bencher<'_, '_>) {
    let _ = profiler();
    // SAFETY: макет ненулевой.
    let mut p = unsafe { PLAIN.alloc(LAYOUT) };
    let mut size = 64;
    b.bench_local(|| {
        size = if size == 64 { 128 } else { 64 };
        let old = Layout::from_size_align(if size == 64 { 128 } else { 64 }, 8).unwrap();
        // SAFETY: `p` выделен этим аллокатором с макетом `old`.
        p = unsafe { PLAIN.realloc(p, old, size) };
        black_box(p);
    });
    // SAFETY: последний размер блока — `size`.
    unsafe { PLAIN.dealloc(p, Layout::from_size_align(size, 8).unwrap()) };
}

/// База для перевыделения.
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn base_system_realloc(b: divan::Bencher<'_, '_>) {
    // SAFETY: макет ненулевой.
    let mut p = unsafe { System.alloc(LAYOUT) };
    let mut size = 64;
    b.bench_local(|| {
        size = if size == 64 { 128 } else { 64 };
        let old = Layout::from_size_align(if size == 64 { 128 } else { 64 }, 8).unwrap();
        // SAFETY: `p` выделен `System` с макетом `old`.
        p = unsafe { System.realloc(p, old, size) };
        black_box(p);
    });
    // SAFETY: последний размер блока — `size`.
    unsafe { System.dealloc(p, Layout::from_size_align(size, 8).unwrap()) };
}

/// Сырой захват 12 адресов `RtlCaptureStackBackTrace` (эталон ОС).
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn capture12_rtl() -> usize {
    let mut buf = [0u64; 12];
    prof_alloc::__unwind::capture_os(black_box(&mut buf))
}

/// Сырой захват 12 адресов быстрой раскруткой (кэш рецептов).
#[divan::bench(sample_count = 200, sample_size = 2000)]
fn capture12_fast() -> Option<usize> {
    let mut buf = [0u64; 12];
    prof_alloc::__unwind::capture_fast(black_box(&mut buf))
}
