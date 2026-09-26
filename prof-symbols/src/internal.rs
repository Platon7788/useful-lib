//! Служебные кадры профайлера: код `prof-core` / `prof-alloc` /
//! `prof-stack` / `prof-fast`, встроенный в функцию программы (зона,
//! захват стека), и шимы глобального аллокатора (`__rust_alloc`, …). Они
//! стоят в начале каждого стека и заслоняют место события — при показе их
//! прячут (по умолчанию, [`crate::LabelStyle::hide_internal`]). Кэш и
//! кадры не меняются: срез делается при показе, без пересимволизации.

use crate::frame::Frame;
use crate::names::StackEntry;

/// Пути крейтов профайлера (`crate::`).
const INTERNAL_CRATES: [&str; 5] = [
    "prof_core::",
    "prof_alloc::",
    "prof_stack::",
    "prof_fast::",
    "prof_shm::",
];

/// Шимы глобального аллокатора, которые rustc генерирует между
/// `alloc::alloc::*` и `#[global_allocator]` (`__rust_*` → `__rg_*` при
/// своём аллокаторе, `__rdl_*` — системный по умолчанию).
const ALLOC_SHIMS: [&str; 14] = [
    "__rust_alloc",
    "__rust_dealloc",
    "__rust_realloc",
    "__rust_alloc_zeroed",
    "__rust_alloc_error_handler",
    "__rdl_alloc",
    "__rdl_dealloc",
    "__rdl_realloc",
    "__rdl_alloc_zeroed",
    "__rg_alloc",
    "__rg_dealloc",
    "__rg_realloc",
    "__rg_alloc_zeroed",
    "__rust_no_alloc_shim_is_unstable",
];

/// Служебная ли функция профайлера (по demangled-имени): путь в крейтах
/// `prof_core` / `prof_alloc` / `prof_stack` / `prof_fast` / `prof_shm`
/// (в том числе `<prof_alloc::ProfAlloc as GlobalAlloc>::alloc` и
/// `drop_in_place<prof_core::…>`) или шим аллокатора (`__rust_alloc`,
/// `__rdl_alloc`, `__rg_alloc`, …). Стандартная библиотека
/// (`alloc::raw_vec`, `alloc::alloc::alloc`, …) — не служебная: это код
/// программы.
#[must_use]
pub fn is_internal_function(name: &str) -> bool {
    // Mach-O добавляет ведущий `_` к C-именам.
    let bare = name.strip_prefix('_').filter(|n| n.starts_with("__"));
    if ALLOC_SHIMS.contains(&name) || bare.is_some_and(|n| ALLOC_SHIMS.contains(&n)) {
        return true;
    }
    // `<prof_alloc::ProfAlloc as core::alloc::global::GlobalAlloc>::alloc`,
    // `<<prof_core::X as Y>::Z>`: тип реализации — первым после `<`.
    let path = name.trim_start_matches('<');
    if INTERNAL_CRATES.iter().any(|c| path.starts_with(c)) {
        return true;
    }
    // Drop-glue служебного типа (`core::ptr::drop_in_place<prof_core::…>`).
    if let Some(inner) = path.strip_prefix("core::ptr::drop_in_place<") {
        let inner = inner.trim_start_matches(['<', '&', '*']);
        return INTERNAL_CRATES.iter().any(|c| inner.starts_with(c));
    }
    false
}

/// Все функции кадра (встроенные и физическая) служебные.
fn frame_is_internal(f: &Frame) -> bool {
    f.inlined.iter().all(|i| is_internal_function(&i.function)) && is_internal_function(&f.function)
}

/// Сколько ведущих встроенных кадров (от самой внутренней функции наружу)
/// служебные — их прячет подпись с [`crate::LabelStyle::hide_internal`].
#[must_use]
pub fn internal_inline_prefix(frame: &Frame) -> usize {
    frame
        .inlined
        .iter()
        .take_while(|i| is_internal_function(&i.function))
        .count()
}

