#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate self as prof_core;

pub mod analysis;
mod atomics;
pub mod callstack;
mod capture;
mod clock;
mod collector;
pub mod control;
mod drain;
pub mod export;
pub mod format;
#[doc(hidden)]
pub mod gate;
pub mod insights;
mod live;
mod location;
pub mod mem;
mod profiler;
pub mod raw;
pub mod ring;
mod sink;
mod snapshot;
pub mod sync;
#[cfg(feature = "tracing")]
pub mod tracing;

pub use callstack::{CallstackConfig, CallstackId};
pub use capture::{
    Annotation, CallNode, CallTree, CallsiteControl, CallsiteMem, Capture, ChunkCursor, ChunkIter,
    ChunkSlice, DEFAULT_MEM_MAX_EVENTS, DEFAULT_SETTLE_NS, FilteredZones, FrameSet, GapEvent,
    Histogram, Integrity, Lane, LiveAlloc, LocationSnapshot, LockHold, LockKey, LockTrack,
    LockWaitSpan, LodRun, MEM_EVENT_ZONES, MemBucket, MemEvent, MemEventKind, MemIntegrity,
    MemSeries, MemTotals, MemTrack, MemoryUsage, MessageEvent, MessageLane, MessageRef,
    MessageSnapshot, Module, NO_NODE, OPEN, PoolTrack, RecordingSettings, Retention, SIZE_BUCKETS,
    ScopeStats, Series, SeriesBucket, SeriesKind, SizeHistogram, StateChange, StatsOrder,
    StatsQuery, StatsScratch, ThreadWait, ThreadWaits, TimeRange, TreeQuery, WaitRun, WaitRuns,
    Zone, ZoneRef, Zones, envelope_bucket_ns, mem_flags,
};
pub use clock::{CALIBRATION_WINDOW, ClockSource, clock_calibrated, invariant_tsc};
pub use collector::{Collector, CollectorStats};
pub use control::{
    AutoMute, CallsiteStack, CallsiteState, MutedCallsite, callsite_stack, callsite_state,
    clear_callsite_rules, muted_callsites, set_callsite_stack, set_callsite_stack_by_name,
    set_callsite_state, set_callsite_state_by_name,
};
pub use format::{
    ClockKind, FormatError, Level, ModuleIdentity, PlotDef, PlotFormat, PlotStyle, Role,
    StreamInfo, ZoneValue,
};
pub use live::{LiveCapture, LiveCollector, LiveSource, LiveWaker, LiveWrite};
pub use location::{
    Location, LocationId, LocationSlot, define_plot, intern, location, location_count, locations,
    plot_defs, short_function_name, trim_function_name,
};
pub use profiler::{
    DEFAULT_DRAIN_INTERVAL, DEFAULT_MEMORY_BUDGET, DEFAULT_RING_BYTES, FrameGuard, Guard,
    MIN_RING_BYTES, Profiler, ProfilerBuilder, ProfilerConfig, RecorderStats, ZoneToken,
    current_thread_id, default_collector_threads, install, installed, is_armed, set_thread_name,
};
pub use sink::{ChannelSink, Sink, SinkId};
pub use snapshot::{Snapshot, ThreadDef, WireBlock};

#[cfg(feature = "macros")]
pub use prof_core_macros::profile;

/// Собран ли крейт с фичей `enabled` (макросы пишут события).
pub const MACROS_ENABLED: bool = cfg!(feature = "enabled");

/// Собран ли крейт с фичей `fast` (установленный профайлер пишет быстрым
/// путём `prof-fast`, см. [`Profiler::uses_fast_path`]).
pub const FAST_PATH: bool = cfg!(feature = "fast");

