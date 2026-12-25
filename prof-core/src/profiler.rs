//! Запись событий (передний край ядра) и коллектор.
//!
//! # Устройство
//!
//! Каждый поток ОС пишет **сырые записи** ([`crate::raw`]) в собственное
//! SPSC-кольцо ([`crate::ring`]) на `Arc<[AtomicU64]>`. Запись события —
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
//!
//! # Быстрый передний край (фича `fast`)
//!
//! С фичей `fast` **установленный** профайлер ([`install`]) пишет через
//! полосу потока `prof-fast`: `thread_local!` без `RefCell` и без списка
//! привязок, запись в кольцо без проверок границ, прямой `rdtsc`. Кольцо,
//! раскладка сырых записей, коллектор и поток — те же; все записи
//! установленного профайлера на потоке (зоны, текст, графики, сообщения,
//! расширения) идут в одно кольцо, так что порядок и глубина согласованы.
//! Остальные профайлеры (тесты, изоляция) пишут прежним безопасным путём.
//! Если поток писал в профайлер до его установки, его кольцо и глубина
//! открытых зон переходят в полосу без разрыва потока.
//!
//! # Управление объёмом (§4.6)
//!
//! Состояние колсайта ([`crate::control`]: вкл / выкл / выборка 1/N)
//! проверяется одной загрузкой после id колсайта; фильтр коротких зон
//! ([`ProfilerConfig::min_zone_ns`]) и авто-приглушение
//! ([`ProfilerConfig::auto_mute`]) работают в коллекторе; режим «по
//! требованию» ([`ProfilerConfig::on_demand`]) держит запись выключенной,
//! пока нет ни одного синка.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::{self, Display, Write as _};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::callstack::{CallstackConfig, CallstackId};
use crate::clock::{Clock, ClockSource};
use crate::control::{self, AutoMute, CallsiteState, ControlRecord, MutedCallsite, StateReason};
use crate::drain::{PoolHandle, PoolStop};
use crate::format::{
    BlockWriter, ClockKind, Level, LockOp, MAX_ARG_BYTES, MAX_BLOCK_BYTES, MAX_MESSAGE_BYTES,
    PlotDef, StreamInfo, ZoneValue, wire_color,
};
use crate::gate::{self, Gate, GateLock, Sleep};
use crate::location::{self, Location, LocationId, LocationSlot};
use crate::raw::{self, Transcoder};
use crate::ring::{Budget, RingReader, RingWriter, ThreadRing};
use crate::sink::{Sink, SinkId};
use crate::snapshot::{Snapshot, ThreadDef};

#[cfg(all(feature = "fast", not(loom)))]
use prof_fast::lane as fast;

// Сырые записи быстрого пути — те же, что у ядра: расхождение не
// соберётся.
#[cfg(all(feature = "fast", not(loom)))]
const _: () = {
    assert!(prof_fast::raw::BEGIN == raw::BEGIN);
    assert!(prof_fast::raw::END == raw::END);
    assert!(prof_fast::raw::GAP == raw::GAP);
    assert!(prof_fast::raw::END_UNTERMINATED == raw::END_UNTERMINATED);
    assert!(prof_fast::raw::GAP_WORDS == GAP_WORDS);
    assert!(prof_fast::raw::header(7, 1, 2, 3) == raw::header(7, 1, 2, 3));
};

/// Выполнить тело на полосе записи профайлера: полоса `prof-fast` для
/// установленного профайлера с фичей `fast`, иначе безопасная привязка.
/// Тело раскрывается для обоих типов полосы (методы [`LaneOps`]).
macro_rules! with_lane {
    ($profiler:expr, |$b:ident| $body:expr) => {{
        let profiler: &Profiler = $profiler;
        #[cfg(all(feature = "fast", not(loom)))]
        let result = if profiler.fast_route() {
            with_fast_lane(profiler, |$b: &mut prof_fast::LaneRef<'_>| $body)
        } else {
            with_binding(profiler, |$b: &mut Binding| $body)
        };
        #[cfg(not(all(feature = "fast", not(loom))))]
        let result = with_binding(profiler, |$b: &mut Binding| $body);
        result
    }};
}

/// Кольцо потока по умолчанию (256 КиБ = 32 Ki слов, §4.3).
pub const DEFAULT_RING_BYTES: usize = 256 << 10;
/// Кольцо потока, пишущего учёт памяти, по умолчанию (4 МиБ = 512 Ki
/// слов, §4.3): событие памяти — 3–8 слов, со стеками поток пишет их на
/// порядки чаще зон, и 256 КиБ переполнялись за миллисекунды отставания
/// коллектора (8 потоков, стеки 16 — сотни тысяч потерь за прогон).
pub const DEFAULT_MEM_RING_BYTES: usize = 4 << 20;
/// Гарантированный минимум кольца (32 КиБ = 4 Ki слов).
pub const MIN_RING_BYTES: usize = 32 << 10;
/// Глобальный бюджет памяти по умолчанию (кольца + бэклог синков).
pub const DEFAULT_MEMORY_BUDGET: usize = 64 << 20;
/// Интервал фонового коллектора по умолчанию, пока идут данные (в простое
/// коллектор спит без таймера).
pub const DEFAULT_DRAIN_INTERVAL: Duration = Duration::from_millis(1);
/// Интервал опроса там, где уснуть без таймера нельзя (нет системного
/// асимметричного барьера, см. `prof_fast::barrier`).
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Пустых сливов подряд, после которых коллектор засыпает: пустой и
/// контрольный (данные, пришедшие через интервал, не будят поток).
const EMPTY_DRAINS_BEFORE_SLEEP: u32 = 2;
/// Адаптивный интервал коллектора (§4.2): кольцо должно заполняться
/// между сливами не больше чем на эту долю. Коллектор меряет, на какую
/// долю заполнились кольца с прошлого слива, и спит не дольше, чем нужно
/// самому быстрому из них, чтобы дойти до неё.
const TARGET_FILL: f64 = 0.25;
/// Сон короче — не спать: сливать сразу.
const MIN_SLEEP: Duration = Duration::from_micros(20);
/// Сон короче — точным таймером (`thread::sleep`: на Windows — таймер
/// высокого разрешения), а не `park_timeout` (квант ~15 мс).
const FINE_SLEEP: Duration = Duration::from_millis(4);
/// Непрочитанных слов в кольцах на один поток слива: меньше — делить
/// работу незачем (пробуждение рабочего дороже перекодирования).
const PARALLEL_WORDS: usize = 8 << 10;
/// Порция перекодирования кольца: после каждой место возвращается
/// писателю.
const DRAIN_CHUNK_WORDS: usize = 8 << 10;
/// Период `ClockCalib` в системном потоке.
const CALIB_PERIOD: Duration = Duration::from_secs(1);

/// Настройки [`Profiler`]. Удобнее — [`Profiler::builder`].
#[derive(Clone, Debug, PartialEq)]
pub struct ProfilerConfig {
    /// Часы (по умолчанию TSC с откатом на `Instant`).
    pub clock: ClockSource,
    /// Бюджет памяти колец и бэклога синков (по умолчанию 64 МиБ).
    pub memory_budget: usize,
    /// Желаемое кольцо потока (по умолчанию 256 КиБ) — хватает зонам,
    /// сообщениям и блокировкам с большим запасом. Потоку, пишущему учёт
    /// памяти, кольцо растёт до [`ProfilerConfig::mem_ring_bytes`].
    pub ring_bytes: usize,
    /// Кольцо потока, пишущего учёт памяти (по умолчанию 4 МиБ, §4.3):
    /// первое событие памяти потока пересаживает его на кольцо этого
    /// размера (без разрыва потока: коллектор дочитывает прежнее и
    /// продолжает в новом), а поток, заведённый при уже идущем учёте,
    /// получает его сразу. Берётся из бюджета
    /// ([`ProfilerConfig::memory_budget`]): при нехватке — вдвое меньше,
    /// но больше прежнего; не даёт и этого — кольцо остаётся прежним. Не
    /// больше `ring_bytes` — не растёт.
    pub mem_ring_bytes: usize,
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
    /// (`StreamInfo::zone_pair_ns`, ~2 мс). С фичей `fast` меряется быстрый
    /// путь (если часы — TSC).
    pub calibrate_overhead: bool,
    /// Фильтр коротких зон (§4.6): листовые зоны короче порога не попадают
    /// в поток, а учитываются агрегатом `FilteredZones`. Работает при
    /// перекодировании в коллекторе — горячий путь не дешевеет, меньше
    /// становятся поток, файл и `Capture`. 0 — фильтра нет.
    pub min_zone_ns: u64,
    /// Авто-приглушение шумных колсайтов (`None` — выключено, по
    /// умолчанию).
    pub auto_mute: Option<AutoMute>,
    /// Режим «по требованию» (как on-demand в Tracy): запись идёт, только
    /// пока подключён хотя бы один синк (вьюер, файл, `Collector`).
    pub on_demand: bool,
    /// Установленный профайлер пишет быстрым путём `prof-fast` (есть только
    /// с фичей `fast`; по умолчанию да). `false` — безопасным путём даже с
    /// фичей (сравнение, отладка).
    pub fast_path: bool,
    /// Стеки вызовов зон, сообщений и ожиданий блокировок (фича
    /// `callstack`, [`crate::callstack`]): общий выключатель, глубина по
    /// умолчанию, сообщения от уровня, ожидания блокировок.
    pub callstacks: CallstackConfig,
    /// Потоков фонового коллектора (§4.2, «Параллельный слив»): сам
    /// `prof-collector` и `collector_threads − 1` рабочих
    /// `prof-collector-N`, перекодирующих кольца потоков параллельно. 0 —
    /// по числу ядер ([`default_collector_threads`]). Рабочие спят без
    /// таймера и будятся только сливом, где есть что делить.
    pub collector_threads: usize,
}

/// Потоков коллектора по умолчанию: половина логических ядер, от 1 до 8
/// (на машине до 3 ядер — один). Лишние рабочие ничего не стоят: они
/// спят без таймера и будятся, только когда в кольцах есть что делить
/// (замеры — SPEC §14 «Параллельный слив»).
#[must_use]
pub fn default_collector_threads() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    (cores / 2).clamp(1, 8)
}

