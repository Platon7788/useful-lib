//! Запись событий (передний край ядра) и коллектор.
//!
//! # Устройство
//!
//! Каждый поток ОС пишет **сырые записи** ([`crate::raw`]) в собственное
//! SPSC-кольцо ([`crate::ring`]) на `Box<[AtomicU64]>`. Запись события —
//! пара `Relaxed`-сохранений и одно `Release`-сохранение головы; на x86 это
//! обычные `mov`, без блокировок и без `unsafe`. Коллектор (фоновый поток
//! `prof-collector` или [`Profiler::drain_now`] / [`Profiler::sync`])
//! читает опубликованное **любого** потока в любой момент — хвост
//! простаивающего или завершившегося потока не теряется, — перекодирует
//! в wire-блоки формата §3 ([`crate::format`]) и раздаёт синкам
//! ([`crate::Sink`]).
//!
//! Кольца берутся из общего бюджета памяти
//! ([`ProfilerConfig::memory_budget`], 64 МиБ): новый поток при нехватке
//! получает кольцо меньше, но не меньше [`ProfilerConfig::min_ring_bytes`]
//! — никогда не остаётся без кольца (§4.3). Кольцо полно (коллектор
//! отстал) — событие теряется и считается; при возобновлении в поток
//! пишется `Gap`. Потерянное начало зоны не записывает и её конец — пары
//! не рвутся.

use std::cell::{Cell, RefCell};
use std::fmt::{self, Display, Write as _};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::clock::{Clock, ClockSource};
use crate::format::{
    BlockWriter, ClockKind, Level, MAX_ARG_BYTES, MAX_BLOCK_BYTES, MAX_MESSAGE_BYTES, PlotDef,
    StreamInfo, ZoneValue, wire_color,
};
use crate::location::{self, Location, LocationId, LocationSlot};
use crate::raw::{self, Transcoder};
use crate::ring::{Budget, RingReader, RingWriter, ThreadRing};
use crate::sink::{Sink, SinkId};
use crate::snapshot::{Snapshot, ThreadDef};

/// Кольцо потока по умолчанию (256 КиБ = 32 Ki слов, §4.3).
pub const DEFAULT_RING_BYTES: usize = 256 << 10;
/// Гарантированный минимум кольца (32 КиБ = 4 Ki слов).
pub const MIN_RING_BYTES: usize = 32 << 10;
/// Глобальный бюджет памяти по умолчанию (кольца + бэклог синков).
pub const DEFAULT_MEMORY_BUDGET: usize = 64 << 20;
/// Интервал фонового коллектора по умолчанию (адаптивно до 10 мс в
/// простое).
pub const DEFAULT_DRAIN_INTERVAL: Duration = Duration::from_millis(1);
/// Максимальный интервал фонового коллектора в простое.
const MAX_DRAIN_INTERVAL: Duration = Duration::from_millis(10);
/// Слив больше этого — коллектор не спит (плотный поток данных).
const HEAVY_DRAIN_BYTES: usize = 64 << 10;
/// Период `ClockCalib` в системном потоке.
const CALIB_PERIOD: Duration = Duration::from_secs(1);

/// Настройки [`Profiler`]. Удобнее — [`Profiler::builder`].
#[derive(Clone, Debug, PartialEq)]
pub struct ProfilerConfig {
    /// Часы (по умолчанию TSC с откатом на `Instant`).
    pub clock: ClockSource,
    /// Бюджет памяти колец и бэклога синков (по умолчанию 64 МиБ).
    pub memory_budget: usize,
    /// Желаемое кольцо потока (по умолчанию 256 КиБ).
    pub ring_bytes: usize,
    /// Гарантированный минимум кольца (по умолчанию 32 КиБ): выдаётся и
    /// сверх бюджета.
    pub min_ring_bytes: usize,
    /// Запись включена сразу.
    pub enabled: bool,
    /// Имя приложения для заголовка потока.
    pub app_name: String,
    /// Версия приложения для заголовка потока.
    pub app_version: String,
    /// Сведения о запуске для заголовка потока (`"level=forest"`).
    pub app_info: String,
    /// Запустить фоновый коллектор с этим интервалом. `None` — сливать
    /// вручную ([`Profiler::drain_now`], [`crate::Collector::update`]).
    pub collector_interval: Option<Duration>,
    /// Измерить накладные расходы пары begin/end при создании
    /// (`StreamInfo::zone_pair_ns`, ~2 мс).
    pub calibrate_overhead: bool,
}

impl Default for ProfilerConfig {
    fn default() -> Self {
        Self {
            clock: ClockSource::default(),
            memory_budget: DEFAULT_MEMORY_BUDGET,
            ring_bytes: DEFAULT_RING_BYTES,
            min_ring_bytes: MIN_RING_BYTES,
            enabled: false,
            app_name: String::new(),
            app_version: String::new(),
            app_info: String::new(),
            collector_interval: None,
            calibrate_overhead: false,
        }
    }
}

/// Построитель [`Profiler`] (`Profiler::builder()`).
///
/// ```
/// use prof_core::{ClockSource, Profiler};
///
/// let profiler = Profiler::builder()
///     .clock(ClockSource::Manual)
///     .memory_budget(16 << 20)
///     .app_info("demo, level=forest")
///     .enabled(true)
///     .build();
/// assert!(profiler.is_enabled());
/// assert_eq!(profiler.stream_info().app_info, "demo, level=forest");
/// ```
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct ProfilerBuilder {
    config: ProfilerConfig,
}

impl ProfilerBuilder {
    /// Часы.
    pub fn clock(mut self, clock: ClockSource) -> Self {
        self.config.clock = clock;
        self
    }

    /// Бюджет памяти, байт.
    pub fn memory_budget(mut self, bytes: usize) -> Self {
        self.config.memory_budget = bytes;
        self
    }

    /// Кольцо потока, байт (округляется до степени двойки слов).
    pub fn ring_bytes(mut self, bytes: usize) -> Self {
        self.config.ring_bytes = bytes;
        self
    }

    /// Гарантированный минимум кольца, байт.
    pub fn min_ring_bytes(mut self, bytes: usize) -> Self {
        self.config.min_ring_bytes = bytes;
        self
    }

    /// Запись включена сразу.
    pub fn enabled(mut self, on: bool) -> Self {
        self.config.enabled = on;
        self
    }

    /// Имя приложения.
    pub fn app_name(mut self, name: impl Into<String>) -> Self {
        self.config.app_name = name.into();
        self
    }

    /// Версия приложения.
    pub fn app_version(mut self, version: impl Into<String>) -> Self {
        self.config.app_version = version.into();
        self
    }

    /// Сведения о запуске.
    pub fn app_info(mut self, info: impl Into<String>) -> Self {
        self.config.app_info = info.into();
        self
    }

    /// Фоновый коллектор с интервалом [`DEFAULT_DRAIN_INTERVAL`].
    pub fn background_collector(self) -> Self {
        self.collector_interval(DEFAULT_DRAIN_INTERVAL)
    }

    /// Фоновый коллектор с интервалом `interval` (в простое — реже, до
    /// 10 мс).
    pub fn collector_interval(mut self, interval: Duration) -> Self {
        self.config.collector_interval = Some(interval);
        self
    }

    /// Измерить накладные расходы пары begin/end при создании.
    pub fn calibrate_overhead(mut self, on: bool) -> Self {
        self.config.calibrate_overhead = on;
        self
    }

    /// Настройки.
    #[must_use]
    pub fn config(&self) -> &ProfilerConfig {
        &self.config
    }

    /// Собрать профайлер.
    #[must_use]
    pub fn build(self) -> Profiler {
        Profiler::with_config(self.config)
    }

    /// Собрать и установить целью макросов ([`install`]).
    ///
    /// # Errors
    ///
    /// Профайлер уже установлен: возвращается собранный (не установленный).
    pub fn install(self) -> Result<Profiler, Profiler> {
        install(self.build())
    }
}