/// Всё для инструментирования одной строкой: `use prof_core::prelude::*;`.
pub mod prelude {
    pub use crate::{
        ClockSource, Collector, Level, LiveCollector, PlotDef, PlotFormat, PlotStyle, Profiler,
        frame_end, frame_mark, frame_scope, frame_start, install, profile_counter, profile_frame,
        profile_function, profile_message, profile_plot, profile_scope, scope, zone_color,
        zone_text, zone_value,
    };
}

/// Детали раскрытия макросов. Не API.
#[doc(hidden)]
pub mod __private {
    use std::fmt::Display;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use crate::{
        CallsiteStack, FrameGuard, Guard, Level, Location, LocationSlot, PlotDef, ZoneValue,
        installed, is_armed,
    };

    /// Зона на установленном профайлере (после `is_armed`).
    #[inline(always)]
    pub fn scope(slot: &'static LocationSlot, make: impl FnOnce() -> Location) -> Guard<'static> {
        if !cfg!(feature = "enabled") {
            return Guard::disabled();
        }
        let id = slot.get_or_intern(make);
        // Фича `fast`: состояние колсайта и полоса `prof-fast` без
        // разыменования профайлера.
        if crate::profiler::fast_route_installed() {
            return crate::profiler::fast_scope(id);
        }
        match installed() {
            Some(profiler) => profiler.begin(id),
            None => Guard::disabled(),
        }
    }

    /// Зона колсайта со стеком (`profile_scope!("…", callstack)`,
    /// `#[profile(callstack)]`): первое выполнение объявляет стек колсайта
    /// (не перекрывая заданный API или правилом), дальше — как
    /// [`scope`]: запрос стека живёт в слове колсайта.
    #[inline(always)]
    pub fn scope_stack(
        slot: &'static LocationSlot,
        make: impl FnOnce() -> Location,
        stack: CallsiteStack,
    ) -> Guard<'static> {
        if !cfg!(feature = "enabled") {
            return Guard::disabled();
        }
        let fresh = !slot.is_ready();
        let id = slot.get_or_intern(make);
        if fresh {
            crate::control::declare_callsite_stack(id, stack);
        }
        if crate::profiler::fast_route_installed() {
            return crate::profiler::fast_scope(id);
        }
        match installed() {
            Some(profiler) => profiler.begin(id),
            None => Guard::disabled(),
        }
    }