impl Default for ProfilerConfig {
    fn default() -> Self {
        Self {
            clock: ClockSource::default(),
            memory_budget: DEFAULT_MEMORY_BUDGET,
            ring_bytes: DEFAULT_RING_BYTES,
            mem_ring_bytes: DEFAULT_MEM_RING_BYTES,
            min_ring_bytes: MIN_RING_BYTES,
            enabled: false,
            app_name: String::new(),
            app_version: String::new(),
            app_info: String::new(),
            collector_interval: None,
            calibrate_overhead: false,
            min_zone_ns: 0,
            auto_mute: None,
            on_demand: false,
            fast_path: true,
            callstacks: CallstackConfig::DEFAULT,
            collector_threads: 0,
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

    /// Кольцо потока, байт (округляется до степени двойки слов). По
    /// умолчанию 256 КиБ — зонам, сообщениям и блокировкам с большим
    /// запасом. Учёт памяти (`prof-alloc`) пишет на порядки чаще: его
    /// потокам кольцо растёт само до [`ProfilerBuilder::mem_ring_bytes`]
    /// (4 МиБ) — `ring_bytes` ради него поднимать не нужно.
    pub fn ring_bytes(mut self, bytes: usize) -> Self {
        self.config.ring_bytes = bytes;
        self
    }

    /// Кольцо потока, пишущего учёт памяти, байт
    /// ([`ProfilerConfig::mem_ring_bytes`], по умолчанию 4 МиБ). Потери
    /// при многопоточной нагрузке со стеками
    /// (`RecorderStats::dropped_events`, `MemIntegrity::dropped_events`)
    /// — повод поднять его и бюджет памяти (кольца берутся из него).
    pub fn mem_ring_bytes(mut self, bytes: usize) -> Self {
        self.config.mem_ring_bytes = bytes;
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

    /// Фоновый коллектор с интервалом `interval`, пока идут данные; в
    /// простое он спит без таймера до первой записи.
    pub fn collector_interval(mut self, interval: Duration) -> Self {
        self.config.collector_interval = Some(interval);
        self
    }

    /// Потоков фонового коллектора ([`ProfilerConfig::collector_threads`];
    /// 0 — по числу ядер).
    pub fn collector_threads(mut self, threads: usize) -> Self {
        self.config.collector_threads = threads;
        self
    }

    /// Измерить накладные расходы пары begin/end при создании.
    pub fn calibrate_overhead(mut self, on: bool) -> Self {
        self.config.calibrate_overhead = on;
        self
    }

    /// Фильтр коротких зон, нс ([`ProfilerConfig::min_zone_ns`]).
    pub fn min_zone_ns(mut self, ns: u64) -> Self {
        self.config.min_zone_ns = ns;
        self
    }

    /// Авто-приглушение шумных колсайтов ([`AutoMute`]).
    pub fn auto_mute(mut self, config: AutoMute) -> Self {
        self.config.auto_mute = Some(config);
        self
    }

    /// Режим «по требованию» ([`ProfilerConfig::on_demand`]).
    pub fn on_demand(mut self, on: bool) -> Self {
        self.config.on_demand = on;
        self
    }

    /// Быстрый путь `prof-fast` для установленного профайлера
    /// ([`ProfilerConfig::fast_path`]).
    pub fn fast_path(mut self, on: bool) -> Self {
        self.config.fast_path = on;
        self
    }

    /// Стеки вызовов ([`ProfilerConfig::callstacks`]).
    pub fn callstacks(mut self, config: CallstackConfig) -> Self {
        self.config.callstacks = config;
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
    /// Колец, выросших для учёта памяти
    /// ([`ProfilerConfig::mem_ring_bytes`]).
    pub grown_rings: usize,
    /// Минимальных колец, выданных сверх бюджета.
    pub overcommitted_rings: usize,
    /// Всего потеряно событий за жизнь профайлера.
    pub dropped_events: u64,
    /// Зон, выброшенных фильтром `min_zone_ns` (учтены агрегатом
    /// `FilteredZones`).
    pub filtered_zones: u64,
    /// Колсайтов, приглушённых авто-приглушением (в процессе).
    pub muted_callsites: usize,
    /// Установленный профайлер пишет быстрым путём `prof-fast`.
    pub fast_path: bool,
    /// Пробуждений фонового коллектора за жизнь профайлера. В простое
    /// (включена запись или нет) он спит без таймера: будит первая запись
    /// после сна.
    pub collector_wakeups: u64,
    /// Сливов, поделённых между рабочими потоками коллектора
    /// ([`ProfilerConfig::collector_threads`]): рабочие будятся только
    /// такими сливами — в простое счётчик стоит.
    pub parallel_drains: u64,
    /// Фоновый коллектор спит без таймера: последнее его пробуждение
    /// ([`RecorderStats::collector_wakeups`]) кончилось сном по воротам, и
    /// бит «спит» стоит (запись, снявшая бит, будит его — флаг гаснет
    /// сразу). Для проверок «в простое ни одного пробуждения» без
    /// угадывания времени. Действие, будящее коллектор только `unpark`
    /// (включение записи, новый синк), флаг не гасит, пока коллектор не
    /// проснулся: ждите сна **после** пробуждения, следующего за
    /// действием (`collector_wakeups` больше прежнего).
    pub collector_asleep: bool,
}

static NEXT_PROFILER: AtomicU64 = AtomicU64::new(1);
static NEXT_THREAD: AtomicU32 = AtomicU32::new(1);

/// Быстрое слово макросов на своей кэш-линии: зеркало слова состояния
/// установленного профайлера ([`crate::gate`]: «включено» и «коллектор
/// спит»). Живёт в `prof_fast::armed`: полоса быстрого пути сама читает
/// бит «спит» сразу после публикации записи (внутри своих невстраиваемых
/// листов — у места вызова ни одной лишней инструкции). Читают все потоки
/// на каждом колсайте (`is_armed` — бит «включено»); пишут только под
/// замком ворот (`set_enabled`, `install`, синки «по требованию», сон и
/// пробуждение коллектора).
use prof_fast::armed::WORD as ARMED;

// Биты зеркала — те же, что у слова ворот.
const _: () = {
    assert!(prof_fast::armed::ENABLED == gate::ENABLED);
    assert!(prof_fast::armed::SLEEPING == gate::SLEEPING);
};
/// Установленный профайлер пишет быстрым путём (фича `fast`): макросам не
/// нужно разыменовывать профайлер, чтобы это узнать.
#[cfg(all(feature = "fast", not(loom)))]
static FAST_ROUTE: AtomicBool = AtomicBool::new(false);
static INSTALL: Mutex<()> = Mutex::new(());
static GLOBAL: OnceLock<Profiler> = OnceLock::new();

/// Поля горячего пути: потоки-писатели только читают их.
#[repr(align(64))]
#[derive(Debug)]
struct Hot {
    id: u64,
    /// Слово состояния ([`crate::gate`]): действующее включение (запрошено
    /// и — не «по требованию» или есть синк) и «потребитель спит».
    gate: Gate,
    clock: Clock,
    /// Этот профайлер пишет быстрым путём (установлен, фича `fast`).
    fast: AtomicBool,
}

/// Кольцо потока с его именем.
#[derive(Debug)]
struct RingEntry {
    ring: Arc<ThreadRing>,
    thread_id: u32,
    os_tid: u64,
    name: Mutex<Arc<str>>,
    /// Кольцо-продолжение (рост кольца для учёта памяти): ставится **до**
    /// закрытия этого. Коллектор, дочитав закрытое кольцо, переходит к
    /// продолжению тем же перекодировщиком — поток не рвётся, а новое
    /// кольцо не читается раньше, чем дочитано старое.
    next: OnceLock<Arc<RingEntry>>,
}

/// Настройки записи, меняемые на ходу (§4.6).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
struct Settings {
    min_zone_ns: u64,
    auto_mute: Option<AutoMute>,
    on_demand: bool,
}

impl Settings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

struct Shared {
    hot: Hot,
    /// Заголовок потока с итоговой калибровкой часов ([`Shared::info`]):
    /// у TSC заполняется, когда он впервые нужен (калибровка отложена).
    info: OnceLock<Arc<StreamInfo>>,
    /// Заголовок без отношения «нс на тик» — заготовка для `info`.
    info_base: StreamInfo,
    /// Временный заголовок слива до конца калибровки часов
    /// ([`Shared::drain_header`]): слив без синков никуда не уходит, и
    /// коллектор не ждёт калибровку — кольца не переполняются.
    provisional: Arc<StreamInfo>,
    installed: AtomicBool,
    /// Запись запрошена ([`Profiler::set_enabled`]).
    requested: AtomicBool,
    /// Быстрый путь разрешён настройкой ([`ProfilerConfig::fast_path`]).
    #[cfg_attr(not(all(feature = "fast", not(loom))), allow(dead_code))]
    fast_allowed: bool,
    budget: Arc<Budget>,
    ring_words: usize,
    /// Кольцо потока, пишущего учёт памяти, слов.
    mem_ring_words: usize,
    min_ring_words: usize,
    reduced_rings: AtomicUsize,
    /// Колец, выросших для учёта памяти.
    grown_rings: AtomicUsize,
    threads: AtomicUsize,
    /// Потери, уже учтённые коллектором (производитель считает только
    /// в своём кольце — без общего счётчика на горячем пути).
    dropped_total: AtomicU64,
    /// Зоны, выброшенные фильтром `min_zone_ns`.
    filtered_total: AtomicU64,
    /// Пробуждений фонового коллектора.
    collector_wakeups: AtomicU64,
    /// Номер пробуждения коллектора, кончившегося сном без таймера
    /// (`u64::MAX` — не было): совпадает с `collector_wakeups` — спит.
    collector_slept: AtomicU64,
    /// Кольца, зарегистрированные писателями и ещё не подхваченные
    /// коллектором.
    new_rings: Mutex<Vec<Arc<RingEntry>>>,
    app_info: Mutex<Vec<String>>,
    settings: Mutex<Settings>,
    /// Растёт при каждом изменении `settings` (коллектор сверяет без
    /// блокировки).
    settings_gen: AtomicU64,
    consumer: Mutex<Consumer>,
    sinks: Mutex<SinkSet>,
    /// Синков сейчас (для режима «по требованию» без блокировки синков).
    sink_count: AtomicUsize,
    collector: Mutex<Option<CollectorThread>>,
    /// Поколение фонового коллектора: растёт при каждом запуске потока
    /// (аренда помнит поколение и не трогает чужой поток).
    collector_gen: AtomicU64,
    /// Замок ворот сна ([`crate::gate`]).
    gate_lock: GateLock,
    /// Обработчики «данные появились» синхронных потребителей (без
    /// фонового коллектора, [`crate::Collector::set_on_data`]).
    wakers: Mutex<Vec<DataWaker>>,
    /// Поток, записи которого не будят ни один обработчик (0 — нет):
    /// проверка на холодном пути без блокировки.
    waker_ignore: AtomicU32,
    next_waker: AtomicU64,
    /// Состояние учёта памяти для отметки перезапуска (`MemSampleMark`).
    mem_epoch: Mutex<MemEpoch>,
    /// Настройки стеков ([`CallstackConfig`]), упакованные в слово
    /// ([`pack_stacks`]): холодные ветки читают одной загрузкой.
    stacks: AtomicU32,
    /// Потоков фонового коллектора (с ним самим, не меньше 1).
    collector_threads: usize,
    /// Сливов, поделённых между рабочими ([`RecorderStats::parallel_drains`]).
    parallel_drains: AtomicU64,
}

/// Упаковать настройки стеков: бит 0 — включены, биты 8–15 — глубина,
/// 16–23 — уровень сообщений + 1 (0 — без стеков), бит 24 — ожидания
/// блокировок.
fn pack_stacks(c: &CallstackConfig) -> u32 {
    u32::from(c.enabled)
        | (u32::from(c.clamped_depth()) << 8)
        | (c.messages.map_or(0, |l| u32::from(l as u8) + 1) << 16)
        | (u32::from(c.lock_waits) << 24)
}

fn unpack_stacks(w: u32) -> CallstackConfig {
    let level = ((w >> 16) & 0xFF) as u8;
    CallstackConfig {
        enabled: w & 1 != 0,
        depth: ((w >> 8) & 0xFF) as u8,
        messages: level.checked_sub(1).map(Level::from_u8),
        lock_waits: (w >> 24) & 1 != 0,
    }
}

/// Учёт памяти: пишется ли он и с каким шагом семплинга; поколение
/// растёт при каждом (пере)запуске — коллектор пишет отметку.
#[derive(Copy, Clone, Debug, Default)]
struct MemEpoch {
    on: bool,
    sample: u64,
    generation: u64,
    tick: u64,
}

/// Обработчик «данные появились».
pub(crate) type DataHook = Arc<dyn Fn() + Send + Sync>;

/// Обработчик синхронного потребителя.
struct DataWaker {
    id: u64,
    hook: DataHook,
    /// Записи этого потока (`current_thread_id`) обработчик не будят —
    /// поток UI, который сам профилирует свой кадр (0 — нет).
    ignore: u32,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared")
            .field("id", &self.hot.id)
            .field("gate", &self.hot.gate)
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
    /// Номер журнала состояний колсайтов, до которого всё записано.
    control_sent: u64,
    /// Применённые настройки и их поколение.
    settings: Settings,
    settings_seen: u64,
    /// Перепись колсайтов текущего окна авто-приглушения.
    census: HashMap<u32, (u64, u64)>,
    census_since: Option<Instant>,
    /// Слив для [`Profiler::drain_now`].
    snapshot: Snapshot,
    /// Записи учёта памяти уже были (отметка перезапуска нужна только
    /// после них).
    mem_seen: bool,
    /// Поколение [`MemEpoch`], отметка которого уже записана.
    mem_epoch_seen: u64,
    /// Позиции в источниках определений расширений ([`crate::mem`]).
    def_cursors: Vec<u64>,
    /// Рабочие потоки слива (есть при фоновом коллекторе с
    /// `collector_threads > 1`).
    pool: Option<PoolHandle<RingState>>,
    /// Наибольшая доля кольца, заполненная к началу последнего слива (1 —
    /// были потери): по ней коллектор выбирает сон.
    max_fill: f64,
    /// Поделённых между рабочими порций слива (забирает `drain` в
    /// [`Shared::parallel_drains`]).
    parallel: u64,
}

struct RingState {
    entry: Arc<RingEntry>,
    reader: RingReader,
    transcoder: Transcoder,
    dropped_seen: u64,
    filtered_seen: u64,
    announced: Option<Arc<str>>,
    /// Поток завершён и слит целиком (`ThreadExit` записан).
    done: bool,
    /// Выход перекодировщика этого слива: кольца сливаются независимо (и
    /// параллельно), слив собирает выходы в порядке колец.
    out: RingOut,
    /// Непрочитанных слов к началу слива (вес работы для пула).
    pending: usize,
}

/// Блоки одного кольца за слив и запас буферов под них.
#[derive(Default)]
struct RingOut {
    blocks: Vec<crate::snapshot::WireBlock>,
    spare: Vec<Vec<u8>>,
    dropped: u64,
    /// Блоков в прошлом сливе (сколько буферов дать из запаса снимка).
    last_blocks: usize,
}

impl raw::BlockSink for RingOut {
    fn buffer(&mut self) -> Vec<u8> {
        self.spare.pop().unwrap_or_default()
    }

    fn block(&mut self, stream_id: u32, bytes: Vec<u8>, meta: crate::format::BlockMeta) {
        self.blocks.push(crate::snapshot::WireBlock {
            stream_id,
            bytes,
            meta,
        });
    }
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
    /// Рабочие потоки слива и их остановка.
    helpers: Vec<JoinHandle<()>>,
    pool_stop: Option<PoolStop<RingState>>,
    /// Поколение потока ([`Shared::collector_gen`]).
    generation: u64,
    /// Запущен явно ([`Profiler::start_collector`], настройка): живёт до
    /// [`Profiler::stop_collector`], аренды его не останавливают.
    explicit: bool,
    /// Неявных пользователей ([`crate::LiveCollector`]): последний
    /// ушедший останавливает поток, если он не запущен явно.
    leases: usize,
}

impl CollectorThread {
    /// Остановить поток и дождаться последнего слива. Сам себя поток не
    /// ждёт (остановка из синка на потоке коллектора): он выйдет, увидев
    /// `stop`.
    fn join(self, shared: &Shared) {
        self.stop.store(true, Ordering::Release);
        self.handle.thread().unpark();
        let own = self.handle.thread().id() == std::thread::current().id();
        if !own {
            let _ = self.handle.join();
        }
        // Рабочие — после последнего слива (он ещё мог их звать). Слив,
        // идущий сейчас (остановка из синка), доделает работу сам.
        let Some(stop) = &self.pool_stop else { return };
        stop.stop();
        if own {
            // Потребитель занят сливом этого же потока: пул уберёт
            // следующий запуск коллектора (без рабочих слив идёт как
            // последовательный).
            return;
        }
        for helper in self.helpers {
            let _ = helper.join();
        }
        // Пул потребителя — этот (коллектор могли уже перезапустить со
        // своим пулом): без рабочих он не нужен.
        let mut c = lock(&shared.consumer);
        if c.pool.as_ref().is_some_and(|p| p.is(stop)) {
            c.pool = None;
        }
    }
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
        Self::with_clock(config, clock)
    }

    /// Профайлер с готовыми часами (`config.clock` — только для
    /// калибровки накладных расходов).
    fn with_clock(config: ProfilerConfig, clock: Clock) -> Self {
        let epoch = clock.now();
        let mut info = clock.stream_info(epoch);
        info.app_name = config.app_name.clone().into();
        info.app_version = config.app_version.clone().into();
        info.app_info = config.app_info.clone().into();
        if config.calibrate_overhead {
            info.zone_pair_ns = calibrate(config.clock, config.fast_path);
        }
        // Заголовок готов сразу, если часам не нужна калибровка (или она
        // уже прошла); иначе — по её концу ([`Shared::info`]).
        let ready = OnceLock::new();
        if clock.is_calibrated() {
            let mut full = info.clone();
            full.ns_per_tick = clock.ns_per_tick();
            let _ = ready.set(Arc::new(full));
        }
        let ring_words = (config.ring_bytes / 8)
            .max(crate::ring::MIN_RING_WORDS)
            .next_power_of_two();
        let mem_ring_words = (config.mem_ring_bytes / 8)
            .max(crate::ring::MIN_RING_WORDS)
            .next_power_of_two();
        let min_ring_words = (config.min_ring_bytes / 8)
            .max(crate::ring::MIN_RING_WORDS)
            .next_power_of_two()
            .min(ring_words);
        let settings = Settings {
            min_zone_ns: config.min_zone_ns,
            auto_mute: config.auto_mute,
            on_demand: config.on_demand,
        };
        let profiler = Self {
            shared: Arc::new(Shared {
                hot: Hot {
                    id: NEXT_PROFILER.fetch_add(1, Ordering::Relaxed),
                    // Без синков «по требованию» не пишет.
                    gate: Gate::new(config.enabled && !config.on_demand),
                    clock,
                    fast: AtomicBool::new(false),
                },
                info: ready,
                provisional: Arc::new(info.clone()),
                info_base: info,
                installed: AtomicBool::new(false),
                requested: AtomicBool::new(config.enabled),
                fast_allowed: config.fast_path,
                budget: Arc::new(Budget::new(config.memory_budget)),
                ring_words,
                mem_ring_words,
                min_ring_words,
                reduced_rings: AtomicUsize::new(0),
                grown_rings: AtomicUsize::new(0),
                threads: AtomicUsize::new(0),
                dropped_total: AtomicU64::new(0),
                filtered_total: AtomicU64::new(0),
                collector_wakeups: AtomicU64::new(0),
                collector_slept: AtomicU64::new(u64::MAX),
                new_rings: Mutex::new(Vec::new()),
                app_info: Mutex::new(Vec::new()),
                settings: Mutex::new(settings),
                settings_gen: AtomicU64::new(1),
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
                    control_sent: control::log_end(),
                    settings: Settings::default(),
                    settings_seen: 0,
                    census: HashMap::new(),
                    census_since: None,
                    snapshot: Snapshot::new(),
                    mem_seen: false,
                    mem_epoch_seen: 0,
                    def_cursors: Vec::new(),
                    pool: None,
                    max_fill: 0.0,
                    parallel: 0,
                }),
                sinks: Mutex::new(SinkSet {
                    next_id: 1,
                    list: Vec::new(),
                }),
                sink_count: AtomicUsize::new(0),
                collector: Mutex::new(None),
                collector_gen: AtomicU64::new(0),
                gate_lock: GateLock::new(),
                wakers: Mutex::new(Vec::new()),
                waker_ignore: AtomicU32::new(0),
                next_waker: AtomicU64::new(1),
                mem_epoch: Mutex::new(MemEpoch::default()),
                stacks: AtomicU32::new(pack_stacks(&config.callstacks)),
                collector_threads: if config.collector_threads == 0 {
                    default_collector_threads()
                } else {
                    config.collector_threads
                },
                parallel_drains: AtomicU64::new(0),
            }),
        };
        profiler.shared.note_mem_state();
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
    ///
    /// У TSC-часов первый вызов досчитывает калибровку: раньше
    /// [`crate::CALIBRATION_WINDOW`] от создания первого TSC-профайлера
    /// процесса — ждёт остаток окна, позже — микросекунды. Не заставит ли
    /// ждать — [`Profiler::is_clock_calibrated`].
    #[inline]
    #[must_use]
    pub fn stream_info(&self) -> &StreamInfo {
        self.shared.info()
    }

    /// Источник времени без ожидания калибровки (TSC без инвариантного
    /// счётчика откатывается на `Instant` уже при создании).
    #[must_use]
    pub fn clock_kind(&self) -> ClockKind {
        self.shared.hot.clock.kind()
    }

    /// Калибровка часов не заставит ждать: [`Profiler::stream_info`],
    /// [`Profiler::now_ns`] и сливы не ждут. `Instant` и ручные часы —
    /// всегда `true`; TSC — когда прошло [`crate::CALIBRATION_WINDOW`] от
    /// создания первого TSC-профайлера процесса (или итог уже есть).
    #[must_use]
    pub fn is_clock_calibrated(&self) -> bool {
        self.shared.info.get().is_some() || self.shared.hot.clock.is_calibrated()
    }

    /// Отметка перезапуска учёта памяти для определений транспорта
    /// (`prof-shm`, сообщение `DEFS`, PROTOCOL §3.2 п. 4): `(тик, шаг
    /// семплинга)` последнего перезапуска — если записи памяти уже были
    /// или включён семплинг (как у отметки слива); `None` — учёт памяти
    /// не писал ничего. Вьюер, подключившийся после среза истории, узнаёт
    /// шаг семплинга и рубеж «неизвестной судьбы».
    #[must_use]
    pub fn memory_mark(&self) -> Option<(u64, u64)> {
        let seen = lock(&self.shared.consumer).mem_seen;
        let e = *lock(&self.shared.mem_epoch);
        (e.generation > 0 && (seen || e.sample != 0)).then_some((e.tick, e.sample))
    }

    /// Заголовок потока (общий `Arc`).
    #[inline]
    #[must_use]
    pub fn stream_info_arc(&self) -> Arc<StreamInfo> {
        Arc::clone(self.shared.info())
    }

    /// Бюджет памяти профайлера (кольца + бэклог синков).
    #[inline]
    #[must_use]
    pub fn budget(&self) -> &Arc<Budget> {
        &self.shared.budget
    }

    /// Пишет ли профайлер события сейчас: запись запрошена
    /// ([`Profiler::set_enabled`]) и — в режиме «по требованию» — есть
    /// хотя бы один синк.
    #[inline]
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.shared.hot.gate.is_enabled()
    }

    /// Запрошена ли запись ([`Profiler::set_enabled`]), независимо от
    /// режима «по требованию».
    #[must_use]
    pub fn is_enabled_requested(&self) -> bool {
        self.shared.requested.load(Ordering::Relaxed)
    }

    /// Включить или выключить запись.
    ///
    /// Уже открытая зона всё равно закроется. Для установленного
    /// ([`install`]) профайлера переключает и быстрый флаг макросов. В
    /// режиме «по требованию» запись фактически идёт, только пока есть
    /// синк.
    pub fn set_enabled(&self, on: bool) {
        let _gate = install_lock();
        self.shared.requested.store(on, Ordering::Relaxed);
        self.shared.update_armed();
    }

    /// Пишет ли установленный профайлер быстрым путём `prof-fast`.
    #[inline]
    #[must_use]
    pub fn uses_fast_path(&self) -> bool {
        self.shared.hot.fast.load(Ordering::Relaxed)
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
        self.shared.info().ticks_to_ns(self.now_ticks())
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
            grown_rings: s.grown_rings.load(Ordering::Relaxed),
            overcommitted_rings: s.budget.overcommitted(),
            dropped_events: self.pending_dropped(),
            filtered_zones: s.filtered_total.load(Ordering::Relaxed),
            muted_callsites: control::muted_callsites().len(),
            fast_path: self.uses_fast_path(),
            collector_wakeups: s.collector_wakeups.load(Ordering::Acquire),
            parallel_drains: s.parallel_drains.load(Ordering::Relaxed),
            collector_asleep: self.collector_asleep(),
        }
    }

    /// Фоновый коллектор спит без таймера ([`RecorderStats::collector_asleep`]).
    fn collector_asleep(&self) -> bool {
        let s = &self.shared;
        let before = s.collector_wakeups.load(Ordering::Acquire);
        let slept = s.collector_slept.load(Ordering::Acquire);
        let asleep = slept == before && s.hot.gate.is_sleeping();
        asleep && s.collector_wakeups.load(Ordering::Acquire) == before && self.collector_running()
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

    // ── Управление объёмом (§4.6) ───────────────────────────────────────

    /// Изменить настройки записи (коллектор применит их при следующем
    /// сливе и запишет в поток `RecordingConfig`).
    fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        let s = &self.shared;
        {
            let mut settings = lock(&s.settings);
            f(&mut settings);
        }
        s.settings_gen.fetch_add(1, Ordering::Release);
    }

    /// Порог фильтра коротких зон, нс ([`ProfilerConfig::min_zone_ns`];
    /// 0 — выключить).
    pub fn set_min_zone_ns(&self, ns: u64) {
        self.update_settings(|s| s.min_zone_ns = ns);
    }

    /// Порог фильтра коротких зон, нс.
    #[must_use]
    pub fn min_zone_ns(&self) -> u64 {
        lock(&self.shared.settings).min_zone_ns
    }

    /// Включить (`Some`) или выключить авто-приглушение шумных колсайтов.
    pub fn set_auto_mute(&self, config: Option<AutoMute>) {
        self.update_settings(|s| s.auto_mute = config);
    }

    /// Настройки авто-приглушения.
    #[must_use]
    pub fn auto_mute(&self) -> Option<AutoMute> {
        lock(&self.shared.settings).auto_mute
    }

    /// Режим «по требованию»: писать, только пока есть синк.
    pub fn set_on_demand(&self, on: bool) {
        let _gate = install_lock();
        self.update_settings(|s| s.on_demand = on);
        self.shared.update_armed();
    }

    /// Включён ли режим «по требованию».
    #[must_use]
    pub fn is_on_demand(&self) -> bool {
        lock(&self.shared.settings).on_demand
    }

    /// Состояние колсайта `id` ([`crate::control::set_callsite_state`];
    /// действует на все профайлеры процесса, как интернер колсайтов).
    pub fn set_callsite_state(&self, id: LocationId, state: CallsiteState) {
        control::set_callsite_state(id, state);
    }

    /// Состояние колсайтов по маске имени
    /// ([`crate::control::set_callsite_state_by_name`]). Возвращает число
    /// уже известных подошедших колсайтов.
    #[allow(clippy::must_use_candidate)]
    pub fn set_callsite_state_by_name(&self, pattern: &str, state: CallsiteState) -> usize {
        control::set_callsite_state_by_name(pattern, state)
    }

    /// Состояние колсайта `id`.
    #[must_use]
    pub fn callsite_state(&self, id: LocationId) -> CallsiteState {
        control::callsite_state(id)
    }

    /// Колсайты, приглушённые авто-приглушением.
    #[must_use]
    pub fn muted_callsites(&self) -> Vec<MutedCallsite> {
        control::muted_callsites()
    }

    // ── Зоны ────────────────────────────────────────────────────────────