/// Счётчики записывающей стороны.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct RecorderStats {
    /// Потоков с кольцом, ещё не слитых до конца.
    pub threads: usize,
    /// Занято бюджета, байт (кольца + бэклог синков).
    pub memory_used: usize,
    /// Бюджет, байт.
    pub memory_budget: usize,
    /// Колец, выданных меньше желаемого (бюджет был тесен).
    pub reduced_rings: usize,
    /// Минимальных колец, выданных сверх бюджета.
    pub overcommitted_rings: usize,
    /// Всего потеряно событий за жизнь профайлера.
    pub dropped_events: u64,
}

static NEXT_PROFILER: AtomicU64 = AtomicU64::new(1);
static NEXT_THREAD: AtomicU32 = AtomicU32::new(1);

/// Быстрый флаг макросов на своей кэш-линии: читают все потоки на каждом
/// колсайте, пишут только `set_enabled`/`install`.
#[repr(align(64))]
struct Armed(AtomicBool);
static ARMED: Armed = Armed(AtomicBool::new(false));
static INSTALL: Mutex<()> = Mutex::new(());
static GLOBAL: OnceLock<Profiler> = OnceLock::new();

/// Поля горячего пути: потоки-писатели только читают их.
#[repr(align(64))]
#[derive(Debug)]
struct Hot {
    id: u64,
    enabled: AtomicBool,
    clock: Clock,
}

/// Кольцо потока с его именем.
#[derive(Debug)]
struct RingEntry {
    ring: Arc<ThreadRing>,
    thread_id: u32,
    os_tid: u64,
    name: Mutex<Arc<str>>,
}

struct Shared {
    hot: Hot,
    info: Arc<StreamInfo>,
    installed: AtomicBool,
    budget: Arc<Budget>,
    ring_words: usize,
    min_ring_words: usize,
    reduced_rings: AtomicUsize,
    threads: AtomicUsize,
    /// Потери, уже учтённые коллектором (производитель считает только
    /// в своём кольце — без общего счётчика на горячем пути).
    dropped_total: AtomicU64,
    /// Кольца, зарегистрированные писателями и ещё не подхваченные
    /// коллектором.
    new_rings: Mutex<Vec<Arc<RingEntry>>>,
    app_info: Mutex<Vec<String>>,
    consumer: Mutex<Consumer>,
    sinks: Mutex<SinkSet>,
    collector: Mutex<Option<CollectorThread>>,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared")
            .field("id", &self.hot.id)
            .field("enabled", &self.hot.enabled)
            .field("clock", &self.hot.clock)
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

/// Состояние потребителя: кольца, перекодировщики, что уже объявлено.
struct Consumer {
    rings: Vec<RingState>,
    callsites_sent: usize,
    plots_sent: usize,
    app_info_sent: usize,
    system_seq: u64,
    writer: BlockWriter,
    last_calib: Option<Instant>,
    threads: Arc<[ThreadDef]>,
    threads_dirty: bool,
    /// Слив для [`Profiler::drain_now`].
    snapshot: Snapshot,
}

struct RingState {
    entry: Arc<RingEntry>,
    reader: RingReader,
    transcoder: Transcoder,
    dropped_seen: u64,
    announced: Option<Arc<str>>,
    /// Поток завершён и слит целиком (`ThreadExit` записан).
    done: bool,
}

struct SinkSlot {
    id: SinkId,
    sink: Box<dyn Sink>,
    /// Ещё не получил преамбулу определений.
    fresh: bool,
}

struct SinkSet {
    next_id: u64,
    list: Vec<SinkSlot>,
}

struct CollectorThread {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

/// Инструментирующий профайлер: дешёвый клонируемый дескриптор.
///
/// [`Profiler::new`] / [`Profiler::builder`] — реальные часы,
/// [`Profiler::manual`] — ручные для тестов. Запись выключена до
/// [`Profiler::set_enabled`].
///
/// Макросы пишут в профайлер, переданный [`install`]. Свой экземпляр
/// записывает только зоны, открытые на нём напрямую, — так изолируются
/// тесты. Один поток может писать в несколько профайлеров: у каждого своё
/// кольцо, данные не теряются при переключении.
///
/// # Слив
///
/// Каждый слив ([`Profiler::drain_now`], [`Profiler::sync`], фоновый
/// коллектор) забирает опубликованное **всеми** потоками и раздаёт всем
/// синкам ([`Profiler::add_sink`]). Сливы сериализуются: одновременно
/// идёт один.
#[derive(Clone, Debug)]
pub struct Profiler {
    shared: Arc<Shared>,
}

impl Profiler {
    /// Лучшие доступные часы (TSC или `Instant`), запись выключена.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(ProfilerConfig::default())
    }

    /// Ручные часы (стоят до [`Profiler::advance`]), запись выключена.
    #[must_use]
    pub fn manual() -> Self {
        Self::with_config(ProfilerConfig {
            clock: ClockSource::Manual,
            ..ProfilerConfig::default()
        })
    }

    /// Построитель.
    pub fn builder() -> ProfilerBuilder {
        ProfilerBuilder::default()
    }

    /// Профайлер с настройками.
    #[must_use]
    pub fn with_config(config: ProfilerConfig) -> Self {
        let clock = Clock::new(config.clock);
        let epoch = clock.now();
        let mut info = clock.stream_info(epoch);
        info.app_name = config.app_name.clone().into();
        info.app_version = config.app_version.clone().into();
        info.app_info = config.app_info.clone().into();
        if config.calibrate_overhead {
            info.zone_pair_ns = calibrate(config.clock);
        }
        let ring_words = (config.ring_bytes / 8)
            .max(crate::ring::MIN_RING_WORDS)
            .next_power_of_two();
        let min_ring_words = (config.min_ring_bytes / 8)
            .max(crate::ring::MIN_RING_WORDS)
            .next_power_of_two()
            .min(ring_words);
        let profiler = Self {
            shared: Arc::new(Shared {
                hot: Hot {
                    id: NEXT_PROFILER.fetch_add(1, Ordering::Relaxed),
                    enabled: AtomicBool::new(config.enabled),
                    clock,
                },
                info: Arc::new(info),
                installed: AtomicBool::new(false),
                budget: Arc::new(Budget::new(config.memory_budget)),
                ring_words,
                min_ring_words,
                reduced_rings: AtomicUsize::new(0),
                threads: AtomicUsize::new(0),
                dropped_total: AtomicU64::new(0),
                new_rings: Mutex::new(Vec::new()),
                app_info: Mutex::new(Vec::new()),
                consumer: Mutex::new(Consumer {
                    rings: Vec::new(),
                    callsites_sent: 0,
                    plots_sent: 0,
                    app_info_sent: 0,
                    system_seq: 0,
                    writer: BlockWriter::new(),
                    last_calib: None,
                    threads: Arc::from([]),
                    threads_dirty: false,
                    snapshot: Snapshot::new(),
                }),
                sinks: Mutex::new(SinkSet {
                    next_id: 1,
                    list: Vec::new(),
                }),
                collector: Mutex::new(None),
            }),
        };
        if let Some(interval) = config.collector_interval {
            profiler.start_collector(interval);
        }
        profiler
    }

    /// Номер профайлера в процессе.
    #[inline]
    #[must_use]
    pub fn id(&self) -> u64 {
        self.shared.hot.id
    }

    /// Заголовок потока: часы, эпоха, калибровка, процесс.
    #[inline]
    #[must_use]
    pub fn stream_info(&self) -> &StreamInfo {
        &self.shared.info
    }

    /// Заголовок потока (общий `Arc`).
    #[inline]
    #[must_use]
    pub fn stream_info_arc(&self) -> Arc<StreamInfo> {
        Arc::clone(&self.shared.info)
    }

    /// Бюджет памяти профайлера (кольца + бэклог синков).
    #[inline]
    #[must_use]
    pub fn budget(&self) -> &Arc<Budget> {
        &self.shared.budget
    }

