#![doc = include_str!("../README.md")]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

mod atomics;
mod sys;
mod table;
#[cfg(all(windows, target_arch = "x86_64"))]
mod unwind;
mod zeroed;

pub use sys::{
    MAX_FRAMES, ModuleIdentity, ModuleInfo, SUPPORTED, capture, capture_os, function_start,
    module_generation, module_of, watch_modules,
};
pub use table::{
    AlreadyCreated, DEFAULT_MAX_FRAMES, DEFAULT_MAX_STACKS, Definition, GIVE_UP, MAX_STACK_FRAMES,
    MAX_STACKS, StackTable, StackTableConfig, config, configure, definitions, table,
    table_if_ready,
};

/// Захват стеков поддержан на этой цели (Windows x86-64 / AArch64).
#[must_use]
pub const fn supported() -> bool {
    SUPPORTED
}

/// Счётчики таблицы стеков процесса и загрузчика.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Стеков заведено.
    pub stacks: u32,
    /// Адресов в арене стеков.
    pub frames: u64,
    /// Стеков не записано (таблица или арена полна).
    pub dropped: u64,
    /// Записей журнала пропущено: поток, заводивший стек, не опубликовал
    /// его (убит посреди записи) — журнал не встаёт.
    pub abandoned: u64,
    /// Загрузок и выгрузок модулей замечено (`LdrRegisterDllNotification`,
    /// после [`watch_modules`]): кэши рецептов раскрутки потоков
    /// сбрасываются.
    pub module_changes: u64,
    /// Стеков, чьи модули журнал разрешил по текущему состоянию, а не на
    /// момент захвата: между захватом и сливом загрузчик сменил модули
    /// больше раз, чем помнит кольцо событий (64).
    pub stale_modules: u64,
    /// Предел числа стеков таблицы ([`StackTableConfig::max_stacks`]; 0 —
    /// таблица не заведена).
    pub max_stacks: u32,
    /// Предел адресов арены ([`StackTableConfig::max_frames`]; 0 — таблица
    /// не заведена).
    pub max_frames: u64,
    /// Кусков арены, под которые выделена память (растёт по мере
    /// заполнения).
    pub arena_segments: usize,
}

/// Счётчики таблицы стеков (нули — таблица не заведена).
#[must_use]
pub fn stats() -> Stats {
    let t = table_if_ready();
    Stats {
        stacks: t.map_or(0, StackTable::len),
        frames: t.map_or(0, StackTable::frames_used),
        dropped: t.map_or(0, StackTable::dropped),
        abandoned: t.map_or(0, StackTable::abandoned),
        module_changes: module_generation(),
        stale_modules: table::stale_modules(),
        max_stacks: t.map_or(0, StackTable::max_stacks),
        max_frames: t.map_or(0, StackTable::max_frames),
        arena_segments: t.map_or(0, StackTable::arena_segments),
    }
}

/// Сверка быстрой раскрутки с ОС (тесты `tests/unwind.rs`,
/// `tests/unwind_images.rs`, бенч). Не API.
#[doc(hidden)]
pub mod __test {
    /// Быстрая раскрутка: адреса возврата, первый — в функцию, вызвавшую
    /// эту. `None` — первый кадр не раскрутился (или цель без быстрой
    /// раскрутки).
    #[inline(never)]
    #[must_use]
    pub fn capture_fast(out: &mut [u64]) -> Option<usize> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            crate::unwind::capture(1, out)
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            let _ = out;
            None
        }
    }

    /// `RtlCaptureStackBackTrace`: то же начало.
    #[inline(never)]
    #[must_use]
    pub fn capture_os(out: &mut [u64]) -> usize {
        crate::sys::capture_os(1, out)
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub use crate::unwind::ImageCheck;

    /// Сверить рецепты всех функций образа, содержащего адрес `addr`, с
    /// `RtlVirtualUnwind`.
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[must_use]
    pub fn check_image_of(addr: u64) -> Option<ImageCheck> {
        let base = crate::sys::module_of(addr)?.base;
        Some(crate::unwind::check_image(base))
    }

    /// Рабочий набор процесса, байт (`None` — цель без стеков).
    #[must_use]
    pub fn working_set() -> Option<u64> {
        #[cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            crate::sys::working_set()
        }
        #[cfg(not(all(windows, any(target_arch = "x86_64", target_arch = "aarch64"))))]
        {
            None
        }
    }

    /// Подписаться на загрузку и выгрузку модулей и вернуть поколение
    /// модулей и поколение кэша рецептов текущего потока (после захвата).
    #[must_use]
    pub fn module_generations() -> (u64, u64) {
        crate::sys::watch_modules();
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            let mut buf = [0u64; 4];
            let _ = crate::unwind::capture(0, &mut buf);
            (
                crate::sys::module_generation(),
                crate::unwind::cache_generation(),
            )
        }
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        {
            (crate::sys::module_generation(), 0)
        }
    }
}
