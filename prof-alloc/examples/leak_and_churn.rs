//! Демонстрация учёта памяти: цикл кадров с устойчивой утечкой, churn
//! (короткоживущие выделения каждый кадр) и пулом текстур; в конце —
//! отчёт `analysis::memory_report` (зоны, утечки со стеками
//! «модуль+смещение», пулы, churn, рост без возврата) и выводы `alloc.*`.
//!
//! ```text
//! cargo run -p prof-alloc --release --example leak_and_churn [out.prof]
//! ```
//!
//! С путём — история сохраняется в `.prof` (`prof info out.prof`).

use std::alloc::System;
use std::time::Duration;

use prof_alloc::{Config, ProfAlloc};
use prof_core::analysis::{
    MemOrder, MemoryQuery, callstack_text, fmt_bytes, memory_report, pool_name,
};
use prof_core::insights::{self, AllocBudget, Budgets, InsightKind};
use prof_core::{Collector, Location, LocationSlot, Profiler, Retention, Role, TimeRange};

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 12,
        sample_bytes: 0,
    },
);

#[inline(never)]
fn load_level_chunk(frame: usize) {
    // Утечка: 16 КиБ на кадр, никогда не освобождается.
    let chunk = vec![frame as u8; 16 * 1024].into_boxed_slice();
    std::hint::black_box(Box::leak(chunk));
}

#[inline(never)]
fn update_particles(frame: usize) -> usize {
    // Churn: временные строки и векторы каждый кадр.
    let mut names = Vec::new();
    for i in 0..200 {
        names.push(format!("particle-{frame}-{i}"));
    }
    names.iter().map(String::len).sum()
}

#[inline(never)]
fn upload_texture(frame: usize, textures: &mut Vec<Vec<u8>>) {
    let pool = prof_alloc::pool!("textures");
    let _in_pool = pool.scope();
    // Текстура живёт два кадра.
    textures.push(vec![0u8; 256 * 1024 + frame % 7]);
    if textures.len() > 2 {
        textures.remove(0);
    }
}

fn main() {
    let profiler = Profiler::builder()
        .enabled(true)
        .app_name("leak_and_churn")
        .background_collector()
        .build();
    let profiler = prof_core::install(profiler).expect("профайлер устанавливается один раз");
    let mut collector = Collector::new(profiler.clone());
    collector.set_retention(Retention {
        max_age_ns: None,
        max_zones: None,
    });

    static FRAME: LocationSlot = LocationSlot::new();
    static UPDATE: LocationSlot = LocationSlot::new();
    static LOAD: LocationSlot = LocationSlot::new();
    static RENDER: LocationSlot = LocationSlot::new();
    let frame_id = FRAME
        .get_or_intern(|| Location::new("frame", file!(), line!(), "main").with_role(Role::Frame));
    let mut textures = Vec::new();
    let mut checksum = 0usize;
    for frame in 0..180 {
        profiler.frame(frame_id);
        {
            let _z = profiler.zone(&UPDATE, Location::new("update", file!(), line!(), "main"));
            checksum += update_particles(frame);
        }
        {
            let _z = profiler.zone(&LOAD, Location::new("load", file!(), line!(), "main"));
            load_level_chunk(frame);
        }
        {
            let _z = profiler.zone(&RENDER, Location::new("render", file!(), line!(), "main"));
            upload_texture(frame, &mut textures);
        }
        std::thread::sleep(Duration::from_millis(1));
        if frame % 30 == 0 {
            collector.update();
        }
    }
    profiler.frame(frame_id);
    // Хвосты: фоновый коллектор сливает раз в миллисекунду — дослить
    // сейчас (и ещё раз: определения стеков — системным блоком следующего
    // слива), затем принять.
    for _ in 0..2 {
        profiler.drain_now();
        collector.update();
    }
    std::hint::black_box(checksum);

    let c = collector.capture();
    let r = memory_report(c, &MemoryQuery::new(TimeRange::all()));
    let s = &r.summary;
    println!(
        "memory: {} allocations ({}), {} frees ({}), live {} at end, peak {}",
        s.allocs,
        fmt_bytes(s.alloc_bytes as f64),
        s.frees,
        fmt_bytes(s.free_bytes as f64),
        fmt_bytes(s.live_end as f64),
        s.peak.map_or_else(|| "-".into(), |p| fmt_bytes(p.0 as f64)),
    );
    println!(
        "churn: mean {:.0} allocations per frame, p95 {}, max {}",
        r.churn.mean_allocs, r.churn.p95_allocs, r.churn.max_allocs
    );
    println!("\ntop zones by allocations:");
    for row in r.top_callsites(MemOrder::Count, 5) {
        let name = c
            .location(row.callsite)
            .map_or("(outside zones)".into(), |l| l.name.to_string());
        println!(
            "  {name:<16} {:>7} allocs {:>10}  net {:>10}  live {:>10}",
            row.allocs,
            fmt_bytes(row.alloc_bytes as f64),
            fmt_bytes(row.net() as f64),
            fmt_bytes(row.live_bytes as f64)
        );
    }
    println!("\nlive at end (top 5 groups):");
    for g in r.leaks.iter().take(5) {
        println!(
            "  {:>10} in {} block(s), pool {}: {}",
            fmt_bytes(g.bytes as f64),
            g.count,
            pool_name(c, g.pool),
            callstack_text(c, g.stack, 4)
        );
    }
    println!("\npools:");
    for p in &r.pools {
        println!(
            "  {:<10} live {:>10}  peak {:>10}",
            pool_name(c, p.pool),
            fmt_bytes(p.live_end as f64),
            p.peak.map_or_else(|| "-".into(), |x| fmt_bytes(x.0 as f64))
        );
    }
    if let Some(g) = &r.growth {
        println!(
            "\ngrowth without return: +{} over {} frames (rose in {})",
            fmt_bytes(g.retained as f64),
            g.frames,
            g.rising_frames
        );
    }
    let budgets = Budgets {
        alloc: Some(AllocBudget {
            per_frame_max: Some(150),
            leak_min_bytes: Some(512 * 1024),
            ..AllocBudget::default()
        }),
        ..Budgets::default()
    };
    let report = insights::run(c, &budgets, None);
    println!("\ninsights:");
    for i in report
        .insights
        .iter()
        .filter(|i| matches!(i.kind, InsightKind::AllocChurn | InsightKind::AllocLeak))
    {
        println!("  {} {}: {}", i.severity.label(), i.kind.id(), i.title);
        for line in i.detail.lines().take(4) {
            println!("      {line}");
        }
    }
    if let Some(path) = std::env::args().nth(1) {
        let mut out = Vec::new();
        prof_core::export::save_capture(c, &mut out).expect("запись в память");
        std::fs::write(&path, out).expect("файл");
        println!("\nsaved {path}");
    }
}