    /// Пишет ли профайлер события.
    #[inline]
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.shared.hot.enabled.load(Ordering::Relaxed)
    }

    /// Включить или выключить запись.
    ///
    /// Уже открытая зона всё равно закроется. Для установленного
    /// ([`install`]) профайлера переключает и быстрый флаг макросов.
    pub fn set_enabled(&self, on: bool) {
        let _gate = install_lock();
        let installed = self.shared.installed.load(Ordering::Relaxed);
        if on {
            self.shared.hot.enabled.store(true, Ordering::Release);
            if installed {
                ARMED.0.store(true, Ordering::Release);
            }
        } else {
            // Сначала гасим флаг макросов, потом свой.
            if installed {
                ARMED.0.store(false, Ordering::Release);
            }
            self.shared.hot.enabled.store(false, Ordering::Release);
        }
    }

    /// Сдвинуть ручные часы. `false` на реальных.
    #[allow(clippy::must_use_candidate)]
    pub fn advance(&self, delta_ns: u64) -> bool {
        self.shared.hot.clock.advance(delta_ns)
    }

    /// Текущие сырые тики.
    #[inline]
    #[must_use]
    pub fn now_ticks(&self) -> u64 {
        self.shared.hot.clock.now()
    }

    /// Наносекунды от эпохи профайлера (ось [`crate::Capture`]).
    #[inline]
    #[must_use]
    pub fn now_ns(&self) -> u64 {
        self.shared.info.ticks_to_ns(self.now_ticks())
    }

    /// Счётчики записывающей стороны.
    #[must_use]
    pub fn recorder_stats(&self) -> RecorderStats {
        let s = &self.shared;
        RecorderStats {
            threads: s.threads.load(Ordering::Relaxed),
            memory_used: s.budget.used(),
            memory_budget: s.budget.limit(),
            reduced_rings: s.reduced_rings.load(Ordering::Relaxed),
            overcommitted_rings: s.budget.overcommitted(),
            dropped_events: self.pending_dropped(),
        }
    }

    /// Все потери: учтённые коллектором плюс ещё не слитые из колец.
    fn pending_dropped(&self) -> u64 {
        let s = &self.shared;
        let c = lock(&s.consumer);
        let mut total = s.dropped_total.load(Ordering::Relaxed);
        for r in &c.rings {
            total += r.reader.ring().dropped().saturating_sub(r.dropped_seen);
        }
        drop(c);
        for e in lock(&s.new_rings).iter() {
            total += e.ring.dropped();
        }
        total
    }

    /// Добавить строку сведений о приложении (запись `AppInfo` в
    /// системный поток; получат и синки, подключённые позже).
    pub fn add_app_info(&self, text: impl Into<String>) {
        lock(&self.shared.app_info).push(text.into());
    }

    /// Оформление графика колсайта `id` (единицы, стиль, цвет).
    pub fn define_plot(&self, id: LocationId, def: PlotDef) {
        location::define_plot(id, def);
    }

    // ── Зоны ────────────────────────────────────────────────────────────

