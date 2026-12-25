//! Стеки зон, сообщений и ожиданий блокировок (фаза 5b, этап B; фича
//! `callstack` prof-core) символизируются тем же путём, что стеки
//! выделений: те же `DefModule` / `DefCallstack` — первый кадр стека зоны
//! и сообщения — функция с макросом (имя, файл, строка внутри неё), в
//! том числе после сохранения и загрузки `.prof`. Проверять и в
//! `--profile release-pdb`.
//!
//! Свой процесс: установленный профайлер — один на процесс.

#![cfg(all(windows, target_env = "msvc"))]

mod common;

use std::hint::black_box;

use prof_core::analysis::{callstack_text_with, zone_stacks};
use prof_core::{
    CallstackConfig, CallstackId, Collector, Level, Profiler, TimeRange, profile_message,
    profile_scope,
};
use prof_symbols::{CaptureSymbols, Symbolizer, resolve_callstack};

const FIRST_LINE: u32 = line!() + 2;
#[inline(never)]
fn stacked_zone_here(n: u32) {
    let _z = profile_scope!("sym.zone", callstack);
    profile_message!(warn: "sym warn {}", n);
    black_box(n);
}
const LAST_LINE: u32 = line!();

#[test]
fn zone_and_message_stacks_are_symbolized_to_the_function_with_the_macro() {
    if common::ran_with_pdb(
        "prof-symbols",
        "zone_stacks",
        "zone_and_message_stacks_are_symbolized_to_the_function_with_the_macro",
    ) {
        return;
    }
    let p = Profiler::builder()
        .enabled(true)
        .callstacks(CallstackConfig {
            messages: Some(Level::Warn),
            ..CallstackConfig::DEFAULT
        })
        .build();
    let p = prof_core::install(p).expect("установка");
    let mut col = Collector::new(p.clone());
    col.update();
    for n in 0..3 {
        stacked_zone_here(n);
    }
    col.update();
    col.update();

    let mut bytes = Vec::new();
    prof_core::export::save_capture(col.capture(), &mut bytes).expect("сохранение");
    let c = prof_core::export::load_capture(&bytes).expect("загрузка");

    let site = c
        .locations()
        .iter()
        .position(|l| l.name == "sym.zone")
        .map(|i| prof_core::LocationId::from_raw(u32::try_from(i + 1).unwrap()))
        .expect("колсайт");
    let hot = zone_stacks(&c, site, TimeRange::all());
    let message_stacks: Vec<_> = c
        .lanes()
        .flat_map(|l| l.messages().iter().map(|m| m.callstack).collect::<Vec<_>>())
        .collect();
    assert_eq!(message_stacks.len(), 3);
    if !prof_alloc::callstacks_supported() {
        // Цель без стеков (x86): зоны и сообщения целы, стеков нет.
        assert_eq!((hot.total, hot.without_stack, hot.rows.len()), (3, 3, 0));
        assert!(message_stacks.iter().all(|&s| s == CallstackId::NONE));
        return;
    }
    assert_eq!((hot.total, hot.without_stack, hot.rows.len()), (3, 0, 1));
    let zone_stack = hot.rows[0].stack;
    let message_stack = message_stacks
        .into_iter()
        .find(|&s| s != CallstackId::NONE)
        .expect("сообщение со стеком");

    let sym = Symbolizer::default();
    let names = CaptureSymbols::new(&c, &sym);
    for (what, stack) in [("зона", zone_stack), ("сообщение", message_stack)] {
        let text = callstack_text_with(&c, stack.raw(), 3, &names);
        eprintln!("{what}: {text}");
        let entries = resolve_callstack(&c, &sym, stack.raw());
        let first = entries
            .first()
            .and_then(|e| e.symbol.as_ref()?.as_ref().ok())
            .unwrap_or_else(|| panic!("{what}: первый кадр не символизирован: {entries:#?}"));
        assert!(
            first.function.ends_with("::stacked_zone_here"),
            "{what}: первый кадр — {}",
            first.function
        );
        assert!(first.file.as_deref().unwrap().ends_with("zone_stacks.rs"));
        let line = first.line.unwrap();
        assert!(
            (FIRST_LINE..=LAST_LINE).contains(&line),
            "{what}: строка {line} вне {FIRST_LINE}..{LAST_LINE}"
        );
    }
}