    /// Зона колсайта со стеком и текстом (`profile_scope!("…",
    /// callstack, "{}", x)`): стек колсайта — как у [`scope_stack`], текст —
    /// как у [`scope_arg`].
    #[inline(always)]
    pub fn scope_stack_arg(
        slot: &'static LocationSlot,
        make: impl FnOnce() -> Location,
        stack: CallsiteStack,
        arg: &dyn Display,
    ) -> Guard<'static> {
        if !cfg!(feature = "enabled") {
            return Guard::disabled();
        }
        let fresh = !slot.is_ready();
        let id = slot.get_or_intern(make);
        if fresh {
            crate::control::declare_callsite_stack(id, stack);
        }
        match installed() {
            Some(profiler) => profiler.begin_arg(id, arg),
            None => Guard::disabled(),
        }
    }

    /// Зона с аргументом.
    #[inline(always)]
    pub fn scope_arg(
        slot: &'static LocationSlot,
        make: impl FnOnce() -> Location,
        arg: &dyn Display,
    ) -> Guard<'static> {
        // Атрибут `#[profile(arg = …)]` зовёт напрямую (у макросов без
        // фичи `enabled` сюда не доходит): константа, в сборке с фичей
        // ветки нет.
        if !cfg!(feature = "enabled") {
            return Guard::disabled();
        }
        match installed() {
            Some(profiler) => profiler.begin_arg(slot.get_or_intern(make), arg),
            None => Guard::disabled(),
        }
    }

    /// Future, открывающий зону на каждом `poll` (`#[profile]` на
    /// `async fn`). Гард не переживает `.await`, future остаётся `Send`.
    #[derive(Debug)]
    pub struct Instrumented<F, M> {
        inner: Pin<Box<F>>,
        slot: &'static LocationSlot,
        make: M,
        stack: CallsiteStack,
    }

    /// Обернуть future.
    pub fn instrument<F: Future, M: Fn() -> Location + Unpin>(
        slot: &'static LocationSlot,
        make: M,
        future: F,
    ) -> Instrumented<F, M> {
        instrument_stack(slot, make, CallsiteStack::Off, future)
    }

    /// Обернуть future; зона каждого `poll` — со стеком колсайта `stack`
    /// (`#[profile(callstack)]` на `async fn`).
    pub fn instrument_stack<F: Future, M: Fn() -> Location + Unpin>(
        slot: &'static LocationSlot,
        make: M,
        stack: CallsiteStack,
        future: F,
    ) -> Instrumented<F, M> {
        Instrumented {
            inner: Box::pin(future),
            slot,
            make,
            stack,
        }
    }

    impl<F: Future, M: Fn() -> Location + Unpin> Future for Instrumented<F, M> {
        type Output = F::Output;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
            let this = self.get_mut();
            let _zone = if !is_armed() {
                Guard::disabled()
            } else if this.stack == CallsiteStack::Off {
                scope(this.slot, || (this.make)())
            } else {
                scope_stack(this.slot, || (this.make)(), this.stack)
            };
            this.inner.as_mut().poll(cx)
        }
    }

    /// Отметка кадра.
    #[inline]
    pub fn frame(slot: &'static LocationSlot, make: impl FnOnce() -> Location) {
        if let Some(profiler) = installed() {
            profiler.frame(slot.get_or_intern(make));
        }
    }

    /// Начало разрывного кадра.
    #[inline]
    pub fn frame_start(slot: &'static LocationSlot, make: impl FnOnce() -> Location) {
        if let Some(profiler) = installed() {
            profiler.frame_start(slot.get_or_intern(make));
        }
    }

    /// Конец разрывного кадра.
    #[inline]
    pub fn frame_end(slot: &'static LocationSlot, make: impl FnOnce() -> Location) {
        if let Some(profiler) = installed() {
            profiler.frame_end(slot.get_or_intern(make));
        }
    }

    /// Разрывный кадр до `drop` гарда.
    #[inline]
    pub fn frame_scope(
        slot: &'static LocationSlot,
        make: impl FnOnce() -> Location,
    ) -> FrameGuard<'static> {
        match installed() {
            Some(profiler) => profiler.frame_scope(slot.get_or_intern(make)),
            None => FrameGuard::disabled(),
        }
    }

    /// Отсчёт графика.
    #[inline]
    pub fn plot(slot: &'static LocationSlot, make: impl FnOnce() -> Location, value: f64) {
        if let Some(profiler) = installed() {
            profiler.plot(slot.get_or_intern(make), value);
        }
    }

    /// Отсчёт графика с оформлением (`DefPlot` при первом вызове).
    #[inline]
    pub fn plot_def(
        slot: &'static LocationSlot,
        make: impl FnOnce() -> Location,
        def: PlotDef,
        value: f64,
    ) {
        if let Some(profiler) = installed() {
            let fresh = !slot.is_ready();
            let id = slot.get_or_intern(make);
            if fresh {
                profiler.define_plot(id, def);
            }
            profiler.plot(id, value);
        }
    }

    /// Прирост счётчика (накопление — в анализе).
    #[inline]
    pub fn counter(slot: &'static LocationSlot, make: impl FnOnce() -> Location, delta: f64) {
        if let Some(profiler) = installed() {
            profiler.counter(slot.get_or_intern(make), delta);
        }
    }

    /// Сообщение (встраивается всегда: стек сообщения начинается в месте
    /// вызова, см. `crate::callstack`).
    #[inline(always)]
    pub fn message(
        slot: &'static LocationSlot,
        make: impl FnOnce() -> Location,
        level: Level,
        color: Option<u32>,
        text: &dyn Display,
    ) {
        if let Some(profiler) = installed() {
            profiler.message_colored(slot.get_or_intern(make), level, color, text);
        }
    }

    /// Текст к открытой зоне.
    #[inline]
    pub fn zone_text(text: &dyn Display) {
        if let Some(profiler) = installed() {
            profiler.zone_text(text);
        }
    }

    /// Число к открытой зоне.
    #[inline]
    pub fn zone_value(value: ZoneValue) {
        if let Some(profiler) = installed() {
            profiler.zone_value(value);
        }
    }

    /// Цвет открытой зоны.
    #[inline]
    pub fn zone_color(rgb: u32) {
        if let Some(profiler) = installed() {
            profiler.zone_color(rgb);
        }
    }
}