    /// Открыть зону колсайта `id`. Гард закрывает её при `drop`.
    #[inline]
    pub fn zone_id(&self, id: LocationId) -> Guard<'_> {
        if !self.is_enabled() {
            return Guard::disabled();
        }
        self.begin(id)
    }

    /// Открыть зону через ячейку колсайта (удобно без макросов).
    ///
    /// Первый вызов интернирует `callsite` в `slot`; дальше `callsite`
    /// игнорируется.
    #[inline]
    pub fn zone(&self, slot: &LocationSlot, callsite: Location) -> Guard<'_> {
        if !self.is_enabled() {
            return Guard::disabled();
        }
        self.begin(slot.get_or_intern(|| callsite))
    }

    /// [`Profiler::zone`] с текстовым аргументом. `arg` форматируется
    /// только при включённой записи, прямо в кольцо потока, без `String`.
    #[inline]
    pub fn zone_arg(
        &self,
        slot: &LocationSlot,
        callsite: Location,
        arg: impl Display,
    ) -> Guard<'_> {
        if !self.is_enabled() {
            return Guard::disabled();
        }
        self.begin_arg(slot.get_or_intern(|| callsite), &arg)
    }

    /// [`Profiler::zone_id`] с текстовым аргументом.
    #[inline]
    pub fn zone_id_arg(&self, id: LocationId, arg: impl Display) -> Guard<'_> {
        if !self.is_enabled() {
            return Guard::disabled();
        }
        self.begin_arg(id, &arg)
    }

    /// Открыть зону без гарда — для адаптеров (`tracing`). Закрыть **на
    /// том же потоке** через [`Profiler::end_detached`].
    #[must_use = "без токена зона не закроется"]
    pub fn begin_detached(&self, id: LocationId, arg: Option<&dyn Display>) -> Option<ZoneToken> {
        if !self.is_enabled() {
            return None;
        }
        let guard = match arg {
            Some(arg) => self.begin_arg(id, arg),
            None => self.begin(id),
        };
        let token = guard.token();
        std::mem::forget(guard);
        token
    }

    /// Закрыть зону, открытую [`Profiler::begin_detached`].
    pub fn end_detached(&self, token: ZoneToken) {
        self.end(token.depth);
    }

    /// Начало зоны без проверки `enabled` (макросы уже проверили
    /// [`is_armed`]).
    #[doc(hidden)]
    #[inline]
    pub fn begin(&self, id: LocationId) -> Guard<'_> {
        let clock = &self.shared.hot.clock;
        let depth = with_binding(self, |b| {
            let depth = b.depth;
            if depth == u16::MAX {
                return None;
            }
            let time = clock.now();
            if !b.push2(raw::header(raw::BEGIN, 1, depth, id.raw()), time, time) {
                // Начало потеряно — конец тоже не пишем, пара цела.
                return None;
            }
            b.depth = depth + 1;
            Some(depth)
        });
        match depth {
            Some(depth) => Guard {
                profiler: Some(self),
                depth,
                _unsend: PhantomData,
            },
            None => Guard::disabled(),
        }
    }

    #[inline]
    #[doc(hidden)]
    pub fn begin_arg(&self, id: LocationId, arg: &dyn Display) -> Guard<'_> {
        let clock = &self.shared.hot.clock;
        let depth = with_binding(self, |b| {
            let depth = b.depth;
            if depth == u16::MAX {
                return None;
            }
            let time = clock.now();
            if !b.push_text(
                raw::BEGIN_TEXT,
                depth,
                id.raw(),
                time,
                &[],
                MAX_ARG_BYTES,
                format_args!("{arg}"),
            ) {
                return None;
            }
            b.depth = depth + 1;
            Some(depth)
        });
        match depth {
            Some(depth) => Guard {
                profiler: Some(self),
                depth,
                _unsend: PhantomData,
            },
            None => Guard::disabled(),
        }
    }

    #[inline]
    fn end(&self, depth: u16) {
        let clock = &self.shared.hot.clock;
        let time = clock.now();
        with_binding(self, |b| {
            // Глубина не меньше текущей — зону уже закрыл внешний гард
            // (нарушенный порядок `drop`): поток остаётся согласованным.
            if depth >= b.depth {
                return None;
            }
            // Внутренние гарды забыты (`mem::forget`) — закрываем их
            // синтезированными концами, чтобы вложенность не поехала.
            while b.depth > depth + 1 {
                let d = b.depth - 1;
                b.push2(
                    raw::header(raw::END, 1, d, raw::END_UNTERMINATED),
                    time,
                    time,
                );
                b.depth = d;
            }
            b.push2(raw::header(raw::END, 1, depth, 0), time, time);
            b.depth = depth;
            Some(())
        });
    }

    /// Дописать текст к самой внутренней открытой зоне этого потока
    /// (`ZoneText`, через перевод строки). Нет открытой зоны — ничего.
    pub fn zone_text(&self, text: impl Display) {
        self.zone_text_at(None, &text);
    }

    /// Число к самой внутренней открытой зоне этого потока (`ZoneValue`).
    pub fn zone_value(&self, value: impl Into<ZoneValue>) {
        self.zone_value_at(None, value.into());
    }

    /// Цвет `0xRRGGBB` самой внутренней открытой зоны (`ZoneColor`).
    pub fn zone_color(&self, rgb: u32) {
        self.zone_color_at(None, rgb);
    }

    /// Применить к зоне глубины `depth` (гард) или к верхней (`None`).
    fn top_matches(b: &Binding, depth: Option<u16>) -> bool {
        b.depth > 0 && depth.is_none_or(|d| d + 1 == b.depth)
    }

    fn zone_text_at(&self, depth: Option<u16>, text: &dyn Display) {
        if !self.is_enabled() {
            return;
        }
        let clock = &self.shared.hot.clock;
        with_binding(self, |b| {
            if !Self::top_matches(b, depth) {
                return None;
            }
            let time = clock.now();
            b.push_text(
                raw::ZONE_TEXT,
                b.depth - 1,
                0,
                time,
                &[],
                MAX_ARG_BYTES,
                format_args!("{text}"),
            )
            .then_some(())
        });
    }

    fn zone_value_at(&self, depth: Option<u16>, value: ZoneValue) {
        if !self.is_enabled() {
            return;
        }
        let clock = &self.shared.hot.clock;
        with_binding(self, |b| {
            if !Self::top_matches(b, depth) {
                return None;
            }
            let time = clock.now();
            let (tag, bits) = value.to_raw();
            let d = b.depth - 1;
            b.push_words(
                &[
                    raw::header(raw::ZONE_VALUE, 2, d, u32::from(tag)),
                    time,
                    bits,
                ],
                time,
            )
            .then_some(())
        });
    }

    fn zone_color_at(&self, depth: Option<u16>, rgb: u32) {
        if !self.is_enabled() {
            return;
        }
        let clock = &self.shared.hot.clock;
        with_binding(self, |b| {
            if !Self::top_matches(b, depth) {
                return None;
            }
            let time = clock.now();
            let d = b.depth - 1;
            b.push2(
                raw::header(raw::ZONE_COLOR, 1, d, rgb & 0x00FF_FFFF),
                time,
                time,
            )
            .then_some(())
        });
    }

    // ── Отметки ─────────────────────────────────────────────────────────

    fn mark(&self, kind: u8, id: LocationId) {
        if !self.is_enabled() {
            return;
        }
        let clock = &self.shared.hot.clock;
        with_binding(self, |b| {
            let time = clock.now();
            b.push2(raw::header(kind, 1, 0, id.raw()), time, time)
                .then_some(())
        });
    }

    /// Отметка кадра набора `id` (главный цикл, проход анализа…) — на
    /// текущем потоке ОС.
    pub fn frame(&self, id: LocationId) {
        self.mark(raw::FRAME, id);
    }

    /// Начало разрывного кадра набора `id` (`FrameStart`).
    pub fn frame_start(&self, id: LocationId) {
        self.mark(raw::FRAME_START, id);
    }

    /// Конец разрывного кадра набора `id` (`FrameEnd`).
    pub fn frame_end(&self, id: LocationId) {
        self.mark(raw::FRAME_END, id);
    }

    /// Разрывный кадр до `drop` гарда.
    pub fn frame_scope(&self, id: LocationId) -> FrameGuard<'_> {
        if !self.is_enabled() {
            return FrameGuard::disabled();
        }
        self.frame_start(id);
        FrameGuard {
            profiler: Some(self),
            id,
            _unsend: PhantomData,
        }
    }

    /// Отсчёт графика — на текущем потоке ОС.
    pub fn plot(&self, id: LocationId, value: f64) {
        self.value(raw::PLOT, id, value);
    }

    /// Прирост монотонного счётчика. Накопленное значение считает
    /// анализ ([`crate::Series`]) — без атомарного RMW на горячем пути, и
    /// приросты из разных мест с одним именем складываются в один ряд.
    pub fn counter(&self, id: LocationId, delta: f64) {
        self.value(raw::COUNTER, id, delta);
    }

    fn value(&self, kind: u8, id: LocationId, value: f64) {
        if !self.is_enabled() {
            return;
        }
        let clock = &self.shared.hot.clock;
        with_binding(self, |b| {
            let time = clock.now();
            b.push_words(
                &[raw::header(kind, 2, 0, id.raw()), time, value.to_bits()],
                time,
            )
            .then_some(())
        });
    }

    /// Текстовое сообщение. Форматируется только при включённой записи,
    /// прямо в кольцо потока; длиннее [`MAX_MESSAGE_BYTES`] — обрезается.
    pub fn message(&self, id: LocationId, level: Level, text: impl Display) {
        self.message_colored(id, level, None, text);
    }

    /// Сообщение с цветом `0xRRGGBB`.
    pub fn message_colored(
        &self,
        id: LocationId,
        level: Level,
        color: Option<u32>,
        text: impl Display,
    ) {
        if !self.is_enabled() {
            return;
        }
        let clock = &self.shared.hot.clock;
        with_binding(self, |b| {
            let time = clock.now();
            b.push_text(
                raw::MESSAGE,
                level as u16,
                id.raw(),
                time,
                &[u64::from(wire_color(color))],
                MAX_MESSAGE_BYTES,
                format_args!("{text}"),
            )
            .then_some(())
        });
    }

    /// Программная аннотация интервала `[from_ticks, to_ticks]` (тики —
    /// [`Profiler::now_ticks`]) с цветом и текстом.
    pub fn annotate(&self, from_ticks: u64, to_ticks: u64, color: Option<u32>, text: impl Display) {
        if !self.is_enabled() {
            return;
        }
        with_binding(self, |b| {
            b.push_text(
                raw::ANNOTATION,
                0,
                0,
                from_ticks,
                &[to_ticks.max(from_ticks), u64::from(wire_color(color))],
                MAX_MESSAGE_BYTES,
                format_args!("{text}"),
            )
            .then_some(())
        });
    }

    // ── Расширения ──────────────────────────────────────────────────────

    /// Записать в поток текущего потока ОС запись расширения — точка
    /// подключения `prof-alloc`, `prof-sys` и пользовательских видов
    /// (SPEC §3.4: `wire_kind` из `0x80..=0xFE`). `timed` — перед `payload`
    /// в wire-запись идёт дельта времени (как у записей ядра). Читатели,
    /// не знающие вида, пропускают его по длине.
    ///
    /// `false` — запись выключена, вид вне диапазона расширений, `payload`
    /// длиннее 1984 байт или событие потеряно (кольцо полно).
    #[allow(clippy::must_use_candidate)]
    pub fn ext_record(&self, wire_kind: u8, timed: bool, payload: &[u8]) -> bool {
        if !self.is_enabled()
            || !(0x80..=0xFE).contains(&wire_kind)
            || payload.len() > MAX_MESSAGE_BYTES
        {
            return false;
        }
        let clock = &self.shared.hot.clock;
        with_binding(self, |b| {
            let time = clock.now();
            b.push_ext(u16::from(wire_kind), u32::from(timed), time, payload)
                .then_some(())
        })
        .is_some()
    }

    // ── Синки и коллектор ───────────────────────────────────────────────

    /// Добавить синк. Первым он получит преамбулу со всеми определениями.
    #[allow(clippy::must_use_candidate)]
    pub fn add_sink(&self, sink: Box<dyn Sink>) -> SinkId {
        let mut sinks = lock(&self.shared.sinks);
        let id = SinkId(sinks.next_id);
        sinks.next_id += 1;
        sinks.list.push(SinkSlot {
            id,
            sink,
            fresh: true,
        });
        id
    }

    /// Слить профайлер, убрать синк и закрыть его (`Sink::on_close`).
    /// `false` — такого синка нет.
    #[allow(clippy::must_use_candidate)]
    pub fn remove_sink(&self, id: SinkId) -> bool {
        self.drain_now();
        let slot = {
            let mut sinks = lock(&self.shared.sinks);
            let at = sinks.list.iter().position(|s| s.id == id);
            at.map(|at| sinks.list.remove(at))
        };
        match slot {
            Some(mut slot) => {
                slot.sink.on_close();
                true
            }
            None => false,
        }
    }

    /// Убрать синк без слива и без `Sink::on_close` и вернуть его.
    #[allow(clippy::must_use_candidate)]
    pub fn detach_sink(&self, id: SinkId) -> Option<Box<dyn Sink>> {
        let mut sinks = lock(&self.shared.sinks);
        let at = sinks.list.iter().position(|s| s.id == id)?;
        Some(sinks.list.remove(at).sink)
    }

    /// Синков сейчас.
    #[must_use]
    pub fn sink_count(&self) -> usize {
        lock(&self.shared.sinks).list.len()
    }

    /// Писать поток в файл `.prof` (lz4, индекс, футер) — синк
    /// [`crate::export::StreamRecorder`]. Файл закрывается
    /// [`Profiler::remove_sink`] или [`Profiler::shutdown`]; после краха
    /// процесса он читается без футера.
    ///
    /// # Errors
    ///
    /// Не удалось создать файл.
    pub fn record_to_file(&self, path: impl AsRef<std::path::Path>) -> std::io::Result<SinkId> {
        let recorder = crate::export::StreamRecorder::create(path, self.stream_info())?;
        Ok(self.add_sink(Box::new(recorder)))
    }

    /// Запустить фоновый коллектор `prof-collector` (сливает каждые
    /// `interval`, в простое реже — до 10 мс). `false` — уже запущен или
    /// поток не создался.
    #[allow(clippy::must_use_candidate)]
    pub fn start_collector(&self, interval: Duration) -> bool {
        let mut slot = lock(&self.shared.collector);
        if slot.is_some() {
            return false;
        }
        let weak = Arc::downgrade(&self.shared);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_in = Arc::clone(&stop);
        let interval = interval.max(Duration::from_micros(50));
        let spawned = std::thread::Builder::new()
            .name("prof-collector".into())
            .spawn(move || collector_loop(&weak, &stop_in, interval));
        match spawned {
            Ok(handle) => {
                *slot = Some(CollectorThread { stop, handle });
                true
            }
            Err(_) => false,
        }
    }

    /// Остановить фоновый коллектор (дожидается последнего слива).
    pub fn stop_collector(&self) {
        let thread = lock(&self.shared.collector).take();
        if let Some(thread) = thread {
            thread.stop.store(true, Ordering::Release);
            thread.handle.thread().unpark();
            let _ = thread.handle.join();
        }
    }

    /// Работает ли фоновый коллектор.
    #[must_use]
    pub fn collector_running(&self) -> bool {
        lock(&self.shared.collector).is_some()
    }

    /// Остановить коллектор, слить всё и закрыть все синки (файлы
    /// получают индекс и футер). Запись дальше возможна — нужен новый
    /// синк. Установленный профайлер живёт до конца процесса: зовите
    /// `shutdown` перед выходом, чтобы файл был полным.
    pub fn shutdown(&self) {
        self.stop_collector();
        self.drain_now();
        let slots = std::mem::take(&mut lock(&self.shared.sinks).list);
        for mut slot in slots {
            slot.sink.on_close();
        }
    }

    // ── Слив ────────────────────────────────────────────────────────────

    /// Слить профайлер и раздать слив синкам. `true` — были данные.
    #[allow(clippy::must_use_candidate)]
    pub fn drain_now(&self) -> bool {
        self.shared.drain_internal()
    }

    /// Слить профайлер: всё опубликованное всеми потоками. Слив получают
    /// и синки.
    #[must_use]
    pub fn sync(&self) -> Snapshot {
        let mut out = Snapshot::new();
        self.sync_into(&mut out);
        out
    }

    /// Слить в `out`, переиспользуя его буферы (синки тоже получают слив).
    pub fn sync_into(&self, out: &mut Snapshot) {
        let mut consumer = lock(&self.shared.consumer);
        self.shared.drain(&mut consumer, out);
    }
}

