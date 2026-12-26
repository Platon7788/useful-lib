//! Анализ: индексированная история, статистика, кадры, дерево вызовов.
//!
//! [`Capture`] — то, что держит вьюер или CLI. Он принимает сливы
//! ([`Capture::ingest`]) или байты потока из файла/транспорта
//! ([`Capture::ingest_stream`]), разбирает пары начало/конец в зоны и
//! раскладывает их по дорожкам потоков и глубинам. Все запросы окна —
//! двоичным поиском; статистика и дерево вызовов всей истории ведутся
//! инкрементально.

mod chunked;
mod control;
mod cow;
mod lane;
mod liveset;
mod locks;
mod lod;
mod memory;
mod messages;
mod metadata;
mod minmax;
mod series;
mod stats;
#[cfg(test)]
mod text_tests;
mod tree;

use std::collections::HashMap;
use std::sync::Arc;

use foldhash::fast::FixedState;

use crate::callstack::CallstackId;
use crate::control::CallsiteState;
use crate::format::{
    BlockReader, FileIndex, FormatError, FrameEvent, PlotDef, Record, STREAM_MAGIC, StreamInfo,
    StreamItem, TextStatus, ZoneValue, read_footer, scan_stream_while,
};
use crate::location::{Location, LocationId};
use crate::snapshot::Snapshot;

pub use chunked::{ChunkCursor, ChunkIter, ChunkSlice, Zones};
pub use control::{CallsiteControl, FilteredZones, RecordingSettings, StateChange};
pub use lane::{Lane, LodRun, MessageEvent, OPEN, Zone};
pub use locks::{
    LockHold, LockKey, LockTrack, LockWaitSpan, ThreadWait, ThreadWaits, WaitRun, WaitRuns,
};
pub use memory::{
    CallsiteMem, LiveAlloc, MemBucket, MemEvent, MemEventKind, MemIntegrity, MemSeries, MemTotals,
    MemTrack, Module, PoolTrack, SIZE_BUCKETS, SizeHistogram, mem_flags,
};
pub use messages::{MessageLane, MessageSnapshot};
pub use metadata::LocationSnapshot;
pub use series::{FrameSet, Series, SeriesBucket, SeriesKind, envelope_bucket_ns};
pub use stats::{Histogram, ScopeStats, StatsOrder, StatsScratch};

pub(crate) use stats::{Acc, stddev_from_sums};
pub use tree::{CallNode, CallTree, NO_NODE, TreeQuery};

use cow::CowCell;
use tree::HistoryTree;

type FastMap<K, V> = HashMap<K, V, FixedState>;

/// Стабильное сообщение внутри одной линии истории. Timestamp не является id.
/// Clear/пересоздание дорожки и переполнение ordinal инвалидируют старые ссылки.
/// Независимые изменяемые ветви клона требуют отдельной идентичности источника.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MessageRef {
    thread_id: u32,
    epoch: u64,
    ordinal: u64,
}
impl MessageRef {
    /// Дорожка исходного сообщения.
    #[must_use]
    pub const fn thread_id(self) -> u32 {
        self.thread_id
    }
}

/// Предел индекса колсайта в плотных таблицах анализа (защита от мусорных
/// id в потоке: таблицы не раздуваются до гигабайт).
pub(crate) const MAX_CALLSITE_INDEX: usize = 1 << 20;

/// Насколько id колсайта может опережать известную таблицу (колсайты
/// плотные, с единицы; определения идут раньше зон).
const CALLSITE_SLACK: usize = 1 << 16;

/// Полуоткрытое окно `[start_ns, end_ns)` на оси захвата (по умолчанию —
/// пустое `0..0`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TimeRange {
    /// Начало, включительно.
    pub start_ns: u64,
    /// Конец, исключительно.
    pub end_ns: u64,
}

impl TimeRange {
    /// Окно `[start_ns, end_ns)`. Перевёрнутое — пустое.
    #[inline]
    #[must_use]
    pub const fn new(start_ns: u64, end_ns: u64) -> Self {
        Self { start_ns, end_ns }
    }

    /// Вся ось.
    #[inline]
    #[must_use]
    pub const fn all() -> Self {
        Self {
            start_ns: 0,
            end_ns: u64::MAX,
        }
    }

    /// В окне нет ни одной точки.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start_ns >= self.end_ns
    }

    /// Длина окна.
    #[inline]
    #[must_use]
    pub const fn len(self) -> u64 {
        self.end_ns.saturating_sub(self.start_ns)
    }

    /// Момент внутри окна.
    #[inline]
    #[must_use]
    pub const fn contains(self, t: u64) -> bool {
        t >= self.start_ns && t < self.end_ns
    }
}

/// Длина `[start, end)` внутри окна. Точечная зона считается, если точка
/// в окне, и даёт `Some(0)`.
#[inline]
pub(crate) fn clip(start: u64, end: u64, range: TimeRange) -> Option<u64> {
    if end < start || range.is_empty() {
        return None;
    }
    if start == end {
        return range.contains(start).then_some(0);
    }
    let from = start.max(range.start_ns);
    let to = end.min(range.end_ns);
    (to > from).then(|| to - from)
}

/// Что считать в [`Capture::stats_into`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct StatsQuery {
    /// Окно.
    pub range: TimeRange,
    /// Только этот поток; `None` — все.
    pub thread: Option<u32>,
    /// Считать открытые зоны, как будто они кончаются в `now_ns`.
    pub include_open: bool,
    /// «Сейчас» для открытых зон.
    pub now_ns: u64,
    /// Порядок строк.
    pub order: StatsOrder,
}

impl StatsQuery {
    /// Окно по всем потокам, без открытых зон, по убыванию self.
    #[must_use]
    pub const fn new(range: TimeRange) -> Self {
        Self {
            range,
            thread: None,
            include_open: false,
            now_ns: 0,
            order: StatsOrder::SelfDesc,
        }
    }
}

/// Делитель запаса удержания: превышен предел — срез до `1 − 1/20` от
/// него (95 %), т. е. запас 5 %.
const RETENTION_HEADROOM: u64 = 20;

/// Политика удержания истории ([`Capture::enforce`]). Предел держится с
/// гистерезисом: при превышении история срезается до 95 % (возраста и
/// числа зон), так что удержание срабатывает не на каждом приёме.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Retention {
    /// Хранить не дольше, нс от последнего события. `None` — без предела.
    pub max_age_ns: Option<u64>,
    /// Хранить не больше зон (удержания и ожидания блокировок
    /// `prof_core::sync` считаются сюда же, по одной на запись). События
    /// памяти сюда **не входят**: у них свой предел
    /// ([`Capture::mem_max_events`]), срез по нему зон не трогает.
    /// `None` — без предела.
    pub max_zones: Option<usize>,
}

impl Default for Retention {
    /// 60 секунд и 20 млн зон (~720 МБ).
    fn default() -> Self {
        Self {
            max_age_ns: Some(60_000_000_000),
            max_zones: Some(20_000_000),
        }
    }
}

/// Счётчики целостности разбора.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Integrity {
    /// Потеряно событий у производителей (кольца были полны).
    pub dropped_events: u64,
    /// Зон, закрытых без своего конца (внешним концом, потерей, выходом
    /// потока).
    pub orphan_zones: u64,
    /// Концов без пары (отброшены).
    pub unmatched_ends: u64,
    /// Испорченных записей/блоков/сегментов в потоке (пропущены).
    pub malformed_records: u64,
    /// Блоков, потерянных транспортом или бэклогом (разрывы `seq`).
    pub lost_blocks: u64,
    /// Валидные блоки, явно отброшенные перегрузкой транспорта. Позднейший
    /// seq-разрыв может описывать те же блоки: счётчики нельзя суммировать.
    pub transport_dropped_blocks: u64,
    /// Отказы хранения текста; события/стеки сохранены, текст помечен явно.
    pub text_storage_losses: u64,
}

impl Integrity {
    fn merge_saved(&mut self, totals: crate::format::SavedIntegrity) {
        self.text_storage_losses = self.text_storage_losses.max(totals.text_storage_losses);
        self.dropped_events = self.dropped_events.max(totals.dropped_events);
        self.orphan_zones = self.orphan_zones.max(totals.orphan_zones);
        self.unmatched_ends = self.unmatched_ends.max(totals.unmatched_ends);
        self.malformed_records = self.malformed_records.max(totals.malformed_records);
        self.lost_blocks = self.lost_blocks.max(totals.lost_blocks);
        self.transport_dropped_blocks = self
            .transport_dropped_blocks
            .max(totals.transport_dropped_blocks);
    }

    /// Данные полные: ни потерь, ни порчи.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.text_storage_losses == 0
            && self.dropped_events == 0
            && self.malformed_records == 0
            && self.lost_blocks == 0
            && self.transport_dropped_blocks == 0
    }
}

/// Оценка памяти истории ([`Capture::memory`]), байт — по ёмкостям
/// контейнеров, без накладных расходов аллокатора.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    /// Зоны.
    pub zones: usize,
    /// Индексы: узлы дерева вызовов, префиксные суммы, дерево всей
    /// истории, статистика колсайтов.
    pub indexes: usize,
    /// LOD-пирамида.
    pub lod: usize,
    /// Текст: приписки зон, строки, сообщения.
    pub text: usize,
    /// Кадры, графики, блокировки, прочее.
    pub other: usize,
    /// Учёт памяти программы: события, живое множество, ряды, стеки
    /// ([`Capture::mem`]).
    pub allocations: usize,
}

impl MemoryUsage {
    /// Всего, байт.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.zones + self.indexes + self.lod + self.text + self.other + self.allocations
    }
}

/// Ссылка на зону, устойчивая к удалению старой истории (для выделения).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct ZoneRef {
    /// Поток.
    pub thread_id: u32,
    /// Глубина.
    pub depth: u16,
    /// Начало.
    pub start_ns: u64,
}

/// Потеря событий потоком (запись `Gap`): производитель выбросил события
/// в `[from_ns, to_ns]`, данные внутри неполные.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct GapEvent {
    /// Поток (`stream_id`).
    pub thread_id: u32,
    /// Первая потеря, нс от эпохи.
    pub from_ns: u64,
    /// Возобновление записи, нс от эпохи.
    pub to_ns: u64,
    /// Потеряно событий.
    pub events: u64,
}

/// Аннотация интервала: программная (запись `Annotation`) или
/// пользовательская (закладка вьюера, секция индекса файла).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Annotation {
    /// Начало, нс от эпохи.
    pub start_ns: u64,
    /// Конец, нс от эпохи.
    pub end_ns: u64,
    /// Цвет `0xRRGGBB`.
    pub color: Option<u32>,
    /// Текст.
    pub text: String,
    /// Поток, записавший аннотацию (0 — пользовательская).
    pub thread_id: u32,
    /// Пользовательская (сохраняется в индекс файла, не удаляется
    /// удержанием).
    pub user: bool,
}

/// История: дорожки потоков, кадры, ряды, статистика.
///
/// # Снимки
///
/// Закрытые куски событий разделяют `Arc`: клон не копирует их содержимое.
/// Однако после прямого приёма/загрузки дорожки и накопители колсайтов могут
/// оставаться своими (`CowCell::Own`). Обычный `clone` тогда копирует их
/// открытые части, списки глубин и каждый накопитель с гистограммой; исходная
/// история при этом не становится общей. Повторный клон повторяет эту работу.
/// Поэтому большое число глубин или колсайтов может делать `clone` дорогим,
/// даже если все зоны уже закрыты.
///
/// [`Capture::snapshot`] сначала переводит дорожки, накопители, ряды,
/// наборы кадров и учёт памяти в общие части без копии их содержимого.
/// Публикация [`crate::LiveCapture`] выполняет это в потоке приёма.
/// Последующие клоны неизменного опубликованного снимка копируют указатели,
/// карты и мелкие хвосты; это всё ещё `O(дорожки + колсайты + прочие списки)`,
/// а не постоянная цена. Первое изменение общей части делает её своей,
/// копируя данные только пока прежний снимок жив.
///
/// Для тяжёлой неизменной истории вызовите `snapshot()` перед передачей
/// в UI/фоновые задачи, на выбранном владельцем потоке. Сам по себе
/// `Arc::new(capture)` не переводит внутренние свои части в общие.
#[derive(Clone, Debug)]
pub struct Capture {
    info: Option<Arc<StreamInfo>>,
    has_time: bool,
    locations: Arc<Vec<Location>>,
    locations_revision: (u64, u64),
    last_location_replacement: u64,
    thread_names_revision: (u64, u64),
    lanes: Vec<CowCell<Lane>>,
    lane_of: FastMap<u32, usize>,
    frames: Vec<FrameSet>,
    frame_of: FastMap<u32, usize>,
    series: Vec<Series>,
    series_of: FastMap<u32, usize>,
    plot_defs: FastMap<u32, PlotDef>,
    annotations: Arc<Vec<Annotation>>,
    app_info: Arc<Vec<String>>,
    clock_calib: Arc<Vec<(u64, u64)>>,
    gaps: Arc<Vec<GapEvent>>,
    /// Сколько первых `gaps` стоят по порядку; остальные приняты только что
    /// ([`Capture::sort_gaps`]).
    gaps_sorted: usize,
    /// Переставлено потерь (тест линейности).
    #[cfg(test)]
    gap_moves: usize,
    control: control::ControlState,
    locks: locks::Locks,
    mem: memory::MemTrack,
    totals: Vec<CowCell<Acc>>,
    tree: HistoryTree,
    integrity: Integrity,
    /// Идёт загрузка файла ([`Capture::ingest_stream_while`]): записи
    /// сохранения действуют только в нём.
    loading: bool,
    /// В принимаемом файле — сохранённая история ([`Record::SavedHistory`]).
    saved_history: bool,
    /// Часть событий загружаемого файла не прочлась.
    damaged: bool,
    /// История загружена из оборванного или испорченного файла: событий, а
    /// то и целых потоков, в ней не хватает. Сохраняется вместе с ней.
    cut: bool,
    /// Начало хранимых событий.
    start_ns: u64,
    /// Конец последнего события.
    end_ns: u64,
    /// Начало самой ранней аннотации программы (`u64::MAX` — нет): входит
    /// в видимый диапазон ([`Capture::start_ns`]), но не в возраст истории.
    annotations_start_ns: u64,
    /// Конец последней аннотации программы: входит в видимый диапазон
    /// ([`Capture::end_ns`]), но не в возраст истории и рубежи приёма.
    annotations_end_ns: u64,
    zone_count: usize,
    generation: u64,
    max_depth: usize,
    /// Следующий `seq` дорожек, чьи блоки выброшены на паузе
    /// ([`Capture::ingest_paused`]): вне дорожки, чтобы пауза не снимала
    /// её общность со снимками на каждом блоке.
    skipped_seq: FastMap<u32, u64>,
    /// Конец истории после трёх последних **целых** сливов (старший —
    /// первым): рубеж сирот и повторов памяти и рубеж держателей
    /// блокировок не ниже старшего
    /// ([`Capture::begin_batch`]).
    mem_batches: [u64; 3],
    /// Границы целых сливов известны ([`Capture::begin_batch`], целый
    /// слив): рубеж держателей блокировок — только по ним.
    batched: bool,
    /// Окно «потоки пишут» водяного знака и страховка рубежа памяти, нс
    /// ([`Capture::settle_ns`]).
    settle_ns: u64,
    /// Предел событий памяти в истории ([`Capture::mem_max_events`]).
    mem_max_events: Option<usize>,
    /// Конец истории при появлении дорожки (`DefThread` раньше её
    /// блоков): дорожка без событий держит водяной знак памяти, пока не
    /// старше окна [`Capture::settle_ns`].
    lane_born: FastMap<u32, u64>,
}