    /// Открыть зону колсайта `id`. Гард закрывает её при `drop`.
    #[inline(always)]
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
    #[inline(always)]
    pub fn zone(&self, slot: &LocationSlot, callsite: Location) -> Guard<'_> {
        if !self.is_enabled() {
            return Guard::disabled();
        }
        self.begin(slot.get_or_intern(|| callsite))
    }

    /// [`Profiler::zone`] с текстовым аргументом. `arg` форматируется
    /// только при включённой записи, прямо в кольцо потока, без `String`.
    #[inline(always)]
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
    #[inline(always)]
    pub fn zone_id_arg(&self, id: LocationId, arg: impl Display) -> Guard<'_> {
        if !self.is_enabled() {
            return Guard::disabled();
        }
        self.begin_arg(id, &arg)
    }

    /// Открыть линейный токен зоны для адаптеров (`tracing`). Токен
    /// закрывается на том же потоке при drop или [`ZoneToken::finish`].
    #[must_use = "сохраните токен до конца зоны"]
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

    /// Закрыть зону, открытую [`Profiler::begin_detached`]. Всегда закрывает
    /// владельца токена, даже если метод вызван через другой профайлер.
    /// Новым адаптерам удобнее [`ZoneToken::finish`].
    pub fn end_detached(&self, token: ZoneToken) {
        token.finish();
    }

    /// Пишет ли этот профайлер быстрым путём (установлен, фича `fast`).
    #[inline(always)]
    fn fast_route(&self) -> bool {
        #[cfg(all(feature = "fast", not(loom)))]
        {
            self.shared.hot.fast.load(Ordering::Relaxed)
        }
        #[cfg(not(all(feature = "fast", not(loom))))]
        {
            false
        }
    }

    /// Начало зоны без проверки `enabled` (макросы уже проверили
    /// [`is_armed`]). Учитывает состояние и стек колсайта (§4.6, фаза 5b):
    /// одна загрузка слова колсайта, ненулевое — холодная ветка.
    ///
    /// Не встраивается никогда — как до фазы 5b, у места вызова один
    /// вызов (этап D: встроенные в каждое место вызова обе полосы записи
    /// раздували его, и пара зон теряла ≈ 0,5 нс).
    /// Место вызова зовёт `begin` напрямую (обёртки встраиваются всегда),
    /// холодная ветка — из `begin`: стек зоны пропускает оба кадра
    /// профайлера и начинается в месте вызова ([`crate::callstack`]).
    #[doc(hidden)]
    #[inline(never)]
    pub fn begin(&self, id: LocationId) -> Guard<'_> {
        let word = control::hot_word(id);
        if word != 0 {
            let guard = self.begin_controlled(id, word);
            // Не хвостовой вызов: кадр `begin` остаётся в стеке (пропуск
            // кадров захвата на него рассчитан).
            std::hint::black_box(());
            return guard;
        }
        self.begin_sampled::<false>(id, 0)
    }

    /// Колсайт не «вкл без стека»: выключен — ничего, выборка — 1 из N,
    /// стек — зона со стеком вызовов.
    #[cold]
    #[inline(never)]
    fn begin_controlled(&self, id: LocationId, word: u32) -> Guard<'_> {
        let sample = match CallsiteState::from_raw(control::word_state(word)) {
            CallsiteState::Off => return Guard::disabled(),
            CallsiteState::On => 0,
            CallsiteState::Sampled(n) => n,
        };
        let depth = self.zone_stack_depth(control::word_stack(word));
        if depth > 0 {
            // Выборка — до захвата: зоне вне выборки стек не нужен.
            if !self.pick(sample) {
                return Guard::disabled();
            }
            // Прямо из этой функции, её зовёт `begin`: кадр 0 стека — место
            // вызова `begin`.
            let stack = crate::callstack::capture_caller::<2>(depth);
            if stack != CallstackId::NONE {
                return self.begin_stacked(id, 0, stack, None);
            }
            return self.begin_sampled::<true>(id, 0);
        }
        self.begin_sampled::<true>(id, sample)
    }

    /// Выбор 1/`n` зоны колсайта со стеком — до захвата стека (решение
    /// выборки у такой зоны принимается здесь, запись идёт с `sample = 0`).
    /// `false` — зона не пишется (полоса занята — тоже).
    fn pick(&self, n: u16) -> bool {
        n <= 1 || with_lane!(self, |b| Some(b.sample(n))).unwrap_or(false)
    }

    /// Зона со стеком вызовов `stack` (сырая запись `BEGIN_STACK`, `arg` —
    /// текст зоны): гард того пути, которым записана.
    fn begin_stacked(
        &self,
        id: LocationId,
        sample: u16,
        stack: CallstackId,
        arg: Option<&dyn Display>,
    ) -> Guard<'_> {
        let fast = self.fast_route();
        match self.open_stacked(id, sample, stack, arg) {
            Some(depth) if fast => Guard::fast(depth),
            Some(depth) => Guard::safe(self, depth),
            None => Guard::disabled(),
        }
    }

    /// Записать начало зоны со стеком; глубина или `None` (выборка,
    /// потеря).
    #[inline(never)]
    fn open_stacked(
        &self,
        id: LocationId,
        sample: u16,
        stack: CallstackId,
        arg: Option<&dyn Display>,
    ) -> Option<u16> {
        let clock = &self.shared.hot.clock;
        let depth = with_lane!(self, |b| {
            let depth = b.depth();
            if depth == u16::MAX || !b.sample(sample) {
                return None;
            }
            let time = clock.now();
            let stack = u64::from(stack.raw());
            let written = match arg {
                None => push_words(
                    b,
                    &[
                        raw::header(raw::BEGIN_STACK, 2, depth, id.raw()),
                        time,
                        stack,
                    ],
                    time,
                ),
                Some(arg) => push_text(
                    b,
                    raw::BEGIN_STACK,
                    depth,
                    id.raw(),
                    time,
                    &[stack],
                    MAX_ARG_BYTES,
                    format_args!("{arg}"),
                ),
            };
            if !written {
                // Начало потеряно — конец тоже не пишем, пара цела.
                return None;
            }
            b.set_depth(depth + 1);
            Some(depth)
        });
        if depth.is_some() {
            self.shared.after_write();
        }
        depth
    }

    // ── Стеки (фаза 5b) ─────────────────────────────────────────────────

    /// Настройки стеков ([`ProfilerConfig::callstacks`]).
    #[must_use]
    pub fn callstacks(&self) -> CallstackConfig {
        unpack_stacks(self.shared.stacks.load(Ordering::Relaxed))
    }

    /// Задать настройки стеков на ходу (вьюер, CLI): действуют со
    /// следующего события.
    pub fn set_callstacks(&self, config: CallstackConfig) {
        self.shared
            .stacks
            .store(pack_stacks(&config), Ordering::Relaxed);
    }

    /// Глубина стека зоны колсайта с кодом стека `code` (0 — без стека).
    #[inline]
    fn zone_stack_depth(&self, code: u8) -> usize {
        if !crate::callstack::supported() || code == 0 {
            return 0;
        }
        let w = self.shared.stacks.load(Ordering::Relaxed);
        if w & 1 == 0 {
            return 0;
        }
        let depth = match code {
            control::STACK_DEFAULT => ((w >> 8) & 0xFF) as u8,
            n => n,
        };
        usize::from(depth.min(crate::callstack::MAX_DEPTH))
    }

    /// Глубина стека сообщения уровня `level` (0 — без стека).
    #[inline]
    fn message_stack_depth(&self, level: Level) -> usize {
        if !crate::callstack::supported() {
            return 0;
        }
        let w = self.shared.stacks.load(Ordering::Relaxed);
        let min = ((w >> 16) & 0xFF) as u8;
        if w & 1 == 0 || min == 0 || (level as u8) + 1 < min {
            return 0;
        }
        usize::from(((w >> 8) & 0xFF) as u8)
    }

    /// Глубина стека места ожидания блокировки (0 — без стека).
    #[inline]
    pub(crate) fn lock_wait_stack_depth(&self) -> usize {
        if !crate::callstack::supported() {
            return 0;
        }
        let w = self.shared.stacks.load(Ordering::Relaxed);
        if w & 1 == 0 || (w >> 24) & 1 == 0 {
            return 0;
        }
        usize::from(((w >> 8) & 0xFF) as u8)
    }

    /// Запись начала зоны. `COLD` — экземпляр холодной ветки: у каждого
    /// экземпляра свои замыкания (и свои экземпляры доступа к полосе), так
    /// что у горячего он один вызывающий — `begin`, и LLVM встраивает запись
    /// целиком. Общий экземпляр с двумя вызывающими он не встраивал, и
    /// безопасный путь терял ≈ 0,5 нс (этап D фазы 5b).
    #[inline(always)]
    fn begin_sampled<const COLD: bool>(&self, id: LocationId, sample: u16) -> Guard<'_> {
        #[cfg(all(feature = "fast", not(loom)))]
        if self.fast_route() {
            return fast_guard(fast_open(Some(self), id, sample));
        }
        let clock = &self.shared.hot.clock;
        let depth = with_binding(self, |b| {
            let depth = b.depth;
            if depth == u16::MAX || !b.sample(sample) {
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
            Some(depth) => {
                self.shared.after_write();
                Guard::safe(self, depth)
            }
            None => Guard::disabled(),
        }
    }

    /// Начало зоны с текстом (макросы уже проверили [`is_armed`]). Не
    /// встраивается никогда, как [`Profiler::begin`]: форматирование и
    /// две полосы записи, встроенные в каждое место вызова, стоили дороже
    /// вызова (замер фазы 5b).
    #[inline(never)]
    #[doc(hidden)]
    pub fn begin_arg(&self, id: LocationId, arg: &dyn Display) -> Guard<'_> {
        let word = control::hot_word(id);
        if word != 0 {
            let guard = self.begin_arg_controlled(id, arg, word);
            // Не хвостовой вызов (см. [`Profiler::begin`]).
            std::hint::black_box(());
            return guard;
        }
        self.begin_arg_sampled::<false>(id, arg, 0)
    }

    /// [`Profiler::begin_controlled`] для зоны с текстом.
    #[cold]
    #[inline(never)]
    fn begin_arg_controlled(&self, id: LocationId, arg: &dyn Display, word: u32) -> Guard<'_> {
        let sample = match CallsiteState::from_raw(control::word_state(word)) {
            CallsiteState::Off => return Guard::disabled(),
            CallsiteState::On => 0,
            CallsiteState::Sampled(n) => n,
        };
        let depth = self.zone_stack_depth(control::word_stack(word));
        if depth > 0 {
            // Выборка — до захвата (как у [`Profiler::begin_controlled`]).
            if !self.pick(sample) {
                return Guard::disabled();
            }
            // Прямо из этой функции, её зовёт `begin_arg`: кадр 0 стека —
            // место вызова `begin_arg`.
            let stack = crate::callstack::capture_caller::<2>(depth);
            if stack != CallstackId::NONE {
                return self.begin_stacked(id, 0, stack, Some(arg));
            }
            return self.begin_arg_sampled::<true>(id, arg, 0);
        }
        self.begin_arg_sampled::<true>(id, arg, sample)
    }

    /// Тело зоны с текстом (в [`Profiler::begin_arg`] и в холодной ветке;
    /// `COLD` — как у [`Profiler::begin_sampled`]). Запись текста в полосу
    /// встраивается сюда целиком ([`LaneOps::write_zone_text`], этап D).
    #[inline(always)]
    fn begin_arg_sampled<const COLD: bool>(
        &self,
        id: LocationId,
        arg: &dyn Display,
        sample: u16,
    ) -> Guard<'_> {
        let clock = &self.shared.hot.clock;
        let fast = self.fast_route();
        let depth = with_lane!(self, |b| {
            let depth = b.depth();
            if depth == u16::MAX || !b.sample(sample) {
                return None;
            }
            let time = clock.now();
            let rec = TextRecord {
                kind: raw::BEGIN_TEXT,
                aux: depth,
                id: id.raw(),
                time,
                extra: &[],
                max_bytes: MAX_ARG_BYTES,
            };
            // Холодной ветке — общий путь текста: у встроенного целиком
            // остаётся один вызывающий.
            let written = if COLD {
                b.write_text(rec, format_args!("{arg}"))
            } else {
                b.write_zone_text(rec, format_args!("{arg}"))
            };
            if !written {
                return None;
            }
            b.set_depth(depth + 1);
            Some(depth)
        });
        if depth.is_some() {
            self.shared.after_write();
        }
        match depth {
            Some(depth) if fast => Guard::fast(depth),
            Some(depth) => Guard::safe(self, depth),
            None => Guard::disabled(),
        }
    }

    /// Конец зоны. Не встраивается: `drop` гарда остаётся крошечным и
    /// встраивается сам — у выключенного гарда он сворачивается в ничто, а
    /// у быстрого это один вызов `prof_fast::lane::zone_end`.
    #[inline(never)]
    fn end(&self, depth: u16) {
        #[cfg(all(feature = "fast", not(loom)))]
        if self.fast_route() {
            // Зона могла открыться безопасным путём до установки: первая
            // запись полосы перенесёт кольцо и глубину.
            if fast::state() == fast::State::Unbound {
                self.bind_fast();
            }
            // Спящий коллектор будит сама полоса (`prof_fast::armed`).
            fast::zone_end(depth);
            return;
        }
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
        // Конец записан (или отброшен): спящий коллектор будит первая
        // запись после сна — одна `Relaxed`-загрузка слова состояния с той
        // же строки кэша, что и часы (см. `crate::gate`).
        self.shared.after_write();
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
    fn top_matches<L: LaneOps + ?Sized>(b: &L, depth: Option<u16>) -> bool {
        let top = b.depth();
        top > 0 && depth.is_none_or(|d| d + 1 == top)
    }

    fn zone_text_at(&self, depth: Option<u16>, text: &dyn Display) {
        if !self.is_enabled() {
            return;
        }
        let clock = &self.shared.hot.clock;
        with_lane!(self, |b| {
            if !Self::top_matches(b, depth) {
                return None;
            }
            let time = clock.now();
            let d = b.depth() - 1;
            push_text(
                b,
                raw::ZONE_TEXT,
                d,
                0,
                time,
                &[],
                MAX_ARG_BYTES,
                format_args!("{text}"),
            )
            .then_some(())
        });
        self.shared.after_write();
    }

    fn zone_value_at(&self, depth: Option<u16>, value: ZoneValue) {
        if !self.is_enabled() {
            return;
        }
        let clock = &self.shared.hot.clock;
        with_lane!(self, |b| {
            if !Self::top_matches(b, depth) {
                return None;
            }
            let time = clock.now();
            let (tag, bits) = value.to_raw();
            let d = b.depth() - 1;
            push_words(
                b,
                &[
                    raw::header(raw::ZONE_VALUE, 2, d, u32::from(tag)),
                    time,
                    bits,
                ],
                time,
            )
            .then_some(())
        });
        self.shared.after_write();
    }

    fn zone_color_at(&self, depth: Option<u16>, rgb: u32) {
        if !self.is_enabled() {
            return;
        }
        let clock = &self.shared.hot.clock;
        with_lane!(self, |b| {
            if !Self::top_matches(b, depth) {
                return None;
            }
            let time = clock.now();
            let d = b.depth() - 1;
            b.push2(
                raw::header(raw::ZONE_COLOR, 1, d, rgb & 0x00FF_FFFF),
                time,
                time,
            )
            .then_some(())
        });
        self.shared.after_write();
    }

    // ── Отметки ─────────────────────────────────────────────────────────

    fn mark(&self, kind: u8, id: LocationId) {
        // Выборка кадры не прореживает (границы кадров), «выкл» — глушит.
        if !self.is_enabled() || control::raw_state(id) == 1 {
            return;
        }
        let clock = &self.shared.hot.clock;
        #[cfg(all(feature = "fast", not(loom)))]
        if self.fast_route() {
            let time = clock.now();
            // Спящий коллектор будит сама полоса (`prof_fast::armed`).
            self.fast_write(&[raw::header(kind, 1, 0, id.raw()), time], time);
            return;
        }
        with_binding(self, |b| {
            let time = clock.now();
            b.push2(raw::header(kind, 1, 0, id.raw()), time, time)
                .then_some(())
        });
        self.shared.after_write();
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

    /// Писать ли события блокировки `lock`: запись включена и колсайт не
    /// «выкл». Решение принимает захват; «ждёт», «захвачена» и «отпущена»
    /// записанного захвата пишутся потом без проверки
    /// ([`Profiler::lock_event`]), иначе пауза посреди удержания оставила
    /// бы его открытым навсегда.
    pub(crate) fn lock_traced(&self, lock: LocationId) -> bool {
        self.is_enabled() && control::raw_state(lock) != 1
    }

    /// Событие блокировки (`prof_core::sync`) — без проверки включения
    /// (см. [`Profiler::lock_traced`]).
    ///
    /// Часы упорядочены. «Захвачена» — иначе процессор вправе взять время
    /// до самого захвата, и удержание начнётся раньше, чем кончилось чужое.
    /// «Отпущена» — иначе время берётся, не дожидаясь чтений под
    /// блокировкой: порядок верен (чтение часов завершается до того, как
    /// следующая запись становится видна другим потокам), но удержание с
    /// промахом кэша выходит короче настоящего (медиана 70 нс вместо 190), и
    /// у 29 % ожиданий вместо 1,3 % не находится держателя (условия замера —
    /// SPEC §4.5). Выигрыш был бы ≈ 7 нс.
    pub(crate) fn lock_event(&self, op: LockOp, lock: LocationId, instance: u32) {
        let (shared, site) = match op {
            LockOp::Obtain { shared } => (shared, 0),
            LockOp::Mark { site } => (false, site.raw()),
            LockOp::Wait | LockOp::Release => (false, 0),
        };
        let aux = u16::from(op.kind()) | if shared { 0x100 } else { 0 };
        let packed = u64::from(instance) | (u64::from(site) << 32);
        let clock = &self.shared.hot.clock;
        #[cfg(all(feature = "fast", not(loom)))]
        if self.fast_route() {
            let time = clock.now_ordered();
            let words = [raw::header(raw::LOCK, 2, aux, lock.raw()), time, packed];
            // Спящий коллектор будит сама полоса (`prof_fast::armed`).
            self.fast_write(&words, time);
            return;
        }
        with_binding(self, |b| {
            let time = clock.now_ordered();
            push_words(
                b,
                &[raw::header(raw::LOCK, 2, aux, lock.raw()), time, packed],
                time,
            )
            .then_some(())
        });
        // Событие блокировки пишется и при выключенной записи (конец
        // удержания, начатого до выключения): спящий коллектор будит та же
        // проверка слова, что у конца зоны.
        self.shared.after_write();
    }

    /// «Ждёт» блокировку со стеком места ожидания (`stack`; `NONE` — без
    /// стека) — как [`Profiler::lock_event`] с `LockOp::Wait`. Часы
    /// упорядочены: ожидание не начнётся раньше сорвавшейся попытки.
    pub(crate) fn lock_wait(&self, lock: LocationId, instance: u32, stack: CallstackId) {
        let aux = u16::from(crate::format::kind::LOCK_WAIT);
        let packed = u64::from(instance) | (u64::from(stack.raw()) << 32);
        let clock = &self.shared.hot.clock;
        #[cfg(all(feature = "fast", not(loom)))]
        if self.fast_route() {
            let time = clock.now_ordered();
            let words = [raw::header(raw::LOCK, 2, aux, lock.raw()), time, packed];
            self.fast_write(&words, time);
            return;
        }
        with_binding(self, |b| {
            let time = clock.now_ordered();
            push_words(
                b,
                &[raw::header(raw::LOCK, 2, aux, lock.raw()), time, packed],
                time,
            )
            .then_some(())
        });
        self.shared.after_write();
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
        // Выборка графики и счётчики не прореживает (сумма приростов),
        // «выкл» — глушит.
        if !self.is_enabled() || control::raw_state(id) == 1 {
            return;
        }
        let clock = &self.shared.hot.clock;
        #[cfg(all(feature = "fast", not(loom)))]
        if self.fast_route() {
            let time = clock.now();
            let words = [raw::header(kind, 2, 0, id.raw()), time, value.to_bits()];
            // Спящий коллектор будит сама полоса (`prof_fast::armed`).
            self.fast_write(&words, time);
            return;
        }
        with_binding(self, |b| {
            let time = clock.now();
            push_words(
                b,
                &[raw::header(kind, 2, 0, id.raw()), time, value.to_bits()],
                time,
            )
            .then_some(())
        });
        self.shared.after_write();
    }

    /// Текстовое сообщение. Форматируется только при включённой записи,
    /// прямо в кольцо потока; длиннее [`MAX_MESSAGE_BYTES`] — обрезается.
    /// Уровень не ниже [`CallstackConfig::messages`] — со стеком вызовов
    /// (первый кадр — место вызова).
    #[inline(always)]
    pub fn message(&self, id: LocationId, level: Level, text: impl Display) {
        if self.is_enabled() {
            self.message_dyn(id, level, None, &text);
        }
    }

    /// Сообщение с цветом `0xRRGGBB`.
    #[inline(always)]
    pub fn message_colored(
        &self,
        id: LocationId,
        level: Level,
        color: Option<u32>,
        text: impl Display,
    ) {
        if self.is_enabled() {
            self.message_dyn(id, level, color, &text);
        }
    }

    /// Запись сообщения: место вызова зовёт её напрямую (обёртки
    /// встраиваются всегда) — стек сообщения начинается в нём.
    #[inline(never)]
    fn message_dyn(&self, id: LocationId, level: Level, color: Option<u32>, text: &dyn Display) {
        if control::raw_state(id) == 1 {
            return;
        }
        let depth = self.message_stack_depth(level);
        let stack = if depth > 0 {
            // Прямо из этой функции: кадр 0 стека — место вызова.
            crate::callstack::capture_caller::<1>(depth)
        } else {
            CallstackId::NONE
        };
        // Цвет — младшая половина слова, стек — старшая.
        let packed = u64::from(wire_color(color)) | (u64::from(stack.raw()) << 32);
        let clock = &self.shared.hot.clock;
        with_lane!(self, |b| {
            let time = clock.now();
            push_text(
                b,
                raw::MESSAGE,
                level as u16,
                id.raw(),
                time,
                &[packed],
                MAX_MESSAGE_BYTES,
                format_args!("{text}"),
            )
            .then_some(())
        });
        self.shared.after_write();
    }

    /// Программная аннотация интервала `[from_ticks, to_ticks]` (тики —
    /// [`Profiler::now_ticks`]) с цветом и текстом. Интервал может быть и в
    /// прошлом, и в будущем: он входит в диапазон истории, но время
    /// остальных событий не меняет.
    pub fn annotate(&self, from_ticks: u64, to_ticks: u64, color: Option<u32>, text: impl Display) {
        if !self.is_enabled() {
            return;
        }
        with_lane!(self, |b| {
            push_text(
                b,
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
        self.shared.after_write();
    }

    // ── Расширения ──────────────────────────────────────────────────────

    /// Записать в поток текущего потока ОС запись расширения — точка
    /// подключения `prof-alloc`, `prof-sys` и пользовательских видов
    /// (SPEC §3.4: `wire_kind` из `0x80..=0xFE`). `timed` — перед `payload`
    /// в wire-запись идёт дельта времени (как у записей ядра). Читатели,
    /// не знающие вида, пропускают его по длине.
    ///
    /// Запись расширения со временем цепочку времени блока не двигает
    /// (SPEC §3.1). Виды учёта памяти `0x80–0x83` пишет только
    /// [`crate::mem`] (их разбирает анализ).
    ///
    /// `false` — запись выключена, вид вне диапазона расширений (или вид
    /// учёта памяти), `payload` длиннее 1984 байт или событие потеряно
    /// (кольцо полно).
    #[allow(clippy::must_use_candidate)]
    pub fn ext_record(&self, wire_kind: u8, timed: bool, payload: &[u8]) -> bool {
        if !self.is_enabled()
            || !crate::format::kind::is_extension(wire_kind)
            || crate::format::kind::is_memory(wire_kind)
            || payload.len() > MAX_MESSAGE_BYTES
        {
            return false;
        }
        let clock = &self.shared.hot.clock;
        let written = with_lane!(self, |b| {
            let time = clock.now();
            push_ext(b, u16::from(wire_kind), u32::from(timed), time, payload).then_some(())
        })
        .is_some();
        self.shared.after_write();
        written
    }

    // ── Учёт памяти ─────────────────────────────────────────────────────

    /// Записать выделение `a` в поток текущего потока ОС (ручной учёт;
    /// хук аллокатора пишет через [`crate::mem::enter`]). Вес 0 — равен
    /// размеру. `false` — запись выключена или событие потеряно.
    #[allow(clippy::must_use_candidate)]
    pub fn record_mem_alloc(&self, a: &crate::format::AllocRecord) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let _quiet = crate::mem::quiet();
        self.mem_raw_alloc(
            a.pool,
            a.space != 0 && a.space == a.pool,
            a.ptr,
            a.size,
            a.align,
            a.callstack,
            a.weight,
        )
    }

    /// Записать освобождение блока `ptr` пространства `space` (0 — куча).
    #[allow(clippy::must_use_candidate)]
    pub fn record_mem_free(&self, ptr: u64, space: u32) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let _quiet = crate::mem::quiet();
        self.mem_raw_free(space, ptr)
    }

    /// Записать перевыделение `r` (`r.free_tick` 0 — освобождение в тот
    /// же момент, что и выделение).
    #[allow(clippy::must_use_candidate)]
    pub fn record_mem_realloc(&self, r: &crate::format::ReallocRecord) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let _quiet = crate::mem::quiet();
        let free_tick = if r.free_tick == 0 {
            self.mem_ticks()
        } else {
            r.free_tick
        };
        self.mem_raw_realloc(
            r.pool,
            r.space != 0 && r.space == r.pool,
            free_tick,
            r.old_ptr,
            r.new_ptr,
            r.new_size,
            r.align,
            r.callstack,
            r.weight,
        )
    }

    /// Состояние учёта памяти изменилось ([`crate::mem::set_enabled`],
    /// шаг семплинга): зеркало слова макросов и отметка перезапуска.
    pub(crate) fn mem_state_changed(&self) {
        let shared = &self.shared;
        shared
            .hot
            .gate
            .sync_mirror(&shared.gate_lock, |w| shared.mirror(w));
        shared.note_mem_state();
    }

    /// Сырая запись выделения (после проверок включения).
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn mem_raw_alloc(
        &self,
        pool: u32,
        own_space: bool,
        ptr: u64,
        size: u64,
        align: u64,
        stack: u32,
        weight: u64,
    ) -> bool {
        let mut words = [0u64; 8];
        let n =
            crate::mem::alloc_words(&mut words, pool, own_space, ptr, size, align, stack, weight);
        self.mem_write(&mut words[..n], None)
    }

    /// Сырая запись освобождения (в момент записи).
    #[inline]
    pub(crate) fn mem_raw_free(&self, space: u32, ptr: u64) -> bool {
        let mut words = [raw::header(raw::MEM, 2, raw::MEM_FREE, space), 0, ptr];
        self.mem_write(&mut words, None)
    }

    /// Сырая запись освобождения с тиком `tick` (раньше момента записи:
    /// освобождение прежнего блока неудачного по семплингу
    /// перевыделения).
    pub(crate) fn mem_raw_free_at(&self, space: u32, ptr: u64, tick: u64) -> bool {
        let mut words = [raw::header(raw::MEM, 2, raw::MEM_FREE, space), 0, ptr];
        self.mem_write(&mut words, Some(tick))
    }

    /// Сырая запись перевыделения.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn mem_raw_realloc(
        &self,
        pool: u32,
        own_space: bool,
        free_tick: u64,
        old: u64,
        new: u64,
        size: u64,
        align: u64,
        stack: u32,
        weight: u64,
    ) -> bool {
        let mut words = [0u64; 8];
        let n = crate::mem::realloc_words(
            &mut words, pool, own_space, free_tick, old, new, size, align, stack, weight,
        );
        self.mem_write(&mut words[..n], None)
    }

    /// Тик события памяти, снятый до его записи (освобождение прежнего
    /// блока перевыделения): упорядочен, как у самих записей.
    #[inline]
    pub(crate) fn mem_ticks(&self) -> u64 {
        self.shared.hot.clock.now_ordered()
    }

    /// Записать сырую запись `MEM` (тик — сейчас или `tick`) в полосу
    /// потока. Спящий коллектор будит проверка слова после записи, как у
    /// любой записи.
    #[inline]
    fn mem_write(&self, words: &mut [u64], tick: Option<u64>) -> bool {
        // Кольцо потока ещё не проверено под учёт памяти — один раз на
        // кольцо (дальше — одно чтение TLS на событие).
        if MEM_RING.try_with(Cell::get) != Ok(self.id()) {
            self.grow_mem_ring();
        }
        let clock = &self.shared.hot.clock;
        #[cfg(all(feature = "fast", not(loom)))]
        if self.fast_route() {
            let time = tick.unwrap_or_else(|| clock.now_ordered());
            words[1] = time;
            // Спящий коллектор будит сама полоса (`prof_fast::armed`).
            return self.fast_write(words, time);
        }
        let written = with_binding(self, |b| {
            let time = tick.unwrap_or_else(|| clock.now_ordered());
            words[1] = time;
            push_words(b, words, time).then_some(())
        })
        .is_some();
        self.shared.after_write();
        written
    }

    // ── Синки и коллектор ───────────────────────────────────────────────

    /// Добавить синк. Первым он получит преамбулу со всеми определениями.
    /// В режиме «по требованию» первый синк включает запись.
    #[allow(clippy::must_use_candidate)]
    pub fn add_sink(&self, sink: Box<dyn Sink>) -> SinkId {
        let _quiet = crate::mem::quiet();
        let id = {
            let mut sinks = lock(&self.shared.sinks);
            let id = SinkId(sinks.next_id);
            sinks.next_id += 1;
            sinks.list.push(SinkSlot {
                id,
                sink,
                fresh: true,
            });
            self.shared
                .sink_count
                .store(sinks.list.len(), Ordering::Relaxed);
            id
        };
        self.shared.rearm();
        id
    }

    /// Слить профайлер, убрать синк и закрыть его (`Sink::on_close`).
    /// `false` — такого синка нет.
    #[allow(clippy::must_use_candidate)]
    pub fn remove_sink(&self, id: SinkId) -> bool {
        self.drain_now();
        let slot = self.shared.take_sink(id);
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
        self.shared.take_sink(id).map(|slot| slot.sink)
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

    /// Запустить фоновый коллектор `prof-collector`: пока идут данные,
    /// сливает каждые `interval`; в простое спит без таймера, будит его
    /// первая запись после сна ([`crate::gate`]). `false` — уже запущен
    /// или поток не создался.
    #[allow(clippy::must_use_candidate)]
    pub fn start_collector(&self, interval: Duration) -> bool {
        let _quiet = crate::mem::quiet();
        let mut slot = lock(&self.shared.collector);
        if let Some(thread) = slot.as_mut() {
            // Уже запущен (возможно, неявно — арендой): теперь он явный и
            // переживёт своих арендаторов.
            thread.explicit = true;
            return false;
        }
        self.spawn_collector(&mut slot, interval, true, 0).is_some()
    }

    /// Арендовать фоновый коллектор: запустить (`interval`), если его
    /// нет. Поток живёт, пока есть аренды или он запущен явно. Возвращает
    /// поколение арендованного потока — его отдают в
    /// [`Profiler::release_collector`]. `None` — поток не создался (аренды
    /// нет).
    pub(crate) fn lease_collector(&self, interval: Duration) -> Option<u64> {
        let _quiet = crate::mem::quiet();
        let mut slot = lock(&self.shared.collector);
        if let Some(thread) = slot.as_mut() {
            thread.leases += 1;
            return Some(thread.generation);
        }
        self.spawn_collector(&mut slot, interval, false, 1)
    }

    /// Вернуть аренду поколения `generation`: последняя аренда неявно
    /// запущенного коллектора останавливает его (последний слив — как у
    /// [`Profiler::stop_collector`]). Поток другого поколения (прежний
    /// уже остановлен и запущен новый) аренду не знает — не трогаем.
    pub(crate) fn release_collector(&self, generation: u64) {
        let _quiet = crate::mem::quiet();
        let thread = {
            let mut slot = lock(&self.shared.collector);
            match slot.as_mut() {
                Some(t) if t.generation == generation => {
                    t.leases = t.leases.saturating_sub(1);
                    if t.leases == 0 && !t.explicit {
                        slot.take()
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        if let Some(thread) = thread {
            thread.join(&self.shared);
        }
    }

    fn spawn_collector(
        &self,
        slot: &mut Option<CollectorThread>,
        interval: Duration,
        explicit: bool,
        leases: usize,
    ) -> Option<u64> {
        let weak = Arc::downgrade(&self.shared);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_in = Arc::clone(&stop);
        let interval = interval.max(Duration::from_micros(50));
        // Внутренний поток: служебные блоки запуска — внутренние (учёт
        // памяти), сам поток «тихий» с первой строки.
        let spawned = crate::mem::spawn_internal(
            std::thread::Builder::new().name("prof-collector".into()),
            move || collector_loop(&weak, &stop_in, interval),
        );
        match spawned {
            Ok(handle) => {
                let generation = self.shared.collector_gen.fetch_add(1, Ordering::Relaxed) + 1;
                let (helpers, pool_stop) = self.spawn_drain_pool();
                *slot = Some(CollectorThread {
                    stop,
                    handle,
                    helpers,
                    pool_stop,
                    generation,
                    explicit,
                    leases,
                });
                Some(generation)
            }
            Err(_) => None,
        }
    }

    /// Рабочие потоки слива фонового коллектора (`collector_threads − 1`):
    /// пул — потребителю (сливы делят кольца между ними), потоки и
    /// остановка — коллектору.
    fn spawn_drain_pool(&self) -> (Vec<JoinHandle<()>>, Option<PoolStop<RingState>>) {
        let helpers = self.shared.collector_threads.saturating_sub(1);
        if helpers == 0 {
            lock(&self.shared.consumer).pool = None;
            return (Vec::new(), None);
        }
        let (pool, handles) = PoolHandle::start(helpers, drain_ring, |i, body| {
            crate::mem::spawn_internal(
                std::thread::Builder::new().name(format!("prof-collector-{i}")),
                move || {
                    // Как у коллектора: под нагрузкой — впереди писателей.
                    let _ = prof_fast::sched::raise_current_thread();
                    body();
                },
            )
            .ok()
        });
        let stop = pool.stopper();
        // Прежний пул (коллектор перезапущен) уходит — его рабочие выйдут.
        lock(&self.shared.consumer).pool = Some(pool);
        (handles, Some(stop))
    }

    /// Остановить фоновый коллектор, запущенный явно (дожидается
    /// последнего слива). Арендованный ([`crate::LiveCollector`]) поток
    /// продолжает работать на арендаторов — снимается только отметка
    /// «явный»; остановит его уход последнего арендатора.
    pub fn stop_collector(&self) {
        let _quiet = crate::mem::quiet();
        let thread = {
            let mut slot = lock(&self.shared.collector);
            match slot.as_mut() {
                Some(t) if t.leases > 0 => {
                    t.explicit = false;
                    None
                }
                _ => slot.take(),
            }
        };
        if let Some(thread) = thread {
            thread.join(&self.shared);
        }
    }

    /// Потоков фонового коллектора ([`ProfilerConfig::collector_threads`]
    /// после выбора по умолчанию): `prof-collector` и рабочие слива.
    #[must_use]
    pub fn collector_threads(&self) -> usize {
        self.shared.collector_threads
    }

    /// Работает ли фоновый коллектор.
    #[must_use]
    pub fn collector_running(&self) -> bool {
        lock(&self.shared.collector).is_some()
    }

    /// Остановить коллектор (как [`Profiler::stop_collector`]: арендованный
    /// поток остаётся арендаторам), слить всё и закрыть все синки (файлы
    /// получают индекс и футер). Запись дальше возможна — нужен новый
    /// синк. Установленный профайлер живёт до конца процесса: зовите
    /// `shutdown` перед выходом, чтобы файл был полным.
    pub fn shutdown(&self) {
        let _quiet = crate::mem::quiet();
        self.stop_collector();
        self.drain_now();
        let slots = {
            let mut sinks = lock(&self.shared.sinks);
            self.shared.sink_count.store(0, Ordering::Relaxed);
            std::mem::take(&mut sinks.list)
        };
        self.shared.rearm();
        for mut slot in slots {
            slot.sink.on_close();
        }
    }

    // ── Потребители без фонового коллектора ─────────────────────────────

    /// Зарегистрировать обработчик «данные появились» синхронного
    /// потребителя (без фонового коллектора; [`crate::Collector`]). Зовётся
    /// из холодного пути писателя — первой записи после того, как
    /// потребитель уснул ([`Profiler::try_sleep`]), — не чаще раза на
    /// период простоя. Записи потока `ignore` (`current_thread_id`, 0 —
    /// нет) обработчик не будят. Возвращает номер для
    /// [`Profiler::remove_data_waker`].
    pub(crate) fn add_data_waker(&self, hook: DataHook, ignore: u32) -> u64 {
        let _quiet = crate::mem::quiet();
        let id = self.shared.next_waker.fetch_add(1, Ordering::Relaxed);
        let mut wakers = lock(&self.shared.wakers);
        wakers.push(DataWaker { id, hook, ignore });
        self.shared.update_waker_ignore(&wakers);
        id
    }

    /// Снять обработчик [`Profiler::add_data_waker`].
    pub(crate) fn remove_data_waker(&self, id: u64) {
        let _quiet = crate::mem::quiet();
        let mut wakers = lock(&self.shared.wakers);
        wakers.retain(|w| w.id != id);
        self.shared.update_waker_ignore(&wakers);
    }

    /// Синхронный потребитель (без фонового коллектора) слил всё и
    /// засыпает: поставить «спит» ([`crate::gate`]). Первая запись после
    /// этого зовёт обработчики [`Profiler::add_data_waker`]. При переходе в
    /// сон синки получают `Sink::on_sleep`.
    pub(crate) fn try_sleep(&self) -> Sleep {
        self.shared.try_sleep()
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
        // Заголовок — до замка (см. [`Shared::info`]).
        let _ = self.shared.info();
        let mut consumer = lock(&self.shared.consumer);
        self.shared.drain(&mut consumer, out);
    }

    // ── Быстрый путь (фича `fast`) ──────────────────────────────────────

    /// Запись без пользовательского кода (отметки, графики) на полосу
    /// `prof-fast`: одно обращение, без отметки «занята». `false` —
    /// потеряна или полоса недоступна.
    #[cfg(all(feature = "fast", not(loom)))]
    #[inline]
    fn fast_write(&self, words: &[u64], time: u64) -> bool {
        match fast::write(words, time) {
            Ok(written) => written,
            Err(fast::State::Unbound) if self.bind_fast() => {
                fast::write(words, time).unwrap_or(false)
            }
            Err(_) => false,
        }
    }

    /// Поток пишет учёт памяти: кольцо меньше
    /// [`ProfilerConfig::mem_ring_bytes`] — пересадить поток на большее
    /// (кольцо-продолжение, `RingEntry::next`); глубина зон, серия потерь
    /// и выборка сохраняются. Кольцо проверено (или расти некуда) —
    /// отметка в TLS до следующей смены кольца потока.
    #[cold]
    #[inline(never)]
    fn grow_mem_ring(&self) {
        // Выделения кольца — память профайлера, не программы.
        let _quiet = crate::mem::quiet();
        #[cfg(all(feature = "fast", not(loom)))]
        if self.fast_route() {
            if self.grow_fast_lane() {
                let _ = MEM_RING.try_with(|c| c.set(self.id()));
            }
            return;
        }
        let checked = with_binding(self, |b| {
            let current = b.writer.ring().capacity();
            if current >= self.shared.mem_ring_words {
                return Some(());
            }
            if let Some(next) = self.shared.successor_ring(&b.entry, current) {
                let writer = RingWriter::new(Arc::clone(&next.ring));
                // Продолжение — до закрытия прежнего кольца (его закроет
                // `drop` прежнего писателя).
                let _ = b.entry.next.set(Arc::clone(&next));
                let old = std::mem::replace(&mut b.writer, writer);
                b.entry = next;
                drop(old);
            }
            Some(())
        })
        .is_some();
        if checked {
            let _ = MEM_RING.try_with(|c| c.set(self.id()));
        }
    }

    /// `Profiler::grow_mem_ring` для полосы `prof-fast`. `true` — кольцо
    /// проверено (выросло, уже большое или расти некуда); `false` — полоса
    /// не привязана или занята (проверка — на следующем событии).
    #[cfg(all(feature = "fast", not(loom)))]
    fn grow_fast_lane(&self) -> bool {
        if fast::state() != fast::State::Bound {
            return false;
        }
        let entry = LOCAL
            .try_with(|local| local.try_borrow().ok()?.fast_entry.clone())
            .ok()
            .flatten();
        let Some(old) = entry else {
            return false;
        };
        let current = old.ring.capacity();
        if current >= self.shared.mem_ring_words {
            return true;
        }
        let Some(next) = self.shared.successor_ring(&old, current) else {
            return true;
        };
        let Some(mut producer) = next.ring.fast_producer() else {
            return true;
        };
        let weak = Arc::downgrade(&self.shared);
        producer.set_on_close(move || {
            if let Some(shared) = weak.upgrade() {
                shared.after_close();
            }
        });
        match fast::replace(producer) {
            Ok(prev) => {
                // Продолжение — до закрытия прежнего кольца (`drop`
                // прежнего производителя, он же будит коллектор).
                let _ = old.next.set(Arc::clone(&next));
                drop(prev);
                let _ = LOCAL.try_with(|local| {
                    if let Ok(mut local) = local.try_borrow_mut() {
                        local.fast_entry = Some(next);
                    }
                });
                true
            }
            Err((_, producer)) => {
                // Полоса занята — новое кольцо никому не видно, его память
                // вернётся в бюджет.
                drop(producer);
                self.shared.grown_rings.fetch_sub(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Привязать полосу `prof-fast` текущего потока к кольцу этого
    /// (установленного) профайлера. Безопасная привязка потока к нему,
    /// если была, передаёт полосе своё кольцо и глубину открытых зон —
    /// поток ОС остаётся одним потоком записи. `false` — полоса занята или
    /// поток завершается.
    #[cfg(all(feature = "fast", not(loom)))]
    #[cold]
    #[inline(never)]
    fn bind_fast(&self) -> bool {
        if fast::state() != fast::State::Unbound {
            return false;
        }
        // Выделения привязки полосы не пишутся: хук аллокатора иначе
        // вернулся бы сюда же (полоса ещё не привязана) под замками.
        let _quiet = crate::mem::quiet();
        if crate::mem::refuse_binding() {
            return false;
        }
        let id = self.id();
        let migrated = LOCAL
            .try_with(|local| {
                let mut local = local.try_borrow_mut().ok()?;
                let at = local.bindings.iter().position(|b| b.id == id)?;
                let mut b = local.bindings.remove(at);
                // Кольцо переходит полосе `prof-fast` открытым — будить
                // коллектор незачем.
                b.exit.armed = false;
                Some((b.entry, b.writer.into_ring(), b.depth))
            })
            .ok()
            .flatten();
        let (entry, ring, depth) = match migrated {
            Some(m) => m,
            None => {
                let entry = self.shared.register_ring();
                let ring = Arc::clone(&entry.ring);
                (entry, ring, 0)
            }
        };
        let Some(mut producer) = ring.fast_producer() else {
            // Раскладка кольца не подошла (не бывает): кольцо закрываем,
            // коллектор его дочитает.
            ring.close();
            return false;
        };
        // Выход потока с полосой `prof-fast` (деструктор её TLS закрывает
        // кольцо) будит спящий коллектор, как `ExitWake` обычной привязки:
        // в простое он спит без таймера и иначе не узнал бы о закрытии.
        let weak = Arc::downgrade(&self.shared);
        producer.set_on_close(move || {
            if let Some(shared) = weak.upgrade() {
                shared.after_close();
            }
        });
        let clock = if self.shared.hot.clock.kind() == ClockKind::Tsc && prof_fast::tsc::NATIVE {
            prof_fast::Clock::Tsc
        } else {
            prof_fast::Clock::Func(installed_now)
        };
        if fast::bind(producer, clock).is_err() {
            // Производитель уничтожен — кольцо закрыто.
            return false;
        }
        if depth > 0 {
            let _ = fast::with(|lane| lane.set_depth(depth));
        }
        let _ = LOCAL.try_with(|local| {
            if let Ok(mut local) = local.try_borrow_mut() {
                local.fast_entry = Some(entry);
            }
        });
        true
    }
}

impl Default for Profiler {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// Часы полосы `prof-fast` без TSC: часы установленного профайлера.
#[cfg(all(feature = "fast", not(loom)))]
fn installed_now() -> u64 {
    installed().map_or(0, Profiler::now_ticks)
}

/// Открыть зону быстрым путём; глубина или `None`. `profiler` — `None` из
/// макросов (гард быстрого пути профайлер не хранит). Все ветки отдают
/// `Option<u16>` в регистре, гард собирается в одном месте — у места
/// вызова он раскладывается по регистрам, без копий через стек.
#[cfg(all(feature = "fast", not(loom)))]
#[inline(always)]
fn fast_open(profiler: Option<&Profiler>, id: LocationId, sample: u16) -> Option<u16> {
    // Одна проверка на горячем пути; остальное — в холодной ветке.
    // Спящий коллектор будит сама полоса сразу после публикации начала
    // (`prof_fast::armed`, обработчик — [`fast_wake`]).
    match fast::zone_begin(id.raw(), sample) {
        fast::Begin::Open(depth) => Some(depth),
        other => fast_open_other(profiler, id, sample, other),
    }
}

/// Обработчик пробуждения полосы `prof-fast` (`prof_fast::armed::set_wake`):
/// запись быстрого пути увидела бит «спит» в слове макросов — снять его
/// (один победитель на период сна) и разбудить коллектор установленного
/// профайлера.
#[cfg(all(feature = "fast", not(loom)))]
#[cold]
#[inline(never)]
fn fast_wake() {
    if let Some(p) = installed() {
        p.shared.after_write_cold();
    }
}

/// Зона не открылась: первая запись потока — привязать полосу и
/// повторить; иначе (выборка, потеря, повторный вход) — ничего.
#[cfg(all(feature = "fast", not(loom)))]
#[cold]
#[inline(never)]
fn fast_open_other(
    profiler: Option<&Profiler>,
    id: LocationId,
    sample: u16,
    begin: fast::Begin,
) -> Option<u16> {
    if begin != fast::Begin::Unbound {
        return None;
    }
    let profiler = match profiler {
        Some(p) => p,
        None => installed()?,
    };
    if !profiler.bind_fast() {
        return None;
    }
    match fast::zone_begin(id.raw(), sample) {
        fast::Begin::Open(depth) => Some(depth),
        _ => None,
    }
}

/// Гард быстрого пути по результату открытия.
#[cfg(all(feature = "fast", not(loom)))]
#[inline(always)]
fn fast_guard(depth: Option<u16>) -> Guard<'static> {
    match depth {
        Some(depth) => Guard::fast(depth),
        None => Guard::disabled(),
    }
}

/// Пишет ли установленный профайлер быстрым путём (одна `Relaxed`-загрузка
/// статического флага, профайлер не разыменовывается).
#[inline(always)]
pub(crate) fn fast_route_installed() -> bool {
    #[cfg(all(feature = "fast", not(loom)))]
    {
        FAST_ROUTE.load(Ordering::Relaxed)
    }
    #[cfg(not(all(feature = "fast", not(loom))))]
    {
        false
    }
}

/// Зона макроса на быстром пути (после [`is_armed`] и
/// [`fast_route_installed`]): состояние колсайта и полоса потока.
#[cfg(all(feature = "fast", not(loom)))]
#[inline(always)]
pub(crate) fn fast_scope(id: LocationId) -> Guard<'static> {
    let word = control::hot_word(id);
    if word != 0 {
        return fast_guard(fast_open_controlled(id, word));
    }
    // Гард — прямо в каждой ветке (не через общий `Option<u16>`): иначе
    // LLVM сводит ветки перед `drop` гарда, и горячий путь пары зон
    // получает лишние сравнение и переход (≈ 0,5 нс, этап D фазы 5b).
    match fast::zone_begin(id.raw(), 0) {
        fast::Begin::Open(depth) => Guard::fast(depth),
        other => fast_guard(fast_open_other(None, id, 0, other)),
    }
}

/// Колсайт не «вкл без стека» на быстром пути: выключен, выборка, стек
/// (зона со стеком пишется через полосу `prof-fast` той же записью
/// `BEGIN_STACK`, что у безопасного пути). Место вызова зовёт её напрямую
/// — стек начинается в нём.
#[cfg(all(feature = "fast", not(loom)))]
#[cold]
#[inline(never)]
fn fast_open_controlled(id: LocationId, word: u32) -> Option<u16> {
    let sample = match CallsiteState::from_raw(control::word_state(word)) {
        CallsiteState::Off => return None,
        CallsiteState::On => 0,
        CallsiteState::Sampled(n) => n,
    };
    let code = control::word_stack(word);
    if code != 0
        && let Some(p) = installed()
        && p.fast_route()
    {
        let depth = p.zone_stack_depth(code);
        if depth > 0 {
            // Выборка — до захвата: зоне вне выборки стек не нужен.
            if !p.pick(sample) {
                return None;
            }
            // Прямо из этой функции: кадр 0 стека — место вызова.
            let stack = crate::callstack::capture_caller::<1>(depth);
            if stack != CallstackId::NONE {
                return p.open_stacked(id, 0, stack, None);
            }
            return fast_open(None, id, 0);
        }
    }
    fast_open(None, id, sample)
}

/// Без фичи `fast` быстрого пути нет ([`fast_route_installed`] — `false`).
#[cfg(not(all(feature = "fast", not(loom))))]
#[inline(always)]
pub(crate) fn fast_scope(_id: LocationId) -> Guard<'static> {
    Guard::disabled()
}

/// Цикл `prof-collector`.
///
/// Пока идут данные, коллектор сливает кольца каждые `interval`; плотный
/// поток (слив ≥ 64 КиБ) — без сна вовсе. После двух пустых сливов подряд
/// (пустого и контрольного) он **засыпает без таймера** по протоколу
/// ворот ([`crate::gate`]): ставит «спит», проходит тяжёлый барьер,
/// проверяет кольца и паркуется. Будит его первая запись после сна
/// (любого вида: зона, текст, отметка, график, сообщение, блокировка,
/// расширение), закрытие кольца потока (выход потока, отвязка),
/// включение/выключение записи и новый синк (`update_armed`), остановка.
/// Включена запись или нет — в простое ни одного пробуждения; хвосты,
/// пришедшие после выключения (концы открытых зон, отпускания
/// блокировок), будят его той же проверкой слова.
///
/// Перед сном синки получают `Sink::on_sleep` (файл сбрасывает хвост на
/// диск: до новых данных его больше не позовут).
///
/// Без системного асимметричного барьера (см. `prof_fast::barrier`)
/// уснуть без таймера нельзя — тогда простой опрашивается раз в
/// [`POLL_INTERVAL`].
fn collector_loop(weak: &Weak<Shared>, stop: &AtomicBool, interval: Duration) {
    crate::mem::quiet_thread();
    // Под нагрузкой слив не должен ждать своей очереди за писателями
    // (§4.2): в простое поток спит, приоритет ничего не стоит.
    let _ = prof_fast::sched::raise_current_thread();
    // Пустых сливов подряд.
    let mut empty = 0u32;
    // Начало прошлого слива: окно, за которое кольца заполнились.
    let mut last = Instant::now();
    // Начало последнего слива с данными: сон без таймера — только после
    // тишины не короче `interval`.
    let mut last_data = last;
    let mut pace = Pace::new();
    loop {
        let Some(shared) = weak.upgrade() else { return };
        let wakeup = shared.collector_wakeups.fetch_add(1, Ordering::AcqRel) + 1;
        let start = Instant::now();
        let (drained, fill) = shared.drain_load();
        let window = start.duration_since(last);
        last = start;
        if stop.load(Ordering::Acquire) {
            return;
        }
        if drained > 0 {
            // Идут данные — адаптивный сон (§4.2, [`Pace`]).
            empty = 0;
            last_data = start;
            let plan = pace.plan(fill, window, start.elapsed(), interval);
            drop(shared);
            pace.wait(plan, stop);
            if stop.load(Ordering::Acquire) {
                final_drain(weak);
                return;
            }
            continue;
        }
        empty = empty.saturating_add(1);
        // Тишина с последних данных. Сон без таймера — после неё: пустой
        // слив посреди потока (писатели на миг замерли) не усыпляет
        // коллектор, иначе под плотной нагрузкой он засыпал бы и будился
        // десятки тысяч раз в секунду (тяжёлый барьер на каждый сон), а
        // писатель, снявший «спит» и вытесненный до `unpark`, оставлял бы
        // кольца без слива на квант планировщика.
        let quiet = start.duration_since(last_data);
        let forever = if empty < EMPTY_DRAINS_BEFORE_SLEEP || quiet < interval {
            false
        } else {
            match shared.try_sleep() {
                Sleep::Slept | Sleep::StillAsleep => true,
                Sleep::Data => {
                    // Данные пришли между сливом и сном — слить сразу.
                    empty = 0;
                    continue;
                }
                Sleep::Unsupported => {
                    drop(shared);
                    std::thread::park_timeout(POLL_INTERVAL.max(interval));
                    if stop.load(Ordering::Acquire) {
                        final_drain(weak);
                        return;
                    }
                    continue;
                }
            }
        };
        if forever {
            // Наблюдаемо (`RecorderStats::collector_asleep`): это
            // пробуждение кончилось сном без таймера.
            shared.collector_slept.store(wakeup, Ordering::Release);
        }
        drop(shared);
        if forever {
            std::thread::park();
            // Разбудила первая запись после сна: окно темпа — с этого
            // момента (а не со сна), иначе крошечная доля за долгое окно
            // дала бы темп около нуля и полный интервал сна в начале
            // залпа.
            last = Instant::now();
        } else {
            // Контрольный слив — через интервал, но не позже, чем кольца
            // дойдут до цели при недавнем темпе: писатель, замерший на
            // миг посреди потока (пачками), не оставляет кольцо без слива
            // на целый интервал.
            let plan = pace.plan(0.0, window, start.elapsed(), interval);
            pace.wait(plan, stop);
        }
        if stop.load(Ordering::Acquire) {
            final_drain(weak);
            return;
        }
    }
}

/// Адаптивный интервал коллектора (§4.2): оценка темпа заполнения колец
/// и пересыпа таймера ОС.
#[derive(Debug)]
struct Pace {
    /// Темп заполнения самого быстрого кольца, долей кольца в секунду:
    /// пик с затуханием ([`RATE_HALF_LIFE`]) — пачки писателя не
    /// обманывают оценку крошечным окном.
    rate: f64,
    /// Насколько сон длится дольше заказанного (гранулярность таймера ОС:
    /// на Windows `thread::sleep` — около 0,5 мс): растёт сразу, спадает
    /// плавно.
    overshoot: Duration,
}

/// Полураспад пиковой оценки темпа колец.
const RATE_HALF_LIFE: Duration = Duration::from_millis(20);
/// Окно оценки темпа колец — не короче.
const MIN_RATE_WINDOW: Duration = Duration::from_micros(100);
/// Ожидание на месте между сливами — не дольше.
const MAX_SPIN: Duration = Duration::from_micros(50);

impl Pace {
    /// Пересып меряется одним коротким сном при старте потока (дальше
    /// оценка учится на каждом сне).
    fn new() -> Self {
        let probe = Duration::from_micros(100);
        let t = Instant::now();
        std::thread::sleep(probe);
        Self {
            rate: 0.0,
            overshoot: t.elapsed().saturating_sub(probe),
        }
    }

    /// Слив за окно `window` нашёл самое полное кольцо заполненным на
    /// `fill` (1 — потери) и занял `took`: сколько спать и (если сон не
    /// успевает) сколько подождать на месте. Кольцо дойдёт до
    /// [`TARGET_FILL`] за `TARGET_FILL / rate`; сон — это время минус сам
    /// слив и пересып, не дольше `interval`. Кольцо уже у цели (или были
    /// потери — темп выше измеренного) — без сна и ожидания.
    fn plan(
        &mut self,
        fill: f64,
        window: Duration,
        took: Duration,
        interval: Duration,
    ) -> (Duration, Duration) {
        // Окно не короче `MIN_RATE_WINDOW`: крошечная пачка сразу после
        // пробуждения не выдаёт себя за поток.
        let secs = window.max(MIN_RATE_WINDOW).as_secs_f64();
        let decay = 0.5f64.powf(secs / RATE_HALF_LIFE.as_secs_f64());
        self.rate = (fill / secs).max(self.rate * decay);
        if fill >= TARGET_FILL {
            return (Duration::ZERO, Duration::ZERO);
        }
        if self.rate <= 0.0 {
            return (interval, Duration::ZERO);
        }
        // До цели — не дольше часа (крошечный темп): сон всё равно не
        // дольше `interval`.
        let reach =
            Duration::from_secs_f64((TARGET_FILL / self.rate).min(3600.0)).saturating_sub(took);
        let nap = reach.saturating_sub(self.overshoot).min(interval);
        if nap >= MIN_SLEEP {
            (nap, Duration::ZERO)
        } else {
            (Duration::ZERO, (reach / 4).min(MAX_SPIN))
        }
    }

    /// Выполнить план [`Pace::plan`]: сон (с учётом пересыпа) или
    /// ожидание на месте. Ожидание прерывает `stop`.
    fn wait(&mut self, (nap, spin): (Duration, Duration), stop: &AtomicBool) {
        if nap >= MIN_SLEEP {
            let slept = Instant::now();
            nap_for(nap);
            let over = slept.elapsed().saturating_sub(nap);
            self.overshoot = over.max((self.overshoot * 7 + over) / 8);
        } else if !spin.is_zero() {
            // Сон не успеет (квант таймера длиннее запаса кольца):
            // подождать на месте, пока наберётся пачка, — слив крошечными
            // порциями дороже (постоянная цена слива, чтение строк,
            // которые писатель ещё пишет).
            let until = Instant::now() + spin;
            while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        }
    }
}

/// Сон коллектора между сливами: короткий — точным таймером
/// (`thread::sleep`; `unpark` его не прерывает, остановка ждёт не больше
/// [`FINE_SLEEP`]), длинный — `park_timeout` (прерывается `unpark`).
fn nap_for(d: Duration) {
    if d < FINE_SLEEP {
        std::thread::sleep(d);
    } else {
        std::thread::park_timeout(d);
    }
}

/// Последний слив перед остановкой коллектора.
fn final_drain(weak: &Weak<Shared>) {
    if let Some(shared) = weak.upgrade() {
        shared.drain_internal();
    }
}

/// Калибровка накладных расходов: медиана пары begin/end пустой зоны
/// на изолированном профайлере с теми же часами, нс. С фичей `fast` и
/// TSC — пара быстрого пути (если полоса потока свободна).
fn calibrate(clock: ClockSource, fast_path: bool) -> f64 {
    #[cfg(all(feature = "fast", not(loom)))]
    if fast_path && let Some(ns) = calibrate_fast(clock) {
        return ns;
    }
    let _ = fast_path;
    const ROUNDS: usize = 7;
    const PAIRS: u32 = 4096;
    const RING_BYTES: usize = 1 << 20;
    // Все пары всех раундов (begin и end — по два слова) помещаются в
    // кольцо без слива: слив ждал бы калибровку часов, а создание
    // профайлера её не ждёт.
    const _: () = assert!(ROUNDS * PAIRS as usize * 4 * 8 <= RING_BYTES);
    static SLOT: LocationSlot = LocationSlot::new();
    let scratch = Profiler::with_config(ProfilerConfig {
        clock,
        enabled: true,
        ring_bytes: RING_BYTES,
        ..ProfilerConfig::default()
    });
    let id = SLOT.get_or_intern(|| {
        Location::new("prof.calibrate", file!(), line!(), "prof_core::calibrate")
    });
    let mut samples = Vec::with_capacity(ROUNDS);
    for _ in 0..ROUNDS {
        let start = Instant::now();
        for _ in 0..PAIRS {
            drop(scratch.begin(id));
        }
        samples.push(start.elapsed().as_nanos() as f64 / f64::from(PAIRS));
    }
    unbind(scratch.id());
    samples.sort_by(f64::total_cmp);
    samples[ROUNDS / 2]
}

/// Калибровка быстрого пути: полоса потока временно привязывается к
/// отдельному кольцу. `None` — не TSC или полоса уже занята.
#[cfg(all(feature = "fast", not(loom)))]
fn calibrate_fast(clock: ClockSource) -> Option<f64> {
    const ROUNDS: usize = 7;
    const PAIRS: u32 = 4096;
    if Clock::new(clock).kind() != ClockKind::Tsc
        || !prof_fast::tsc::NATIVE
        || fast::state() != fast::State::Unbound
    {
        return None;
    }
    let ring = Arc::new(ThreadRing::new(1 << 17));
    let mut reader = RingReader::new(Arc::clone(&ring));
    fast::bind(ring.fast_producer()?, prof_fast::Clock::Tsc).ok()?;
    let mut samples = Vec::with_capacity(ROUNDS);
    for _ in 0..ROUNDS {
        let start = Instant::now();
        for _ in 0..PAIRS {
            if let fast::Begin::Open(depth) = fast::zone_begin(1, 0) {
                fast::zone_end(depth);
            }
        }
        samples.push(start.elapsed().as_nanos() as f64 / f64::from(PAIRS));
        let n = crate::raw::Words::len(&reader.view());
        reader.consume(n);
    }
    drop(fast::unbind());
    samples.sort_by(f64::total_cmp);
    Some(samples[ROUNDS / 2])
}

impl Shared {
    /// Заголовок потока с итоговой калибровкой часов. У TSC первый вызов
    /// досчитывает её (раньше окна — ждёт его остаток); звать **не** под
    /// замками потребителя — сливы берут заголовок до них.
    fn info(&self) -> &Arc<StreamInfo> {
        self.info.get_or_init(|| {
            let mut info = self.info_base.clone();
            info.ns_per_tick = self.hot.clock.ns_per_tick();
            Arc::new(info)
        })
    }

    /// Включить запись, если она запрошена и (не «по требованию» или есть
    /// синк); для установленного — и слово макросов (зеркало, под замком
    /// ворот). Под `install_lock`.
    fn update_armed(&self) {
        let on_demand = lock(&self.settings).on_demand;
        let on = self.requested.load(Ordering::Relaxed)
            && (!on_demand || self.sink_count.load(Ordering::Relaxed) > 0);
        self.hot
            .gate
            .set_enabled(&self.gate_lock, on, |w| self.mirror(w));
        self.note_mem_state();
        // Разбудить коллектор: новый синк ждёт преамбулу, настройки
        // записи — в поток. Хвосты после выключения будят его сами
        // (проверка слова после каждой записи). Одно пробуждение на
        // действие пользователя, не опрос.
        self.wake_collector();
    }

    /// Зеркало слова состояния в слово макросов (только у установленного;
    /// зовётся под замком ворот).
    fn mirror(&self, word: u8) {
        if self.installed.load(Ordering::Relaxed) {
            // Бит учёта памяти — только в зеркале (хук аллокатора читает
            // `ENABLED | MEMORY` одной загрузкой); слово ворот его не несёт.
            ARMED.store(word | crate::mem::mirror_bits(), Ordering::SeqCst);
        }
    }

    /// Учёт памяти пишется, если запись включена и он разрешён
    /// ([`crate::mem::set_enabled`]). Переход в «пишется» (или смена шага
    /// семплинга) — новое поколение: коллектор запишет отметку
    /// перезапуска `MemSampleMark` с моментом перехода.
    fn note_mem_state(&self) {
        let on = self.hot.gate.is_enabled() && crate::mem::is_enabled();
        let sample = crate::mem::sample_bytes();
        let mut e = lock(&self.mem_epoch);
        if on && (!e.on || e.sample != sample) {
            e.generation += 1;
            // Отметка сравнивается с событиями памяти других потоков.
            e.tick = self.hot.clock.now_ordered();
            // Адреса блоков прежнего поколения учёта — устаревшие
            // (освобождения в паузе не видны).
            crate::mem::new_generation();
        }
        e.on = on;
        e.sample = sample;
    }

    /// Разбудить фоновый коллектор (если он есть).
    fn wake_collector(&self) {
        if let Some(thread) = lock(&self.collector).as_ref() {
            thread.handle.thread().unpark();
        }
    }

    /// После записи в кольцо (любого вида): слово состояния целиком против
    /// `gate::ON` — одна `Relaxed`-загрузка с той же строки кэша, что и
    /// часы, и ветка. Не равно — холодный путь (запись выключена или
    /// потребитель спит). Лёгкий барьер — пара тяжёлому барьеру
    /// потребителя (см. [`crate::gate`]).
    #[inline(always)]
    fn after_write(&self) {
        prof_fast::barrier::light();
        if self.hot.gate.load() != gate::ON {
            self.after_write_cold();
        }
    }

    /// Холодный путь [`Shared::after_write`]: потребитель спит — снять
    /// «спит» (один победитель на период сна) и разбудить. Запись выключена
    /// и потребитель не спит — ничего: он сольёт сам.
    #[cold]
    #[inline(never)]
    fn after_write_cold(&self) {
        if self.hot.gate.load() & gate::SLEEPING == 0 || self.ignores_current_thread() {
            return;
        }
        if self.hot.gate.claim(&self.gate_lock, |w| self.mirror(w)) {
            self.notify_data();
        }
    }

    /// Кольцо потока закрыто (выход потока, отвязка): для потребителя это
    /// данные (`ThreadExit`, освобождение бюджета) — будить, как запись.
    fn after_close(&self) {
        prof_fast::barrier::light();
        if self.hot.gate.load() & gate::SLEEPING != 0
            && self.hot.gate.claim(&self.gate_lock, |w| self.mirror(w))
        {
            self.notify_data();
        }
    }

    /// Записи текущего потока не будят никого: фонового коллектора нет, а
    /// все обработчики синхронных потребителей этот поток игнорируют (поток
    /// UI, профилирующий свой кадр). Бит «спит» тогда остаётся — первая
    /// запись **другого** потока разбудит.
    fn ignores_current_thread(&self) -> bool {
        let ignore = self.waker_ignore.load(Ordering::Relaxed);
        ignore != 0 && ignore == current_thread_id() && lock(&self.collector).is_none()
    }

    /// Пересчитать поток, который игнорируют все обработчики.
    fn update_waker_ignore(&self, wakers: &[DataWaker]) {
        let ignore = match wakers.first() {
            Some(first) if wakers.iter().all(|w| w.ignore == first.ignore) => first.ignore,
            _ => 0,
        };
        self.waker_ignore.store(ignore, Ordering::Relaxed);
    }

    /// Данные появились после сна потребителя: разбудить фоновый коллектор,
    /// а без него — обработчики синхронных потребителей (кроме
    /// игнорирующих текущий поток). Обработчики зовутся вне блокировок.
    fn notify_data(&self) {
        // Обработчики и список — под замками профайлера: выделения здесь
        // не пишутся (хук аллокатора не должен вернуться в эти замки).
        let _quiet = crate::mem::quiet();
        if let Some(thread) = lock(&self.collector).as_ref() {
            thread.handle.thread().unpark();
            return;
        }
        let me = current_thread_id();
        let hooks: Vec<DataHook> = lock(&self.wakers)
            .iter()
            .filter(|w| w.ignore == 0 || w.ignore != me)
            .map(|w| Arc::clone(&w.hook))
            .collect();
        for hook in hooks {
            hook();
        }
    }

    /// Потребитель засыпает (см. [`crate::gate`]): «спит» → тяжёлый
    /// барьер → проверка колец. При переходе в сон синки получают
    /// `Sink::on_sleep`.
    fn try_sleep(&self) -> Sleep {
        let r =
            self.hot
                .gate
                .try_sleep(&self.gate_lock, || self.rings_pending(), |w| self.mirror(w));
        if r == Sleep::Slept {
            let mut sinks = lock(&self.sinks);
            for slot in &mut sinks.list {
                slot.sink.on_sleep();
            }
        }
        r
    }

    /// Есть ли что сливать: новые кольца, опубликованные и не прочитанные
    /// слова, закрытые и не дочитанные кольца. Головы читаются `Acquire`
    /// после тяжёлого барьера.
    fn rings_pending(&self) -> bool {
        if !lock(&self.new_rings).is_empty() {
            return true;
        }
        let c = lock(&self.consumer);
        c.rings
            .iter()
            .any(|r| !r.reader.is_drained() || r.reader.ring().is_closed())
    }

    /// Пересчитать включение после изменения числа синков.
    fn rearm(&self) {
        let _gate = install_lock();
        self.update_armed();
    }

    /// Убрать синк `id` из списка.
    fn take_sink(&self, id: SinkId) -> Option<SinkSlot> {
        let slot = {
            let mut sinks = lock(&self.sinks);
            let at = sinks.list.iter().position(|s| s.id == id)?;
            let slot = sinks.list.remove(at);
            self.sink_count.store(sinks.list.len(), Ordering::Relaxed);
            slot
        };
        self.rearm();
        Some(slot)
    }

    /// Новое кольцо текущего потока из бюджета; коллектор подхватит его
    /// при следующем сливе.
    fn register_ring(&self) -> Arc<RingEntry> {
        // Выделения привязки — не выделения программы; под замком
        // `new_rings` хук аллокатора не должен сюда вернуться.
        let _quiet = crate::mem::quiet();
        let thread_id = current_thread_id();
        // Учёт памяти уже пишется — поток получает кольцо под него сразу
        // (иначе оно вырастет при первом событии памяти).
        let want = if self.installed.load(Ordering::Relaxed) && crate::mem::is_recording() {
            self.ring_words.max(self.mem_ring_words)
        } else {
            self.ring_words
        };
        let ring = Arc::new(ThreadRing::with_budget(
            &self.budget,
            want,
            self.min_ring_words,
        ));
        if ring.capacity() < self.ring_words {
            self.reduced_rings.fetch_add(1, Ordering::Relaxed);
        }
        // Новое кольцо потока — его размер для учёта памяти не проверен.
        let _ = MEM_RING.try_with(|c| c.set(0));
        let entry = Arc::new(RingEntry {
            ring,
            thread_id,
            os_tid: thread_id::get() as u64,
            name: Mutex::new(thread_label(thread_id)),
            next: OnceLock::new(),
        });
        lock(&self.new_rings).push(Arc::clone(&entry));
        self.threads.fetch_add(1, Ordering::Relaxed);
        entry
    }

    /// Кольцо-продолжение для `old` (рост для учёта памяти): тот же поток,
    /// имя и id, больше ёмкость. `None` — бюджет не даёт кольца больше
    /// `current` слов.
    fn successor_ring(&self, old: &RingEntry, current: usize) -> Option<Arc<RingEntry>> {
        let ring = ThreadRing::grown(&self.budget, self.mem_ring_words, current)?;
        self.grown_rings.fetch_add(1, Ordering::Relaxed);
        Some(Arc::new(RingEntry {
            ring: Arc::new(ring),
            thread_id: old.thread_id,
            os_tid: old.os_tid,
            name: Mutex::new(Arc::clone(&lock(&old.name))),
            next: OnceLock::new(),
        }))
    }

    /// Заголовок для слива. Итоговый — если он уже есть или нужен:
    /// калибровка часов не заставит ждать, есть синки (слив уйдёт к ним с
    /// заголовком) или настройки записи переводят нс в тики (фильтр
    /// коротких зон, авто-приглушение). Иначе — временный
    /// ([`Shared::provisional`]): слив без синков выбрасывается, а
    /// фоновый коллектор, дождавшись калибровки, отстал бы от колец на
    /// окно калибровки (потери в первые 50 мс записи).
    fn drain_header(&self) -> Arc<StreamInfo> {
        if let Some(info) = self.info.get() {
            return Arc::clone(info);
        }
        let needed = self.hot.clock.is_calibrated() || !lock(&self.sinks).list.is_empty() || {
            let s = lock(&self.settings);
            s.min_zone_ns != 0 || s.auto_mute.is_some()
        };
        if needed {
            Arc::clone(self.info())
        } else {
            Arc::clone(&self.provisional)
        }
    }

    /// Слив во внутренний снимок.
    fn drain_internal(&self) -> bool {
        // Заголовок — до замка: ожидание калибровки не держит потребителя.
        let _ = self.drain_header();
        let mut consumer = lock(&self.consumer);
        let mut out = std::mem::take(&mut consumer.snapshot);
        self.drain(&mut consumer, &mut out);
        let busy = !out.is_empty() || out.dropped_events > 0;
        consumer.snapshot = out;
        busy
    }

    /// Слив во внутренний снимок: байт блоков потоков (не системных) и
    /// наибольшая доля кольца, заполненная к началу слива (1 — потери).
    fn drain_load(&self) -> (usize, f64) {
        let _ = self.drain_header();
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
        (bytes, consumer.max_fill)
    }

    /// Настроить перекодировщик потока по настройкам записи.
    fn configure(&self, settings: &Settings, t: &mut Transcoder) {
        t.set_min_zone_ticks(if settings.min_zone_ns == 0 {
            0
        } else {
            self.info().ns_to_ticks(settings.min_zone_ns).max(1)
        });
        t.set_census(settings.auto_mute.is_some());
    }

    /// Запись `RecordingConfig` по настройкам.
    fn config_record(&self, settings: &Settings) -> ControlRecord {
        ControlRecord::RecordingConfig {
            tick: self.hot.clock.now(),
            min_zone_ns: settings.min_zone_ns,
            on_demand: settings.on_demand,
            auto_mute: settings.auto_mute,
        }
    }

    /// Авто-приглушение: окно переписи закрыто — решить по нему.
    fn evaluate_mute(&self, c: &mut Consumer) {
        let Some(config) = c.settings.auto_mute else {
            c.census.clear();
            c.census_since = None;
            return;
        };
        let now = Instant::now();
        let since = *c.census_since.get_or_insert(now);
        let elapsed = now.duration_since(since);
        if elapsed < config.window {
            return;
        }
        let secs = elapsed.as_secs_f64();
        let max_mean = config
            .max_mean_ns
            .unwrap_or(if self.info().zone_pair_ns > 0.0 {
                5.0 * self.info().zone_pair_ns
            } else {
                100.0
            });
        let mut census: Vec<_> = c.census.drain().collect();
        census.sort_unstable_by_key(|(id, _)| *id);
        for (id, (count, ticks)) in census {
            let rate = count as f64 / secs;
            let mean_ns = self.info().span_to_ns(ticks) as f64 / count.max(1) as f64;
            if rate <= config.max_rate as f64 || mean_ns >= max_mean {
                continue;
            }
            let state = if config.off {
                CallsiteState::Off
            } else {
                match CallsiteState::sampled_to(rate, config.target_rate as f64) {
                    CallsiteState::On => continue,
                    s => s,
                }
            };
            control::auto_mute(MutedCallsite {
                callsite: LocationId::from_raw(id),
                state,
                rate,
                mean_ns,
            });
        }
        c.census_since = Some(now);
    }

    /// Принять кольца, заведённые потоками с прошлого приёма: число
    /// принятых.
    fn adopt_new_rings(&self, c: &mut Consumer) -> usize {
        let mut new = lock(&self.new_rings);
        let n = new.len();
        for entry in new.drain(..) {
            let mut transcoder = Transcoder::new(entry.thread_id);
            self.configure(&c.settings, &mut transcoder);
            c.rings.push(RingState {
                reader: RingReader::new(Arc::clone(&entry.ring)),
                transcoder,
                entry,
                dropped_seen: 0,
                filtered_seen: 0,
                announced: None,
                done: false,
                out: RingOut::default(),
                pending: 0,
            });
            c.threads_dirty = true;
        }
        n
    }

    fn drain(&self, c: &mut Consumer, out: &mut Snapshot) {
        // Выделения слива (блоки, синки) — память профайлера, не
        // программы: их запись порождала бы новые события на каждом сливе.
        let _quiet = crate::mem::quiet();
        c.max_fill = 0.0;
        // Заголовок слива (до конца калибровки часов без синков —
        // временный, см. `drain_header`).
        let header = self.drain_header();
        // Преамбула для новых синков — из определений, объявленных **до**
        // этого слива: новые придут в самом сливе, в порядке появления.
        let prelude = lock(&self.sinks)
            .list
            .iter()
            .any(|s| s.fresh)
            .then(|| self.prelude(c));
        // Настройки записи изменились — применить ко всем потокам.
        let generation = self.settings_gen.load(Ordering::Acquire);
        let mut config_changed = false;
        if generation != c.settings_seen {
            let settings = *lock(&self.settings);
            config_changed = settings != c.settings;
            c.settings = settings;
            c.settings_seen = generation;
            for r in &mut c.rings {
                self.configure(&settings, &mut r.transcoder);
            }
        }
        // Новые кольца.
        self.adopt_new_rings(c);
        // Переименования.
        for r in &c.rings {
            let name = lock(&r.entry.name);
            if !r.announced.as_ref().is_some_and(|a| Arc::ptr_eq(a, &name)) {
                c.threads_dirty = true;
            }
        }
        if c.threads_dirty {
            c.threads = thread_defs(c);
        }
        // Авто-приглушение по переписи прошлых сливов: изменения попадут
        // в этот же слив через журнал.
        self.evaluate_mute(c);
        let (locations, origins) = location::locations_with_origins();
        let plots = location::plot_defs();
        out.reset_tables(
            &header,
            Arc::clone(&locations),
            Arc::clone(&plots),
            Arc::clone(&c.threads),
        );
        out.location_origins = origins;
        out.location_origins_key = Some(Arc::downgrade(&out.locations));

        // Системный блок: новые определения, настройки записи, состояния
        // колсайтов (калибровка часов — после колец).
        let mut sys = SysBlock::default();
        for (index, loc) in locations.iter().enumerate().skip(c.callsites_sent) {
            sys.writer(c, out).def_callsite(location_id(index), loc);
        }
        c.callsites_sent = c.callsites_sent.max(locations.len());
        for (id, def) in plots.iter().skip(c.plots_sent) {
            sys.writer(c, out).def_plot(*id, def);
        }
        c.plots_sent = c.plots_sent.max(plots.len());
        // Определения расширений (стеки, модули `prof-alloc`).
        define_new(c, out, &mut sys);
        // Учёт памяти перезапущен (после паузы или смены семплинга) —
        // отметка, если записи памяти уже были (иначе перезапускать нечего)
        // или включён семплинг (история узнаёт шаг).
        let epoch = *lock(&self.mem_epoch);
        if epoch.generation != c.mem_epoch_seen {
            c.mem_epoch_seen = epoch.generation;
            if c.mem_seen || epoch.sample != 0 {
                sys.writer(c, out).mem_sample_mark(epoch.tick, epoch.sample);
            }
        }
        announce_threads(c, out, &mut sys);
        {
            let infos = lock(&self.app_info);
            for text in infos.iter().skip(c.app_info_sent) {
                sys.writer(c, out).app_info(text);
            }
            c.app_info_sent = infos.len();
        }
        if config_changed {
            let (kind, payload) = self.config_record(&c.settings).encode();
            sys.writer(c, out).raw(kind, &payload);
        }
        if control::log_end() != c.control_sent {
            let mut changes = Vec::new();
            let tick = self.hot.clock.now();
            match control::changes_since(c.control_sent, &mut changes) {
                Ok(end) => {
                    c.control_sent = end;
                    for ch in changes {
                        let (kind, payload) =
                            state_record(tick, ch.callsite, ch.state, ch.reason, ch.stats).encode();
                        sys.writer(c, out).raw(kind, &payload);
                    }
                }
                Err(end) => {
                    // Журнал ушёл вперёд — снимок текущего состояния.
                    c.control_sent = end;
                    for (id, state) in control::callsite_states() {
                        let (kind, payload) =
                            state_record(tick, id, state, StateReason::Snapshot, None).encode();
                        sys.writer(c, out).raw(kind, &payload);
                    }
                }
            }
        }
        sys.finish(c, out);

        // Кольца потоков.
        let (mut finished, mut filtered) = drain_rings(c, 0, out);
        // Кольца, заведённые потоками уже во время слива (после приёма
        // новых колец выше), — дочитать в этот же слив, пока новые не
        // кончатся. Иначе слив «целый» только для известных потоков:
        // событие уже прочитанного кольца может следовать за событием
        // нового (выделение в новом потоке → освобождение в старом), и
        // вьюер, получивший слив с флагом «конец слива», счёл бы
        // освобождение «без выделения» (флак `prof-shm/tests/memory.rs`,
        // аудит 5b). Кольцо заводится до первой публикации в нём, и
        // заведение видно здесь под тем же замком — всё, что опубликовано
        // до чтения прочитанных колец, дочитывается.
        let mut adopted = false;
        loop {
            let first = c.rings.len();
            if self.adopt_new_rings(c) == 0 {
                break;
            }
            adopted = true;
            let (f, n) = drain_rings(c, first, out);
            finished |= f;
            filtered += n;
        }
        // Второй проход определений: стеки, заведённые уже после первого
        // (между сбором определений и чтением колец), чьи события только
        // что слиты, — в этом же сливе, системным блоком после колец
        // (читатель разрешает стеки лениво, PROTOCOL §3.5 п. 3). Иначе
        // стек последнего события перед `shutdown` остался бы в файле без
        // `DefCallstack`: следующего слива нет. Новых — ни блока. Потоки,
        // чьи кольца дочитаны выше, объявляются здесь же.
        let mut late = SysBlock::default();
        define_new(c, out, &mut late);
        if adopted {
            c.threads = thread_defs(c);
            out.threads = Arc::clone(&c.threads);
            announce_threads(c, out, &mut late);
        }
        late.finish(c, out);
        self.filtered_total.fetch_add(filtered, Ordering::Relaxed);
        self.dropped_total
            .fetch_add(out.dropped_events, Ordering::Relaxed);
        if out.dropped_events > 0 {
            // Кольца переполнялись — сливать без сна.
            c.max_fill = 1.0;
        }
        if c.parallel > 0 {
            self.parallel_drains
                .fetch_add(std::mem::take(&mut c.parallel), Ordering::Relaxed);
        }
        if finished {
            let before = c.rings.len();
            c.rings.retain(|r| !r.done);
            let removed = before - c.rings.len();
            self.threads.fetch_sub(removed, Ordering::Relaxed);
            c.threads = thread_defs(c);
            out.threads = Arc::clone(&c.threads);
        }
        // Калибровка часов (TSC ↔ ОС) — только вместе с данными: она
        // нужна, чтобы переводить тики событий, а в простое событий нет.
        // Пустой слив остаётся пустым — синки и их потребители (поток
        // приёма, UI) не просыпаются раз в `CALIB_PERIOD`.
        let payload = !out.is_empty() || out.dropped_events > 0;
        if payload
            && self.hot.clock.kind() == ClockKind::Tsc
            && c.last_calib.is_none_or(|t| t.elapsed() >= CALIB_PERIOD)
        {
            c.last_calib = Some(Instant::now());
            let tick = self.hot.clock.now();
            let os = crate::clock::os_ns();
            let mut sys = SysBlock::default();
            sys.writer(c, out).clock_calib(tick, os);
            sys.finish(c, out);
        }

        // Синки: новым — преамбула со всеми определениями. Пустой слив
        // (ни блоков, ни потерь) синкам не отдаётся — только
        // `Sink::on_idle` (сброс по времени у файла).
        let mut sinks = lock(&self.sinks);
        if !sinks.list.is_empty() && Arc::ptr_eq(&out.info, &self.provisional) {
            // Синк добавлен во время слива: он получает итоговый заголовок
            // (редкая гонка — ожидание калибровки под замками).
            out.info = Arc::clone(self.info());
        }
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
            if payload {
                slot.sink.on_snapshot(out);
            } else {
                slot.sink.on_idle();
            }
        }
    }

    /// Преамбула позднего синка: все уже объявленные определения
    /// системными блоками, настройки записи и текущие состояния
    /// колсайтов.
    fn prelude(&self, c: &Consumer) -> Snapshot {
        let (locations, origins) = location::locations_with_origins();
        let plots = location::plot_defs();
        let mut out = Snapshot::new();
        out.reset_tables(
            self.info(),
            Arc::clone(&locations),
            Arc::clone(&plots),
            Arc::clone(&c.threads),
        );
        out.location_origins = origins;
        out.location_origins_key = Some(Arc::downgrade(&out.locations));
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
        if !c.settings.is_default() {
            roll(&mut w, &mut out, &mut open);
            let (kind, payload) = self.config_record(&c.settings).encode();
            w.raw(kind, &payload);
        }
        for source in crate::mem::def_sources() {
            source.definitions(0, &mut |d| {
                roll(&mut w, &mut out, &mut open);
                write_definition(&mut w, d);
            });
        }
        // Семплинг учёта памяти: поздний синк узнаёт шаг (выделений до его
        // подключения у него нет — «перезапуск» ничего не делает неясным).
        let epoch = *lock(&self.mem_epoch);
        if epoch.on && epoch.sample != 0 {
            roll(&mut w, &mut out, &mut open);
            w.mem_sample_mark(epoch.tick, epoch.sample);
        }
        let tick = self.hot.clock.now();
        for (id, state) in control::callsite_states() {
            if id.index().is_some_and(|i| i < c.callsites_sent) {
                roll(&mut w, &mut out, &mut open);
                let (kind, payload) =
                    state_record(tick, id, state, StateReason::Snapshot, None).encode();
                w.raw(kind, &payload);
            }
        }
        if open {
            let (bytes, meta) = w.finish_with_meta();
            crate::raw::BlockSink::block(&mut out, 0, bytes, meta);
        }
        out
    }
}

/// Запись смены состояния колсайта.
fn state_record(
    tick: u64,
    callsite: LocationId,
    state: CallsiteState,
    reason: StateReason,
    stats: Option<(f64, f64)>,
) -> ControlRecord {
    ControlRecord::CallsiteState {
        tick,
        callsite,
        state,
        reason,
        rate: stats.map(|s| s.0),
        mean_ns: stats.map(|s| s.1),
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

/// Путь модуля в системном блоке — не длиннее стольких байт: запас блока
/// под запись — 4 КиБ (`SysBlock::writer`, преамбула), запись `DefModule`
/// с таким путём в него укладывается, блок остаётся ≤ `MAX_BLOCK_BYTES`
/// (а значит, проходит транспорт одним сообщением). Пути Windows длиннее
/// бывают только теоретически (до 32 767 символов).
const MAX_MODULE_PATH: usize = 4000;

/// Путь не длиннее [`MAX_MODULE_PATH`] байт (по границе символа, с «…»).
fn clip_path(path: &str) -> std::borrow::Cow<'_, str> {
    if path.len() <= MAX_MODULE_PATH {
        return std::borrow::Cow::Borrowed(path);
    }
    let mut end = MAX_MODULE_PATH - '…'.len_utf8();
    while !path.is_char_boundary(end) {
        end -= 1;
    }
    std::borrow::Cow::Owned(format!("{}…", &path[..end]))
}

/// Слить кольца `c.rings[from..]`: `(поток завершён и слит, зон выброшено
/// фильтром)`.
///
/// Кольца независимы (свой читатель, свой перекодировщик, свой `seq`):
/// при нагрузке их делят рабочие потоки слива (`c.pool`, §4.2
/// «Параллельный слив»), каждое пишет блоки в свой выход, а здесь выходы
/// собираются в `out` в порядке колец — слив тот же, что у
/// последовательного.
fn drain_rings(c: &mut Consumer, from: usize, out: &mut Snapshot) -> (bool, u64) {
    let mut total = 0usize;
    let mut busy = 0usize;
    for r in &mut c.rings[from..] {
        let pending = crate::raw::Words::len(&r.reader.view());
        r.pending = pending;
        if pending == 0 {
            continue;
        }
        total += pending;
        busy += 1;
        let fill = pending as f64 / r.reader.ring().capacity() as f64;
        c.max_fill = c.max_fill.max(fill);
        // Буферы блоков — из запаса снимка, по числу блоков прошлого
        // слива кольца (и один сверху); лишние вернутся ниже.
        while r.out.spare.len() <= r.out.last_blocks {
            let Some(buf) = out.take_spare() else { break };
            r.out.spare.push(buf);
        }
    }
    let helpers = c
        .pool
        .as_ref()
        .map_or(0, PoolHandle::helpers)
        .min(busy.saturating_sub(1))
        .min(total / PARALLEL_WORDS);
    match &c.pool {
        Some(pool) if helpers > 0 => {
            let mut batch: Vec<RingState> = c.rings.drain(from..).collect();
            pool.run_all(&mut batch, |r| r.pending, helpers);
            c.rings.append(&mut batch);
            c.parallel += 1;
        }
        _ => {
            for r in &mut c.rings[from..] {
                drain_ring(r);
            }
        }
    }
    let mut finished = false;
    let census = c.settings.auto_mute.is_some();
    let mut filtered = 0;
    for r in &mut c.rings[from..] {
        finished |= r.done;
        out.dropped_events += std::mem::take(&mut r.out.dropped);
        r.out.last_blocks = r.out.blocks.len();
        out.blocks.append(&mut r.out.blocks);
        for buf in r.out.spare.drain(..) {
            out.put_spare(buf);
        }
        c.mem_seen |= r.transcoder.memory_records() > 0;
        filtered += r.transcoder.filtered_zones() - r.filtered_seen;
        r.filtered_seen = r.transcoder.filtered_zones();
        if census {
            let acc = &mut c.census;
            r.transcoder.take_census(|id, n, ticks| {
                let e = acc.entry(id.raw()).or_insert((0, 0));
                e.0 += n;
                e.1 = e.1.saturating_add(ticks);
            });
        }
    }
    (finished, filtered)
}

/// Таблица потоков потребителя по его кольцам.
fn thread_defs(c: &Consumer) -> Arc<[ThreadDef]> {
    c.rings
        .iter()
        .map(|r| ThreadDef {
            stream_id: r.entry.thread_id,
            os_tid: r.entry.os_tid,
            name: Arc::clone(&lock(&r.entry.name)),
        })
        .collect()
}

/// Объявить новые потоки (`DefThread`) и переименования
/// (`ThreadRename`) в системный блок `sys`, если таблица потоков менялась.
fn announce_threads(c: &mut Consumer, out: &mut Snapshot, sys: &mut SysBlock) {
    if !c.threads_dirty {
        return;
    }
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

/// Новые определения расширений всех источников (с позиции потребителя)
/// — в системный блок `sys`.
fn define_new(c: &mut Consumer, out: &mut Snapshot, sys: &mut SysBlock) {
    let sources = crate::mem::def_sources();
    if c.def_cursors.len() < sources.len() {
        c.def_cursors.resize(sources.len(), 0);
    }
    for (i, source) in sources.iter().enumerate() {
        let from = c.def_cursors[i];
        let to = source.definitions(from, &mut |d| write_definition(sys.writer(c, out), d));
        c.def_cursors[i] = to;
    }
}

/// Определение расширения — в системный блок. Стек — не длиннее
/// [`crate::mem::MAX_CALLSTACK_FRAMES`] кадров (ближние к событию): запись
/// укладывается в запас системного блока (4 КиБ), каким бы ни был
/// источник. Определение с id 0 (зарезервирован: «нет стека / модуля») не
/// пишется.
fn write_definition(w: &mut BlockWriter, d: crate::mem::Definition<'_>) {
    match d {
        crate::mem::Definition::Module { id: 0, .. }
        | crate::mem::Definition::Callstack { id: 0, .. } => {}
        crate::mem::Definition::Module {
            id,
            base,
            size,
            path,
            identity,
        } => w.def_module_with(id, base, size, &clip_path(path), identity),
        crate::mem::Definition::Callstack { id, frames } => w.def_callstack(
            id,
            &frames[..frames.len().min(crate::mem::MAX_CALLSTACK_FRAMES)],
        ),
    }
}

fn location_id(index: usize) -> LocationId {
    LocationId::from_raw(u32::try_from(index + 1).unwrap_or(u32::MAX))
}

/// Слить одно кольцо в его выход (`r.out`); поток завершён и слит
/// целиком — `r.done`. Зовётся потоком слива или рабочим пула.
fn drain_ring(r: &mut RingState) {
    let RingState {
        entry,
        reader,
        transcoder,
        dropped_seen,
        done,
        out,
        ..
    } = r;
    loop {
        // `closed` читаем до данных: всё записанное до закрытия уже видно.
        let closed = reader.ring().is_closed();
        let dropped = reader.ring().dropped();
        let dropped_now = dropped.saturating_sub(*dropped_seen);
        *dropped_seen = dropped;
        transcoder.add_dropped(dropped_now);
        out.dropped += dropped_now;
        // Опубликованное к началу слива — порциями: место возвращается
        // писателю после каждой (`consume`), а не после всего окна —
        // большое кольцо не стоит занятым, пока перекодируется целиком.
        let mut left = crate::raw::Words::len(&reader.view());
        while left > 0 {
            let view = reader.view();
            let n = left.min(DRAIN_CHUNK_WORDS);
            let used = transcoder.transcode(&view, 0, n, out);
            if used == 0 {
                break;
            }
            reader.consume(used);
            left -= used;
        }
        if closed {
            // Закрытое кольцо дочитываем целиком (оборванного хвоста не
            // бывает: голова публикуется только после целой записи).
            let rest = crate::raw::Words::len(&reader.view());
            reader.consume(rest);
        }
        if closed && reader.is_drained() {
            // Кольцо сменилось (рост под учёт памяти): продолжение
            // поставлено до закрытия, значит видно. Поток тот же — тот же
            // перекодировщик, без `ThreadExit`; прежнее кольцо уходит
            // (память — в бюджет), новое читается с начала.
            if let Some(next) = entry.next.get().cloned() {
                *reader = RingReader::new(Arc::clone(&next.ring));
                *entry = next;
                *dropped_seen = 0;
                continue;
            }
            transcoder.thread_exit(out);
            transcoder.flush(out);
            *done = true;
            return;
        }
        transcoder.flush(out);
        return;
    }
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

/// Линейный токен зоны ([`Profiler::begin_detached`]): владеет профайлером,
/// не переносится между потоками и закрывает свою зону при drop.
///
/// ```compile_fail
/// use prof_core::ZoneToken;
/// fn require_send<T: Send>() {}
/// require_send::<ZoneToken>();
/// ```
#[derive(Debug)]
pub struct ZoneToken {
    profiler: Profiler,
    depth: u16,
    _unsend: PhantomData<*const ()>,
}

impl ZoneToken {
    /// Глубина зоны.
    #[inline]
    #[must_use]
    pub const fn depth(&self) -> u16 {
        self.depth
    }

    /// Закрыть зону собственного профайлера. Токен потребляется ровно раз.
    pub fn finish(self) {
        drop(self);
    }
}

impl Drop for ZoneToken {
    fn drop(&mut self) {
        self.profiler.end(self.depth);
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
    /// Профайлер безопасного пути (`None` — выключенный или быстрый гард).
    profiler: Option<&'a Profiler>,
    depth: u16,
    /// Зона открыта быстрым путём `prof-fast` установленного профайлера.
    fast: bool,
    _unsend: PhantomData<*const ()>,
}

impl<'a> Guard<'a> {
    /// Гард, который ничего не пишет.
    #[inline(always)]
    pub const fn disabled() -> Guard<'static> {
        Guard {
            profiler: None,
            depth: 0,
            fast: false,
            _unsend: PhantomData,
        }
    }

    /// Гард безопасного пути.
    #[inline(always)]
    const fn safe(profiler: &'a Profiler, depth: u16) -> Self {
        Guard {
            profiler: Some(profiler),
            depth,
            fast: false,
            _unsend: PhantomData,
        }
    }

    /// Гард быстрого пути (профайлер — установленный).
    #[cfg(all(feature = "fast", not(loom)))]
    #[inline(always)]
    const fn fast(depth: u16) -> Guard<'static> {
        Guard {
            profiler: None,
            depth,
            fast: true,
            _unsend: PhantomData,
        }
    }

    /// Без фичи `fast` быстрых гардов не бывает.
    #[cfg(not(all(feature = "fast", not(loom))))]
    #[inline(always)]
    const fn fast(_depth: u16) -> Guard<'static> {
        Guard::disabled()
    }

    /// `true`, если гард закроет записанную зону.
    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.profiler.is_some() || self.fast
    }

    /// Профайлер зоны гарда.
    fn owner(&self) -> Option<&Profiler> {
        if self.fast {
            installed()
        } else {
            self.profiler
        }
    }

    /// Дописать текст к зоне гарда (`ZoneText`). Действует, только пока
    /// зона гарда — самая внутренняя открытая.
    pub fn text(&self, text: impl Display) {
        if let Some(p) = self.owner() {
            p.zone_text_at(Some(self.depth), &text);
        }
    }

    /// Число к зоне гарда (`ZoneValue`).
    pub fn value(&self, value: impl Into<ZoneValue>) {
        if let Some(p) = self.owner() {
            p.zone_value_at(Some(self.depth), value.into());
        }
    }

    /// Цвет `0xRRGGBB` зоны гарда (`ZoneColor`).
    pub fn color(&self, rgb: u32) {
        if let Some(p) = self.owner() {
            p.zone_color_at(Some(self.depth), rgb);
        }
    }

    fn token(&self) -> Option<ZoneToken> {
        self.owner().map(|profiler| ZoneToken {
            profiler: profiler.clone(),
            depth: self.depth,
            _unsend: PhantomData,
        })
    }
}

impl fmt::Debug for Guard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Guard")
            .field("active", &self.is_active())
            .field("fast", &self.fast)
            .field("depth", &self.depth)
            .finish()
    }
}

impl Drop for Guard<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        #[cfg(all(feature = "fast", not(loom)))]
        if self.fast {
            // Спящий коллектор будит сама полоса (`prof_fast::armed`).
            fast::zone_end(self.depth);
            return;
        }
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
/// Удаётся один раз на процесс. Возвращает дескриптор установленного. С
/// фичей `fast` установленный профайлер пишет быстрым путём `prof-fast`
/// (если не выключено [`ProfilerConfig::fast_path`]).
///
/// # Errors
///
/// Если профайлер уже установлен, возвращает отвергнутый.
pub fn install(profiler: Profiler) -> Result<Profiler, Profiler> {
    let _gate = install_lock();
    let handle = profiler.clone();
    match GLOBAL.set(profiler) {
        Ok(()) => {
            let shared = &handle.shared;
            remember_thread_name();
            #[cfg(all(feature = "fast", not(loom)))]
            if shared.fast_allowed {
                // Обработчик ставится до включения быстрого пути: первая же
                // запись полосы может увидеть «спит».
                let _ = prof_fast::armed::set_wake(fast_wake);
                shared.hot.fast.store(true, Ordering::Release);
                FAST_ROUTE.store(true, Ordering::Release);
            }
            shared.installed.store(true, Ordering::Release);
            shared.update_armed();
            Ok(handle)
        }
        Err(rejected) => Err(rejected),
    }
}

/// Имя `std` потока установки (обычно `main`: у главного потока нет имени
/// ОС) — меткой потока: кольцо, заведённое в пути хука аллокатора (где
/// `std::thread::current` запрещён), получит его, а не «thread N».
fn remember_thread_name() {
    let _quiet = crate::mem::quiet();
    let _ = LABEL.try_with(|label| {
        if let Ok(mut label) = label.try_borrow_mut()
            && label.is_none()
        {
            *label = std::thread::current().name().map(Arc::from);
        }
    });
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
    ARMED.load(Ordering::Relaxed) & gate::ENABLED != 0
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
            if let Some(entry) = &local.fast_entry {
                *lock(&entry.name) = Arc::clone(&name);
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
    static LOCAL: RefCell<Local> = const {
        RefCell::new(Local {
            bindings: Vec::new(),
            fast_entry: None,
        })
    };
    static THREAD_ID: Cell<u32> = const { Cell::new(0) };
    /// Id профайлера, чьё кольцо этого потока уже проверено на размер для
    /// учёта памяти (`Profiler::grow_mem_ring`); 0 — не проверено.
    static MEM_RING: Cell<u64> = const { Cell::new(0) };
    static LABEL: RefCell<Option<Arc<str>>> = const { RefCell::new(None) };
}

struct Local {
    /// Привязки к профайлерам; активная — первая.
    bindings: Vec<Binding>,
    /// Кольцо полосы `prof-fast` установленного профайлера (для имени
    /// потока; саму полосу держит `prof-fast`).
    fast_entry: Option<Arc<RingEntry>>,
}

impl Local {
    #[cold]
    #[inline(never)]
    fn bind_slow(&mut self, profiler: &Profiler) -> Option<&mut Binding> {
        let _quiet = crate::mem::quiet();
        if crate::mem::refuse_binding() {
            return None;
        }
        let id = profiler.id();
        if let Some(index) = self.bindings.iter().position(|b| b.id == id) {
            self.bindings.swap(0, index);
            return self.bindings.first_mut();
        }
        // Мёртвые профайлеры больше не нужны: их кольца закроются.
        self.bindings.retain(|b| b.exit.shared.strong_count() > 0);
        let shared = &profiler.shared;
        let entry = shared.register_ring();
        let writer = RingWriter::new(Arc::clone(&entry.ring));
        self.bindings.insert(
            0,
            Binding {
                id,
                entry,
                writer,
                exit: ExitWake {
                    shared: Arc::downgrade(shared),
                    armed: true,
                },
                depth: 0,
                pending_drop: 0,
                drop_from: 0,
                rng: seed_rng(id),
            },
        );
        self.bindings.first_mut()
    }
}

/// Засев генератора выборки привязки (не ноль).
fn seed_rng(profiler: u64) -> u32 {
    let mut z = profiler
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(u64::from(current_thread_id()));
    z = (z ^ (z >> 31)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (z >> 32) as u32 | 1
}

/// Отвязать текущий поток от профайлера `id` (его кольцо закроется).
fn unbind(id: u64) {
    let _ = LOCAL.try_with(|local| {
        if let Ok(mut local) = local.try_borrow_mut() {
            local.bindings.retain(|b| b.id != id);
        }
    });
}

/// Имя потока для его кольца: метка ([`set_thread_name`]), иначе имя
/// потока — в пути хука аллокатора только от ОС (`std::thread::current`
/// там запрещён: после `rt::thread_cleanup` он паникует, а на повторном
/// входе в `init_current` — прерывает процесс; `crate::mem`).
fn thread_label(thread_id: u32) -> Arc<str> {
    if let Ok(Ok(Some(label))) = LABEL.try_with(|l| l.try_borrow().map(|l| l.clone())) {
        return label;
    }
    crate::mem::with_thread_name(|name| match name {
        Some(name) => Arc::from(name),
        None => Arc::from(format!("thread {thread_id}")),
    })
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

/// Выполнить `body` на полосе `prof-fast` текущего потока (привязав её
/// при первом обращении). `None` — полоса занята (повторный вход из
/// `Display`), поток завершается или `body` вернул `None`.
#[cfg(all(feature = "fast", not(loom)))]
fn with_fast_lane<R>(
    profiler: &Profiler,
    body: impl FnOnce(&mut prof_fast::LaneRef<'_>) -> Option<R>,
) -> Option<R> {
    let mut body = Some(body);
    let mut run = |lane: &mut prof_fast::LaneRef<'_>| body.take().and_then(|f| f(lane));
    match fast::with(&mut run) {
        Ok(r) => r,
        Err(fast::State::Unbound) if profiler.bind_fast() => fast::with(run).ok().flatten(),
        Err(_) => None,
    }
}

/// Сырых слов записи `GAP`.
const GAP_WORDS: usize = 4;

/// Полоса записи потока: безопасная привязка ([`Binding`]) или полоса
/// `prof-fast` (`LaneRef`). Общие записи (текст, расширения, числа)
/// пишутся через этот трейт.
trait LaneOps {
    /// Глубина следующей зоны.
    fn depth(&self) -> u16;
    /// Установить глубину.
    fn set_depth(&mut self, depth: u16);
    /// Выбрать событие с вероятностью ≈ 1/`n` (0 и 1 — всегда).
    fn sample(&mut self, n: u16) -> bool;
    /// Запись из двух слов. `false` — потеряна.
    fn push2(&mut self, w0: u64, w1: u64, time: u64) -> bool;
    /// Готовая запись целиком (после потерь — сначала `GAP`). `false` —
    /// потеряна (посчитано).
    fn write(&mut self, words: &[u64], time: u64) -> bool;
    /// Запись с текстом ([`TextRecord`]); `args` форматируются прямо в
    /// слова записи.
    fn write_text(&mut self, rec: TextRecord<'_>, args: fmt::Arguments<'_>) -> bool;
    /// [`LaneOps::write_text`] для тела зоны с текстом
    /// ([`Profiler::begin_arg`]): встраивается в него целиком, отдельным
    /// экземпляром. Общий путь текста зовут пять мест, и с пятым (зоны со
    /// стеком, фаза 5b) LLVM перестал встраивать его в зону с текстом —
    /// вызовы стоили ей ≈ 2–3 нс (этап D).
    fn write_zone_text(&mut self, rec: TextRecord<'_>, args: fmt::Arguments<'_>) -> bool;
    /// Запись расширения: заголовок, время, длина, байты.
    fn write_ext(&mut self, aux: u16, id: u32, time: u64, bytes: &[u8]) -> bool;
}

/// Шапка записи с текстом: заголовок, время, `extra`, длина, байты.
#[derive(Copy, Clone)]
struct TextRecord<'a> {
    kind: u8,
    aux: u16,
    id: u32,
    time: u64,
    extra: &'a [u64],
    /// Длиннее — обрезается по границе символа.
    max_bytes: usize,
}

impl TextRecord<'_> {
    /// Слов до текста (заголовок, время, `extra`, длина).
    fn fixed(&self) -> usize {
        2 + self.extra.len() + 1
    }

    /// Предел текста, байт (запись не длиннее `MAX_RECORD_WORDS`).
    fn limit(&self) -> usize {
        self.max_bytes
            .min((raw::MAX_RECORD_WORDS - self.fixed()) * 8)
    }

    /// Самая длинная запись, слов.
    fn max_words(&self) -> usize {
        self.fixed() + raw::text_words(self.limit())
    }
}

/// Куда кладутся слова записи.
trait WordSink {
    /// Слово `index` записи.
    fn set(&mut self, index: usize, word: u64);
}

/// Прямо в кольцо безопасной привязки (после `reserve`).
struct RingSink<'w>(&'w RingWriter);

impl WordSink for RingSink<'_> {
    #[inline]
    fn set(&mut self, index: usize, word: u64) {
        self.0.put(index, word);
    }
}

impl WordSink for Vec<u64> {
    #[inline]
    fn set(&mut self, index: usize, word: u64) {
        if index >= self.len() {
            self.resize(index + 1, 0);
        }
        self[index] = word;
    }
}

/// Сложить запись с текстом в `sink`. Возвращает её длину, слов.
#[inline(always)]
fn fill_text<S: WordSink>(sink: &mut S, rec: TextRecord<'_>, args: fmt::Arguments<'_>) -> usize {
    let fixed = rec.fixed();
    let mut text = RingText {
        sink: &mut *sink,
        word: fixed,
        acc: 0,
        acc_len: 0,
        written: 0,
        limit: rec.limit(),
    };
    let _ = text.write_fmt(args);
    let text_len = text.finish();
    let len = fixed - 1 + raw::text_words(text_len);
    sink.set(
        0,
        raw::header(
            rec.kind,
            u8::try_from(len).unwrap_or(u8::MAX),
            rec.aux,
            rec.id,
        ),
    );
    sink.set(1, rec.time);
    for (i, word) in rec.extra.iter().enumerate() {
        sink.set(2 + i, *word);
    }
    sink.set(fixed - 1, text_len as u64);
    1 + len
}

/// Сложить запись расширения в `sink`. `None` — длиннее одной записи.
fn fill_ext<S: WordSink>(
    sink: &mut S,
    aux: u16,
    id: u32,
    time: u64,
    bytes: &[u8],
) -> Option<usize> {
    let words = 3 + raw::text_words(bytes.len());
    let len = u8::try_from(words - 1).ok()?;
    sink.set(0, raw::header(raw::EXT, len, aux, id));
    sink.set(1, time);
    sink.set(2, bytes.len() as u64);
    for (i, chunk) in bytes.chunks(8).enumerate() {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        sink.set(3 + i, u64::from_le_bytes(word));
    }
    Some(words)
}

struct Binding {
    id: u64,
    entry: Arc<RingEntry>,
    /// `Drop` закрывает кольцо: коллектор дочитает хвост и напишет
    /// `ThreadExit`.
    writer: RingWriter,
    /// Уничтожается **после** `writer` (порядок объявления): будит
    /// коллектор, когда кольцо уже закрыто.
    exit: ExitWake,
    /// Открытых записанных зон (глубина следующей).
    depth: u16,
    /// Потеряно подряд, ещё не отмечено записью `Gap`.
    pending_drop: u64,
    /// Тик первой потери серии.
    drop_from: u64,
    /// xorshift32 выборки (§4.6), не ноль.
    rng: u32,
}

/// Пробуждение коллектора при уничтожении привязки: выход потока
/// (деструктор TLS), [`unbind`], уборка привязок мёртвых профайлеров.
///
/// В простое коллектор спит без таймера ([`crate::gate`]) и сам не узнал
/// бы о закрытом кольце: кольцо и его доля бюджета висели бы до следующих
/// данных. Закрытие — такое же событие, как запись: после него та же
/// проверка слова (`Shared::after_close`) — спит потребитель, будим; он
/// дочитывает хвост, пишет `ThreadExit` и освобождает кольцо (бюджет
/// возвращается).
///
/// Деструктор не паникует (если не паникует обработчик «данные появились»
/// синхронного потребителя): `Weak::upgrade` без паник, мьютексы — с
/// восстановлением после отравления (`lock`), `LOCAL` не трогается (это
/// его деструктор). Если профайлер уничтожается в тот же миг в другом
/// потоке, последний `Arc` может уйти здесь — `Shared::drop` тогда
/// дописывает хвост в этом потоке, как при обычном уничтожении.
struct ExitWake {
    shared: Weak<Shared>,
    /// Снимается, когда кольцо не закрыто, а передано дальше (полосе
    /// `prof-fast`, [`Profiler::bind_fast`]).
    armed: bool,
}

impl Drop for ExitWake {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(shared) = self.shared.upgrade() {
            shared.after_close();
        }
    }
}

impl Binding {
    #[cold]
    #[inline(never)]
    fn push2_slow(&mut self, w0: u64, w1: u64, time: u64) -> bool {
        LaneOps::write(self, &[w0, w1], time)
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

impl LaneOps for Binding {
    #[inline]
    fn depth(&self) -> u16 {
        self.depth
    }
    #[inline]
    fn set_depth(&mut self, depth: u16) {
        self.depth = depth;
    }
    /// Выбор 1/`n` генератором привязки (xorshift32).
    #[inline]
    fn sample(&mut self, n: u16) -> bool {
        if n <= 1 {
            return true;
        }
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        (u64::from(x) * u64::from(n)) >> 32 == 0
    }
    /// Горячий путь зон: без потерь в серии — сразу в кольцо.
    #[inline(always)]
    fn push2(&mut self, w0: u64, w1: u64, time: u64) -> bool {
        if self.pending_drop == 0 && self.writer.try_push2(w0, w1) {
            return true;
        }
        self.push2_slow(w0, w1, time)
    }
    fn write(&mut self, words: &[u64], time: u64) -> bool {
        if !self.reserve(words.len(), time) {
            return false;
        }
        for (offset, word) in words.iter().enumerate() {
            self.writer.put(offset, *word);
        }
        self.writer.publish(words.len());
        true
    }
    /// Текст — прямо в кольцо: место под самую длинную запись
    /// резервируется заранее, публикуется только записанное. Повторный вход
    /// из `Display` сюда не попадает (привязка занята — `RefCell`).
    fn write_text(&mut self, rec: TextRecord<'_>, args: fmt::Arguments<'_>) -> bool {
        if !self.reserve(rec.max_words(), rec.time) {
            return false;
        }
        let words = fill_text(&mut RingSink(&self.writer), rec, args);
        self.writer.publish(words);
        true
    }
    #[inline(always)]
    fn write_zone_text(&mut self, rec: TextRecord<'_>, args: fmt::Arguments<'_>) -> bool {
        if !self.reserve(rec.max_words(), rec.time) {
            return false;
        }
        let words = fill_text(&mut RingSink(&self.writer), rec, args);
        self.writer.publish(words);
        true
    }
    fn write_ext(&mut self, aux: u16, id: u32, time: u64, bytes: &[u8]) -> bool {
        let words = 3 + raw::text_words(bytes.len());
        if words > raw::MAX_RECORD_WORDS || !self.reserve(words, time) {
            return false;
        }
        match fill_ext(&mut RingSink(&self.writer), aux, id, time, bytes) {
            Some(words) => {
                self.writer.publish(words);
                true
            }
            None => false,
        }
    }
}

#[cfg(all(feature = "fast", not(loom)))]
thread_local! {
    /// Буфер записей с текстом быстрого пути: текст форматируется сюда (там
    /// работает чужой `Display`), потом запись целиком уходит в полосу
    /// одним обращением. Память переиспользуется.
    static SCRATCH: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Сложить запись в буфер потока и записать её в полосу.
#[cfg(all(feature = "fast", not(loom)))]
#[inline(always)]
fn write_via_scratch(
    lane: &mut prof_fast::LaneRef<'_>,
    time: u64,
    fill: impl FnOnce(&mut Vec<u64>) -> Option<usize>,
) -> bool {
    SCRATCH
        .try_with(|cell| {
            let mut buf = cell.try_borrow_mut().ok()?;
            buf.clear();
            let words = fill(&mut buf)?;
            Some(prof_fast::LaneRef::write(lane, &buf[..words], time))
        })
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// Полоса `prof-fast`: каждый метод — одно короткое обращение к полосе.
#[cfg(all(feature = "fast", not(loom)))]
impl LaneOps for prof_fast::LaneRef<'_> {
    #[inline]
    fn depth(&self) -> u16 {
        prof_fast::LaneRef::depth(self)
    }
    #[inline]
    fn set_depth(&mut self, depth: u16) {
        prof_fast::LaneRef::set_depth(self, depth);
    }
    #[inline]
    fn sample(&mut self, n: u16) -> bool {
        prof_fast::LaneRef::sample(self, n)
    }
    #[inline]
    fn push2(&mut self, w0: u64, w1: u64, time: u64) -> bool {
        prof_fast::LaneRef::push2(self, w0, w1, time)
    }
    #[inline]
    fn write(&mut self, words: &[u64], time: u64) -> bool {
        prof_fast::LaneRef::write(self, words, time)
    }
    fn write_text(&mut self, rec: TextRecord<'_>, args: fmt::Arguments<'_>) -> bool {
        write_via_scratch(self, rec.time, |buf| Some(fill_text(buf, rec, args)))
    }
    /// Своё замыкание — свой экземпляр `write_via_scratch` с единственным
    /// вызывающим: LLVM встраивает его в тело зоны целиком.
    #[inline(always)]
    fn write_zone_text(&mut self, rec: TextRecord<'_>, args: fmt::Arguments<'_>) -> bool {
        write_via_scratch(self, rec.time, |buf| Some(fill_text(buf, rec, args)))
    }
    fn write_ext(&mut self, aux: u16, id: u32, time: u64, bytes: &[u8]) -> bool {
        write_via_scratch(self, time, |buf| fill_ext(buf, aux, id, time, bytes))
    }
}

/// Запись произвольной длины.
#[inline]
fn push_words<L: LaneOps + ?Sized>(lane: &mut L, words: &[u64], time: u64) -> bool {
    lane.write(words, time)
}

/// Запись с текстом: заголовок, время, `extra`, длина, байты; длиннее
/// `max_bytes` — обрезается по границе символа.
#[allow(clippy::too_many_arguments)]
fn push_text<L: LaneOps + ?Sized>(
    lane: &mut L,
    kind: u8,
    aux: u16,
    id: u32,
    time: u64,
    extra: &[u64],
    max_bytes: usize,
    args: fmt::Arguments<'_>,
) -> bool {
    let rec = TextRecord {
        kind,
        aux,
        id,
        time,
        extra,
        max_bytes,
    };
    lane.write_text(rec, args)
}

/// Запись расширения: заголовок, время, длина, байты.
fn push_ext<L: LaneOps + ?Sized>(lane: &mut L, aux: u16, id: u32, time: u64, bytes: &[u8]) -> bool {
    lane.write_ext(aux, id, time, bytes)
}

/// `fmt::Write` в слова записи: байты копятся в `u64` и сохраняются по
/// восемь.
struct RingText<'s, S: WordSink> {
    sink: &'s mut S,
    word: usize,
    acc: u64,
    acc_len: u32,
    written: usize,
    limit: usize,
}

impl<S: WordSink> RingText<'_, S> {
    #[inline]
    fn flush(&mut self) {
        self.sink.set(self.word, self.acc);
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

impl<S: WordSink> fmt::Write for RingText<'_, S> {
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
                self.sink.set(self.word, u64::from_le_bytes(*chunk));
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

    fn pace(overshoot_us: u64) -> Pace {
        Pace {
            rate: 0.0,
            overshoot: Duration::from_micros(overshoot_us),
        }
    }

    const MS: Duration = Duration::from_millis(1);

    /// Кольцо у цели (или потери) — сливать сразу, без сна и ожидания.
    #[test]
    fn pace_drains_at_once_when_ring_reached_target() {
        let mut p = pace(500);
        assert_eq!(
            p.plan(TARGET_FILL, MS, Duration::ZERO, MS),
            (Duration::ZERO, Duration::ZERO)
        );
        assert_eq!(
            p.plan(1.0, MS, Duration::ZERO, MS),
            (Duration::ZERO, Duration::ZERO)
        );
    }

    /// Темпа нет — сон на интервал; медленный поток — тоже (не дольше
    /// интервала).
    #[test]
    fn pace_sleeps_the_interval_when_rings_fill_slowly() {
        let mut p = pace(500);
        assert_eq!(p.plan(0.0, MS, Duration::ZERO, MS), (MS, Duration::ZERO));
        // 1 % кольца за 10 мс: до цели — 250 мс.
        let (nap, spin) = p.plan(0.01, 10 * MS, Duration::ZERO, MS);
        assert_eq!((nap, spin), (MS, Duration::ZERO));
    }

    /// Средний темп: сон до цели минус слив и пересып таймера.
    #[test]
    fn pace_shortens_the_nap_by_drain_time_and_overshoot() {
        let mut p = pace(200);
        // 1 % за 100 мкс: 100 долей/с, до 25 % — 2,5 мс; интервал 10 мс.
        let (nap, spin) = p.plan(
            0.01,
            Duration::from_micros(100),
            Duration::from_micros(50),
            10 * MS,
        );
        assert_eq!(spin, Duration::ZERO);
        let want = Duration::from_micros(2500 - 50 - 200);
        assert!(nap.abs_diff(want) < Duration::from_micros(2), "{nap:?}");
    }

    /// Плотный поток: сон не успевает (пересып таймера больше запаса) —
    /// ждать на месте четверть запаса, не дольше `MAX_SPIN`.
    #[test]
    fn pace_spins_when_the_timer_is_too_coarse() {
        let mut p = pace(500);
        // 10 % за 100 мкс: до 25 % — 250 мкс, меньше пересыпа.
        let (nap, spin) = p.plan(0.1, Duration::from_micros(100), Duration::ZERO, MS);
        assert_eq!(nap, Duration::ZERO);
        assert!(spin > Duration::ZERO && spin <= MAX_SPIN, "{spin:?}");
    }

    /// Оценка темпа — пик с затуханием: крошечная пачка в окне короче
    /// `MIN_RATE_WINDOW` не выдаёт себя за поток, а быстрый поток
    /// помнится несколько полураспадов.
    #[test]
    fn pace_rate_is_a_decaying_peak() {
        let mut p = pace(0);
        // 1 % за 1 мкс считается как за 100 мкс: 100 долей/с.
        let _ = p.plan(0.01, Duration::from_micros(1), Duration::ZERO, MS);
        assert!((p.rate - 100.0).abs() < 1e-6, "{}", p.rate);
        // Пустой слив через полураспад — вдвое меньше.
        let _ = p.plan(0.0, RATE_HALF_LIFE, Duration::ZERO, MS);
        assert!((p.rate - 50.0).abs() < 1e-6, "{}", p.rate);
    }

    /// Слив без синков не ждёт калибровку часов (фоновый коллектор не
    /// отстаёт от колец на окно калибровки), слив к синку — ждёт и отдаёт
    /// итоговый заголовок. Своя калибровка: видно, досчитана ли она.
    #[cfg(all(feature = "tsc", not(loom)))]
    #[test]
    fn drain_without_sinks_does_not_wait_for_clock_calibration() {
        use crate::clock::Calibration;
        static LONG: Calibration = Calibration::new(Duration::from_secs(10));
        static SHORT: Calibration = Calibration::new(Duration::from_millis(20));
        static SLOT: LocationSlot = LocationSlot::new();
        let config = || ProfilerConfig {
            enabled: true,
            ..ProfilerConfig::default()
        };
        let p = Profiler::with_clock(config(), Clock::tsc_with(&LONG));
        if p.clock_kind() != ClockKind::Tsc {
            return;
        }
        drop(p.zone(&SLOT, Location::new("calib", file!(), line!(), "t")));
        let started = Instant::now();
        assert!(p.drain_now(), "данные слиты");
        assert!(started.elapsed() < Duration::from_secs(5), "слив ждал");
        assert!(!LONG.is_done() && !p.is_clock_calibrated());

        let q = Profiler::with_clock(config(), Clock::tsc_with(&SHORT));
        let (sink, rx) = crate::ChannelSink::new();
        let _ = q.add_sink(Box::new(sink));
        drop(q.zone(&SLOT, Location::new("calib", file!(), line!(), "t")));
        assert!(q.drain_now());
        assert!(SHORT.is_done(), "синку — итоговый заголовок");
        let snap = rx.try_recv().expect("преамбула");
        assert!(snap.info.ns_per_tick > 0.0 && snap.info.ns_per_tick < 10.0);
        assert!((snap.info.ns_per_tick - 1.0).abs() > 1e-9 || !prof_fast::tsc::NATIVE);
    }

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

    #[test]
    fn huge_module_path_fits_the_system_block() {
        assert_eq!(clip_path(r"C:pp.exe"), r"C:pp.exe");
        let huge = "я".repeat(20_000);
        let clipped = clip_path(&huge);
        assert!(clipped.len() <= MAX_MODULE_PATH && clipped.ends_with('…'));
        // Запись с таким путём — в запас системного блока (4 КиБ).
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 0, 0);
        let before = w.len();
        write_definition(
            &mut w,
            crate::mem::Definition::Module {
                id: u32::MAX,
                base: u64::MAX,
                size: u64::MAX,
                path: &huge,
                // Самый длинный хвост идентичности.
                identity: &crate::format::ModuleIdentity::BuildId(std::sync::Arc::from(
                    vec![0xFF; crate::format::MAX_BUILD_ID_BYTES],
                )),
            },
        );
        assert!(w.len() - before <= 4096, "{}", w.len() - before);
    }
}