impl Default for Profiler {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

fn collector_loop(weak: &Weak<Shared>, stop: &AtomicBool, interval: Duration) {
    let mut sleep = interval;
    loop {
        let Some(shared) = weak.upgrade() else { return };
        let drained = shared.drain_bytes();
        drop(shared);
        if stop.load(Ordering::Acquire) {
            return;
        }
        if drained >= HEAVY_DRAIN_BYTES {
            // Поток данных плотный: сон (на Windows — квант таймера
            // ~15 мс, а не 1 мс) переполнил бы кольца. Сливаем сразу.
            sleep = interval;
            std::thread::yield_now();
            continue;
        }
        // Адаптивно: пусто — спим дольше (до 10 мс), есть данные — чаще.
        sleep = if drained > 0 {
            interval
        } else {
            (sleep * 2).min(MAX_DRAIN_INTERVAL.max(interval))
        };
        std::thread::park_timeout(sleep);
        if stop.load(Ordering::Acquire) {
            // Последний слив перед остановкой.
            if let Some(shared) = weak.upgrade() {
                shared.drain_internal();
            }
            return;
        }
    }
}

/// Калибровка накладных расходов: медиана пары begin/end пустой зоны
/// на изолированном профайлере с теми же часами, нс.
fn calibrate(clock: ClockSource) -> f64 {
    const ROUNDS: usize = 7;
    const PAIRS: u32 = 4096;
    static SLOT: LocationSlot = LocationSlot::new();
    let scratch = Profiler::with_config(ProfilerConfig {
        clock,
        enabled: true,
        ring_bytes: 1 << 20,
        ..ProfilerConfig::default()
    });
    let id = SLOT.get_or_intern(|| {
        Location::new("prof.calibrate", file!(), line!(), "prof_core::calibrate")
    });
    let mut samples = Vec::with_capacity(ROUNDS);
    let mut sink = Snapshot::new();
    for _ in 0..ROUNDS {
        let start = Instant::now();
        for _ in 0..PAIRS {
            drop(scratch.begin(id));
        }
        samples.push(start.elapsed().as_nanos() as f64 / f64::from(PAIRS));
        scratch.sync_into(&mut sink);
    }
    unbind(scratch.id());
    samples.sort_by(f64::total_cmp);
    samples[ROUNDS / 2]
}

impl Shared {
    /// Слив во внутренний снимок.
    fn drain_internal(&self) -> bool {
        let mut consumer = lock(&self.consumer);
        let mut out = std::mem::take(&mut consumer.snapshot);
        self.drain(&mut consumer, &mut out);
        let busy = !out.is_empty() || out.dropped_events > 0;
        consumer.snapshot = out;
        busy
    }

    /// Слив во внутренний снимок; байт блоков потоков (не системных).
    fn drain_bytes(&self) -> usize {
        let mut consumer = lock(&self.consumer);
        let mut out = std::mem::take(&mut consumer.snapshot);
        self.drain(&mut consumer, &mut out);
        let bytes = out
            .blocks
            .iter()
            .filter(|b| b.stream_id != 0)
            .map(|b| b.bytes.len())
            .sum::<usize>()
            + usize::from(out.dropped_events > 0);
        consumer.snapshot = out;
        bytes
    }

