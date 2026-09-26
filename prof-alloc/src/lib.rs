#![doc = include_str!("../README.md")]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

mod atomics;
mod stacks;
mod sys;
#[cfg(all(windows, target_arch = "x86_64"))]
mod unwind;

use std::alloc::{GlobalAlloc, Layout};

use prof_core::mem::{self, CallstackId};

use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

pub use prof_core::mem::{
    CallstackId as StackId, Pool, PoolId, PoolScope, Quiet, is_recording, quiet, set_enabled,
};
pub use prof_core::pool;

/// Настройки [`ProfAlloc`] (`const` — для `static` глобального
/// аллокатора).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Глубина стека выделения, кадров (0 — без стеков; предел 62). Стек
    /// захватывается только у записанных выделений (с семплингом — только
    /// у образцов).
    pub callstack_depth: u32,
    /// Средний шаг семплинга по байтам: 0 — писать каждое выделение; `n`
    /// — выделения-образцы в среднем раз на `n` байт с весом (как jemalloc
    /// prof, [`prof_core::mem::set_sample_bytes`]).
    pub sample_bytes: u64,
}

impl Config {
    /// Без стеков и без семплинга.
    pub const DEFAULT: Self = Self {
        callstack_depth: 0,
        sample_bytes: 0,
    };
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Состояние настройки: настройки ещё не применены.
const UNCONFIGURED: u8 = 0;
/// Настройки применяются (другим потоком).
const CONFIGURING: u8 = 1;
/// Готово.
const READY: u8 = 2;

/// Обёртка `#[global_allocator]` над аллокатором `A` с учётом памяти
/// prof-core (SPEC §5.6, фаза 6).
///
/// ```
/// #[global_allocator]
/// static ALLOC: prof_alloc::ProfAlloc<std::alloc::System> =
///     prof_alloc::ProfAlloc::new(std::alloc::System, prof_alloc::Config {
///         callstack_depth: 12,
///         sample_bytes: 0,
///     });
/// ```
///
/// Пишет установленный профайлер ([`prof_core::install`]), пока его
/// запись включена и учёт разрешён ([`set_enabled`]); иначе каждое
/// выделение стоит одной загрузки слова ([`is_recording`]). Выделения
/// внутри самого профайлера и его потоков не пишутся (рекурсии нет).
/// Настройки применяются при первом записанном выделении (семплинг,
/// таблица стеков, калибровка кадров аллокатора).
#[derive(Debug)]
pub struct ProfAlloc<A> {
    inner: A,
    depth: AtomicU32,
    sample_bytes: AtomicU64,
    state: AtomicU8,
}

impl<A> ProfAlloc<A> {
    /// Обёртка над `inner` с настройками `config`.
    pub const fn new(inner: A, config: Config) -> Self {
        let depth = if config.callstack_depth > 62 {
            62
        } else {
            config.callstack_depth
        };
        Self {
            inner,
            depth: AtomicU32::new(depth),
            sample_bytes: AtomicU64::new(config.sample_bytes),
            state: AtomicU8::new(UNCONFIGURED),
        }
    }

    /// Внутренний аллокатор.
    pub const fn inner(&self) -> &A {
        &self.inner
    }

    /// Глубина стека выделения (0 — без стеков).
    #[must_use]
    pub fn callstack_depth(&self) -> u32 {
        self.depth.load(Ordering::Relaxed)
    }

    /// Задать глубину стека (0 — выключить стеки; предел 62). Первое
    /// включение заводит таблицу стеков (≈ 20 МиБ виртуальной памяти,
    /// страницы — по мере заполнения) и калибрует пропуск кадров при
    /// следующем записанном выделении.
    pub fn set_callstack_depth(&self, depth: u32) {
        let depth = depth.min(62);
        self.depth.store(depth, Ordering::Relaxed);
        if depth > 0 && stacks::table_if_ready().is_none() {
            // Таблица и калибровка — в пути записи (нужен включённый учёт).
            self.state.store(UNCONFIGURED, Ordering::Release);
        }
    }

    /// Шаг семплинга по байтам (0 — каждое выделение).
    #[must_use]
    pub fn sample_bytes(&self) -> u64 {
        self.sample_bytes.load(Ordering::Relaxed)
    }

    /// Задать шаг семплинга (0 — каждое выделение); смена — перезапуск
    /// учёта (см. `prof_core::mem`).
    pub fn set_sample_bytes(&self, bytes: u64) {
        self.sample_bytes.store(bytes, Ordering::Relaxed);
        mem::set_sample_bytes(bytes);
    }

    /// Разрешить или запретить учёт (для всех потоков).
    pub fn set_enabled(&self, on: bool) {
        mem::set_enabled(on);
    }