/// Окно ожидания отстающих потоков при приёме памяти по умолчанию
/// ([`Capture::settle_ns`]): 2 с.
pub const DEFAULT_SETTLE_NS: u64 = 2_000_000_000;

/// Предел событий памяти в истории по умолчанию
/// ([`Capture::mem_max_events`]): ≈ 6,7 млн — столько их умещалось в
/// прежнем пределе зон по умолчанию (20 млн при весе
/// [`MEM_EVENT_ZONES`]), без зон.
pub const DEFAULT_MEM_MAX_EVENTS: usize = 6_000_000;

/// Вес события памяти относительно зоны, зон: событие (64 Б) с точками
/// рядов пула и общего (по 16 Б) против зоны. Только оценка размера: в
/// предел [`Retention::max_zones`] события памяти **не входят** (их предел
/// — [`Capture::mem_max_events`]).
pub const MEM_EVENT_ZONES: usize = (std::mem::size_of::<MemEvent>()
    + 2 * std::mem::size_of::<(u64, u64)>())
.div_ceil(std::mem::size_of::<Zone>());

impl Default for Capture {
    fn default() -> Self {
        Self::new()
    }
}

impl Capture {
    /// Пустая история.
    #[must_use]
    pub fn new() -> Self {
        Self {
            info: None,
            has_time: false,
            locations: Arc::default(),
            locations_revision: metadata::new_revision(),
            last_location_replacement: 0,
            thread_names_revision: metadata::new_revision(),
            lanes: Vec::new(),
            lane_of: FastMap::default(),
            frames: Vec::new(),
            frame_of: FastMap::default(),
            series: Vec::new(),
            series_of: FastMap::default(),
            plot_defs: FastMap::default(),
            annotations: Arc::default(),
            app_info: Arc::default(),
            clock_calib: Arc::default(),
            gaps: Arc::default(),
            gaps_sorted: 0,
            #[cfg(test)]
            gap_moves: 0,
            control: control::ControlState::default(),
            locks: locks::Locks::default(),
            mem: memory::MemTrack::default(),
            totals: Vec::new(),
            tree: HistoryTree::default(),
            integrity: Integrity::default(),
            loading: false,
            saved_history: false,
            damaged: false,
            cut: false,
            start_ns: 0,
            end_ns: 0,
            annotations_start_ns: u64::MAX,
            annotations_end_ns: 0,
            zone_count: 0,
            generation: 0,
            max_depth: 0,
            skipped_seq: FastMap::default(),
            mem_batches: [0; 3],
            batched: false,
            settle_ns: DEFAULT_SETTLE_NS,
            mem_max_events: Some(DEFAULT_MEM_MAX_EVENTS),
            lane_born: FastMap::default(),
        }
    }

    /// Снимок истории для публикации и фоновой работы: клон (см. «Снимки»
    /// у [`Capture`]), после которого история и снимок делят всё
    /// неизменное. В отличие от `clone`, сначала делает общими дорожки и
    /// накопители колсайтов этой истории (без копии): дорожка, в которую
    /// до следующего снимка ничего не придёт, не копируется вовсе, а
    /// первое изменение остальных копирует только открытые части их
    /// хранилищ. `O(дорожки + колсайты)`.
    pub fn snapshot(&mut self) -> Self {
        for lane in &mut self.lanes {
            lane.share();
        }
        for acc in &mut self.totals {
            acc.share();
        }
        for frames in &mut self.frames {
            frames.share();
        }
        for series in &mut self.series {
            series.share();
        }
        // Снимок видит всё принятое, и посреди слива тоже.
        self.locks.catch_up();
        self.locks.share();
        self.mem.share();
        self.clone()
    }

    /// Копия, где принятые блокировки влиты все; `None` — влиты и здесь
    /// (сохранение посреди слива не должно их терять).
    pub(crate) fn with_all_locks(&self) -> Option<Self> {
        self.locks.behind().then(|| {
            let mut all = self.clone();
            all.locks.catch_up();
            all
        })
    }