    fn drain(&self, c: &mut Consumer, out: &mut Snapshot) {
        // Преамбула для новых синков — из определений, объявленных **до**
        // этого слива: новые придут в самом сливе, в порядке появления.
        let prelude = lock(&self.sinks)
            .list
            .iter()
            .any(|s| s.fresh)
            .then(|| self.prelude(c));
        // Новые кольца.
        {
            let mut new = lock(&self.new_rings);
            for entry in new.drain(..) {
                c.rings.push(RingState {
                    reader: RingReader::new(Arc::clone(&entry.ring)),
                    transcoder: Transcoder::new(entry.thread_id),
                    entry,
                    dropped_seen: 0,
                    announced: None,
                    done: false,
                });
                c.threads_dirty = true;
            }
        }
        // Переименования.
        for r in &c.rings {
            let name = lock(&r.entry.name);
            if !r.announced.as_ref().is_some_and(|a| Arc::ptr_eq(a, &name)) {
                c.threads_dirty = true;
            }
        }
        if c.threads_dirty {
            c.threads = c
                .rings
                .iter()
                .map(|r| ThreadDef {
                    stream_id: r.entry.thread_id,
                    os_tid: r.entry.os_tid,
                    name: Arc::clone(&lock(&r.entry.name)),
                })
                .collect();
        }
        let locations = location::locations();
        let plots = location::plot_defs();
        out.reset_tables(
            &self.info,
            Arc::clone(&locations),
            Arc::clone(&plots),
            Arc::clone(&c.threads),
        );

        // Системный блок: новые определения и калибровка часов.
        let mut sys = SysBlock::default();
        for (index, loc) in locations.iter().enumerate().skip(c.callsites_sent) {
            sys.writer(c, out).def_callsite(location_id(index), loc);
        }
        c.callsites_sent = c.callsites_sent.max(locations.len());
        for (id, def) in plots.iter().skip(c.plots_sent) {
            sys.writer(c, out).def_plot(*id, def);
        }
        c.plots_sent = c.plots_sent.max(plots.len());
        if c.threads_dirty {
            for i in 0..c.rings.len() {
                let name = Arc::clone(&lock(&c.rings[i].entry.name));
                let (thread_id, os_tid) = (c.rings[i].entry.thread_id, c.rings[i].entry.os_tid);
                match c.rings[i].announced.take() {
                    Some(prev) if Arc::ptr_eq(&prev, &name) => {}
                    Some(_) => sys.writer(c, out).thread_rename(thread_id, &name),
                    None => sys.writer(c, out).def_thread(thread_id, os_tid, &name),
                }
                c.rings[i].announced = Some(name);
            }
            c.threads_dirty = false;
        }
        {
            let infos = lock(&self.app_info);
            for text in infos.iter().skip(c.app_info_sent) {
                sys.writer(c, out).app_info(text);
            }
            c.app_info_sent = infos.len();
        }
        if self.hot.clock.kind() == ClockKind::Tsc
            && c.last_calib.is_none_or(|t| t.elapsed() >= CALIB_PERIOD)
        {
            c.last_calib = Some(Instant::now());
            let tick = self.hot.clock.now();
            let os = crate::clock::os_ns();
            sys.writer(c, out).clock_calib(tick, os);
        }
        sys.finish(c, out);

        // Кольца потоков.
        let mut finished = false;
        for r in &mut c.rings {
            finished |= drain_ring(r, out);
        }
        self.dropped_total
            .fetch_add(out.dropped_events, Ordering::Relaxed);
        if finished {
            let before = c.rings.len();
            c.rings.retain(|r| !r.done);
            let removed = before - c.rings.len();
            self.threads.fetch_sub(removed, Ordering::Relaxed);
            c.threads = c
                .rings
                .iter()
                .map(|r| ThreadDef {
                    stream_id: r.entry.thread_id,
                    os_tid: r.entry.os_tid,
                    name: Arc::clone(&lock(&r.entry.name)),
                })
                .collect();
            out.threads = Arc::clone(&c.threads);
        }

        // Синки: новым — преамбула со всеми определениями.
        let mut sinks = lock(&self.sinks);
        for slot in &mut sinks.list {
            if slot.fresh {
                slot.fresh = false;
                // Синк, добавленный во время слива, получает преамбулу по
                // состоянию после слива: часть определений повторится в
                // `out` — повтор безвреден.
                match &prelude {
                    Some(p) => slot.sink.on_snapshot(p),
                    None => slot.sink.on_snapshot(&self.prelude(c)),
                }
            }
            slot.sink.on_snapshot(out);
        }
    }

    /// Преамбула позднего синка: все уже объявленные определения
    /// системными блоками.
    fn prelude(&self, c: &Consumer) -> Snapshot {
        let locations = location::locations();
        let plots = location::plot_defs();
        let mut out = Snapshot::new();
        out.reset_tables(
            &self.info,
            Arc::clone(&locations),
            Arc::clone(&plots),
            Arc::clone(&c.threads),
        );
        let mut w = BlockWriter::new();
        let mut seq = 0u64;
        let mut open = false;
        let mut roll = |w: &mut BlockWriter, out: &mut Snapshot, open: &mut bool| {
            if *open && w.len() + 4096 <= MAX_BLOCK_BYTES {
                return;
            }
            if *open {
                let (bytes, meta) = w.finish_with_meta();
                crate::raw::BlockSink::block(out, 0, bytes, meta);
            }
            w.begin(crate::raw::BlockSink::buffer(out), 0, seq, 0);
            seq += 1;
            *open = true;
        };
        for (index, loc) in locations.iter().enumerate().take(c.callsites_sent) {
            roll(&mut w, &mut out, &mut open);
            w.def_callsite(location_id(index), loc);
        }
        for (id, def) in plots.iter().take(c.plots_sent) {
            roll(&mut w, &mut out, &mut open);
            w.def_plot(*id, def);
        }
        for r in &c.rings {
            if let Some(name) = &r.announced {
                roll(&mut w, &mut out, &mut open);
                w.def_thread(r.entry.thread_id, r.entry.os_tid, name);
            }
        }
        for text in lock(&self.app_info).iter().take(c.app_info_sent) {
            roll(&mut w, &mut out, &mut open);
            w.app_info(text);
        }
        if open {
            let (bytes, meta) = w.finish_with_meta();
            crate::raw::BlockSink::block(&mut out, 0, bytes, meta);
        }
        out
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Последний дескриптор ушёл: коллектор (держит `Weak`) выйдет сам;
        // дописываем хвост и закрываем синки.
        if let Some(thread) = lock(&self.collector).take() {
            thread.stop.store(true, Ordering::Release);
            thread.handle.thread().unpark();
        }
        let has_sinks = !lock(&self.sinks).list.is_empty();
        if has_sinks {
            self.drain_internal();
            let slots = std::mem::take(&mut lock(&self.sinks).list);
            for mut slot in slots {
                slot.sink.on_close();
            }
        }
    }
}

fn location_id(index: usize) -> LocationId {
    LocationId::from_raw(u32::try_from(index + 1).unwrap_or(u32::MAX))
}

/// Слить одно кольцо. `true` — поток завершён и слит целиком.
fn drain_ring(r: &mut RingState, out: &mut Snapshot) -> bool {
    // `closed` читаем до данных: всё записанное до закрытия уже видно.
    let closed = r.reader.ring().is_closed();
    let dropped = r.reader.ring().dropped();
    let dropped_now = dropped.saturating_sub(r.dropped_seen);
    r.dropped_seen = dropped;
    r.transcoder.add_dropped(dropped_now);
    out.dropped_events += dropped_now;
    let view = r.reader.view();
    let available = crate::raw::Words::len(&view);
    let used = r.transcoder.transcode(&view, 0, available, out);
    // Закрытое кольцо дочитываем целиком (оборванного хвоста не бывает:
    // голова публикуется только после целой записи).
    r.reader.consume(if closed { available } else { used });
    if closed && r.reader.is_drained() {
        r.transcoder.thread_exit(out);
        r.transcoder.flush(out);
        r.done = true;
        return true;
    }
    r.transcoder.flush(out);
    false
}

/// Системный блок, который открывается только если есть что писать.
#[derive(Default)]
struct SysBlock {
    open: bool,
}

impl SysBlock {
    fn writer<'c>(&mut self, c: &'c mut Consumer, out: &mut Snapshot) -> &'c mut BlockWriter {
        if !self.open || c.writer.len() > MAX_BLOCK_BYTES - 4096 {
            if self.open {
                let (bytes, meta) = c.writer.finish_with_meta();
                crate::raw::BlockSink::block(out, 0, bytes, meta);
            }
            let seq = c.system_seq;
            c.system_seq += 1;
            let buf = crate::raw::BlockSink::buffer(out);
            c.writer.begin(buf, 0, seq, 0);
            self.open = true;
        }
        &mut c.writer
    }

    fn finish(&mut self, c: &mut Consumer, out: &mut Snapshot) {
        if self.open {
            self.open = false;
            let (bytes, meta) = c.writer.finish_with_meta();
            crate::raw::BlockSink::block(out, 0, bytes, meta);
        }
    }
}