    /// Применить настройки (первое записанное выделение; поток «тихий»).
    #[cold]
    #[inline(never)]
    fn configure(&self) {
        if self
            .state
            .compare_exchange(
                UNCONFIGURED,
                CONFIGURING,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return;
        }
        let sample = self.sample_bytes.load(Ordering::Relaxed);
        if sample != mem::sample_bytes() {
            mem::set_sample_bytes(sample);
        }
        mem::set_thread_name_source(sys::thread_name);
        if self.depth.load(Ordering::Relaxed) > 0 && sys::SUPPORTED {
            let _ = stacks::table();
            mem::register_definitions(&stacks::STACKS);
            sys::watch_modules();
            // Калибровка; не вышла — повтор лениво при захвате стека
            // (`stacks::calibrate_lazily`, не больше нескольких попыток).
            let _ = stacks::calibrate_lazily();
        }
        self.state.store(READY, Ordering::Release);
    }

    /// Захватить и дедуплицировать стек выделения (зовётся прямо из
    /// `on_alloc` / `realloc_hooked`: глубина кадров над машинерией
    /// аллокатора та же, что при калибровке).
    #[inline(always)]
    fn stack(&self) -> CallstackId {
        let depth = self.depth.load(Ordering::Relaxed) as usize;
        if depth == 0 {
            return CallstackId::NONE;
        }
        let Some(table) = stacks::table_if_ready() else {
            return CallstackId::NONE;
        };
        if stacks::calibrated().is_none() {
            // Калибровка не вышла при настройке — ещё попытка (холодно).
            let _ = stacks::calibrate_lazily();
        }
        let mut buf = [0u64; 64];
        let n = sys::capture(stacks::skip(), &mut buf[..depth.min(sys::MAX_FRAMES)]);
        CallstackId(table.intern(&buf[..n]))
    }

    /// Записать выделение (учёт включён; не встраивается: выключенный путь
    /// `alloc` остаётся коротким).
    #[inline(never)]
    fn on_alloc(&self, ptr: *mut u8, layout: Layout) {
        #[cfg(feature = "test-counters")]
        HOOK_ENTRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let Some(e) = mem::alloc_hook(ptr as usize, layout.align()) else {
            // Внутренний блок (вложенный вход, «тихий» участок или поток) —
            // уже в множестве внутренних. Калибровка — сохранить сырой стек
            // (тем же вызовом из этой функции, что и захват).
            if stacks::calibrating_here() {
                let mut buf = [0u64; 64];
                let n = sys::capture(0, &mut buf);
                stacks::store_calibration(&buf[..n]);
            }
            return;
        };
        if self.state.load(Ordering::Acquire) != READY {
            self.configure();
        }
        let sample = e.sample(layout.size());
        if !sample.is_recorded() {
            return;
        }
        let stack = self.stack();
        let _ = e.alloc(ptr as usize, layout.size(), layout.align(), stack, sample);
    }