/// Путь функции колсайта: `module::function` (`'static`).
///
/// Внутри замыкания — путь объемлющей функции.
#[macro_export]
macro_rules! function_name {
    () => {{
        fn __prof_core_fn() {}
        fn __prof_core_type<T>(_: T) -> &'static str {
            ::core::any::type_name::<T>()
        }
        $crate::trim_function_name(__prof_core_type(__prof_core_fn))
    }};
}

/// Колсайт макроса (внутреннее).
#[doc(hidden)]
#[macro_export]
macro_rules! __prof_location {
    ($name:expr $(, category = $cat:expr)? $(, color = $color:expr)?) => {
        $crate::Location::new($name, ::core::file!(), ::core::line!(), $crate::function_name!())
            $(.with_category($cat))?
            $(.with_color($color))?
    };
}

/// Стек колсайта из `callstack` / `callstack = N` (внутреннее).
#[doc(hidden)]
#[macro_export]
macro_rules! __prof_stack {
    () => {
        $crate::CallsiteStack::Default
    };
    ($depth:expr) => {
        $crate::CallsiteStack::depth(($depth) as u32)
    };
}

/// Уровень сообщения по имени (внутреннее).
#[doc(hidden)]
#[macro_export]
macro_rules! __prof_level {
    (trace) => {
        $crate::Level::Trace
    };
    (debug) => {
        $crate::Level::Debug
    };
    (info) => {
        $crate::Level::Info
    };
    (warn) => {
        $crate::Level::Warn
    };
    (error) => {
        $crate::Level::Error
    };
}

/// Зона на установленном профайлере. Возвращает [`Guard`] — привяжите его.
///
/// ```
/// # use prof_core::profile_scope;
/// fn parse(rows: &[u32]) {
///     let _zone = profile_scope!("parse");
///     for row in rows {
///         // Аргумент форматируется только при включённой записи.
///         let _row = profile_scope!("row", row);
///         let _io = profile_scope!("read", category = "io", color = 0x4080FF);
///         let _fmt = profile_scope!("seek", "offset {}", row * 16);
///         _fmt.value(*row); // число к зоне (`ZoneValue`)
///     }
/// }
/// # parse(&[1, 2]);
/// ```
///
/// Форма: имя, затем **именованные параметры в любом порядке** —
/// `category = …`, `color = …`, `callstack` / `callstack = N` (каждый не
/// больше раза), затем необязательный текст зоны — строка формата с
/// аргументами (`"{:#x}", entry`) или одно выражение с `Display`:
///
/// ```
/// # use prof_core::profile_scope;
/// fn query(entry: u64) {
///     let _q = profile_scope!("db::high", category = "db", "{:#x}", entry);
///     let _c = profile_scope!("db::low", color = 0x40A0FF, category = "db", entry);
///     let _s = profile_scope!("db::scan", callstack, category = "db", "{} rows", 3);
/// }
/// # query(0x1000);
/// ```
///
/// Выключено (не установлен профайлер или запись выключена) — одна
/// `Relaxed`-загрузка и ветка: часы не читаются, аргументы (и `category`,
/// `color`) не вычисляются. Без фичи `enabled` макрос раскрывается в
/// пустой гард.
///
/// **Стек вызовов** (фича `callstack`, [`callstack`](crate::callstack)):
/// `profile_scope!("load", callstack)` — зоны колсайта пишутся со стеком
/// глубины профайлера ([`CallstackConfig::depth`]),
/// `profile_scope!("load", callstack = 24)` — своей глубины. Первый кадр
/// стека — функция, где стоит макрос. Без фичи — обычная зона.
///
/// ```
/// # use prof_core::profile_scope;
/// fn load() {
///     let _zone = profile_scope!("load", callstack);
///     let _deep = profile_scope!("parse", category = "io", callstack = 24);
/// }
/// # load();
/// ```
#[macro_export]
macro_rules! profile_scope {
    ($name:literal $(, $($rest:tt)*)?) => {
        $crate::__prof_zone!(@opts (lit $name) [] [] [] $($($rest)*)?)
    };
}