/// Стек без ведущих служебных физических кадров (`hide == false` — как
/// есть): срезаются кадры от места события наружу, пока **все** функции
/// кадра (встроенные и физическая) служебные — `<ProfAlloc as
/// GlobalAlloc>::alloc`, `__rust_alloc`, захват стека `prof_core`.
/// Первый кадр с функцией программы остаётся (его ведущие служебные
/// встроенные кадры прячет подпись, [`crate::LabelStyle::hide_internal`]).
/// Кадр без символа (вне модулей, ошибка) останавливает срез: о нём
/// ничего не известно. Если служебные все кадры — стек как есть.
#[must_use]
pub fn trim_internal(frames: &[StackEntry], hide: bool) -> &[StackEntry] {
    if !hide {
        return frames;
    }
    let n = frames
        .iter()
        .take_while(|e| matches!(&e.symbol, Some(Ok(f)) if frame_is_internal(f)))
        .count();
    if n == frames.len() {
        frames
    } else {
        &frames[n..]
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::frame::{InlineFrame, ModuleInfo, Precision};

    #[test]
    fn internal_names() {
        for n in [
            "prof_core::scope::Scope::new",
            "prof_core::capture_stack",
            "prof_alloc::ProfAlloc::alloc",
            "<prof_alloc::ProfAlloc as core::alloc::global::GlobalAlloc>::alloc",
            "<prof_alloc::ProfAlloc<A> as core::alloc::global::GlobalAlloc>::realloc",
            "prof_stack::walk::capture",
            "prof_fast::now",
            "core::ptr::drop_in_place<prof_core::scope::Scope>",
            "__rust_alloc",
            "__rust_dealloc",
            "__rust_realloc",
            "__rust_alloc_zeroed",
            "__rdl_alloc",
            "__rg_alloc",
            "___rust_alloc",
        ] {
            assert!(is_internal_function(n), "{n}");
        }
        for n in [
            "alloc::raw_vec::RawVec<T,A>::grow_one",
            "alloc::alloc::alloc",
            "alloc::alloc::Global::alloc_impl",
            "core::ptr::drop_in_place<alloc::vec::Vec<u8>>",
            "app::main",
            "my_prof_core::x",
            "<app::Foo as core::ops::drop::Drop>::drop",
            "prof_corex::y",
            "__rust_begin_short_backtrace",
            "",
        ] {
            assert!(!is_internal_function(n), "{n}");
        }
    }

    fn inl(f: &str) -> InlineFrame {
        InlineFrame {
            function: f.into(),
            file: None,
            line: None,
            column: None,
        }
    }

    fn entry(function: &str, inlined: &[&str]) -> StackEntry {
        let f = Frame::new(
            function.into(),
            "app.exe".into(),
            0x10,
            None,
            None,
            None,
            None,
            inlined.iter().map(|s| inl(s)).collect(),
            Precision::Function,
        );
        StackEntry {
            address: 0x1010,
            module: Some(ModuleInfo::new("app.exe", 0x1000, 0x100)),
            symbol: Some(Ok(Arc::new(f))),
        }
    }

    #[test]
    fn trims_leading_internal_frames_only() {
        let stack = vec![
            entry(
                "<prof_alloc::ProfAlloc as core::alloc::global::GlobalAlloc>::alloc",
                &["prof_core::mem::record_alloc", "prof_stack::capture"],
            ),
            entry("__rust_alloc", &[]),
            entry(
                "app::load",
                &["alloc::alloc::alloc", "alloc::raw_vec::RawVec<T>::grow"],
            ),
            entry("prof_core::scope::run", &[]),
            entry("app::main", &[]),
        ];
        let t = trim_internal(&stack, true);
        assert_eq!(t.len(), 3);
        assert_eq!(t[0], stack[2], "кадр программы с std-встроенными остаётся");
        assert_eq!(trim_internal(&stack, false).len(), 5);

        // Физический кадр программы со служебными встроенными остаётся.
        let zone = vec![
            entry(
                "app::work",
                &["prof_core::callstack::capture", "prof_core::zone"],
            ),
            entry("app::main", &[]),
        ];
        assert_eq!(trim_internal(&zone, true).len(), 2);
        let Some(Ok(f)) = &zone[0].symbol else {
            unreachable!()
        };
        assert_eq!(internal_inline_prefix(f), 2);

        // Кадр без символа останавливает срез; всё служебное — как есть.
        let mut unknown = stack.clone();
        unknown[0].symbol = None;
        assert_eq!(trim_internal(&unknown, true).len(), 5);
        assert_eq!(trim_internal(&stack[..2], true).len(), 2);
        assert!(trim_internal(&[], true).is_empty());
    }
}