    /// Записать освобождение (до освобождения блока аллокатором):
    /// внутренний блок снимается молча, блок программы пишется на любом
    /// потоке (`prof_core::mem`).
    #[inline(never)]
    fn on_free(&self, ptr: *mut u8) {
        #[cfg(feature = "test-counters")]
        HOOK_ENTRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = mem::free_hook(ptr as usize);
    }
}

impl<A: GlobalAlloc> ProfAlloc<A> {
    /// Перевыделение с учётом: освобождение прежнего блока — с тиком до
    /// вызова аллокатора (другой поток может получить этот адрес раньше,
    /// чем мы вернёмся), выделение нового — после.
    ///
    /// # Safety
    ///
    /// Контракт [`GlobalAlloc::realloc`].
    #[inline(never)]
    unsafe fn realloc_hooked(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        #[cfg(feature = "test-counters")]
        HOOK_ENTRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // План: внутренний блок остаётся внутренним; блок программы на
        // «тихом» участке — освобождение и новый внутренний; иначе запись.
        let plan = mem::realloc_hook(ptr as usize);
        if plan.is_recorded() && self.state.load(Ordering::Acquire) != READY {
            self.configure();
        }
        // SAFETY: контракт `GlobalAlloc::realloc` вызывающего передаётся
        // внутреннему аллокатору без изменений.
        let new = unsafe { self.inner.realloc(ptr, layout, new_size) };
        if new.is_null() {
            // Прежний блок жив.
            plan.failed();
            return new;
        }
        let sample = plan.sample(new_size);
        let stack = if sample.is_recorded() {
            self.stack()
        } else {
            CallstackId::NONE
        };
        let _ = plan.finish(new as usize, new_size, layout.align(), stack, sample);
        new
    }
}

// SAFETY: каждый метод передаёт свой контракт внутреннему аллокатору без
// изменений (те же указатели, макеты и размеры); учёт только читает
// адреса и размеры и ничего не пишет в выделенную память. Хук не
// выделяет память сам (запись — слова в кольцо потока; однократные
// выделения профайлера идут на «тихом» потоке мимо учёта — рекурсии
// нет) и не паникует.
unsafe impl<A: GlobalAlloc> GlobalAlloc for ProfAlloc<A> {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: контракт `GlobalAlloc::alloc` вызывающего (ненулевой
        // размер макета) передаётся внутреннему аллокатору.
        let ptr = unsafe { self.inner.alloc(layout) };
        if is_recording() && !ptr.is_null() {
            self.on_alloc(ptr, layout);
        }
        ptr
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: как у `alloc`.
        let ptr = unsafe { self.inner.alloc_zeroed(layout) };
        if is_recording() && !ptr.is_null() {
            self.on_alloc(ptr, layout);
        }
        ptr
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if is_recording() {
            self.on_free(ptr);
        }
        // SAFETY: контракт `GlobalAlloc::dealloc` вызывающего (`ptr`
        // выделен этим аллокатором с `layout`) передаётся внутреннему —
        // блоки выделяет только он.
        unsafe { self.inner.dealloc(ptr, layout) };
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if !is_recording() {
            // SAFETY: контракт `GlobalAlloc::realloc` вызывающего
            // передаётся внутреннему аллокатору.
            return unsafe { self.inner.realloc(ptr, layout, new_size) };
        }
        // SAFETY: тот же контракт.
        unsafe { self.realloc_hooked(ptr, layout, new_size) }
    }
}

/// Стек вызывающего (до `depth` кадров, первый — функция, вызвавшая
/// `callstack`), дедуплицированный в таблице стеков процесса — для ручного
/// учёта пулов ([`Pool::record_alloc_with`]). Нет стеков на цели —
/// [`StackId::NONE`](prof_core::mem::CallstackId::NONE).
#[must_use]
#[inline(never)]
pub fn callstack(depth: usize) -> CallstackId {
    if !sys::SUPPORTED || depth == 0 {
        return CallstackId::NONE;
    }
    // Гард снимается после захвата: вызов `capture_here` не хвостовой, и
    // кадр `callstack` на стеке есть (его пропускает `capture_here`).
    let _quiet = quiet();
    mem::register_definitions(&stacks::STACKS);
    stacks::capture_here(depth)
}

/// Захват стеков поддержан на этой цели (Windows x86-64 / AArch64).
#[must_use]
pub const fn callstacks_supported() -> bool {
    sys::SUPPORTED
}

/// Начало функции, содержащей адрес кода `addr` (по таблицам раскрутки
/// образа) — для проверки стеков и символизации «функция + смещение».
/// `None` — адрес вне образа с таблицами или цель без стеков.
#[must_use]
pub fn function_start(addr: u64) -> Option<u64> {
    sys::function_start(addr)
}

/// Счётчики `prof-alloc`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct AllocStats {
    /// Стеков заведено.
    pub stacks: u32,
    /// Адресов в арене стеков.
    pub stack_frames: u64,
    /// Стеков не записано (таблица или арена полна).
    pub stacks_dropped: u64,
    /// Калибровка: кадров аллокатора, пропускаемых в стеке (`None` — не
    /// калибровано).
    pub calibration_skip: Option<u32>,
    /// Образцов семплинга не записано (корзина таблицы блоков полна).
    pub sample_table_full: u64,
    /// Внутренних блоков не поставлено на учёт (корзина таблицы полна).
    pub internal_table_full: u64,
    /// Стеков журнала пропущено: поток, заводивший стек, не опубликовал
    /// его (убит посреди записи) — журнал не встаёт.
    pub stacks_abandoned: u64,
    /// Загрузок и выгрузок модулей замечено (`LdrRegisterDllNotification`):
    /// кэш рецептов раскрутки и кэш модулей потоков сбрасываются.
    pub module_changes: u64,
}

/// Счётчики `prof-alloc`.
#[must_use]
pub fn stats() -> AllocStats {
    let t = stacks::table_if_ready();
    AllocStats {
        stacks: t.map_or(0, stacks::StackTable::len),
        stack_frames: t.map_or(0, stacks::StackTable::frames_used),
        stacks_dropped: t.map_or(0, stacks::StackTable::dropped),
        calibration_skip: stacks::calibrated(),
        sample_table_full: mem::stats().sample_table_full,
        internal_table_full: mem::stats().internal_table_full,
        stacks_abandoned: t.map_or(0, stacks::StackTable::abandoned),
        module_changes: sys::module_generation(),
    }
}

/// Захват стека для сверки быстрой раскрутки с `RtlCaptureStackBackTrace`
/// (тест `tests/unwind.rs`). Не API.
#[doc(hidden)]
pub mod __unwind {
    /// Быстрая раскрутка: адреса возврата, первый — в функцию, вызвавшую
    /// эту. `None` — первый кадр не раскрутился.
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
    /// `RtlVirtualUnwind` (тест `tests/unwind_images.rs`).
    #[cfg(all(windows, target_arch = "x86_64"))]
    #[must_use]
    pub fn check_image_of(addr: u64) -> Option<ImageCheck> {
        let base = crate::sys::module_of(addr)?.base;
        Some(crate::unwind::check_image(base))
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

    /// Имя потока ОС (источник имени для пути хука).
    #[must_use]
    pub fn os_thread_name() -> String {
        let mut buf = [0u8; 256];
        let n = crate::sys::thread_name(&mut buf);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

#[cfg(feature = "test-counters")]
static HOOK_ENTRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Входов в медленный путь хука (после проверки слова) — для тестов
/// (фича `test-counters`). Не API.
#[cfg(feature = "test-counters")]
#[doc(hidden)]
#[must_use]
pub fn hook_entries() -> u64 {
    HOOK_ENTRIES.load(std::sync::atomic::Ordering::Relaxed)
}