/// Зона с именем объемлющей функции (`module::function`).
///
/// Параметры — как у [`profile_scope!`] без имени: именованные
/// (`category`, `color`, `callstack`) в любом порядке, затем
/// необязательный текст (`profile_function!(arg)`,
/// `profile_function!("{:#x}", entry)`):
///
/// ```
/// # use prof_core::profile_function;
/// fn resolve(entry: u64) {
///     let _zone = profile_function!(category = "db", "{:#x}", entry);
/// }
/// # resolve(1);
/// ```
#[macro_export]
macro_rules! profile_function {
    ($($rest:tt)*) => {
        $crate::__prof_zone!(@opts (fn) [] [] [] $($rest)*)
    };
}

/// Разбор параметров [`profile_scope!`] / [`profile_function!`]
/// (внутреннее): `@opts (имя) [category] [color] [стек] остаток…`.
/// Именованные параметры снимаются по одному в любом порядке, остаток —
/// текст зоны; раскрытие — `__prof_zone_emit!`.
#[doc(hidden)]
#[macro_export]
macro_rules! __prof_zone {
    // ── Именованные параметры ──
    (@opts $n:tt [] $col:tt $st:tt category = $v:expr $(, $($rest:tt)*)?) => {
        $crate::__prof_zone!(@opts $n [$v] $col $st $($($rest)*)?)
    };
    (@opts $n:tt [$($c:tt)+] $col:tt $st:tt category = $($rest:tt)*) => {
        ::core::compile_error!("`category` задан дважды")
    };
    (@opts $n:tt $cat:tt [] $st:tt color = $v:expr $(, $($rest:tt)*)?) => {
        $crate::__prof_zone!(@opts $n $cat [$v] $st $($($rest)*)?)
    };
    (@opts $n:tt $cat:tt [$($c:tt)+] $st:tt color = $($rest:tt)*) => {
        ::core::compile_error!("`color` задан дважды")
    };
    (@opts $n:tt $cat:tt $col:tt [] callstack = $d:expr $(, $($rest:tt)*)?) => {
        $crate::__prof_zone!(@opts $n $cat $col [($d)] $($($rest)*)?)
    };
    (@opts $n:tt $cat:tt $col:tt [] callstack $(, $($rest:tt)*)?) => {
        $crate::__prof_zone!(@opts $n $cat $col [()] $($($rest)*)?)
    };
    (@opts $n:tt $cat:tt $col:tt [$($s:tt)+] callstack $($rest:tt)*) => {
        ::core::compile_error!("`callstack` задан дважды")
    };
    // ── Текст зоны ──
    (@opts $n:tt $cat:tt $col:tt $st:tt) => {
        $crate::__prof_zone_emit!($n $cat $col $st)
    };
    (@opts $n:tt $cat:tt $col:tt $st:tt $fmt:literal, $($arg:expr),+ $(,)?) => {
        $crate::__prof_zone_emit!($n $cat $col $st (fmt $fmt, $($arg),+))
    };
    (@opts $n:tt $cat:tt $col:tt $st:tt $arg:expr $(,)?) => {
        $crate::__prof_zone_emit!($n $cat $col $st (arg $arg))
    };
}