/// Токен зоны без гарда ([`Profiler::begin_detached`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ZoneToken {
    depth: u16,
}

impl ZoneToken {
    /// Глубина зоны.
    #[inline]
    #[must_use]
    pub const fn depth(self) -> u16 {
        self.depth
    }
}

/// Закрывает зону при `drop`.
///
/// Привязывайте: `let _zone = ...`. `let _ = ...` закрывает зону сразу же.
/// Гард `!Send` и `!Sync`: зона закрывается на том же потоке, где открыта.
/// Это **не** защищает от удержания через `.await` в однопоточном
/// исполнителе — там зона растянется на время ожидания, а соседние задачи
/// окажутся «внутри» неё. Для асинхронного кода используйте
/// `#[prof_core::profile]` на `async fn` или адаптер `tracing`.
///
/// Порядок `drop` может быть нарушен и гард может быть забыт
/// (`mem::forget`): поток остаётся согласованным — забытые зоны
/// закрываются внешним концом (помечаются незавершёнными), запоздавший
/// конец отбрасывается.
#[must_use = "привяжите гард: `let _zone = ...`, иначе зона закроется сразу"]
pub struct Guard<'a> {
    profiler: Option<&'a Profiler>,
    depth: u16,
    _unsend: PhantomData<*const ()>,
}

impl Guard<'_> {
    /// Гард, который ничего не пишет.
    #[inline(always)]
    pub const fn disabled() -> Guard<'static> {
        Guard {
            profiler: None,
            depth: 0,
            _unsend: PhantomData,
        }
    }

    /// `true`, если гард закроет записанную зону.
    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.profiler.is_some()
    }

    /// Дописать текст к зоне гарда (`ZoneText`). Действует, только пока
    /// зона гарда — самая внутренняя открытая.
    pub fn text(&self, text: impl Display) {
        if let Some(p) = self.profiler {
            p.zone_text_at(Some(self.depth), &text);
        }
    }

    /// Число к зоне гарда (`ZoneValue`).
    pub fn value(&self, value: impl Into<ZoneValue>) {
        if let Some(p) = self.profiler {
            p.zone_value_at(Some(self.depth), value.into());
        }
    }

    /// Цвет `0xRRGGBB` зоны гарда (`ZoneColor`).
    pub fn color(&self, rgb: u32) {
        if let Some(p) = self.profiler {
            p.zone_color_at(Some(self.depth), rgb);
        }
    }

    fn token(&self) -> Option<ZoneToken> {
        self.profiler.map(|_| ZoneToken { depth: self.depth })
    }
}

impl fmt::Debug for Guard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guard")
            .field("active", &self.is_active())
            .field("depth", &self.depth)
            .finish()
    }
}

impl Drop for Guard<'_> {
    #[inline]
    fn drop(&mut self) {
        if let Some(profiler) = self.profiler {
            profiler.end(self.depth);
        }
    }
}

/// Закрывает разрывный кадр (`FrameEnd`) при `drop`.
#[must_use = "привяжите гард: `let _frame = ...`, иначе кадр закроется сразу"]
pub struct FrameGuard<'a> {
    profiler: Option<&'a Profiler>,
    id: LocationId,
    _unsend: PhantomData<*const ()>,
}

impl FrameGuard<'_> {
    /// Гард, который ничего не пишет.
    #[inline(always)]
    pub const fn disabled() -> FrameGuard<'static> {
        FrameGuard {
            profiler: None,
            id: LocationId::NONE,
            _unsend: PhantomData,
        }
    }
}

impl fmt::Debug for FrameGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameGuard")
            .field("active", &self.profiler.is_some())
            .field("frame_set", &self.id)
            .finish()
    }
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        if let Some(profiler) = self.profiler {
            profiler.frame_end(self.id);
        }
    }
}

/// Установить `profiler` целью макросов.
///
/// Удаётся один раз на процесс. Возвращает дескриптор установленного.
///
/// # Errors
///
/// Если профайлер уже установлен, возвращает отвергнутый.
pub fn install(profiler: Profiler) -> Result<Profiler, Profiler> {
    let _gate = install_lock();
    let enabled = profiler.is_enabled();
    let handle = profiler.clone();
    match GLOBAL.set(profiler) {
        Ok(()) => {
            handle.shared.installed.store(true, Ordering::Release);
            if enabled {
                ARMED.0.store(true, Ordering::Release);
            }
            Ok(handle)
        }
        Err(rejected) => Err(rejected),
    }
}

/// Установленный профайлер.
#[inline]
#[must_use]
pub fn installed() -> Option<&'static Profiler> {
    GLOBAL.get()
}

/// Быстрая проверка макросов: одна `Relaxed`-загрузка. `false` — не
/// писать (ничего не установлено или запись выключена).
#[inline(always)]
#[must_use]
pub fn is_armed() -> bool {
    ARMED.0.load(Ordering::Relaxed)
}

/// Имя текущего потока в профайлере. Перекрывает имя ОС; применяется и к
/// уже открытым кольцам этого потока (в поток уйдёт `ThreadRename`).
pub fn set_thread_name(name: impl AsRef<str>) {
    let name: Arc<str> = Arc::from(name.as_ref());
    let _ = LABEL.try_with(|slot| *slot.borrow_mut() = Some(Arc::clone(&name)));
    let _ = LOCAL.try_with(|local| {
        if let Ok(local) = local.try_borrow() {
            for binding in &local.bindings {
                *lock(&binding.entry.name) = Arc::clone(&name);
            }
        }
    });
}

/// Процессный id текущего потока (он же `stream_id` в wire-формате).
#[must_use]
pub fn current_thread_id() -> u32 {
    THREAD_ID
        .try_with(|id| {
            let mut value = id.get();
            if value == 0 {
                value = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
                id.set(value);
            }
            value
        })
        .unwrap_or(0)
}

fn install_lock() -> MutexGuard<'static, ()> {
    INSTALL.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ── Поток-локальная сторона ─────────────────────────────────────────────

thread_local! {
    static LOCAL: RefCell<Local> = const { RefCell::new(Local { bindings: Vec::new() }) };
    static THREAD_ID: Cell<u32> = const { Cell::new(0) };
    static LABEL: RefCell<Option<Arc<str>>> = const { RefCell::new(None) };
}

struct Local {
    /// Привязки к профайлерам; активная — первая.
    bindings: Vec<Binding>,
}

impl Local {
    #[cold]
    #[inline(never)]
    fn bind_slow(&mut self, profiler: &Profiler) -> Option<&mut Binding> {
        let id = profiler.id();
        if let Some(index) = self.bindings.iter().position(|b| b.id == id) {
            self.bindings.swap(0, index);
            return self.bindings.first_mut();
        }
        // Мёртвые профайлеры больше не нужны: их кольца закроются.
        self.bindings.retain(|b| b.shared.strong_count() > 0);
        let shared = &profiler.shared;
        let thread_id = current_thread_id();
        let ring = Arc::new(ThreadRing::with_budget(
            &shared.budget,
            shared.ring_words,
            shared.min_ring_words,
        ));
        if ring.capacity() < shared.ring_words {
            shared.reduced_rings.fetch_add(1, Ordering::Relaxed);
        }
        let entry = Arc::new(RingEntry {
            ring: Arc::clone(&ring),
            thread_id,
            os_tid: thread_id::get() as u64,
            name: Mutex::new(thread_label(thread_id)),
        });
        lock(&shared.new_rings).push(Arc::clone(&entry));
        shared.threads.fetch_add(1, Ordering::Relaxed);
        self.bindings.insert(
            0,
            Binding {
                id,
                shared: Arc::downgrade(shared),
                entry,
                writer: RingWriter::new(ring),
                depth: 0,
                pending_drop: 0,
                drop_from: 0,
            },
        );
        self.bindings.first_mut()
    }
}

