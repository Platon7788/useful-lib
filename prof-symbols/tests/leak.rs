//! Приёмка фазы 5b (SPEC §12): стек утечки, захваченный `prof-alloc`,
//! символизируется offline — в том числе после сохранения и загрузки
//! `.prof` — и указывает в функцию утечки: имя, файл, строка внутри неё.
//! Проверять и в `--profile release-pdb` (оптимизированная сборка с PDB:
//! встраивание `Box::new` в функцию утечки — инлайн-цепочка).
//!
//! Свой процесс: глобальный аллокатор и установленный профайлер — одни на
//! процесс.

#![cfg(all(windows, target_env = "msvc"))]

mod common;

use std::alloc::System;
use std::sync::Arc;

use prof_alloc::{Config, ProfAlloc};
use prof_core::analysis::{
    FrameNames, MemoryQuery, NoSymbols, StackTree, StackTreeOptions, callstack_text,
    callstack_text_with, memory_report, write_frame_label,
};
use prof_core::{Collector, Location, LocationSlot, Profiler, TimeRange};
use prof_symbols::{
    CaptureSymbols, Precision, SymbolService, Symbolizer, preload_capture, resolve_callstack,
};

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 16,
        sample_bytes: 0,
    },
);

const LEAK_FIRST_LINE: u32 = line!() + 2;
#[inline(never)]
fn leak_here(n: usize) {
    // Число итераций скрыто: развёрнутый цикл — разные места вызова.
    for _ in 0..std::hint::black_box(n) {
        let block = Box::new([7u8; 4096]);
        std::hint::black_box(Box::leak(block));
    }
}
const LEAK_LAST_LINE: u32 = line!();

#[test]
fn leak_stack_is_symbolized_to_the_leaking_function() {
    if common::ran_with_pdb(
        "prof-symbols",
        "leak",
        "leak_stack_is_symbolized_to_the_leaking_function",
    ) {
        return;
    }
    let p = Profiler::builder().enabled(true).build();
    let p = prof_core::install(p).expect("установка");
    let mut col = Collector::new(p.clone());
    col.set_retention(prof_core::Retention {
        max_age_ns: None,
        max_zones: None,
    });
    col.update();
    static ZONE: LocationSlot = LocationSlot::new();
    {
        let _z = p.zone(&ZONE, Location::new("leak.zone", file!(), line!(), "leak"));
        leak_here(25);
    }
    col.update();
    col.update();

    // Offline: запись сохранена и загружена, как файл во вьюере / CLI.
    let mut bytes = Vec::new();
    prof_core::export::save_capture(col.capture(), &mut bytes).expect("сохранение");
    let c = prof_core::export::load_capture(&bytes).expect("загрузка");

    let r = memory_report(&c, &MemoryQuery::new(TimeRange::all()));
    let group = r
        .leaks
        .iter()
        .find(|g| g.count == 25 && g.bytes == 25 * 4096)
        .expect("группа утечки");
    let sym = Symbolizer::default();
    if !prof_alloc::callstacks_supported() {
        // Цель без стеков (x86): утечка найдена, символизировать нечего.
        assert_eq!(group.stack, 0);
        assert!(resolve_callstack(&c, &sym, group.stack).is_empty());
        assert_eq!(preload_capture(&c, &sym, 4), 0);
        return;
    }
    assert_ne!(group.stack, 0, "у утечки есть стек");

    assert_eq!(
        preload_capture(&c, &sym, 4),
        sym.stats().modules_loaded.max(1)
    );
    let names = CaptureSymbols::new(&c, &sym);
    let text = callstack_text_with(&c, group.stack, 4, &names);
    let raw = callstack_text(&c, group.stack, 4);
    assert!(raw.contains("+0x"), "{raw}");
    eprintln!("стек утечки: {text}\nбез символов: {raw}");
    assert!(
        text.contains("leak_here (leak.rs:"),
        "символы: {text}\nбез: {raw}"
    );

    // Кадр функции утечки: не дальше второго, строка — внутри функции.
    let entries = resolve_callstack(&c, &sym, group.stack);
    let hit = entries
        .iter()
        .take(2)
        .filter_map(|e| e.symbol.as_ref()?.as_ref().ok())
        .find(|f| f.function.ends_with("::leak_here"))
        .unwrap_or_else(|| panic!("кадр leak_here: {entries:#?}"));
    assert_eq!(hit.precision, Precision::Lines);
    assert!(hit.file.as_deref().unwrap().ends_with("leak.rs"));
    let line = hit.line.unwrap();
    assert!(
        (LEAK_FIRST_LINE..=LEAK_LAST_LINE).contains(&line),
        "строка {line} вне leak_here {LEAK_FIRST_LINE}..{LEAK_LAST_LINE}"
    );

    // Дерево стеков снизу вверх: подписи узлов (корни — место выделения,
    // их дети — вызывающие) через тот же резолвер; в отладочной сборке
    // первый кадр — `Box::new` (не встроен), функция утечки — второй.
    let tree = StackTree::build(
        &c,
        &r.stacks,
        StackTreeOptions {
            bottom_up: true,
            live_only: true,
        },
    );
    let mut labels = Vec::new();
    let near: Vec<u32> = tree
        .roots()
        .iter()
        .flat_map(|&r| std::iter::once(r).chain(tree.children(r).iter().copied()))
        .collect();
    for id in near {
        let n = tree.node(id).unwrap();
        if n.no_stack {
            continue;
        }
        let mut s = String::new();
        write_frame_label(&mut s, &c, n.frame, &names);
        let mut plain = String::new();
        write_frame_label(&mut plain, &c, n.frame, &NoSymbols);
        assert!(plain.contains("+0x") || plain.starts_with("0x"));
        labels.push(s);
    }
    assert!(
        labels.iter().any(|l| l.contains("leak_here")),
        "узлы дерева снизу вверх: {labels:#?}"
    );

    // Фоновый сервис: тот же ответ по событию; пока не готово —
    // `модуль+смещение`.
    let (tx, rx) = std::sync::mpsc::sync_channel(64);
    let svc = SymbolService::new(Arc::new(Symbolizer::default()), move |_| {
        let _ = tx.try_send(());
    })
    .unwrap();
    let frame = c.mem().callstack(group.stack).unwrap()[0];
    let ui = prof_symbols::ServiceNames::new(&c, &svc);
    assert_eq!(ui.name(frame), None, "в очереди");
    rx.recv().unwrap();
    let name = ui.name(frame).expect("готово по событию");
    assert_eq!(name, names.name(frame).unwrap());
}