/// Колсайт зоны из разобранных параметров (внутреннее).
#[doc(hidden)]
#[macro_export]
macro_rules! __prof_zone_loc {
    ((lit $name:literal) [$($cat:expr)?] [$($col:expr)?]) => {
        $crate::Location::new($name, ::core::file!(), ::core::line!(), $crate::function_name!())
            $(.with_category($cat))?
            $(.with_color($col))?
    };
    ((fn) [$($cat:expr)?] [$($col:expr)?]) => {{
        let name = $crate::function_name!();
        $crate::Location::new(name, ::core::file!(), ::core::line!(), name)
            $(.with_category($cat))?
            $(.with_color($col))?
    }};
}

/// Раскрытие зоны (внутреннее): те же вызовы, что у прежних отдельных
/// форм, — горячий путь не меняется.
#[cfg(feature = "enabled")]
#[doc(hidden)]
#[macro_export]
macro_rules! __prof_zone_emit {
    ($n:tt $cat:tt $col:tt []) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::scope(&__PROF_SLOT, || $crate::__prof_zone_loc!($n $cat $col))
        } else {
            $crate::Guard::disabled()
        }
    }};
    ($n:tt $cat:tt $col:tt [$($st:tt)+]) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::scope_stack(
                &__PROF_SLOT,
                || $crate::__prof_zone_loc!($n $cat $col),
                $crate::__prof_stack! $($st)+,
            )
        } else {
            $crate::Guard::disabled()
        }
    }};
    ($n:tt $cat:tt $col:tt [] (fmt $fmt:literal, $($arg:expr),+)) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::scope_arg(
                &__PROF_SLOT,
                || $crate::__prof_zone_loc!($n $cat $col),
                &::core::format_args!($fmt, $($arg),+),
            )
        } else {
            $crate::Guard::disabled()
        }
    }};
    ($n:tt $cat:tt $col:tt [$($st:tt)+] (fmt $fmt:literal, $($arg:expr),+)) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::scope_stack_arg(
                &__PROF_SLOT,
                || $crate::__prof_zone_loc!($n $cat $col),
                $crate::__prof_stack! $($st)+,
                &::core::format_args!($fmt, $($arg),+),
            )
        } else {
            $crate::Guard::disabled()
        }
    }};
    ($n:tt $cat:tt $col:tt [] (arg $arg:expr)) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::scope_arg(&__PROF_SLOT, || $crate::__prof_zone_loc!($n $cat $col), &$arg)
        } else {
            $crate::Guard::disabled()
        }
    }};
    ($n:tt $cat:tt $col:tt [$($st:tt)+] (arg $arg:expr)) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::scope_stack_arg(
                &__PROF_SLOT,
                || $crate::__prof_zone_loc!($n $cat $col),
                $crate::__prof_stack! $($st)+,
                &$arg,
            )
        } else {
            $crate::Guard::disabled()
        }
    }};
}

/// Без фичи `enabled`: пустой гард, аргументы не вычисляются (но
/// проверяются компилятором).
#[cfg(not(feature = "enabled"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __prof_zone_emit {
    ($n:tt $cat:tt $col:tt $st:tt) => {
        $crate::Guard::disabled()
    };
    ($n:tt $cat:tt $col:tt $st:tt (fmt $fmt:literal, $($arg:expr),+)) => {{
        if false {
            let _ = ::core::format_args!($fmt, $($arg),+);
        }
        $crate::Guard::disabled()
    }};
    ($n:tt $cat:tt $col:tt $st:tt (arg $arg:expr)) => {{
        if false {
            let _ = &$arg;
        }
        $crate::Guard::disabled()
    }};
}