    /// Места потерь событий блокировок, нс — для сохранения
    /// ([`locks::Locks::lost_spans`]).
    pub(crate) fn lost_lock_spans(&self) -> Option<Vec<locks::ThreadLosses<'_>>> {
        self.locks.lost_spans()
    }

    /// Слитые удержания без захвата ([`locks::Locks::joined_spans`]).
    pub(crate) fn joined_lock_spans(&self) -> Vec<(u64, u64)> {
        self.locks.joined_spans()
    }

    /// До какого момента блокировки срезаны, нс — для сохранения.
    pub(crate) fn lock_cut_ns(&self) -> u64 {
        self.locks.cut_ns()
    }

    #[inline]
    fn lane_mut(&mut self, lane: usize) -> &mut Lane {
        self.lanes[lane].get_mut()
    }

    // ── Чтение ──────────────────────────────────────────────────────────

    /// Шапка потока (после первого слива).
    #[inline]
    #[must_use]
    pub fn info(&self) -> Option<&StreamInfo> {
        self.info.as_deref()
    }

    /// Растёт при каждом изменении (приём, удаление, очистка). Ключ кэшей
    /// вьюера.
    #[inline]
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Таблица колсайтов.
    #[inline]
    #[must_use]
    pub fn locations(&self) -> &[Location] {
        &self.locations
    }

    /// Колсайт по id.
    #[inline]
    #[must_use]
    pub fn location(&self, id: LocationId) -> Option<&Location> {
        self.locations.get(id.index()?)
    }

    /// Дорожки в порядке появления потоков.
    #[inline]
    pub fn lanes(&self) -> impl ExactSizeIterator<Item = &Lane> {
        self.lanes.iter().map(|l| &**l)
    }

    /// Дорожка по номеру в [`Capture::lanes`].
    #[inline]
    #[must_use]
    pub fn lane_at(&self, index: usize) -> Option<&Lane> {
        self.lanes.get(index).map(|l| &**l)
    }

    /// Дорожка потока.
    #[inline]
    #[must_use]
    pub fn lane(&self, thread_id: u32) -> Option<&Lane> {
        self.lane_of.get(&thread_id).map(|&i| &*self.lanes[i])
    }

    /// Потоки `(id, имя)` в порядке появления.
    pub fn threads(&self) -> impl Iterator<Item = (u32, &str)> {
        self.lanes.iter().map(|l| (l.thread_id, l.name()))
    }

    /// Наборы кадров.
    #[inline]
    #[must_use]
    pub fn frame_sets(&self) -> &[FrameSet] {
        &self.frames
    }

    /// Набор кадров колсайта.
    #[must_use]
    pub fn frames(&self, location: LocationId) -> Option<&FrameSet> {
        self.frame_of.get(&location.raw()).map(|&i| &self.frames[i])
    }

    /// Главный набор кадров: непрерывный с наибольшим числом кадров (нет
    /// непрерывных — разрывный).
    #[must_use]
    pub fn main_frames(&self) -> Option<&FrameSet> {
        self.frames
            .iter()
            .max_by_key(|f| (!f.is_discontinuous(), f.len()))
    }

    /// Графики и счётчики.
    #[inline]
    #[must_use]
    pub fn series(&self) -> &[Series] {
        &self.series
    }

    /// Оформление графика колсайта (`DefPlot`).
    #[must_use]
    pub fn plot_def(&self, location: LocationId) -> Option<PlotDef> {
        self.plot_defs.get(&location.raw()).copied()
    }

    /// Аннотации по времени начала.
    #[inline]
    #[must_use]
    pub fn annotations(&self) -> &[Annotation] {
        &self.annotations
    }

    /// Добавить аннотацию (закладку вьюера — `user: true`).
    pub fn add_annotation(&mut self, annotation: Annotation) {
        let at = self
            .annotations
            .partition_point(|a| a.start_ns <= annotation.start_ns);
        Arc::make_mut(&mut self.annotations).insert(at, annotation);
        self.generation += 1;
    }

    /// Удалить аннотацию по номеру.
    pub fn remove_annotation(&mut self, index: usize) -> Option<Annotation> {
        (index < self.annotations.len()).then(|| {
            self.generation += 1;
            Arc::make_mut(&mut self.annotations).remove(index)
        })
    }

    /// Сведения о приложении (`AppInfo`).
    #[inline]
    #[must_use]
    pub fn app_info(&self) -> &[String] {
        &self.app_info
    }

    /// Калибровочные пары часов `(тик, нс ОС)` (`ClockCalib`, раз в
    /// секунду при TSC).
    #[inline]
    #[must_use]
    pub fn clock_calibration(&self) -> &[(u64, u64)] {
        &self.clock_calib
    }

    /// Счётчики целостности.
    #[inline]
    #[must_use]
    pub fn integrity(&self) -> Integrity {
        self.integrity
    }

    /// История загружена из оборванного файла.
    pub(crate) fn is_cut(&self) -> bool {
        self.cut
    }

    /// Потери событий (записи `Gap`) по времени возобновления.
    #[inline]
    #[must_use]
    pub fn gaps(&self) -> &[GapEvent] {
        &self.gaps
    }

    // ── Управление записью (служебные записи §4.6) ────────────────────

    /// Действующее у производителя состояние колсайта (по последней
    /// записи `CallsiteState`; нет записей — [`CallsiteState::On`]).
    #[inline]
    #[must_use]
    pub fn callsite_state(&self, callsite: LocationId) -> CallsiteState {
        self.control.state(callsite)
    }

    /// Подробности состояния колсайта, отличного от «вкл»: причина,
    /// момент, частота и средняя при авто-приглушении.
    #[inline]
    #[must_use]
    pub fn callsite_control(&self, callsite: LocationId) -> Option<&CallsiteControl> {
        self.control.control(callsite)
    }

    /// Колсайты, которые производитель сейчас не пишет целиком
    /// (выключены или прорежены), в произвольном порядке.
    pub fn restricted_callsites(&self) -> impl Iterator<Item = (LocationId, &CallsiteControl)> {
        self.control.non_default()
    }

    /// Журнал смен состояния колсайтов по времени (удержание истории
    /// удаляет старые смены, действующие состояния остаются).
    #[inline]
    #[must_use]
    pub fn state_changes(&self) -> &[StateChange] {
        self.control.changes()
    }

    /// Зоны колсайта, выброшенные фильтром `min_zone_ns` (за всё время
    /// приёма).
    #[inline]
    #[must_use]
    pub fn filtered_zones(&self, callsite: LocationId) -> Option<FilteredZones> {
        self.control.filtered(callsite)
    }

    /// Выброшенные фильтром `min_zone_ns` зоны по колсайтам, в
    /// произвольном порядке.
    pub fn filtered_zones_all(&self) -> impl Iterator<Item = (LocationId, FilteredZones)> + '_ {
        self.control.filtered_all()
    }

    /// Сумма выброшенных фильтром `min_zone_ns` зон по всем колсайтам.
    #[inline]
    #[must_use]
    pub fn filtered_zones_total(&self) -> FilteredZones {
        self.control.filtered_total()
    }

    /// Последние известные настройки записи производителя.
    #[inline]
    #[must_use]
    pub fn recording_settings(&self) -> Option<RecordingSettings> {
        self.control.settings()
    }

    /// Оценка занятой памяти по частям (`O(потоки × глубины + наборы)`).
    #[must_use]
    pub fn memory(&self) -> MemoryUsage {
        let mut m = MemoryUsage::default();
        for lane in &self.lanes {
            let (zones, index, lod, text) = lane.heap_bytes();
            m.zones += zones;
            m.indexes += index;
            m.lod += lod;
            m.text += text;
        }
        m.indexes +=
            self.tree.heap_bytes() + self.totals.capacity() * std::mem::size_of::<CowCell<Acc>>();
        m.other += self.frames.iter().map(FrameSet::heap_bytes).sum::<usize>()
            + self.series.iter().map(Series::heap_bytes).sum::<usize>()
            + self.gaps.capacity() * std::mem::size_of::<GapEvent>()
            + self.locks.heap_bytes()
            + self.locations.capacity() * std::mem::size_of::<Location>();
        m.allocations = self.mem.heap_bytes();
        m
    }

    /// Учёт памяти программы (`prof-alloc`, [`crate::mem`]): события
    /// выделений и освобождений по времени, живое множество, ряды занятой
    /// памяти по пулам, агрегаты по колсайтам зон, стеки и модули. Отчёт
    /// для UI — [`crate::analysis::memory_report`].
    #[must_use]
    pub const fn mem(&self) -> &MemTrack {
        &self.mem
    }

    /// Блокировки (`prof_core::sync`): удержания и ожидания по
    /// экземплярам (экземпляры — в порядке появления, внутри — по
    /// времени начала). Опустевшие удержанием истории экземпляры
    /// удаляются.
    #[must_use]
    pub fn locks(&self) -> &[LockTrack] {
        self.locks.tracks()
    }

    /// Экземпляр блокировки по ключу (`O(1)`).
    #[must_use]
    pub fn lock_track(&self, key: LockKey) -> Option<&LockTrack> {
        self.locks.track_of(key)
    }

    /// Ожидания потока `thread_id` по всем блокировкам, по началу —
    /// индекс, который ведётся при приёме (обычно добавлением в конец) и
    /// срезается удержанием истории вместе с треками; снимок делит его без
    /// копии. Для полосы ожиданий за `O(пикселей)`:
    /// [`ThreadWaits::runs`]. Пусто — поток не ждал.
    ///
    /// Удержание срезает из индекса ровно ожидания, кончившиеся до среза;
    /// экземпляр ([`Capture::locks`]) может держать такие чуть дольше (до
    /// своего префиксного максимума концов). Всё, что кончилось не раньше
    /// среза, есть и там, и там.
    #[must_use]
    pub fn thread_waits(&self, thread_id: u32) -> ThreadWaits<'_> {
        self.locks.thread_waits(thread_id)
    }

    /// Самый ранний хранимый момент — событий и аннотаций программы.
    #[inline]
    #[must_use]
    pub fn start_ns(&self) -> u64 {
        match self.annotations_start_ns {
            u64::MAX => self.start_ns,
            annotated if self.has_time => self.start_ns.min(annotated),
            annotated => annotated,
        }
    }

    /// Конец последнего события — «сейчас» для открытого (зоны,
    /// удержания, ожидания тянутся до него). [`Capture::end_ns`] для этого
    /// не годится: аннотация программы может кончаться в будущем.
    #[inline]
    #[must_use]
    pub fn last_event_ns(&self) -> u64 {
        self.end_ns
    }

    /// Самый поздний известный момент — событий и аннотаций программы.
    #[inline]
    #[must_use]
    pub fn end_ns(&self) -> u64 {
        self.end_ns.max(self.annotations_end_ns)
    }

    /// Хранимая история целиком, вместе с событиями в момент
    /// [`Capture::end_ns`]: окно полуоткрыто, поэтому его конец — на 1 нс
    /// позже. Длительность истории — `end_ns() − start_ns()`. Нет ни
    /// событий, ни аннотаций — окно пустое.
    #[inline]
    #[must_use]
    pub fn time_range(&self) -> TimeRange {
        if !self.has_time && self.annotations_start_ns == u64::MAX {
            return TimeRange::default();
        }
        TimeRange::new(self.start_ns(), self.end_ns().saturating_add(1))
    }

    /// Зон сейчас.
    #[inline]
    #[must_use]
    pub fn zone_count(&self) -> usize {
        self.zone_count
    }

    /// Наибольшая глубина по всем дорожкам за историю (+1).
    #[inline]
    #[must_use]
    pub fn max_depth(&self) -> usize {
        self.max_depth
    }

    /// Истории нет.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.zone_count == 0
            && self.frames.is_empty()
            && self.series.is_empty()
            && self.annotations.is_empty()
            && self.lanes.iter().all(|l| l.messages.is_empty())
            && self.mem.is_empty()
    }

    /// Зона по устойчивой ссылке.
    #[must_use]
    pub fn find(&self, zone: ZoneRef) -> Option<(&Lane, &Zone)> {
        let lane = self.lane(zone.thread_id)?;
        let (_, z) = lane.find(usize::from(zone.depth), zone.start_ns)?;
        Some((lane, z))
    }

    /// Стек вызовов зоны по устойчивой ссылке (`ZoneBeginEx` с флагом
    /// `callstack`, фаза 5b). `None` — зоны нет или она без стека. Адреса
    /// стека — [`Capture::callstack`], модули — [`Capture::module_of`].
    #[must_use]
    pub fn zone_callstack(&self, zone: ZoneRef) -> Option<CallstackId> {
        let (lane, z) = self.find(zone)?;
        lane.zone_callstack(z)
    }

    /// Адреса стека вызовов `id` (`DefCallstack`): от места события
    /// наружу. Один журнал на процесс — у зон, сообщений, ожиданий
    /// блокировок и выделений памяти общие id. `None` — стек не определён
    /// (ещё не пришёл или `id` мусорный).
    #[must_use]
    pub fn callstack(&self, id: CallstackId) -> Option<&[u64]> {
        self.mem.callstack(id.raw()).filter(|f| !f.is_empty())
    }

    /// Модуль, содержащий адрес `addr`, и смещение в нём (`DefModule`).
    #[must_use]
    pub fn module_of(&self, addr: u64) -> Option<(&Module, u64)> {
        self.mem.module_of(addr)
    }

    /// Открытые зоны всех потоков: `(поток, глубина, зона)`.
    pub fn open_zones(&self) -> impl Iterator<Item = (&Lane, usize, &Zone)> {
        self.lanes()
            .flat_map(|lane| lane.open_zones().map(move |(d, z)| (lane, d, z)))
    }

    // ── Приём ───────────────────────────────────────────────────────────

    /// Принять слив профайлера (или часть потока транспорта —
    /// [`Snapshot::whole_flush`]).
    pub fn ingest(&mut self, snapshot: &Snapshot) {
        self.ingest_part(snapshot, 0..snapshot.blocks.len());
    }

    /// Принять часть слива — блоки `blocks` (по порядку, от `0` до
    /// `len`): приём порциями, между которыми история доступна читателям
    /// ([`crate::LiveCollector`] отпускает блокировку). Таблицы колсайтов и
    /// графиков принимаются с первой порцией (`blocks.start == 0`), имена
    /// потоков — с последней (`blocks.end == len`). Каждая порция
    /// увеличивает [`Capture::generation`].
    ///
    /// Память: события порции применяются до водяного знака (см.
    /// [`Capture::settle_ns`]); последняя порция слива с
    /// [`Snapshot::whole_flush`] — граница целых сливов
    /// ([`Capture::begin_batch`]): применяется всё отложенное.
    pub fn ingest_part(&mut self, snapshot: &Snapshot, blocks: std::ops::Range<usize>) {
        let end = blocks.end.min(snapshot.blocks.len());
        let start = blocks.start.min(end);
        if start == 0 {
            self.integrity.transport_dropped_blocks = self
                .integrity
                .transport_dropped_blocks
                .saturating_add(snapshot.transport_dropped_blocks);
            self.integrity.malformed_records = self
                .integrity
                .malformed_records
                .saturating_add(snapshot.malformed_blocks);
            self.ingest_tables(snapshot);
        }
        // Держатели блокировок — один раз, по всей порции.
        self.locks.begin_part();
        for block in &snapshot.blocks[start..end] {
            self.ingest_block_inner(&block.bytes);
        }
        self.sort_gaps();
        // Память — партией: события всех потоков порции по времени; конец
        // целого слива — граница целых сливов.
        let whole = end == snapshot.blocks.len() && snapshot.whole_flush;
        if whole {
            self.end_whole_batch();
        } else {
            self.flush_mem(false);
        }
        let next = if whole {
            locks::AfterPart::Boundary
        } else if end < snapshot.blocks.len() {
            locks::AfterPart::More
        } else {
            locks::AfterPart::Unknown
        };
        self.locks.end_part(self.lock_frontier(), next);
        if end == snapshot.blocks.len() {
            self.ingest_thread_names(snapshot);
        }
        self.generation += 1;
    }

    /// Принять слив на паузе живой истории ([`crate::LiveCapture`]):
    /// таблицы и системный поток — определения колсайтов, потоков и
    /// графиков, сведения о приложении, настройки записи и состояния
    /// колсайтов, калибровку часов; события потоков выбрасываются, и
    /// диапазон истории не растёт. Зоны, открытые к паузе, закрываются
    /// незавершёнными в последний известный момент дорожки (их концы
    /// выброшены); `seq` дорожки продолжается — пауза не считается
    /// потерей блоков. `true` — история изменилась.
    pub fn ingest_paused(&mut self, snapshot: &Snapshot) -> bool {
        let known = (self.locations_revision, self.plot_defs.len());
        let names_before = self.thread_names_revision;
        let control_before = self.control.revision();
        self.ingest_tables(snapshot);
        let mut changed = known != (self.locations_revision, self.plot_defs.len())
            || snapshot.malformed_blocks > 0
            || snapshot.transport_dropped_blocks > 0;
        self.integrity.transport_dropped_blocks = self
            .integrity
            .transport_dropped_blocks
            .saturating_add(snapshot.transport_dropped_blocks);
        self.integrity.malformed_records = self
            .integrity
            .malformed_records
            .saturating_add(snapshot.malformed_blocks);
        for block in &snapshot.blocks {
            changed |= if block.stream_id == 0 {
                self.ingest_definitions(&block.bytes)
            } else {
                self.skip_block(&block.bytes)
            };
        }
        // Удержания, закрытые паузой, могли сменить держателей ожиданий.
        self.locks.settle(self.lock_frontier());
        self.ingest_thread_names(snapshot);
        changed |=
            self.thread_names_revision != names_before || self.control.revision() != control_before;
        if changed {
            self.generation += 1;
        }
        changed
    }

    /// Поставить принятые потери на место — по времени возобновления, равные
    /// в порядке приёма. Один раз на порцию: блоки идут поток за потоком, и
    /// вставка каждой сдвигала бы все потери следующих потоков (квадрат).
    fn sort_gaps(&mut self) {
        let Some(new) = self.gaps.get(self.gaps_sorted..) else {
            return;
        };
        let Some(first) = new.iter().map(|g| g.to_ns).min() else {
            return;
        };
        let sorted = self.gaps_sorted;
        self.gaps_sorted = self.gaps.len();
        let at = self.gaps[..sorted].partition_point(|g| g.to_ns <= first);
        if self.gaps[at..].is_sorted_by_key(|g| g.to_ns) {
            return;
        }
        #[cfg(test)]
        {
            self.gap_moves += self.gaps.len() - at;
        }
        // Сортировка устойчивая и сливает готовые отрезки.
        Arc::make_mut(&mut self.gaps)[at..].sort_by_key(|g| g.to_ns);
    }

    /// Системный блок на паузе: всё, кроме событий во времени (они
    /// растянули бы замершую историю). `true` — что-то принято.
    fn ingest_definitions(&mut self, block: &[u8]) -> bool {
        let Ok(reader) = self.block_reader(block) else {
            self.integrity.malformed_records = self.integrity.malformed_records.saturating_add(1);
            return false;
        };
        let info = self.info.as_deref().cloned().unwrap_or_default();
        let mut changed = false;
        for record in reader {
            let Ok(record) = record else {
                self.integrity.malformed_records =
                    self.integrity.malformed_records.saturating_add(1);
                break;
            };
            match record {
                Record::DefCallsite { .. }
                | Record::DefThread { .. }
                | Record::ThreadRename { .. }
                | Record::DefPlot { .. }
                | Record::AppInfo { .. }
                | Record::CaptureIntegrity { .. }
                | Record::ClockCalib { .. }
                | Record::DefModule { .. }
                | Record::DefCallstack { .. } => {
                    self.apply(None, &info, record);
                    changed = true;
                }
                // Перезапуск учёта на паузе: освобождения после него
                // выброшены — отметка выброса, перезапуск — перед
                // следующей партией.
                Record::MemSampleMark { tick, .. } => {
                    self.mem.note_skipped(info.ticks_to_ns(tick));
                }
                Record::Unknown { kind, payload } => {
                    // Состояния колсайтов и настройки записи — без отметки
                    // во времени.
                    if let Some(record) = crate::control::ControlRecord::decode(kind, payload) {
                        self.control.apply(record, &info);
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        changed
    }

    /// Блок потока на паузе: события выбрасываются, дорожка помнит `seq`
    /// и закрывает открытые зоны; `ThreadExit` помечает дорожку
    /// завершённой (без отметки во времени: удержания блокировок и зоны
    /// закрываются последним известным моментом). `true` — зоны закрыты
    /// или поток завершён.
    fn skip_block(&mut self, block: &[u8]) -> bool {
        let Ok(reader) = self.block_reader(block) else {
            return false;
        };
        let header = reader.header();
        let mut changed = false;
        let info = self.info.as_deref().cloned().unwrap_or_default();
        // Блок может быть у потока последним: о потере больше ничто не
        // скажет. Поток без дорожки держал так же, как и остальные.
        if header.stream_id != 0 {
            let last = crate::format::BlockMeta::scan(block).last_tick;
            let first = info.ticks_to_ns(header.base_tick);
            let from = match self.lane_of.get(&header.stream_id) {
                Some(&lane) => self.lanes[lane].last_ns,
                None if header.seq == 0 => first,
                // Держать мог и между выброшенными блоками.
                None => self.locks.lost_until(header.stream_id).unwrap_or(0),
            };
            let to = info.ticks_to_ns(last.max(header.base_tick));
            self.locks.note_lost(header.stream_id, from, to.max(from));
        }
        if let Some(&lane) = self.lane_of.get(&header.stream_id) {
            // `seq` — вне дорожки: дорожка без открытых зон остаётся
            // общей со снимком.
            self.skipped_seq
                .insert(header.stream_id, header.seq.saturating_add(1));
            let (thread, t) = (self.lanes[lane].thread_id, self.lanes[lane].last_ns);
            if self.lanes[lane].open > 0 {
                self.close_from(lane, 0, t);
                changed = true;
            }
            // События потока выброшены: открытые удержания — «конец
            // потерян» в последний известный момент, начатые ожидания
            // забыты (их «захвачена» выброшена — иначе ожидание до паузы
            // склеилось бы с захватом после неё).
            changed |= self.locks.on_loss(thread, t);
        }
        // `ThreadExit` — последняя запись блока выхода; на испорченной
        // записи разбор блока прекращается. Выброшенные события памяти —
        // живое множество больше не точно: перезапуск учёта перед
        // следующей партией.
        for record in reader {
            let stream_id = match record {
                Ok(Record::ThreadExit { stream_id }) => stream_id,
                Ok(
                    Record::MemAlloc { tick, .. }
                    | Record::MemFree { tick, .. }
                    | Record::MemRealloc { tick, .. },
                ) => {
                    self.mem.note_skipped(info.ticks_to_ns(tick));
                    changed = true;
                    continue;
                }
                Ok(
                    ref record @ (Record::LockObtain {
                        tick,
                        lock,
                        instance,
                        ..
                    }
                    | Record::LockRelease {
                        tick,
                        lock,
                        instance,
                        ..
                    }),
                ) => {
                    let released = matches!(record, Record::LockRelease { .. });
                    let (key, t) = (LockKey { lock, instance }, info.ticks_to_ns(tick));
                    self.locks.skip(header.stream_id, key, t, released);
                    continue;
                }
                Ok(_) => continue,
                Err(_) => break,
            };
            let Some(&lane) = self.lane_of.get(&stream_id) else {
                continue;
            };
            if self.lanes[lane].exited {
                continue;
            }
            let (thread, t) = (self.lanes[lane].thread_id, self.lanes[lane].last_ns);
            self.locks.on_exit(thread, t);
            self.close_lane(lane);
            changed = true;
        }
        changed
    }

    fn ingest_tables(&mut self, snapshot: &Snapshot) {
        self.set_info(&snapshot.info);
        // Колсайты процесса берём таблицей (строки `'static`, без копий);
        // записи `DefCallsite` в системном блоке тогда уже известны.
        let known = self.locations.len();
        if snapshot.locations.len() > known {
            Arc::make_mut(&mut self.locations).extend_from_slice(&snapshot.locations[known..]);
            self.touch_locations(false);
        }
        for (id, def) in snapshot.plots.iter() {
            self.plot_defs.insert(id.raw(), *def);
        }
    }

    fn ingest_thread_names(&mut self, snapshot: &Snapshot) {
        // Имена из таблицы — после блоков: порядок дорожек задают блоки,
        // а таблица чинит имена, если системные блоки потерялись.
        for t in snapshot.threads.iter() {
            if let Some(&lane) = self.lane_of.get(&t.stream_id) {
                // Без изменений дорожку не трогать: она общая со снимками.
                let l = &self.lanes[lane];
                let rename = !t.name.is_empty() && l.name != t.name;
                if l.os_tid == t.os_tid && !rename {
                    continue;
                }
                let l = self.lane_mut(lane);
                l.os_tid = t.os_tid;
                if rename {
                    l.name = Arc::clone(&t.name);
                    l.touch_name();
                    self.touch_thread_names();
                }
            }
        }
    }

    /// Принять байты потока: файл/поток с заголовком (`STREAM_MAGIC`) или
    /// кадры без заголовка. Сегменты LZ4 распаковываются, индекс файла
    /// даёт пользовательские аннотации; файл без футера (крах записи)
    /// читается до последнего целого кадра, испорченный сегмент
    /// пропускается ([`Integrity::malformed_records`]). Туда же — обрыв:
    /// посреди кадра или, у сохранённой истории, до футера.
    ///
    /// # Errors
    ///
    /// Ошибка формата заголовка или обрыв кадра. Всё, что разобрано до
    /// неё, уже принято.
    pub fn ingest_stream(&mut self, bytes: &[u8]) -> Result<(), FormatError> {
        self.ingest_stream_while(bytes, |_| true).map(|_| ())
    }

    /// Принимать файл, пока callback после каждого блока возвращает true.
    /// [`Capture::gaps`] до конца приёма — в порядке блоков, не времени.
    /// Bulk-учёт всегда завершается, даже при остановке или битом хвосте.
    /// `false` — остановка потребителем; частичная модель остаётся в self.
    ///
    /// # Errors
    ///
    /// Ошибка заголовка или внешнего кадра; принятый префикс сохраняется.
    pub fn ingest_stream_while(
        &mut self,
        bytes: &[u8],
        mut keep_going: impl FnMut(&Self) -> bool,
    ) -> Result<bool, FormatError> {
        let mut base = 0;
        if bytes.starts_with(&STREAM_MAGIC) {
            let (info, used) = StreamInfo::decode(bytes)?;
            self.set_info(&Arc::new(info));
            base = used;
        }
        let mut end = bytes.len();
        let footer = read_footer(bytes).filter(|f| f.index_offset >= base);
        if let Some(f) = footer {
            end = f.index_offset;
        }
        let mut scratch = Vec::new();
        self.loading = true;
        self.saved_history = false;
        self.damaged = false;
        let mut index_seen = None;
        // Файл идёт поток за потоком: рубежа уточнения держателей нет —
        // один проход по полной истории в конце.
        self.locks.begin_bulk();
        // Память — одной партией на весь файл: после сортировки порядок
        // окончателен.
        self.mem.set_bulk(true);
        let result = scan_stream_while(&bytes[base..end], &mut scratch, |item| match item {
            StreamItem::Block { bytes, .. } => {
                self.ingest_block_inner(bytes);
                keep_going(self)
            }
            StreamItem::Index { bytes, .. } => {
                index_seen = FileIndex::decode(bytes).ok();
                true
            }
            StreamItem::Corrupt { .. } => {
                self.damaged = true;
                self.integrity.malformed_records =
                    self.integrity.malformed_records.saturating_add(1);
                keep_going(self)
            }
        });
        self.loading = false;
        // Сохранённая история идёт поток за потоком: обрыв и остановка
        // потребителем оставляют её без целых потоков, хотя каждый
        // принятый кадр цел. Событий за индексом нет — испорченный футер
        // отнял не их.
        let stopped = matches!(result, Ok(false));
        let unfinished = self.saved_history && (stopped || footer.is_none());
        self.damaged |= unfinished && (stopped || index_seen.is_none());
        // Кадр не прочёлся, а файл закончен: за ним было ещё что-то. У
        // записи как есть без футера это просто её конец.
        self.damaged |= result.is_err() && footer.is_some();
        self.cut |= self.damaged;
        let torn = unfinished || result == Err(FormatError::Truncated);
        // Отметка файла без счёта порчи (бит `SavedHistory`) — тоже порча.
        if torn || self.cut && self.integrity.malformed_records == 0 {
            self.integrity.malformed_records = self.integrity.malformed_records.saturating_add(1);
        }
        self.sort_gaps();
        self.locks.end_bulk(self.cut.then_some(self.end_ns));
        self.flush_mem(true);
        self.mem.set_bulk(false);
        if !stopped {
            let index = match footer {
                Some(f) => {
                    let at = f.index_offset + crate::format::FRAME_HEADER_BYTES;
                    bytes
                        .get(at..at + f.index_len)
                        .and_then(|b| FileIndex::decode(b).ok())
                }
                None => index_seen,
            };
            if let Some(index) = index {
                let info = self.info.as_deref().cloned().unwrap_or_default();
                let annotations = Arc::make_mut(&mut self.annotations);
                for a in index.annotations {
                    annotations.push(Annotation {
                        start_ns: info.ticks_to_ns(a.start_tick),
                        end_ns: info.ticks_to_ns(a.end_tick),
                        color: a.color,
                        text: a.text,
                        thread_id: 0,
                        user: true,
                    });
                }
                annotations.sort_by_key(|a| a.start_ns);
            }
        }
        self.generation += 1;
        result
    }

    /// Принять один wire-блок (сообщение транспорта) — часть слива:
    /// события памяти применяются до водяного знака (см.
    /// [`Capture::settle_ns`]). Транспорт, знающий границы сливов
    /// продюсера, отмечает их [`Capture::begin_batch`]. Блокировки
    /// длинного слива видны порциями: последние — после границы, в
    /// [`Capture::snapshot`] и в сохранённом файле.
    pub fn ingest_block(&mut self, block: &[u8]) {
        self.locks.begin_part();
        self.ingest_block_inner(block);
        self.sort_gaps();
        self.flush_mem(false);
        self.locks
            .end_part(self.lock_frontier(), locks::AfterPart::Unknown);
    }

    /// Граница **целых сливов**: всё принятое до вызова — целые сливы
    /// продюсера (все кольца слиты на один момент), следующий блок
    /// начинает новый слив. Для транспорта, принимающего блоками
    /// ([`Capture::ingest_block`]) и знающего границы сливов (например, по
    /// флагу «конец слива» сообщения); [`Capture::ingest`] слива с
    /// [`Snapshot::whole_flush`] отмечает её сам.
    ///
    /// Память: отложенные события применяются все (водяной знак не
    /// нужен), рубеж сирот и повторов поднимается до конца истории два
    /// целых слива назад — молчащий поток его не держит. Блокировки: тот
    /// же рубеж делает держателей ожиданий окончательными, а блоки,
    /// принятые с прошлой границы, видны все.
    pub fn begin_batch(&mut self) {
        self.end_whole_batch();
        self.locks.settle(self.lock_frontier());
    }

    /// Рубеж приёма по целым сливам: всё, что раньше конца истории два
    /// целых слива назад, уже слито со всех потоков; без границ сливов —
    /// «конец − [`Capture::settle_ns`]».
    fn batch_frontier(&self) -> u64 {
        self.mem_batches[0].max(self.end_ns.saturating_sub(self.settle_ns))
    }

    /// Рубеж держателей блокировок. Границы сливов известны — только по
    /// ним: слив может быть длиннее окна [`Capture::settle_ns`], и конец
    /// истории ничего не говорит о потоках, чьи блоки ещё не пришли.
    /// Неизвестны — окно или наименьший последний момент живых потоков:
    /// удержание, начатое раньше, уже принято (кроме потока, которого
    /// среди дорожек ещё нет).
    fn lock_frontier(&self) -> u64 {
        if self.batched {
            return self.mem_batches[0];
        }
        if !self.locks.has_pending() {
            return 0;
        }
        let lanes = self.lanes.iter().filter(|l| !l.exited);
        let lanes = lanes.map(|l| l.last_ns).min().unwrap_or(u64::MAX);
        self.batch_frontier().max(lanes)
    }

    /// Конец целого слива: рубеж памяти по целым сливам, всё отложенное —
    /// в историю.
    fn end_whole_batch(&mut self) {
        self.mem_batches = [self.mem_batches[1], self.mem_batches[2], self.end_ns];
        self.batched = true;
        self.flush_mem(true);
    }

    /// Окно ожидания отстающих потоков при приёме памяти, нс (по умолчанию
    /// [`DEFAULT_SETTLE_NS`] = 2 с).
    ///
    /// При приёме частями (без границ целых сливов) события памяти
    /// применяются до **водяного знака** — наименьшего «последнего
    /// момента» потоков, писавших за последние `settle_ns` от конца
    /// истории (блоки потока идут по порядку: раньше этого момента от них
    /// ничего не придёт), но не ниже «конец − `settle_ns`»; новее ждут
    /// ([`crate::MemTrack::pending_len`]). Так же **рубеж** (освобождение
    /// без выделения — окончательно «неизвестный адрес», повтор адреса —
    /// потерянное освобождение) не ниже «конец − `settle_ns`»: поток,
    /// отстающий в доставке больше окна, может дать ложную сироту;
    /// молчащий поток не держит ни знак, ни рубеж дольше окна. Время — по
    /// данным (конец истории), не по часам приёма: простаивающий приём
    /// ничего не ждёт и ничего не опрашивает.
    #[must_use]
    pub const fn settle_ns(&self) -> u64 {
        self.settle_ns
    }

    /// Задать [`Capture::settle_ns`] (0 — не ждать: знак и рубеж — конец
    /// истории).
    pub fn set_settle_ns(&mut self, ns: u64) {
        self.settle_ns = ns;
    }

    /// Предел числа событий памяти в истории (по умолчанию
    /// [`DEFAULT_MEM_MAX_EVENTS`]; `None` — без предела). Отдельный от
    /// [`Retention::max_zones`]: при превышении [`Capture::enforce`]
    /// срезает **только** память (события и точки рядов раньше среза;
    /// живое множество остаётся), зоны, кадры и сообщения не страдают —
    /// событий памяти на порядки больше, чем зон (VectRE RV-F4: вес
    /// событий памяти в общем пределе уносил из истории зоны). Срез
    /// гистерезисный (до 95 %); `Some(0)` — не хранить событий памяти. Настройка переживает [`Capture::clear`].
    #[must_use]
    pub const fn mem_max_events(&self) -> Option<usize> {
        self.mem_max_events
    }

    /// Задать [`Capture::mem_max_events`].
    pub fn set_mem_max_events(&mut self, max: Option<usize>) {
        self.mem_max_events = max;
    }

    /// Применить отложенные события памяти до водяного знака (`whole` —
    /// все: граница целых сливов, файл). Рубеж — конец истории два целых
    /// слива назад, не ниже «конец − `settle_ns`» (см.
    /// [`Capture::settle_ns`]); на границе целых сливов — ещё и не ниже
    /// наименьшего последнего момента живых потоков (все известные потоки
    /// слиты до него). Частями — без него: блок потока, которого ещё нет
    /// среди дорожек (поток появился в этом сливе), может прийти позже со
    /// временем раньше этого минимума.
    fn flush_mem(&mut self, whole: bool) {
        let floor = self.end_ns.saturating_sub(self.settle_ns);
        let batches = self.batch_frontier();
        let (mut all, mut recent) = (u64::MAX, u64::MAX);
        for l in self.lanes.iter().filter(|l| !l.exited) {
            all = all.min(l.last_ns);
            // Дорожка без событий (объявлена `DefThread`, блоков ещё нет) —
            // «пишущая» с момента появления: её первый блок может быть
            // старше знака.
            let active = if l.last_ns == 0 {
                self.lane_born.get(&l.thread_id).copied().unwrap_or(0)
            } else {
                l.last_ns
            };
            if active >= floor {
                recent = recent.min(l.last_ns);
            }
        }
        let watermark = if whole { u64::MAX } else { recent.max(floor) };
        let lanes = if whole { all } else { 0 };
        let frontier = lanes.max(batches);
        self.mem.flush(watermark, frontier);
    }

    /// Колсайт зоны события памяти: заданный явно (`explicit` ≠ 0 —
    /// сохранённая история), иначе самая внутренняя открытая зона потока.
    fn block_reader<'b>(&self, block: &'b [u8]) -> Result<BlockReader<'b>, FormatError> {
        let minor = self
            .info
            .as_deref()
            .map_or(crate::format::FORMAT_MINOR, |i| i.minor);
        BlockReader::new(block).map(|r| r.with_minor(minor))
    }

    fn zone_of(&self, lane: Option<usize>, explicit: u32) -> LocationId {
        if explicit != 0 {
            return LocationId::from_raw(explicit);
        }
        lane.map_or(LocationId::NONE, |l| self.open_callsite(l))
    }

    /// Колсайт самой внутренней открытой зоны дорожки (`NONE` — вне зон).
    fn open_callsite(&self, lane: usize) -> LocationId {
        let l = &self.lanes[lane];
        l.open
            .checked_sub(1)
            .and_then(|d| l.depths.get(d))
            .and_then(|z| z.last())
            .map_or(LocationId::NONE, |z| z.location)
    }

    /// События блокировок потока дорожки между его последним моментом и
    /// `next` (начало нового блока) потеряны.
    fn note_locks_lost(&mut self, lane: usize, next: u64) {
        let l = &self.lanes[lane];
        let (thread, from) = (l.thread_id, l.last_ns);
        // Дорожки не было, а о потере известно от паузы: прежнее уже учтено.
        let known = if l.next_seq.is_none() {
            self.locks.lost_until(thread)
        } else {
            None
        };
        let from = known.unwrap_or(from);
        self.locks.note_lost(thread, from, next.max(from));
    }

    /// Остаток блока потока не прочёлся: события до его следующего блока
    /// потеряны, хотя номера блоков идут подряд.
    fn note_torn_block(&mut self, lane: usize, header: &crate::format::BlockHeader) {
        let (thread, t) = (self.lanes[lane].thread_id, self.lanes[lane].last_ns);
        self.locks.on_loss(thread, t);
        self.skipped_seq
            .insert(header.stream_id, header.seq.saturating_add(1));
    }

    fn ingest_block_inner(&mut self, block: &[u8]) {
        let Ok(reader) = self.block_reader(block) else {
            self.damaged = true;
            self.integrity.malformed_records = self.integrity.malformed_records.saturating_add(1);
            return;
        };
        let header = reader.header();
        let info = self.info.as_deref().cloned().unwrap_or_default();
        let lane = if header.stream_id == 0 {
            None
        } else {
            let lane = self.lane_index(header.stream_id, "");
            // Разрыв `seq` — блоки потеряны в транспорте: состояние стека
            // неизвестно, открытые зоны закрываем незавершёнными.
            let skipped = self.skipped_seq.remove(&header.stream_id);
            // Первый принятый блок потока — не первый у производителя: что было
            // раньше, неизвестно.
            let late = self.lanes[lane].next_seq.is_none() && header.seq > 0;
            let expected = skipped.or(self.lanes[lane].next_seq);
            let hole = late || expected.is_some_and(|e| header.seq > e);
            // Писатель истории нумерует блоки подряд.
            self.damaged |= hole && self.saved_history;
            // Потерянное до сохранения файл уже назвал — точнее.
            let dropped = header.dropped_before > 0 && !self.locks.losses_loaded();
            if hole || skipped.is_some() || dropped {
                self.note_locks_lost(lane, info.ticks_to_ns(header.base_tick));
            }
            let l = self.lanes[lane].get_mut();
            if let Some(expected) = skipped.or(l.next_seq)
                && header.seq > expected
            {
                self.integrity.lost_blocks = self
                    .integrity
                    .lost_blocks
                    .saturating_add(header.seq - expected);
                let t = l.last_ns;
                self.close_from(lane, 0, t);
                self.locks.on_loss(header.stream_id, t);
                self.note_locks_lost(lane, info.ticks_to_ns(header.base_tick));
                // Память: выделения и освобождения потока в потерянных
                // блоках неизвестны.
                let hi = t.max(info.ticks_to_ns(header.base_tick));
                self.mem
                    .push_loss(header.stream_id, t, hi, 0, header.seq - expected);
            }
            self.lane_mut(lane).next_seq = Some(header.seq.saturating_add(1));
            if header.dropped_before > 0 {
                let t = self.lanes[lane].last_ns;
                self.locks.on_loss(header.stream_id, t);
                let hi = t.max(info.ticks_to_ns(header.base_tick));
                self.mem
                    .push_loss(header.stream_id, t, hi, header.dropped_before, 0);
                let l = self.lanes[lane].get_mut();
                l.dropped = l.dropped.saturating_add(header.dropped_before);
                self.integrity.dropped_events = self
                    .integrity
                    .dropped_events
                    .saturating_add(header.dropped_before);
            }
            Some(lane)
        };
        for record in reader {
            let record = match record {
                Ok(record) => record,
                Err(_) => {
                    self.integrity.malformed_records =
                        self.integrity.malformed_records.saturating_add(1);
                    self.damaged = true;
                    if let Some(lane) = lane {
                        self.note_torn_block(lane, &header);
                    }
                    break;
                }
            };
            // Горячий путь — начало и конец зоны потока (почти все записи
            // блока): прямо здесь, без общего `apply`. Он разросся
            // (блокировки, служебные записи) и перестал встраиваться, а
            // вызов на каждую запись с повторной проверкой дорожки стоил
            // заметной доли приёма.
            if let Some(lane) = lane {
                match record {
                    Record::ZoneBegin {
                        tick,
                        callsite,
                        text: None,
                        text_status: TextStatus::Available,
                        value: None,
                        color: None,
                        callstack: 0,
                    } => {
                        let t = self.stamp(lane, info.ticks_to_ns(tick));
                        self.begin(
                            lane,
                            t,
                            callsite,
                            None,
                            None,
                            None,
                            CallstackId::NONE,
                            TextStatus::Available,
                        );
                        continue;
                    }
                    Record::ZoneEnd { tick, unterminated } if self.lanes[lane].open > 0 => {
                        let t = self.stamp(lane, info.ticks_to_ns(tick));
                        self.close_top(lane, t, unterminated);
                        continue;
                    }
                    _ => {}
                }
            }
            self.apply(lane, &info, record);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn apply(&mut self, lane: Option<usize>, info: &StreamInfo, record: Record<'_>) {
        let thread = lane.map_or(0, |l| self.lanes[l].thread_id);
        match record {
            Record::ZoneBegin {
                tick,
                callsite,
                text,
                text_status,
                value,
                color,
                callstack,
            } => {
                if let Some(lane) = lane {
                    let t = self.stamp(lane, info.ticks_to_ns(tick));
                    let stack = CallstackId(callstack);
                    self.begin(lane, t, callsite, text, value, color, stack, text_status);
                }
            }
            Record::ZoneEnd { tick, unterminated } => {
                if let Some(lane) = lane {
                    let t = self.stamp(lane, info.ticks_to_ns(tick));
                    if self.lanes[lane].open == 0 {
                        self.integrity.unmatched_ends =
                            self.integrity.unmatched_ends.saturating_add(1);
                    } else {
                        self.close_top(lane, t, unterminated);
                    }
                }
            }
            Record::ZoneText { text } => {
                if let Some(lane) = lane
                    && let Some(depth) = self.lanes[lane].open.checked_sub(1)
                    && self.lane_mut(lane).append_text(depth, text).is_err()
                {
                    self.integrity.text_storage_losses =
                        self.integrity.text_storage_losses.saturating_add(1);
                }
            }
            Record::ZoneValue { value } => {
                if let Some(lane) = lane
                    && let Some(depth) = self.lanes[lane].open.checked_sub(1)
                    && let Some(extra) = self.lanes[lane].get_mut().extra_mut(depth)
                {
                    extra.value = Some(value);
                }
            }
            Record::ZoneColor { color } => {
                if let Some(lane) = lane
                    && let Some(depth) = self.lanes[lane].open.checked_sub(1)
                    && let Some(extra) = self.lanes[lane].get_mut().extra_mut(depth)
                {
                    extra.color = Some(color);
                }
            }
            Record::FrameMark { tick, frame_set } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                if let Some(i) = self.frame_set_index(frame_set, false) {
                    self.frames[i].push_mark(t, thread);
                }
            }
            Record::FrameStart { tick, frame_set } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                if let Some(i) = self.frame_set_index(frame_set, true) {
                    self.frames[i].push_start(t, thread);
                }
            }
            Record::FrameEnd { tick, frame_set } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                if let Some(i) = self.frame_set_index(frame_set, true) {
                    self.frames[i].push_end(t);
                }
            }
            Record::Plot {
                tick,
                plot,
                value,
                counter,
            } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                let kind = if counter {
                    SeriesKind::Counter
                } else {
                    SeriesKind::Plot
                };
                self.push_series(plot, kind, t, value, thread);
            }
            Record::Message {
                tick,
                level,
                color,
                text,
                text_status,
                callsite,
                callstack,
            } => {
                if let Some(lane) = lane {
                    let t = self.stamp(lane, info.ticks_to_ns(tick));
                    let l = self.lanes[lane].get_mut();
                    let span = if text_status == TextStatus::Unavailable {
                        self.integrity.text_storage_losses =
                            self.integrity.text_storage_losses.saturating_add(1);
                        lane::TextSpan::MISSING
                    } else {
                        match l.push_message_text(text) {
                            Ok(span) => span,
                            Err(_) => {
                                self.integrity.text_storage_losses =
                                    self.integrity.text_storage_losses.saturating_add(1);
                                lane::TextSpan::MISSING
                            }
                        }
                    };
                    l.prepare_message_append();
                    l.messages.push(MessageEvent {
                        time_ns: t,
                        location: callsite,
                        level,
                        color,
                        // Испорченный id (больше `u32`) — без стека.
                        callstack: CallstackId(u32::try_from(callstack).unwrap_or(0)),
                        text: span,
                    });
                    l.touch_messages();
                }
            }
            Record::Annotation {
                tick,
                end_tick,
                color,
                text,
            } => {
                // Интервал задал вызвавший — это не момент записи: он может
                // быть в прошлом и в будущем. Время дорожки, рубежи приёма
                // и возраст истории не двигает, а видимый диапазон — да.
                let start = info.ticks_to_ns(tick);
                let end = info.ticks_to_ns(end_tick).max(start);
                if !self.has_time || end >= self.start_ns {
                    self.annotations_start_ns = self.annotations_start_ns.min(start);
                }
                self.annotations_end_ns = self.annotations_end_ns.max(end);
                self.add_annotation(Annotation {
                    start_ns: start,
                    end_ns: end,
                    color,
                    text: text.to_owned(),
                    thread_id: thread,
                    user: false,
                });
            }
            Record::DefCallsite { id, location } => {
                let Some(index) = id.index() else { return };
                if index >= self.locations.len() {
                    // Защита от мусора: id не может быть сильно больше
                    // числа уже известных колсайтов.
                    if index >= MAX_CALLSITE_INDEX || index >= self.locations.len() + CALLSITE_SLACK
                    {
                        self.integrity.malformed_records =
                            self.integrity.malformed_records.saturating_add(1);
                        return;
                    }
                    let locations = Arc::make_mut(&mut self.locations);
                    locations.resize(index + 1, Location::new("?", "", 0, ""));
                    locations[index] = location;
                    self.touch_locations(false);
                } else if self.locations[index].name == "?" && self.locations[index] != location {
                    Arc::make_mut(&mut self.locations)[index] = location;
                    self.touch_locations(true);
                }
            }
            Record::DefThread {
                stream_id,
                os_tid,
                name,
                ..
            } => {
                let lane = self.lane_index(stream_id, name);
                let l = &self.lanes[lane];
                let rename = !name.is_empty() && l.name.as_ref() != name;
                if l.os_tid != os_tid || rename {
                    let l = self.lane_mut(lane);
                    l.os_tid = os_tid;
                    if rename {
                        l.name = Arc::from(name);
                        l.touch_name();
                        self.touch_thread_names();
                    }
                }
            }
            Record::ThreadRename { stream_id, name } => {
                let lane = self.lane_index(stream_id, name);
                if !name.is_empty() && self.lanes[lane].name.as_ref() != name {
                    let l = self.lane_mut(lane);
                    l.name = Arc::from(name);
                    l.touch_name();
                    self.touch_thread_names();
                }
            }
            Record::DefPlot { id, def } => {
                self.plot_defs.insert(id.raw(), def);
            }
            Record::CaptureIntegrity { totals } => {
                let lost = [
                    totals.dropped_events,
                    totals.lost_blocks,
                    totals.transport_dropped_blocks,
                ];
                if lost != [0; 3] {
                    self.locks.note_lost_somewhere(self.end_ns);
                }
                self.integrity.merge_saved(totals);
            }
            // Записи сохранения: только в системном потоке файла. Живой поток
            // их не пишет — там это порча, и верить ей нельзя.
            Record::SavedHistory { .. } | Record::LockLosses { .. }
                if !self.loading || lane.is_some() => {}
            Record::SavedHistory { cut, since_tick } => {
                self.saved_history = true;
                self.cut |= cut;
                let cut_ns = match since_tick {
                    0 => 0,
                    t => info.ticks_to_ns(t),
                };
                self.locks.load_saved(cut_ns);
            }
            // Без отметки истории места шли после событий и до конца файла
            // могли не дойти: такой файл — как без них.
            Record::LockLosses { .. } if !self.saved_history => {}
            Record::LockLosses { stream_id, spans } => {
                let ns = |t| info.ticks_to_ns(t);
                let spans = spans.iter().map(|(from, to)| (ns(from), ns(to)));
                self.locks.load_lost(stream_id, spans);
            }
            Record::AppInfo { text } => {
                if !self.app_info.iter().any(|t| t == text) {
                    Arc::make_mut(&mut self.app_info).push(text.to_owned());
                }
            }
            Record::ClockCalib { tick, os_ns } => {
                if self.clock_calib.last().is_none_or(|&(t, _)| t < tick) {
                    Arc::make_mut(&mut self.clock_calib).push((tick, os_ns));
                }
            }
            Record::Gap {
                stream_id,
                from_tick,
                to_tick,
                events,
                open_depth,
                ..
            } => {
                let lane = lane.unwrap_or_else(|| self.lane_index(stream_id, ""));
                let t = self.stamp(lane, info.ticks_to_ns(to_tick));
                let gap = GapEvent {
                    thread_id: self.lanes[lane].thread_id,
                    from_ns: info.ticks_to_ns(from_tick).min(t),
                    to_ns: t,
                    events,
                };
                // По порядку — в конце приёма ([`Capture::sort_gaps`]).
                Arc::make_mut(&mut self.gaps).push(gap);
                // «Отпущена» могла потеряться: открытые удержания потока —
                // до начала потери (пришедшее потом «отпущена» продлит).
                self.locks.on_loss(gap.thread_id, gap.from_ns);
                self.locks.note_lost(gap.thread_id, gap.from_ns, t);
                // Открытые у нас зоны глубже, чем у производителя, свой
                // конец потеряли.
                self.close_from(lane, usize::from(open_depth.unwrap_or(0)), t);
                let l = self.lanes[lane].get_mut();
                for d in 0..l.open {
                    if let Some(z) = l.depths.get_mut(d).and_then(|v| v.last_mut()) {
                        z.mark_gap();
                    }
                }
            }
            Record::Unknown { kind, payload } => {
                if let Some(record) = crate::control::ControlRecord::decode(kind, payload) {
                    // Смена состояния — событие во времени (как отметка
                    // кадра). Снимок состояния, настройки и агрегат
                    // фильтра — сведения, диапазон истории не расширяют.
                    if let crate::control::ControlRecord::CallsiteState { tick, reason, .. } =
                        record
                        && reason != crate::control::StateReason::Snapshot
                    {
                        self.stamp_opt(lane, info.ticks_to_ns(tick));
                    }
                    self.control.apply(record, info);
                }
            }
            Record::LockWait {
                tick,
                lock,
                instance,
                callstack,
            } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                self.locks.wait_stacked(
                    thread,
                    LockKey { lock, instance },
                    t,
                    CallstackId(callstack),
                );
            }
            Record::LockMark {
                lock,
                instance,
                site,
                ..
            } => self.locks.mark(thread, LockKey { lock, instance }, site),
            Record::LockObtain {
                tick,
                lock,
                instance,
                shared,
            } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                self.locks
                    .obtain(thread, LockKey { lock, instance }, t, shared);
            }
            Record::LockRelease {
                tick,
                lock,
                instance,
                lost_end,
            } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                self.locks
                    .release_as(thread, LockKey { lock, instance }, t, lost_end);
            }
            Record::DropReport { .. } => {}
            Record::MemAlloc { tick, alloc } => {
                let t = info.ticks_to_ns(tick);
                match lane {
                    Some(lane) => {
                        let t = self.stamp(lane, t);
                        let zone = self.zone_of(Some(lane), alloc.zone);
                        let thread = if alloc.thread != 0 {
                            alloc.thread
                        } else {
                            thread
                        };
                        self.mem.push_alloc(t, thread, zone, &alloc, false);
                    }
                    // Системный поток: снимок живого выделения из-за начала
                    // истории (сохранение `.prof`) — в живое множество, без
                    // события и без расширения истории.
                    None => self.mem.push_alloc(
                        t,
                        alloc.thread,
                        LocationId::from_raw(alloc.zone),
                        &alloc,
                        true,
                    ),
                }
            }
            Record::MemFree {
                tick,
                ptr,
                space,
                zone,
            } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                let zone = self.zone_of(lane, zone);
                self.mem.push_free(t, thread, zone, ptr, space);
            }
            Record::MemRealloc { tick, realloc } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                let free_ns = info.ticks_to_ns(realloc.free_tick).min(t);
                let zone = self.zone_of(lane, realloc.zone);
                self.mem.push_realloc(t, free_ns, thread, zone, &realloc);
            }
            Record::MemSampleMark { tick, sample_bytes } => {
                self.mem.push_epoch(info.ticks_to_ns(tick), sample_bytes);
            }
            Record::MemLoss { tick, events } => {
                // Прореживание бэклога: только учёт памяти (блокировки и
                // зоны потока целы), окно потери — до конца убранного.
                let lo = lane.map_or(0, |l| self.lanes[l].last_ns);
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                self.mem.push_thinned(thread, lo.min(t), t, events);
            }
            Record::DefModule {
                id,
                base,
                size,
                path,
                identity,
            } => self.mem.define_module(id, base, size, path, identity),
            Record::DefCallstack { id, frames } => self.mem.define_callstack(id, frames.iter()),
            Record::ThreadExit { stream_id } => {
                let lane = lane.unwrap_or_else(|| self.lane_index(stream_id, ""));
                let (thread, t) = (self.lanes[lane].thread_id, self.lanes[lane].last_ns);
                self.locks.on_exit(thread, t);
                self.close_lane(lane);
            }
        }
    }

    fn set_info(&mut self, info: &Arc<StreamInfo>) {
        if self.info.is_none() {
            self.info = Some(Arc::clone(info));
        }
    }

    /// Точный ключ применённого CONTROL-состояния и доступных настроек записи.
    /// Дубликаты по wire bits не меняют ключ; независимые ветви требуют source id.
    #[must_use]
    pub fn control_revision(&self) -> (u64, u64) {
        self.control.revision()
    }

    /// Ключ имён потоков, кроме игнорируемого UI-потока; O(1), без обхода дорожек.
    /// Вычитание modulo сохраняет quiet при изменении только исключённого имени.
    pub(crate) fn thread_names_revision_except(&self, ignore: u32) -> (u64, u64) {
        let ignored = self.lane(ignore).map_or(0, |l| l.name_changes);
        (
            self.thread_names_revision.0,
            self.thread_names_revision.1.wrapping_sub(ignored),
        )
    }
    fn touch_thread_names(&mut self) {
        if let Some(next) = self.thread_names_revision.1.checked_add(1) {
            self.thread_names_revision.1 = next;
        } else {
            self.thread_names_revision = metadata::new_revision();
        }
    }

    fn lane_index(&mut self, thread_id: u32, name: &str) -> usize {
        if let Some(&index) = self.lane_of.get(&thread_id) {
            return index;
        }
        let name: Arc<str> = if name.is_empty() {
            Arc::from(format!("thread {thread_id}"))
        } else {
            Arc::from(name)
        };
        self.lanes.push(CowCell::Own(Lane::new(thread_id, name)));
        self.touch_thread_names();
        let index = self.lanes.len() - 1;
        self.lane_of.insert(thread_id, index);
        self.lane_born.insert(thread_id, self.end_ns);
        index
    }

    /// Набор кадров колсайта: по id, иначе по имени и виду (`frame_mark!()`
    /// в разных местах пишет в один набор «frame»). Набор другого вида —
    /// `None`.
    fn frame_set_index(&mut self, frame_set: LocationId, discontinuous: bool) -> Option<usize> {
        if let Some(&index) = self.frame_of.get(&frame_set.raw()) {
            return (self.frames[index].is_discontinuous() == discontinuous).then_some(index);
        }
        let name = self.location(frame_set).map(|l| l.name.clone());
        let same = self.frames.iter().position(|f| {
            f.is_discontinuous() == discontinuous
                && name.is_some()
                && self.location(f.location()).map(|l| &l.name) == name.as_ref()
        });
        let index = same.unwrap_or_else(|| {
            self.frames.push(FrameSet::new(frame_set, discontinuous));
            self.frames.len() - 1
        });
        self.frame_of.insert(frame_set.raw(), index);
        Some(index)
    }

    /// Время записи дорожки: монотонно по потоку (защита от TSC разных
    /// ядер и испорченных файлов).
    #[inline(always)]
    fn stamp(&mut self, lane: usize, t: u64) -> u64 {
        let l = self.lanes[lane].get_mut();
        let t = t.max(l.last_ns);
        l.last_ns = t;
        self.note_time(t)
    }

    #[inline]
    fn stamp_opt(&mut self, lane: Option<usize>, t: u64) -> u64 {
        match lane {
            Some(lane) => self.stamp(lane, t),
            None => self.note_time(t),
        }
    }

    #[inline(always)]
    fn note_time(&mut self, t: u64) -> u64 {
        if !self.has_time {
            self.has_time = true;
            self.start_ns = t;
        }
        self.end_ns = self.end_ns.max(t);
        t
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn begin(
        &mut self,
        lane: usize,
        t: u64,
        location: LocationId,
        text: Option<&str>,
        value: Option<ZoneValue>,
        color: Option<u32>,
        callstack: CallstackId,
        text_status: TextStatus,
    ) {
        let l = self.lanes[lane].get_mut();
        let depth = l.open;
        l.ensure_depth(depth);
        let mut zone = Zone::new(t, location);
        if let Some(active) = l.active_slot(location) {
            if *active > 0 {
                zone.mark_recursive();
            }
            *active = active.saturating_add(1);
        }
        let parent = match depth.checked_sub(1) {
            Some(d) => l.nodes[d].last().copied().unwrap_or(NO_NODE),
            None => NO_NODE,
        };
        let node = self.tree.child(parent, location, depth);
        l.depths[depth].push(zone);
        l.nodes[depth].push(node);
        if text.is_some()
            || value.is_some()
            || color.is_some()
            || callstack != CallstackId::NONE
            || text_status != TextStatus::Available
        {
            let mut stored_status = text_status;
            let span = if text_status == TextStatus::Unavailable {
                self.integrity.text_storage_losses =
                    self.integrity.text_storage_losses.saturating_add(1);
                Some(lane::TextSpan::MISSING)
            } else {
                if text_status == TextStatus::Incomplete {
                    self.integrity.text_storage_losses =
                        self.integrity.text_storage_losses.saturating_add(1);
                }
                text.map(|t| match l.push_text(t) {
                    Ok(span) => span,
                    Err(_) => {
                        self.integrity.text_storage_losses =
                            self.integrity.text_storage_losses.saturating_add(1);
                        stored_status = TextStatus::Unavailable;
                        lane::TextSpan::MISSING
                    }
                })
            };
            if let Some(extra) = l.extra_mut(depth) {
                extra.text = span;
                extra.text_status = stored_status;
                extra.value = value;
                extra.color = color;
                extra.callstack = callstack;
            }
        }
        l.open += 1;
        l.zone_count += 1;
        l.max_depth_seen = l.max_depth_seen.max(depth + 1);
        self.max_depth = self.max_depth.max(depth + 1);
        self.zone_count += 1;
    }

    /// Закрыть незавершёнными все открытые зоны глубже `depth`.
    fn close_from(&mut self, lane: usize, depth: usize, t: u64) {
        while self.lanes[lane].open > depth {
            self.close_top(lane, t, true);
        }
    }

    fn close_lane(&mut self, lane: usize) {
        let t = self.lanes[lane].last_ns;
        self.close_from(lane, 0, t);
        self.lane_mut(lane).exited = true;
    }

    #[inline]
    fn close_top(&mut self, lane: usize, t: u64, orphan: bool) {
        let l = self.lanes[lane].get_mut();
        if l.open == 0 {
            return;
        }
        l.open -= 1;
        let depth = l.open;
        let Some(zone) = l.depths.get_mut(depth).and_then(|v| v.last_mut()) else {
            return;
        };
        zone.end_ns = t.max(zone.start_ns);
        if orphan {
            zone.mark_orphan();
            self.integrity.orphan_zones = self.integrity.orphan_zones.saturating_add(1);
        }
        let zone = *zone;
        let duration = zone.end_ns - zone.start_ns;
        let self_ns = duration.saturating_sub(zone.child_ns);
        if let Some(active) = l.active_slot(zone.location) {
            *active = active.saturating_sub(1);
        }
        if let Some(sums) = l.sums.get_mut(depth) {
            sums.on_close(zone.start_ns, zone.end_ns, l.depths[depth].view());
        }
        if let Some(&node) = l.nodes.get(depth).and_then(|v| v.last()) {
            self.tree.add(node, duration, self_ns);
        }
        if depth > 0
            && let Some(parent) = l.depths.get_mut(depth - 1).and_then(|v| v.last_mut())
        {
            parent.child_ns = parent.child_ns.saturating_add(duration);
        }
        let total = if zone.is_recursive() { 0 } else { duration };
        if let Some(acc) = self.total_acc(zone.location) {
            acc.add(duration, total, self_ns);
        }
    }

    fn total_acc(&mut self, location: LocationId) -> Option<&mut Acc> {
        let index = location.index()?;
        if index >= self.totals.len() {
            if index >= MAX_CALLSITE_INDEX || index >= self.locations.len() + CALLSITE_SLACK {
                return None;
            }
            self.totals.resize_with(index + 1, CowCell::default);
        }
        self.totals.get_mut(index).map(CowCell::get_mut)
    }

    fn push_series(&mut self, location: LocationId, kind: SeriesKind, t: u64, v: f64, thread: u32) {
        let index = match self.series_of.get(&location.raw()) {
            Some(&index) => index,
            None => {
                // Ряд — по имени и виду: один ряд из разных мест раскрытия.
                let name = self.location(location).map(|l| l.name.clone());
                let same = self.series.iter().position(|s| {
                    s.kind() == kind
                        && name.is_some()
                        && self.location(s.location()).map(|l| &l.name) == name.as_ref()
                });
                let index = same.unwrap_or_else(|| {
                    self.series.push(Series::new(location, kind));
                    self.series.len() - 1
                });
                self.series_of.insert(location.raw(), index);
                index
            }
        };
        self.series[index].push(t, v, thread);
    }

    // ── Удержание ───────────────────────────────────────────────────────

    /// Удалить всё, что кончилось раньше `cut_ns`.
    ///
    /// Зона, пересекающая срез (например, вечно открытый главный цикл),
    /// остаётся, а её старые дети удаляются: их время уже учтено в
    /// `child_ns` родителя, так что self-время родителя верно. Память
    /// освобождается при любом профиле нагрузки. Статистика и дерево
    /// вызовов всей истории вычитают удалённые зоны. Пользовательские
    /// аннотации остаются.
    pub fn retain_since(&mut self, cut_ns: u64) {
        if cut_ns <= self.start_ns {
            return;
        }
        let mut removed_total = 0usize;
        for lane_index in 0..self.lanes.len() {
            // Дорожку, которой нечего удалять, не трогать: она общая со
            // снимками.
            let cell = &self.lanes[lane_index];
            let stale = cell
                .depths
                .iter()
                .any(|z| z.first().is_some_and(|z| z.end_ns < cut_ns))
                || cell.messages.first().is_some_and(|m| m.time_ns < cut_ns);
            if !stale {
                continue;
            }
            let lane = self.lanes[lane_index].get_mut();
            let mut removed_lane = 0usize;
            for depth in 0..lane.depths.len() {
                let zones = lane.depths[depth].view();
                let k = zones.partition_point(|z| z.end_ns < cut_ns);
                if k == 0 {
                    continue;
                }
                for (i, zone) in zones.slice(0..k).iter().enumerate() {
                    let duration = zone.end_ns - zone.start_ns;
                    let total = if zone.is_recursive() { 0 } else { duration };
                    let self_ns = duration.saturating_sub(zone.child_ns);
                    if let Some(index) = zone.location.index()
                        && let Some(acc) = self.totals.get_mut(index)
                    {
                        acc.get_mut().remove(duration, total, self_ns);
                    }
                    if let Some(&node) = lane.nodes.get(depth).and_then(|n| n.get(i)) {
                        self.tree.remove(node, duration, self_ns);
                    }
                    if let Some(extra) = zone.extra_index().and_then(|e| lane.extras.get(e)) {
                        lane.dead_extras += 1;
                        if let Some(text) = extra.text {
                            lane.dead_text += text.len as usize;
                        }
                    }
                }
                lane.depths[depth].drain_front(k);
                if let Some(nodes) = lane.nodes.get_mut(depth) {
                    nodes.drain_front(k);
                }
                let first_start = lane.depths[depth].first().map(|z| z.start_ns);
                if let Some(sums) = lane.sums.get_mut(depth) {
                    sums.on_drain(k, first_start);
                }
                removed_lane += k;
            }
            let messages = lane.messages.view();
            let k = messages.partition_point(|m| m.time_ns < cut_ns);
            if k > 0 {
                lane.dead_message_text += messages
                    .slice(0..k)
                    .iter()
                    .map(|m| m.text.len as usize)
                    .sum::<usize>();
                lane.messages.drain_front(k);
                lane.advance_message_base(k);
                lane.touch_messages();
            }
            lane.zone_count -= removed_lane;
            removed_total += removed_lane;
            // При отказе уплотнения исходные данные сохраняются; это не потеря текста.
            let _ = lane.maybe_compact_text();
        }
        self.zone_count -= removed_total;
        // Завершившиеся и опустевшие потоки больше не показываем.
        let before = self.lanes.len();
        self.lanes
            .retain(|l| !(l.exited && l.zone_count == 0 && l.messages.is_empty()));
        if self.lanes.len() != before {
            self.lane_of.clear();
            for (i, l) in self.lanes.iter().enumerate() {
                self.lane_of.insert(l.thread_id, i);
            }
            let lane_of = &self.lane_of;
            self.lane_born.retain(|t, _| lane_of.contains_key(t));
        }
        for frames in &mut self.frames {
            frames.retain_since(cut_ns);
        }
        for series in &mut self.series {
            series.retain_since(cut_ns);
        }
        let keep = |a: &Annotation| a.user || a.end_ns >= cut_ns;
        if !self.annotations.iter().all(keep) {
            Arc::make_mut(&mut self.annotations).retain(keep);
        }
        let k = self.gaps.partition_point(|g| g.to_ns < cut_ns);
        if k > 0 {
            Arc::make_mut(&mut self.gaps).drain(..k);
            self.gaps_sorted = self.gaps.len();
        }
        self.control.retain_since(cut_ns);
        self.locks.retain_since(cut_ns);
        self.mem.retain_since(cut_ns);
        // Калибровка часов: последняя точка до среза остаётся — опора
        // перевода тиков для начала оставшейся истории.
        if let Some(info) = self.info.as_deref() {
            let k = self
                .clock_calib
                .partition_point(|&(tick, _)| info.ticks_to_ns(tick) < cut_ns);
            if k > 1 {
                Arc::make_mut(&mut self.clock_calib).drain(..k - 1);
            }
        }
        self.start_ns = cut_ns.min(self.end_ns());
        if self.annotations_start_ns != u64::MAX {
            self.annotations_start_ns = self.annotations_start_ns.max(self.start_ns);
        }
        self.generation += 1;
    }

    /// Применить политику удержания. Возвращает срез, если что-то удалено
    /// (при срезе одной только памяти — его время).
    ///
    /// Предел по числу зон находит срез двоичным поиском по времени:
    /// `O(потоки × глубины × log² n)`, без прохода по истории. Предел
    /// событий памяти ([`Capture::mem_max_events`]) срезает только память.
    pub fn enforce(&mut self, retention: &Retention) -> Option<u64> {
        let cut = self.retention_cut(retention);
        if let Some(cut) = cut {
            self.retain_since(cut);
        }
        // После общего среза: память считается по оставшимся событиям.
        let mem_cut = self.mem_retention_cut();
        if let Some(mem_cut) = mem_cut {
            self.mem.retain_since(mem_cut);
            self.generation += 1;
        }
        cut.max(mem_cut)
    }

    /// Срез только памяти, которого требует [`Capture::mem_max_events`]
    /// (ничего не удаляет). `None` — предел не превышен или не задан, или
    /// срез ничего бы не убрал (много событий в один и тот же момент:
    /// срез удаляет события строго раньше него). `Some(0)` — «не хранить
    /// событий памяти»: срез сразу за последним событием. `O(log n)`.
    #[must_use]
    pub fn mem_retention_cut(&self) -> Option<u64> {
        let max = self.mem_max_events?;
        let len = self.mem.len();
        if len <= max {
            return None;
        }
        let cut = if max == 0 {
            self.mem.time_of_event(len - 1)?.saturating_add(1)
        } else {
            // Гистерезис, как у зон: срез до 95 % предела.
            let target = max - max / RETENTION_HEADROOM as usize;
            self.mem.time_of_event(len - target)?
        };
        (self.mem.ending_before(cut) > 0).then_some(cut)
    }

    /// Срез, которого требует политика удержания (ничего не удаляет).
    /// `None` — удалять нечего. `O(потоки × глубины × log² n)`. Событий
    /// памяти не касается — для них [`Capture::mem_retention_cut`].
    #[must_use]
    pub fn retention_cut(&self, retention: &Retention) -> Option<u64> {
        let mut cut = self.start_ns;
        // Гистерезис: предел превышен — срез до 95 % (возраста / числа
        // зон), чтобы следующие приёмы удержание не трогали. Иначе живая
        // история у предела искала бы срез на каждой партии.
        if let Some(age) = retention.max_age_ns
            && self.end_ns.saturating_sub(self.start_ns) > age
        {
            let keep = age - age / RETENTION_HEADROOM;
            cut = cut.max(self.end_ns.saturating_sub(keep));
        }
        // Удержания и ожидания блокировок — в том же пределе, что и зоны.
        // События памяти — нет (свой предел): иначе они вытесняли зоны.
        let held = self.zone_count + self.locks.len();
        if let Some(max) = retention.max_zones
            && held > max
        {
            let headroom = RETENTION_HEADROOM as usize;
            let target = max - max / headroom;
            cut = cut.max(self.cut_for(held - target, max / (2 * headroom)));
        }
        (cut > self.start_ns).then_some(cut)
    }

    /// Момент `t`, до которого кончилось не меньше `excess` зон (и не
    /// больше `excess + slack`, если так быстро найти): интерполяция по
    /// числу зон вперемежку с делением пополам — несколько подсчётов
    /// (каждый — двоичные поиски по дорожкам и глубинам) вместо десятков.
    fn cut_for(&self, excess: usize, slack: usize) -> u64 {
        let (mut lo, mut hi) = (self.start_ns, self.end_ns.saturating_add(1));
        let (mut n_lo, mut n_hi) = (0usize, self.held_ending_before(hi));
        for i in 0..64 {
            if hi - lo <= 1 {
                break;
            }
            let t = if i % 2 == 0 && n_hi > n_lo && excess > n_lo {
                let f = (excess - n_lo) as u128 * u128::from(hi - lo) / (n_hi - n_lo) as u128;
                (lo + u64::try_from(f).unwrap_or(u64::MAX)).clamp(lo + 1, hi - 1)
            } else {
                lo + (hi - lo) / 2
            };
            let n = self.held_ending_before(t);
            if n >= excess {
                hi = t;
                n_hi = n;
                if n - excess <= slack {
                    break;
                }
            } else {
                lo = t;
                n_lo = n;
            }
        }
        hi
    }

    /// Шаг к срезу `cut`: удалить порядка `max_zones` зон (не больше
    /// удвоенного, кроме случая, когда даже наименьший шаг больше — тогда
    /// ровно его, чтобы продвинуться). `true` — срез достигнут.
    ///
    /// Для живой истории под блокировкой: удержание миллионов зон одним
    /// [`Capture::retain_since`] — десятки миллисекунд, частями — каждая
    /// порция коротка, а читатели входят между ними.
    pub fn retain_toward(&mut self, cut: u64, max_zones: usize) -> bool {
        if cut <= self.start_ns {
            return true;
        }
        let max_zones = max_zones.max(1);
        let total = self.zones_ending_before(cut);
        if total <= max_zones {
            self.retain_since(cut);
            return true;
        }
        // Шаг — интерполяцией по числу зон (история равномерна в
        // среднем), затем не больше нескольких уточнений: каждый подсчёт
        // — двоичные поиски по всем дорожкам и глубинам, их немного.
        let span = cut - self.start_ns;
        let mut step = ((u128::from(span) * max_zones as u128 / total as u128) as u64).max(1);
        for _ in 0..8 {
            let n = self.zones_ending_before(self.start_ns + step);
            if n <= max_zones * 2 || step == 1 {
                break;
            }
            step = (step / 2).max(1);
        }
        let mut t = self.start_ns + step;
        if self.zones_ending_before(t) == 0 {
            // Пусто до `t` — до первого момента, где что-то кончилось.
            let (mut a, mut b) = (t, cut);
            while a < b {
                let mid = a + (b - a) / 2;
                if self.zones_ending_before(mid + 1) > 0 {
                    b = mid;
                } else {
                    a = mid + 1;
                }
            }
            t = a + 1;
        }
        let t = t.min(cut);
        self.retain_since(t);
        t >= cut
    }

    /// Сколько зон, удержаний и ожиданий блокировок и событий памяти (по
    /// весу [`MEM_EVENT_ZONES`]) удалит срез `t` (предел удержания
    /// [`Retention::max_zones`] считает их вместе).
    fn held_ending_before(&self, t: u64) -> usize {
        self.zones_ending_before(t) + self.locks.ending_before(t)
    }

    /// Сколько зон кончилось раньше `t`.
    #[must_use]
    pub fn zones_ending_before(&self, t: u64) -> usize {
        self.lanes
            .iter()
            .flat_map(|l| l.depths.iter())
            .map(|zones| zones.view().partition_point(|z| z.end_ns < t))
            .sum()
    }

    /// Забыть всё (колсайты, оформление графиков, шапка, сведения о
    /// приложении, действующие состояния колсайтов и настройки записи
    /// остаются).
    pub fn clear(&mut self) {
        let info = self.info.take();
        let locations = std::mem::take(&mut self.locations);
        let locations_revision = self.locations_revision;
        let last_location_replacement = self.last_location_replacement;
        let plot_defs = std::mem::take(&mut self.plot_defs);
        let app_info = std::mem::take(&mut self.app_info);
        let mut control = std::mem::take(&mut self.control);
        control.clear_history();
        let mut mem = std::mem::take(&mut self.mem);
        mem.clear();
        let generation = self.generation;
        let settle_ns = self.settle_ns;
        let mem_max_events = self.mem_max_events;
        *self = Self::new();
        self.settle_ns = settle_ns;
        self.mem_max_events = mem_max_events;
        self.mem = mem;
        self.control = control;
        self.info = info;
        self.locations = locations;
        self.locations_revision = locations_revision;
        self.last_location_replacement = last_location_replacement;
        self.plot_defs = plot_defs;
        self.app_info = app_info;
        self.generation = generation + 1;
    }

    // ── Статистика ──────────────────────────────────────────────────────

    /// Статистика всей хранимой истории: ведётся при приёме и удалении,
    /// запрос — `O(колсайтов)`. Открытые зоны не входят.
    #[must_use]
    pub fn history_stats(&self, order: StatsOrder) -> Vec<ScopeStats> {
        let mut out: Vec<ScopeStats> = self
            .totals
            .iter()
            .enumerate()
            .filter(|(_, acc)| acc.count > 0)
            .map(|(i, acc)| {
                acc.to_stats(LocationId::from_raw(
                    u32::try_from(i + 1).unwrap_or(u32::MAX),
                ))
            })
            .collect();
        stats::sort_stats(&mut out, order);
        out
    }

    /// Статистика одного колсайта за всю хранимую историю, `O(1)`.
    #[must_use]
    pub fn history_stats_for(&self, location: LocationId) -> Option<ScopeStats> {
        let acc = self.totals.get(location.index()?)?;
        (acc.count > 0).then(|| acc.to_stats(location))
    }

    /// Накопитель колсайта за всю историю (для анализа внутри крейта).
    pub(crate) fn history_acc(&self, location: LocationId) -> Option<&Acc> {
        let acc = self.totals.get(location.index()?)?;
        (acc.count > 0).then_some(&**acc)
    }

    /// Гистограмма длительностей колсайта за всю хранимую историю
    /// (ведётся инкрементально): произвольные квантили
    /// ([`Histogram::quantile`]) без прохода по зонам.
    #[must_use]
    pub fn history_histogram(&self, location: LocationId) -> Option<&Histogram> {
        let acc = self.totals.get(location.index()?)?;
        (acc.count > 0).then_some(&acc.hist)
    }

    /// Статистика окна (все потоки, без открытых зон, по убыванию self).
    #[must_use]
    pub fn stats(&self, range: TimeRange) -> Vec<ScopeStats> {
        let mut out = Vec::new();
        self.stats_into(&StatsQuery::new(range), &mut StatsScratch::new(), &mut out);
        out
    }

    /// Вклад зоны в статистику окна: `(полная длительность, total, self)`.
    fn window_part(
        lane: &Lane,
        depth: usize,
        zone: &Zone,
        range: TimeRange,
        include_open: bool,
        now_ns: u64,
    ) -> Option<(u64, u64, u64)> {
        if zone.is_open() && !include_open {
            return None;
        }
        let end = zone.end_or(now_ns);
        let clipped = clip(zone.start_ns, end, range)?;
        let inside = zone.start_ns >= range.start_ns && end <= range.end_ns && !zone.is_open();
        let self_ns = if inside {
            clipped.saturating_sub(zone.child_ns)
        } else {
            // Край окна: вычитаем детей, обрезанных окном.
            let part = TimeRange::new(zone.start_ns.max(range.start_ns), end.min(range.end_ns));
            let children: u64 = lane
                .zones_in(depth + 1, part)
                .iter()
                .filter(|c| !c.is_open() || include_open)
                .filter_map(|c| clip(c.start_ns, c.end_or(now_ns), part))
                .sum();
            clipped.saturating_sub(children)
        };
        let total = if zone.is_recursive() { 0 } else { clipped };
        Some((end - zone.start_ns, total, self_ns))
    }

    /// Статистика окна в переиспользуемые буферы. `O(зон в окне)`.
    pub fn stats_into(
        &self,
        query: &StatsQuery,
        scratch: &mut StatsScratch,
        out: &mut Vec<ScopeStats>,
    ) {
        scratch.begin(self.locations.len());
        let range = query.range;
        if !range.is_empty() {
            for lane in &self.lanes {
                if query.thread.is_some_and(|t| t != lane.thread_id) {
                    continue;
                }
                for depth in 0..lane.depth_count() {
                    for zone in lane.zones_in(depth, range) {
                        let Some((duration, total, self_ns)) = Self::window_part(
                            lane,
                            depth,
                            zone,
                            range,
                            query.include_open,
                            query.now_ns,
                        ) else {
                            continue;
                        };
                        if let Some(acc) = scratch.acc(zone.location) {
                            acc.add(duration, total, self_ns);
                        }
                    }
                }
            }
        }
        scratch.finish(query.order, out);
    }

    /// Статистика одного колсайта в окне (закрытые зоны всех потоков).
    /// `O(зон в окне)`; `None` — вхождений нет.
    #[must_use]
    pub fn stats_for(&self, location: LocationId, range: TimeRange) -> Option<ScopeStats> {
        let mut acc = Acc::default();
        acc.reset();
        if !range.is_empty() {
            for lane in &self.lanes {
                for depth in 0..lane.depth_count() {
                    for zone in lane.zones_in(depth, range) {
                        if zone.location != location {
                            continue;
                        }
                        if let Some((duration, total, self_ns)) =
                            Self::window_part(lane, depth, zone, range, false, 0)
                        {
                            acc.add(duration, total, self_ns);
                        }
                    }
                }
            }
        }
        (acc.count > 0).then(|| acc.to_stats(location))
    }

    /// Дерево вызовов окна (см. [`CallTree`]).
    pub fn call_tree_into(&self, query: &TreeQuery, tree: &mut CallTree) {
        tree.build_top_down(self, query);
    }

    /// Дерево вызовов **всей** хранимой истории (все потоки, закрытые
    /// зоны). Ведётся инкрементально при приёме и удалении; вызов —
    /// `O(узлов дерева)`, без прохода по зонам.
    pub fn history_tree_into(&self, tree: &mut CallTree) {
        self.tree.export(tree);
    }

    /// Гистограмма длительностей колсайта в окне (для «найти зону»).
    #[must_use]
    pub fn duration_histogram(
        &self,
        location: LocationId,
        range: TimeRange,
        now_ns: u64,
    ) -> Histogram {
        let mut hist = Histogram::new();
        for lane in &self.lanes {
            for depth in 0..lane.depth_count() {
                for zone in lane.zones_in(depth, range) {
                    if zone.location == location {
                        hist.add(zone.duration_or(now_ns));
                    }
                }
            }
        }
        hist
    }

    /// События кадров для сохранения (все наборы).
    pub(crate) fn frame_events(&self) -> impl Iterator<Item = (LocationId, u64, u32, FrameEvent)> {
        self.frames.iter().flat_map(|set| {
            set.events().into_iter().map(move |(t, th, kind)| {
                let event = match kind {
                    0 => FrameEvent::Mark,
                    1 => FrameEvent::Start,
                    _ => FrameEvent::End,
                };
                (set.location(), t, th, event)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Потери многих потоков одним сливом: блоки идут поток за потоком, а
    /// времена перемежаются. Порядок — как при вставке по одной, а
    /// переставляются они один раз, а не на каждую.
    #[test]
    fn many_gaps_are_ordered_in_one_pass() {
        let gap = |thread: u32, seq: u64, times: &[u64]| {
            let mut w = crate::format::BlockWriter::new();
            w.begin(Vec::new(), thread, seq, 0);
            for &t in times {
                w.gap(thread, t - 1, t, 1, 0);
            }
            w.finish()
        };
        let (threads, rounds) = (50u32, 40u64);
        let mut blocks = Vec::new();
        for th in 1..=threads {
            // Соседние потоки теряют в один момент: важен порядок приёма.
            let times: Vec<_> = (0..rounds)
                .map(|k| 100 + k * 100 + u64::from(th / 2))
                .collect();
            blocks.push((th, gap(th, 0, &times)));
        }
        let late = [(3, gap(3, 1, &[9_000])), (2, gap(2, 1, &[8_000]))];
        let mut want: Vec<(u64, u32)> = Vec::new();
        for (th, bytes) in blocks.iter().chain(&late) {
            for r in crate::format::BlockReader::new(bytes).unwrap() {
                if let Record::Gap { to_tick, .. } = r.unwrap() {
                    let at = want.partition_point(|w| w.0 <= to_tick);
                    want.insert(at, (to_tick, *th));
                }
            }
        }
        let mut snapshots = [Snapshot::new(), Snapshot::new()];
        for (s, blocks) in snapshots.iter_mut().zip([&blocks[..], &late[..]]) {
            s.info = Arc::new(StreamInfo::default());
            s.blocks = blocks
                .iter()
                .map(|(th, bytes)| crate::WireBlock {
                    stream_id: *th,
                    bytes: bytes.clone(),
                    ..crate::WireBlock::default()
                })
                .collect();
        }
        let mut c = Capture::new();
        for s in &snapshots {
            c.ingest(s);
        }
        let got =
            |c: &Capture| -> Vec<_> { c.gaps().iter().map(|g| (g.to_ns, g.thread_id)).collect() };
        assert_eq!(got(&c), want);
        assert!(
            c.gap_moves <= 2 * want.len(),
            "переставлено {}",
            c.gap_moves
        );
        // По блоку — то же, и срез истории видит их по порядку.
        let mut one = Capture::new();
        one.set_info(&snapshots[0].info);
        for (_, bytes) in blocks.iter().chain(&late) {
            one.ingest_block(bytes);
        }
        assert_eq!(got(&one), want);
        // Из файла — так же.
        let options = crate::export::RecorderOptions::default();
        let mut rec = crate::export::StreamRecorder::in_memory(&snapshots[0].info, options);
        for s in &snapshots {
            rec.push(s);
        }
        let file = rec.finish().unwrap();
        assert_eq!(got(&crate::export::load_capture(&file).unwrap()), want);
        one.retain_since(2_000);
        let kept: Vec<_> = want.iter().copied().filter(|w| w.0 >= 2_000).collect();
        assert_eq!(got(&one), kept);
        c.retain_since(2_000);
        assert_eq!(got(&c), kept);
        c.ingest_block(&gap(4, 1, &[8_500]));
        assert!(c.gaps().is_sorted_by_key(|g| g.to_ns));
    }

    #[test]
    fn retention_bounds_zone_extras() {
        let p = crate::Profiler::manual();
        p.set_enabled(true);
        let mut col = crate::Collector::new(p.clone());
        col.set_retention(Retention {
            max_age_ns: None,
            max_zones: Some(10_000),
        });
        let slot = crate::LocationSlot::new();
        for _ in 0..100 {
            for i in 0..2_000u64 {
                let z = p.zone(&slot, Location::new("cap.extras", file!(), line!(), "cap"));
                // Только число, без текста: мёртвые приписки раньше не
                // считались и копились вечно.
                z.value(i);
                p.advance(10);
                drop(z);
            }
            col.update();
        }
        let lane = col.capture().lanes().next().unwrap();
        assert!(lane.zone_count() <= 10_000);
        assert!(
            lane.extras.len() <= 2 * lane.zone_count() + 4_096,
            "приписки ограничены: {} на {} зон",
            lane.extras.len(),
            lane.zone_count()
        );
        let zones = lane.zones(0);
        let last = zones.last().unwrap();
        assert_eq!(lane.zone_value(last), Some(ZoneValue::from(1_999u64)));
    }

    #[test]
    fn retention_trims_clock_calibration() {
        let mut c = Capture::new();
        c.set_info(&Arc::new(StreamInfo::default()));
        c.clock_calib = Arc::new((0..100u64).map(|i| (i * 1_000, i)).collect());
        c.end_ns = 100_000;
        c.retain_since(50_500);
        // Опора для начала оставшейся истории — последняя точка до среза.
        assert_eq!(c.clock_calibration().first(), Some(&(50_000, 50)));
        assert_eq!(c.clock_calibration().len(), 50);
    }

    /// Блок потока `stream`: `n` пар вложенных зон (сообщение раз в 100),
    /// точка своего графика, отметка своего набора кадров, захват и
    /// отпускание своего экземпляра блокировки.
    fn thread_block(stream: u32, seq: u64, t0: u64, n: u64) -> Vec<u8> {
        use crate::format::{BlockWriter, Level, LockOp};
        let id = LocationId::from_raw;
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), stream, seq, 0);
        let mut t = t0;
        for i in 0..n {
            w.zone_begin(t, id(1));
            w.zone_begin(t + 1, id(2));
            w.zone_end(t + 5, false);
            w.zone_end(t + 8, false);
            t += 10;
            if i % 100 == 0 {
                w.message(t, Level::Info, None, id(3), "сообщение");
            }
        }
        w.plot(t, id(4 + stream), 1.0, false);
        w.frame_mark(t, id(10 + stream));
        w.lock(LockOp::Obtain { shared: false }, t, id(20), stream);
        w.lock(LockOp::Release, t + 1, id(20), stream);
        w.finish()
    }

    #[test]
    fn snapshot_does_not_copy_parts_without_new_data() {
        let mut c = Capture::new();
        for s in 1..=3u32 {
            c.ingest_block(&thread_block(s, 0, 0, 3_000));
        }
        let a = c.snapshot();
        // Новые данные — только у потока 1.
        c.ingest_block(&thread_block(1, 1, 30_000, 50));
        let b = c.snapshot();
        assert_eq!(a.zone_count(), 18_000, "прежний снимок не изменился");
        assert_eq!(b.zone_count(), 18_100);
        // Дорожки без новых данных — те же (`Arc::ptr_eq`), с новыми — нет.
        assert!(!a.lanes[0].same_as(&b.lanes[0]));
        for i in 1..3 {
            assert!(a.lanes[i].same_as(&b.lanes[i]), "дорожка {i} скопирована");
        }
        // У изменённой дорожки куски зон и участки пирамиды — общие:
        // скопированы только открытые части.
        let (la, lb) = (&*a.lanes[0], &*b.lanes[0]);
        for d in 0..2 {
            assert_eq!(
                lb.depths[d].shared_chunks(&la.depths[d]),
                la.depths[d].full_chunks(),
                "глубина {d}: все куски снимка общие"
            );
            assert!(lb.sums[d].lod.shares_with(&la.sums[d].lod), "глубина {d}");
        }
        assert_eq!(
            lb.messages.shared_chunks(&la.messages),
            la.messages.full_chunks()
        );
        // Ряды, наборы кадров, экземпляры блокировок — то же.
        assert!(!a.series[0].same_as(&b.series[0]));
        assert!(!a.frames[0].same_as(&b.frames[0]));
        assert!(!a.locks.tracks()[0].same_as(&b.locks.tracks()[0]));
        for i in 1..3 {
            assert!(a.series[i].same_as(&b.series[i]), "ряд {i}");
            assert!(a.frames[i].same_as(&b.frames[i]), "набор кадров {i}");
            assert!(
                a.locks.tracks()[i].same_as(&b.locks.tracks()[i]),
                "блокировка {i}"
            );
        }
        // Накопители колсайтов и мелкие списки — общие, пока не менялись.
        assert!(Arc::ptr_eq(&a.locations, &b.locations));
        assert!(Arc::ptr_eq(&a.gaps, &b.gaps));
        // Клон снимка не копирует ничего.
        let c2 = b.clone();
        for i in 0..3 {
            assert!(c2.lanes[i].same_as(&b.lanes[i]));
        }
        assert!(c2.totals.iter().zip(&b.totals).all(|(x, y)| x.same_as(y)));
        // Данные снимков верны.
        let lane = b.lane(1).unwrap();
        assert_eq!(lane.zones(0).len(), 3_050);
        assert_eq!(lane.messages().len(), 31);
        assert_eq!(lane.message_text(&lane.messages()[30]), "сообщение");
        assert_eq!(a.lane(1).unwrap().zones(0).len(), 3_000);
    }

    #[test]
    fn late_holder_is_found_without_a_time_window() {
        use crate::format::{BlockWriter, LockOp};
        let id = LocationId::from_raw;
        let lock = |w: &mut BlockWriter, op, t| w.lock(op, t, id(20), 1);
        let mut c = Capture::new();
        let mut sys = BlockWriter::new();
        sys.begin(Vec::new(), 0, 0, 0);
        for s in 1..=3u32 {
            sys.def_thread(s, u64::from(s), &format!("t{s}"));
        }
        c.ingest_block(&sys.finish());
        let mut w = BlockWriter::new();
        // Держатель (поток 2) уже известен, его последнее событие — 100 нс.
        w.begin(Vec::new(), 2, 0, 0);
        w.zone_begin(50, id(1));
        w.zone_end(100, false);
        c.ingest_block(&w.finish());
        // Ждавший (поток 1): ожидание 1–2 мс, держатель не виден.
        w.begin(Vec::new(), 1, 0, 0);
        lock(&mut w, LockOp::Wait, 1_000_000);
        lock(&mut w, LockOp::Obtain { shared: false }, 2_000_000);
        lock(&mut w, LockOp::Release, 2_100_000);
        c.ingest_block(&w.finish());
        // Другой поток ушёл на секунду вперёд: окно «100 мс от последнего
        // момента» давно бы закрылось.
        w.begin(Vec::new(), 3, 0, 0);
        w.zone_begin(10, id(1));
        w.lock(LockOp::Obtain { shared: false }, 900_000_000, id(20), 2);
        w.lock(LockOp::Release, 900_000_100, id(20), 2);
        w.zone_end(1_000_000_000, false);
        c.ingest_block(&w.finish());
        assert_eq!(
            c.locks.pending_len(),
            1,
            "поток 2 ещё не прошёл начало ожидания"
        );
        // Блок держателя — через 1 с после ожидания.
        w.begin(Vec::new(), 2, 1, 0);
        lock(&mut w, LockOp::Obtain { shared: false }, 500_000);
        lock(&mut w, LockOp::Release, 2_000_000);
        w.zone_begin(2_000_000, id(1));
        w.zone_end(1_200_000_000, false);
        c.ingest_block(&w.finish());
        let t = &c.locks()[0];
        let wait = t.waits()[0];
        assert_eq!((wait.holder, wait.holders), (Some(2), 1), "{wait:?}");
        assert_eq!(t.blocking_hold(&wait).map(|h| h.start_ns), Some(500_000));
        assert_eq!(c.locks.pending_len(), 0, "держатель подтверждён");
    }

    #[test]
    fn pending_wait_settles_when_every_thread_passed_its_start() {
        use crate::format::{BlockWriter, LockOp};
        let id = LocationId::from_raw;
        let mut c = Capture::new();
        let mut w = BlockWriter::new();
        for s in [2u32, 3] {
            w.begin(Vec::new(), s, 0, 0);
            w.zone_begin(50, id(1));
            w.zone_end(100, false);
            c.ingest_block(&w.finish());
        }
        w.begin(Vec::new(), 1, 0, 0);
        w.lock(LockOp::Wait, 1_000, id(20), 1);
        w.lock(LockOp::Obtain { shared: false }, 2_000, id(20), 1);
        c.ingest_block(&w.finish());
        assert_eq!(c.locks.pending_len(), 1);
        // Поток 2 прошёл начало ожидания, поток 3 — ещё нет.
        w.begin(Vec::new(), 2, 1, 0);
        w.zone_begin(5_000, id(1));
        w.zone_end(6_000, false);
        c.ingest_block(&w.finish());
        assert_eq!(c.locks.pending_len(), 1);
        // Поток 3 вышел: живых, отстающих от начала ожидания, нет.
        w.begin(Vec::new(), 3, 1, 0);
        w.thread_exit(3);
        c.ingest_block(&w.finish());
        assert_eq!(c.locks.pending_len(), 0, "держатель окончателен");
        assert_eq!(c.locks()[0].waits()[0].holder, None);
    }

    #[test]
    fn silent_thread_does_not_hold_the_frontier_across_batches() {
        use crate::format::{BlockWriter, LockOp};
        use crate::snapshot::WireBlock;
        let id = LocationId::from_raw;
        let batch = |blocks: Vec<(u32, Vec<u8>)>| {
            let mut s = Snapshot::new();
            s.blocks = blocks
                .into_iter()
                .map(|(stream_id, bytes)| WireBlock {
                    stream_id,
                    bytes,
                    ..WireBlock::default()
                })
                .collect();
            s
        };
        let mut c = Capture::new();
        let mut w = BlockWriter::new();
        // Поток 3 записал одну зону в самом начале и замолчал навсегда.
        w.begin(Vec::new(), 3, 0, 0);
        w.zone_begin(1, id(1));
        w.zone_end(2, false);
        c.ingest(&batch(vec![(3, w.finish())]));
        // Поток 1 ждёт без видимого держателя; сливы идут дальше.
        for k in 0..8u64 {
            let t = 1_000_000 * (k + 1);
            w.begin(Vec::new(), 1, k, 0);
            w.lock(LockOp::Wait, t, id(20), 1);
            w.lock(LockOp::Obtain { shared: false }, t + 500, id(20), 1);
            w.lock(LockOp::Release, t + 600, id(20), 1);
            c.ingest(&batch(vec![(1, w.finish())]));
        }
        // Раньше рубеж — последний момент молчащего потока (2 нс): список
        // уточнения только рос. Теперь — не ниже конца истории на начало
        // позапрошлой партии: старые ожидания окончательны.
        assert!(
            c.locks.pending_len() <= 3,
            "уточнения ждут только свежие: {}",
            c.locks.pending_len()
        );
    }

    #[test]
    fn clip_points_and_edges() {
        let r = TimeRange::new(50, 60);
        assert_eq!(clip(50, 50, r), Some(0));
        assert_eq!(clip(60, 60, r), None);
        assert_eq!(clip(0, 100, r), Some(10));
        assert_eq!(clip(40, 50, r), None);
        assert_eq!(clip(0, 10, TimeRange::new(5, 5)), None);
    }

    #[test]
    fn thread_waits_index_follows_ingest_snapshot_and_retention() {
        use crate::format::{BlockWriter, LockOp};
        let id = LocationId::from_raw;
        let mut c = Capture::new();
        let mut w = BlockWriter::new();
        // Потоки 1 и 2 по очереди ждут экземпляры 1 и 2 одной блокировки.
        let block = |w: &mut BlockWriter, stream: u32, seq: u64, t0: u64| {
            w.begin(Vec::new(), stream, seq, 0);
            for k in 0..100u64 {
                let t = t0 + k * 1_000 + u64::from(stream) * 10;
                let inst = 1 + u32::try_from(k % 2).unwrap();
                w.lock(LockOp::Wait, t, id(20), inst);
                w.lock(LockOp::Obtain { shared: false }, t + 300, id(20), inst);
                w.lock(LockOp::Release, t + 400, id(20), inst);
            }
            w.finish()
        };
        for (seq, t0) in [(0u64, 0u64), (1, 100_000)] {
            for s in [1u32, 2] {
                c.ingest_block(&block(&mut w, s, seq, t0));
            }
        }
        let snap = c.snapshot();
        for s in [1u32, 2] {
            let tw = c.thread_waits(s);
            assert_eq!(tw.len(), 200, "поток {s}");
            let want: usize = c
                .locks()
                .iter()
                .map(|t| t.waits().iter().filter(|w| w.thread_id == s).count())
                .sum();
            assert_eq!(want, 200);
            for tw in tw.waits().iter() {
                let t = c.lock_track(tw.key).unwrap();
                let i = t.find_wait(s, tw.start_ns).unwrap();
                assert_eq!(t.waits()[i].end_ns, tw.end_ns);
            }
        }
        assert!(c.memory().other > 0);
        // Удержание: индекс срезан с треками, снимок цел.
        c.retain_since(150_000);
        for s in [1u32, 2] {
            let tw = c.thread_waits(s);
            assert!(tw.waits().iter().all(|w| w.end_ns >= 150_000));
            assert_eq!(tw.len(), 50, "поток {s}");
            assert_eq!(snap.thread_waits(s).len(), 200);
        }
        assert!(c.thread_waits(3).is_empty());
    }
}