/// Отвязать текущий поток от профайлера `id` (его кольцо закроется).
fn unbind(id: u64) {
    let _ = LOCAL.try_with(|local| {
        if let Ok(mut local) = local.try_borrow_mut() {
            local.bindings.retain(|b| b.id != id);
        }
    });
}

fn thread_label(thread_id: u32) -> Arc<str> {
    if let Ok(Some(label)) = LABEL.try_with(|l| l.borrow().clone()) {
        return label;
    }
    match std::thread::current().name() {
        Some(name) => Arc::from(name),
        None => Arc::from(format!("thread {thread_id}")),
    }
}

/// Выполнить `body` на привязке текущего потока к `profiler`.
///
/// `None` — во время разрушения TLS, при реентрантном вызове (например,
/// из `Display` аргумента) или если `body` вернул `None`.
#[inline(always)]
fn with_binding<R>(profiler: &Profiler, body: impl FnOnce(&mut Binding) -> Option<R>) -> Option<R> {
    LOCAL
        .try_with(|cell| {
            let mut local = cell.try_borrow_mut().ok()?;
            let id = profiler.id();
            let hit = local.bindings.first().is_some_and(|b| b.id == id);
            let binding = if hit {
                local.bindings.first_mut()?
            } else {
                local.bind_slow(profiler)?
            };
            body(binding)
        })
        .ok()
        .flatten()
}

/// Сырых слов записи `GAP`.
const GAP_WORDS: usize = 4;

struct Binding {
    id: u64,
    shared: Weak<Shared>,
    entry: Arc<RingEntry>,
    /// `Drop` закрывает кольцо: коллектор дочитает хвост и напишет
    /// `ThreadExit`.
    writer: RingWriter,
    /// Открытых записанных зон (глубина следующей).
    depth: u16,
    /// Потеряно подряд, ещё не отмечено записью `Gap`.
    pending_drop: u64,
    /// Тик первой потери серии.
    drop_from: u64,
}

impl Binding {
    /// Запись из двух слов — горячий путь зон. `false` — событие потеряно.
    #[inline(always)]
    fn push2(&mut self, w0: u64, w1: u64, time: u64) -> bool {
        if self.pending_drop == 0 && self.writer.try_push2(w0, w1) {
            return true;
        }
        self.push_words(&[w0, w1], time)
    }

    /// Запись произвольной длины (не горячий путь).
    #[cold]
    #[inline(never)]
    fn push_words(&mut self, words: &[u64], time: u64) -> bool {
        if !self.reserve(words.len(), time) {
            return false;
        }
        for (offset, word) in words.iter().enumerate() {
            self.writer.put(offset, *word);
        }
        self.writer.publish(words.len());
        true
    }

    /// Запись с текстом: заголовок, время, `extra`, длина, байты. Текст
    /// форматируется прямо в кольцо; длиннее `max_bytes` — обрезается по
    /// границе символа.
    #[allow(clippy::too_many_arguments)]
    fn push_text(
        &mut self,
        kind: u8,
        aux: u16,
        id: u32,
        time: u64,
        extra: &[u64],
        max_bytes: usize,
        args: fmt::Arguments<'_>,
    ) -> bool {
        let fixed = 2 + extra.len() + 1;
        if !self.reserve(fixed + raw::text_words(max_bytes), time) {
            return false;
        }
        let mut text = RingText {
            writer: &self.writer,
            word: fixed,
            acc: 0,
            acc_len: 0,
            written: 0,
            limit: max_bytes,
        };
        let _ = text.write_fmt(args);
        let text_len = text.finish();
        let len = fixed - 1 + raw::text_words(text_len);
        self.writer.put(
            0,
            raw::header(kind, u8::try_from(len).unwrap_or(u8::MAX), aux, id),
        );
        self.writer.put(1, time);
        for (i, word) in extra.iter().enumerate() {
            self.writer.put(2 + i, *word);
        }
        self.writer.put(fixed - 1, text_len as u64);
        self.writer.publish(1 + len);
        true
    }

    /// Запись расширения: заголовок, время, длина, байты.
    fn push_ext(&mut self, aux: u16, id: u32, time: u64, bytes: &[u8]) -> bool {
        let words = 3 + raw::text_words(bytes.len());
        let Ok(len) = u8::try_from(words - 1) else {
            return false;
        };
        if !self.reserve(words, time) {
            return false;
        }
        self.writer.put(0, raw::header(raw::EXT, len, aux, id));
        self.writer.put(1, time);
        self.writer.put(2, bytes.len() as u64);
        for (i, chunk) in bytes.chunks(8).enumerate() {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.writer.put(3 + i, u64::from_le_bytes(word));
        }
        self.writer.publish(words);
        true
    }

    /// Гарантировать `words` свободных слов (плюс место под `Gap`, если
    /// были потери — тогда `Gap` пишется первым). `false` — кольцо полно,
    /// событие потеряно и посчитано.
    fn reserve(&mut self, words: usize, time: u64) -> bool {
        let gap = if self.pending_drop > 0 { GAP_WORDS } else { 0 };
        if !self.writer.reserve(words + gap) {
            self.lose(time);
            return false;
        }
        if self.pending_drop > 0 {
            let dropped = std::mem::take(&mut self.pending_drop);
            self.writer.put(0, raw::header(raw::GAP, 3, self.depth, 0));
            self.writer.put(1, time);
            self.writer.put(2, dropped);
            self.writer.put(3, self.drop_from);
            self.writer.publish(GAP_WORDS);
        }
        true
    }

    fn lose(&mut self, time: u64) {
        if self.pending_drop == 0 {
            self.drop_from = time;
        }
        self.pending_drop += 1;
        self.writer.add_dropped(1);
    }
}

/// `fmt::Write` прямо в слова кольца: байты копятся в `u64` и
/// сохраняются по восемь.
struct RingText<'w> {
    writer: &'w RingWriter,
    word: usize,
    acc: u64,
    acc_len: u32,
    written: usize,
    limit: usize,
}

impl RingText<'_> {
    #[inline]
    fn flush(&mut self) {
        self.writer.put(self.word, self.acc);
        self.word += 1;
        self.acc = 0;
        self.acc_len = 0;
    }

    fn finish(mut self) -> usize {
        if self.acc_len > 0 {
            self.flush();
        }
        self.written
    }
}

impl fmt::Write for RingText<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.limit - self.written;
        let take = if s.len() <= room {
            s.len()
        } else {
            s.floor_char_boundary(room)
        };
        let mut rest = &s.as_bytes()[..take];
        // Выровненный путь: целые слова без побайтового цикла.
        if self.acc_len == 0 {
            while let Some((chunk, tail)) = rest.split_first_chunk::<8>() {
                self.writer.put(self.word, u64::from_le_bytes(*chunk));
                self.word += 1;
                rest = tail;
            }
        }
        for &byte in rest {
            self.acc |= u64::from(byte) << (self.acc_len * 8);
            self.acc_len += 1;
            if self.acc_len == 8 {
                self.flush();
            }
        }
        self.written += take;
        if take < s.len() {
            // Лимит исчерпан: дальше не пишем.
            self.limit = self.written;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Profiler>();
        assert_send_sync::<LocationSlot>();
    }

    #[test]
    fn guard_is_small() {
        assert!(std::mem::size_of::<Guard<'_>>() <= 16);
    }
}