/// Отметка кадра: `profile_frame!()` — основной набор `"frame"`,
/// `profile_frame!("analysis")` — именованный. Пишется в поток текущего
/// потока ОС. Гарда нет.
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! profile_frame {
    () => {
        $crate::profile_frame!("frame")
    };
    ($name:literal) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::frame(&__PROF_SLOT, || {
                $crate::__prof_location!($name).with_role($crate::Role::Frame)
            });
        }
    }};
}

/// Без фичи `enabled`: ничего.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! profile_frame {
    () => {
        ()
    };
    ($name:literal) => {
        ()
    };
}

/// Начало разрывного кадра набора `$name` (`FrameStart`): загрузка
/// уровня, проход анализа — кадры с паузами между ними.
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! frame_start {
    ($name:literal) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::frame_start(&__PROF_SLOT, || {
                $crate::__prof_location!($name).with_role($crate::Role::Frame)
            });
        }
    }};
}

/// Без фичи `enabled`: ничего.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! frame_start {
    ($name:literal) => {
        ()
    };
}

/// Конец разрывного кадра набора `$name` (`FrameEnd`). Колсайт другой,
/// чем у `frame_start!`, — набор сопоставляется по имени.
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! frame_end {
    ($name:literal) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::frame_end(&__PROF_SLOT, || {
                $crate::__prof_location!($name).with_role($crate::Role::Frame)
            });
        }
    }};
}

/// Без фичи `enabled`: ничего.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! frame_end {
    ($name:literal) => {
        ()
    };
}

/// Разрывный кадр на время жизни гарда: `let _f = frame_scope!("load");`.
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! frame_scope {
    ($name:literal) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::frame_scope(&__PROF_SLOT, || {
                $crate::__prof_location!($name).with_role($crate::Role::Frame)
            })
        } else {
            $crate::FrameGuard::disabled()
        }
    }};
}

/// Без фичи `enabled`: пустой гард.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! frame_scope {
    ($name:literal) => {
        $crate::FrameGuard::disabled()
    };
}

/// Отсчёт графика: `profile_plot!("queue", len as f64)`; с оформлением —
/// `profile_plot!("rss", bytes as f64, PlotDef::new(PlotFormat::Memory))`.
/// Значение (`f64`) вычисляется только при записи; пишется в поток
/// текущего потока ОС.
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! profile_plot {
    ($name:literal, $value:expr $(,)?) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::plot(
                &__PROF_SLOT,
                || $crate::__prof_location!($name).with_role($crate::Role::Plot),
                $value,
            );
        }
    }};
    ($name:literal, $value:expr, $def:expr $(,)?) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::plot_def(
                &__PROF_SLOT,
                || $crate::__prof_location!($name).with_role($crate::Role::Plot),
                $def,
                $value,
            );
        }
    }};
}

/// Без фичи `enabled`: ничего, значение не вычисляется.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! profile_plot {
    ($name:literal, $value:expr $(, $def:expr)? $(,)?) => {{
        if false {
            let _ = &$value;
            $(let _ = &$def;)?
        }
    }};
}

/// Прирост монотонного счётчика (приводится к `f64`). Накопленное значение
/// считает анализ: приросты из разных мест с одним именем складываются в
/// один ряд. Учитывается только время записи.
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! profile_counter {
    ($name:literal, $delta:expr $(,)?) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::counter(
                &__PROF_SLOT,
                || $crate::__prof_location!($name).with_role($crate::Role::Plot),
                ($delta) as f64,
            );
        }
    }};
}

/// Без фичи `enabled`: ничего.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! profile_counter {
    ($name:literal, $delta:expr $(,)?) => {{
        if false {
            let _ = &$delta;
        }
    }};
}

/// Сообщение: `profile_message!("text")`, `profile_message!("x = {}", x)`,
/// с уровнем — `profile_message!(warn: "мало памяти: {}", free)`, с цветом
/// — `profile_message!(color = 0xFF8800, warn: "…")`. Форматируется только
/// при записи, прямо в кольцо потока.
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! profile_message {
    (color = $color:expr, $level:ident : $fmt:literal $(, $arg:expr)* $(,)?) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::message(
                &__PROF_SLOT,
                || $crate::__prof_location!("message").with_role($crate::Role::Message),
                $crate::__prof_level!($level),
                ::core::option::Option::Some($color),
                &::core::format_args!($fmt $(, $arg)*),
            );
        }
    }};
    ($level:ident : $fmt:literal $(, $arg:expr)* $(,)?) => {{
        static __PROF_SLOT: $crate::LocationSlot = $crate::LocationSlot::new();
        if $crate::is_armed() {
            $crate::__private::message(
                &__PROF_SLOT,
                || $crate::__prof_location!("message").with_role($crate::Role::Message),
                $crate::__prof_level!($level),
                ::core::option::Option::None,
                &::core::format_args!($fmt $(, $arg)*),
            );
        }
    }};
    ($fmt:literal $(, $arg:expr)* $(,)?) => {
        $crate::profile_message!(info: $fmt $(, $arg)*)
    };
}

/// Без фичи `enabled`: ничего.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! profile_message {
    (color = $color:expr, $level:ident : $fmt:literal $(, $arg:expr)* $(,)?) => {{
        if false {
            let _ = &$color;
            let _ = ::core::format_args!($fmt $(, $arg)*);
        }
    }};
    ($level:ident : $fmt:literal $(, $arg:expr)* $(,)?) => {{
        if false {
            let _ = ::core::format_args!($fmt $(, $arg)*);
        }
    }};
    ($fmt:literal $(, $arg:expr)* $(,)?) => {{
        if false {
            let _ = ::core::format_args!($fmt $(, $arg)*);
        }
    }};
}

/// Дописать текст к самой внутренней открытой зоне потока (`ZoneText`):
/// `zone_text!("items: {}", n)`.
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! zone_text {
    ($fmt:literal $(, $arg:expr)* $(,)?) => {{
        if $crate::is_armed() {
            $crate::__private::zone_text(&::core::format_args!($fmt $(, $arg)*));
        }
    }};
}

/// Без фичи `enabled`: ничего.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! zone_text {
    ($fmt:literal $(, $arg:expr)* $(,)?) => {{
        if false {
            let _ = ::core::format_args!($fmt $(, $arg)*);
        }
    }};
}

/// Число к самой внутренней открытой зоне потока (`ZoneValue`):
/// `zone_value!(bodies.len())`.
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! zone_value {
    ($value:expr $(,)?) => {{
        if $crate::is_armed() {
            $crate::__private::zone_value($crate::ZoneValue::from($value));
        }
    }};
}

/// Без фичи `enabled`: ничего.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! zone_value {
    ($value:expr $(,)?) => {{
        if false {
            let _ = &$value;
        }
    }};
}

/// Цвет `0xRRGGBB` самой внутренней открытой зоны потока (`ZoneColor`).
#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! zone_color {
    ($rgb:expr $(,)?) => {{
        if $crate::is_armed() {
            $crate::__private::zone_color($rgb);
        }
    }};
}

/// Без фичи `enabled`: ничего.
#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! zone_color {
    ($rgb:expr $(,)?) => {{
        if false {
            let _ = &$rgb;
        }
    }};
}

/// Короткий алиас [`profile_scope`].
#[macro_export]
macro_rules! scope {
    ($($t:tt)*) => {
        $crate::profile_scope!($($t)*)
    };
}

/// Короткий алиас [`profile_frame`].
#[macro_export]
macro_rules! frame_mark {
    ($($t:tt)*) => {
        $crate::profile_frame!($($t)*)
    };
}

/// Доступность текста записи; пустой текст Available не означает потерю.
pub use format::TextStatus;
