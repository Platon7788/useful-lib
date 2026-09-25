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
mod lane;
mod locks;
mod lod;
mod series;
mod stats;
mod tree;

use std::collections::HashMap;
use std::sync::Arc;

use foldhash::fast::FixedState;

use crate::control::CallsiteState;
use crate::format::{
    BlockReader, FileIndex, FormatError, FrameEvent, PlotDef, Record, STREAM_MAGIC, StreamInfo,
    StreamItem, ZoneValue, read_footer, scan_stream,
};
use crate::location::{Location, LocationId};
use crate::snapshot::Snapshot;

pub use chunked::{ChunkIter, ChunkSlice, Zones};
pub use control::{CallsiteControl, FilteredZones, RecordingSettings, StateChange};
pub use lane::{Lane, LodRun, MessageEvent, OPEN, Zone};
pub use locks::{LockHold, LockKey, LockTrack, LockWaitSpan};
pub use series::{FrameSet, Series, SeriesKind};
pub use stats::{Histogram, ScopeStats, StatsOrder, StatsScratch};

pub(crate) use stats::{Acc, stddev_from_sums};
pub use tree::{CallNode, CallTree, NO_NODE, TreeQuery};

use tree::HistoryTree;

type FastMap<K, V> = HashMap<K, V, FixedState>;

/// Предел индекса колсайта в плотных таблицах анализа (защита от мусорных
/// id в потоке: таблицы не раздуваются до гигабайт).
pub(crate) const MAX_CALLSITE_INDEX: usize = 1 << 20;

/// Насколько id колсайта может опережать известную таблицу (колсайты
/// плотные, с единицы; определения идут раньше зон).
const CALLSITE_SLACK: usize = 1 << 16;

/// Полуоткрытое окно `[start_ns, end_ns)` на оси захвата.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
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

/// Запас удержания: превышен предел — срез до `1 − 1/20` (95 %).
const RETENTION_HEADROOM: u64 = 20;

/// Политика удержания истории ([`Capture::enforce`]). Предел держится с
/// гистерезисом: при превышении история срезается до 95 % (возраста и
/// числа зон), так что удержание срабатывает не на каждом приёме.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Retention {
    /// Хранить не дольше, нс от последнего события. `None` — без предела.
    pub max_age_ns: Option<u64>,
    /// Хранить не больше зон. `None` — без предела.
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
}

impl Integrity {
    /// Данные полные: ни потерь, ни порчи.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.dropped_events == 0 && self.malformed_records == 0 && self.lost_blocks == 0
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
    /// Кадры, графики, прочее.
    pub other: usize,
}

impl MemoryUsage {
    /// Всего, байт.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.zones + self.indexes + self.lod + self.text + self.other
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
#[derive(Clone, Debug)]
pub struct Capture {
    info: Option<Arc<StreamInfo>>,
    has_time: bool,
    locations: Vec<Location>,
    lanes: Vec<Lane>,
    lane_of: FastMap<u32, usize>,
    frames: Vec<FrameSet>,
    frame_of: FastMap<u32, usize>,
    series: Vec<Series>,
    series_of: FastMap<u32, usize>,
    plot_defs: FastMap<u32, PlotDef>,
    annotations: Vec<Annotation>,
    app_info: Vec<String>,
    clock_calib: Vec<(u64, u64)>,
    gaps: Vec<GapEvent>,
    control: control::ControlState,
    locks: locks::Locks,
    totals: Vec<Acc>,
    tree: HistoryTree,
    integrity: Integrity,
    start_ns: u64,
    end_ns: u64,
    zone_count: usize,
    generation: u64,
    max_depth: usize,
}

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
            locations: Vec::new(),
            lanes: Vec::new(),
            lane_of: FastMap::default(),
            frames: Vec::new(),
            frame_of: FastMap::default(),
            series: Vec::new(),
            series_of: FastMap::default(),
            plot_defs: FastMap::default(),
            annotations: Vec::new(),
            app_info: Vec::new(),
            clock_calib: Vec::new(),
            gaps: Vec::new(),
            control: control::ControlState::default(),
            locks: locks::Locks::default(),
            totals: Vec::new(),
            tree: HistoryTree::default(),
            integrity: Integrity::default(),
            start_ns: 0,
            end_ns: 0,
            zone_count: 0,
            generation: 0,
            max_depth: 0,
        }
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
    #[must_use]
    pub fn lanes(&self) -> impl ExactSizeIterator<Item = &Lane> {
        self.lanes.iter()
    }

    /// Дорожка по номеру в [`Capture::lanes`].
    #[inline]
    #[must_use]
    pub fn lane_at(&self, index: usize) -> Option<&Lane> {
        self.lanes.get(index)
    }

    /// Дорожка потока.
    #[inline]
    #[must_use]
    pub fn lane(&self, thread_id: u32) -> Option<&Lane> {
        self.lane_of.get(&thread_id).map(|&i| &self.lanes[i])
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
        self.annotations.insert(at, annotation);
        self.generation += 1;
    }

    /// Удалить аннотацию по номеру.
    pub fn remove_annotation(&mut self, index: usize) -> Option<Annotation> {
        (index < self.annotations.len()).then(|| {
            self.generation += 1;
            self.annotations.remove(index)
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
        m.indexes += self.tree.heap_bytes() + self.totals.capacity() * std::mem::size_of::<Acc>();
        m.other += self.frames.iter().map(FrameSet::heap_bytes).sum::<usize>()
            + self.series.iter().map(Series::heap_bytes).sum::<usize>()
            + self.gaps.capacity() * std::mem::size_of::<GapEvent>()
            + self.locks.heap_bytes()
            + self.locations.capacity() * std::mem::size_of::<Location>();
        m
    }

    /// Блокировки (`prof_core::sync`): удержания и ожидания по
    /// экземплярам, в порядке появления.
    #[must_use]
    pub fn locks(&self) -> &[LockTrack] {
        self.locks.tracks()
    }

    /// Самый ранний хранимый момент.
    #[inline]
    #[must_use]
    pub fn start_ns(&self) -> u64 {
        self.start_ns
    }

    /// Самый поздний известный момент.
    #[inline]
    #[must_use]
    pub fn end_ns(&self) -> u64 {
        self.end_ns
    }

    /// Хранимая история целиком.
    #[inline]
    #[must_use]
    pub fn time_range(&self) -> TimeRange {
        TimeRange::new(self.start_ns, self.end_ns)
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
    }

    /// Зона по устойчивой ссылке.
    #[must_use]
    pub fn find(&self, zone: ZoneRef) -> Option<(&Lane, &Zone)> {
        let lane = self.lane(zone.thread_id)?;
        let (_, z) = lane.find(usize::from(zone.depth), zone.start_ns)?;
        Some((lane, z))
    }

    /// Открытые зоны всех потоков: `(поток, глубина, зона)`.
    pub fn open_zones(&self) -> impl Iterator<Item = (&Lane, usize, &Zone)> {
        self.lanes
            .iter()
            .flat_map(|lane| lane.open_zones().map(move |(d, z)| (lane, d, z)))
    }

    // ── Приём ───────────────────────────────────────────────────────────

    /// Принять слив профайлера.
    pub fn ingest(&mut self, snapshot: &Snapshot) {
        self.ingest_part(snapshot, 0..snapshot.blocks.len());
    }

    /// Принять часть слива — блоки `blocks` (по порядку, от `0` до
    /// `len`): приём порциями, между которыми история доступна читателям
    /// ([`crate::LiveCollector`] отпускает блокировку). Таблицы колсайтов и
    /// графиков принимаются с первой порцией (`blocks.start == 0`), имена
    /// потоков — с последней (`blocks.end == len`). Каждая порция
    /// увеличивает [`Capture::generation`].
    pub fn ingest_part(&mut self, snapshot: &Snapshot, blocks: std::ops::Range<usize>) {
        let end = blocks.end.min(snapshot.blocks.len());
        let start = blocks.start.min(end);
        if start == 0 {
            self.ingest_tables(snapshot);
        }
        for block in &snapshot.blocks[start..end] {
            self.ingest_block(&block.bytes);
        }
        if end == snapshot.blocks.len() {
            self.ingest_thread_names(snapshot);
        }
        self.generation += 1;
    }

    fn ingest_tables(&mut self, snapshot: &Snapshot) {
        self.set_info(&snapshot.info);
        // Колсайты процесса берём таблицей (строки `'static`, без копий);
        // записи `DefCallsite` в системном блоке тогда уже известны.
        if snapshot.locations.len() > self.locations.len() {
            self.locations
                .extend_from_slice(&snapshot.locations[self.locations.len()..]);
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
                let l = &mut self.lanes[lane];
                l.os_tid = t.os_tid;
                if !t.name.is_empty() && l.name != t.name {
                    l.name = Arc::clone(&t.name);
                }
            }
        }
    }

    /// Принять байты потока: файл/поток с заголовком (`STREAM_MAGIC`) или
    /// кадры без заголовка. Сегменты LZ4 распаковываются, индекс файла
    /// даёт пользовательские аннотации; файл без футера (крах записи)
    /// читается до последнего целого кадра, испорченный сегмент
    /// пропускается ([`Integrity::malformed_records`]).
    ///
    /// # Errors
    ///
    /// Ошибка формата заголовка или обрыв кадра. Всё, что разобрано до
    /// неё, уже принято.
    pub fn ingest_stream(&mut self, bytes: &[u8]) -> Result<(), FormatError> {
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
        let result = scan_stream(&bytes[base..end], &mut scratch, |item| match item {
            StreamItem::Block { bytes, .. } => self.ingest_block(bytes),
            StreamItem::Index { .. } => {}
            StreamItem::Corrupt { .. } => self.integrity.malformed_records += 1,
        });
        if let Some(f) = footer {
            let at = f.index_offset + crate::format::FRAME_HEADER_BYTES;
            if let Some(index) = bytes
                .get(at..at + f.index_len)
                .and_then(|b| FileIndex::decode(b).ok())
            {
                let info = self.info.as_deref().cloned().unwrap_or_default();
                for a in index.annotations {
                    self.annotations.push(Annotation {
                        start_ns: info.ticks_to_ns(a.start_tick),
                        end_ns: info.ticks_to_ns(a.end_tick),
                        color: a.color,
                        text: a.text,
                        thread_id: 0,
                        user: true,
                    });
                }
                self.annotations.sort_by_key(|a| a.start_ns);
            }
        }
        self.generation += 1;
        result
    }

    /// Принять один wire-блок (сообщение транспорта).
    pub fn ingest_block(&mut self, block: &[u8]) {
        let Ok(reader) = BlockReader::new(block) else {
            self.integrity.malformed_records += 1;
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
            let l = &mut self.lanes[lane];
            if let Some(expected) = l.next_seq
                && header.seq > expected
            {
                self.integrity.lost_blocks += header.seq - expected;
                let t = l.last_ns;
                self.close_from(lane, 0, t);
            }
            self.lanes[lane].next_seq = Some(header.seq.saturating_add(1));
            if header.dropped_before > 0 {
                let l = &mut self.lanes[lane];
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
                    self.integrity.malformed_records += 1;
                    break;
                }
            };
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
                value,
                color,
            } => {
                if let Some(lane) = lane {
                    let t = self.stamp(lane, info.ticks_to_ns(tick));
                    self.begin(lane, t, callsite, text, value, color);
                }
            }
            Record::ZoneEnd { tick, unterminated } => {
                if let Some(lane) = lane {
                    let t = self.stamp(lane, info.ticks_to_ns(tick));
                    if self.lanes[lane].open == 0 {
                        self.integrity.unmatched_ends += 1;
                    } else {
                        self.close_top(lane, t, unterminated);
                    }
                }
            }
            Record::ZoneText { text } => {
                if let Some(lane) = lane
                    && let Some(depth) = self.lanes[lane].open.checked_sub(1)
                {
                    self.lanes[lane].append_text(depth, text);
                }
            }
            Record::ZoneValue { value } => {
                if let Some(lane) = lane
                    && let Some(depth) = self.lanes[lane].open.checked_sub(1)
                    && let Some(extra) = self.lanes[lane].extra_mut(depth)
                {
                    extra.value = Some(value);
                }
            }
            Record::ZoneColor { color } => {
                if let Some(lane) = lane
                    && let Some(depth) = self.lanes[lane].open.checked_sub(1)
                    && let Some(extra) = self.lanes[lane].extra_mut(depth)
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
                callsite,
                ..
            } => {
                if let Some(lane) = lane {
                    let t = self.stamp(lane, info.ticks_to_ns(tick));
                    let l = &mut self.lanes[lane];
                    let span = l.push_text(text);
                    l.messages.push(MessageEvent {
                        time_ns: t,
                        location: callsite,
                        level,
                        color,
                        text: span,
                    });
                }
            }
            Record::Annotation {
                tick,
                end_tick,
                color,
                text,
            } => {
                let start = self.stamp_opt(lane, info.ticks_to_ns(tick));
                let end = info.ticks_to_ns(end_tick).max(start);
                self.note_time(end);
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
                        self.integrity.malformed_records += 1;
                        return;
                    }
                    self.locations
                        .resize(index + 1, Location::new("?", "", 0, ""));
                    self.locations[index] = location;
                } else if self.locations[index].name == "?" {
                    self.locations[index] = location;
                }
            }
            Record::DefThread {
                stream_id,
                os_tid,
                name,
                ..
            } => {
                let lane = self.lane_index(stream_id, name);
                let l = &mut self.lanes[lane];
                l.os_tid = os_tid;
                if !name.is_empty() && l.name.as_ref() != name {
                    l.name = Arc::from(name);
                }
            }
            Record::ThreadRename { stream_id, name } => {
                let lane = self.lane_index(stream_id, name);
                if !name.is_empty() && self.lanes[lane].name.as_ref() != name {
                    self.lanes[lane].name = Arc::from(name);
                }
            }
            Record::DefPlot { id, def } => {
                self.plot_defs.insert(id.raw(), def);
            }
            Record::AppInfo { text } => {
                if !self.app_info.iter().any(|t| t == text) {
                    self.app_info.push(text.to_owned());
                }
            }
            Record::ClockCalib { tick, os_ns } => {
                if self.clock_calib.last().is_none_or(|&(t, _)| t < tick) {
                    self.clock_calib.push((tick, os_ns));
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
                let at = self.gaps.partition_point(|g| g.to_ns <= t);
                self.gaps.insert(at, gap);
                // Открытые у нас зоны глубже, чем у производителя, свой
                // конец потеряли.
                self.close_from(lane, usize::from(open_depth.unwrap_or(0)), t);
                let l = &mut self.lanes[lane];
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
            } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                self.locks.wait(thread, LockKey { lock, instance }, t);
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
            } => {
                let t = self.stamp_opt(lane, info.ticks_to_ns(tick));
                self.locks.release(thread, LockKey { lock, instance }, t);
            }
            Record::DropReport { .. } => {}
            Record::ThreadExit { stream_id } => {
                let lane = lane.unwrap_or_else(|| self.lane_index(stream_id, ""));
                self.close_lane(lane);
            }
        }
    }

    fn set_info(&mut self, info: &Arc<StreamInfo>) {
        if self.info.is_none() {
            self.info = Some(Arc::clone(info));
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
        self.lanes.push(Lane::new(thread_id, name));
        let index = self.lanes.len() - 1;
        self.lane_of.insert(thread_id, index);
        index
    }

    /// Набор кадров колсайта: по id, иначе по имени и виду (`frame_mark!()`
    /// в разных местах пишет в один набор «frame»). Набор другого вида —
    /// `None`.
    fn frame_set_index(&mut self, frame_set: LocationId, discontinuous: bool) -> Option<usize> {
        if let Some(&index) = self.frame_of.get(&frame_set.raw()) {
            return (self.frames[index].discontinuous == discontinuous).then_some(index);
        }
        let name = self.location(frame_set).map(|l| l.name.clone());
        let same = self.frames.iter().position(|f| {
            f.discontinuous == discontinuous
                && name.is_some()
                && self.location(f.location).map(|l| &l.name) == name.as_ref()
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
    #[inline]
    fn stamp(&mut self, lane: usize, t: u64) -> u64 {
        let l = &mut self.lanes[lane];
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

    #[inline]
    fn note_time(&mut self, t: u64) -> u64 {
        if !self.has_time {
            self.has_time = true;
            self.start_ns = t;
        }
        self.end_ns = self.end_ns.max(t);
        t
    }

    fn begin(
        &mut self,
        lane: usize,
        t: u64,
        location: LocationId,
        text: Option<&str>,
        value: Option<ZoneValue>,
        color: Option<u32>,
    ) {
        let l = &mut self.lanes[lane];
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
        if text.is_some() || value.is_some() || color.is_some() {
            let span = text.map(|t| l.push_text(t));
            if let Some(extra) = l.extra_mut(depth) {
                extra.text = span;
                extra.value = value;
                extra.color = color;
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
        self.lanes[lane].exited = true;
    }

    fn close_top(&mut self, lane: usize, t: u64, orphan: bool) {
        let l = &mut self.lanes[lane];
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
            self.integrity.orphan_zones += 1;
        }
        let zone = *zone;
        let duration = zone.end_ns - zone.start_ns;
        let self_ns = duration.saturating_sub(zone.child_ns);
        if let Some(active) = l.active_slot(zone.location) {
            *active = active.saturating_sub(1);
        }
        if let Some(sums) = l.sums.get_mut(depth) {
            sums.on_close(zone.start_ns, zone.end_ns);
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
            self.totals.resize_with(index + 1, Acc::default);
        }
        self.totals.get_mut(index)
    }

    fn push_series(&mut self, location: LocationId, kind: SeriesKind, t: u64, v: f64, thread: u32) {
        let index = match self.series_of.get(&location.raw()) {
            Some(&index) => index,
            None => {
                // Ряд — по имени и виду: один ряд из разных мест раскрытия.
                let name = self.location(location).map(|l| l.name.clone());
                let same = self.series.iter().position(|s| {
                    s.kind == kind
                        && name.is_some()
                        && self.location(s.location).map(|l| &l.name) == name.as_ref()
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
            let lane = &mut self.lanes[lane_index];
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
                        acc.remove(duration, total, self_ns);
                    }
                    if let Some(&node) = lane.nodes.get(depth).and_then(|n| n.get(i)) {
                        self.tree.remove(node, duration, self_ns);
                    }
                    if let Some(text) = zone
                        .extra_index()
                        .and_then(|e| lane.extras.get(e))
                        .and_then(|e| e.text)
                    {
                        lane.dead_text += text.len as usize;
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
            let k = lane.messages.partition_point(|m| m.time_ns < cut_ns);
            if k > 0 {
                lane.dead_text += lane.messages[..k]
                    .iter()
                    .map(|m| m.text.len as usize)
                    .sum::<usize>();
                lane.messages.drain(..k);
            }
            lane.zone_count -= removed_lane;
            removed_total += removed_lane;
            lane.maybe_compact_text();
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
        }
        for frames in &mut self.frames {
            frames.retain_since(cut_ns);
        }
        for series in &mut self.series {
            series.retain_since(cut_ns);
        }
        self.annotations.retain(|a| a.user || a.end_ns >= cut_ns);
        let k = self.gaps.partition_point(|g| g.to_ns < cut_ns);
        self.gaps.drain(..k);
        self.control.retain_since(cut_ns);
        self.locks.retain_since(cut_ns);
        self.start_ns = cut_ns.min(self.end_ns);
        self.generation += 1;
    }

    /// Применить политику удержания. Возвращает срез, если что-то удалено.
    ///
    /// Предел по числу зон находит срез двоичным поиском по времени:
    /// `O(потоки × глубины × log² n)`, без прохода по истории.
    pub fn enforce(&mut self, retention: &Retention) -> Option<u64> {
        let cut = self.retention_cut(retention)?;
        self.retain_since(cut);
        Some(cut)
    }

    /// Срез, которого требует политика удержания (ничего не удаляет).
    /// `None` — удалять нечего. `O(потоки × глубины × log² n)`.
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
        if let Some(max) = retention.max_zones
            && self.zone_count > max
        {
            let headroom = RETENTION_HEADROOM as usize;
            let target = max - max / headroom;
            cut = cut.max(self.cut_for(self.zone_count - target, max / (2 * headroom)));
        }
        (cut > self.start_ns).then_some(cut)
    }

    /// Момент `t`, до которого кончилось не меньше `excess` зон (и не
    /// больше `excess + slack`, если так быстро найти): интерполяция по
    /// числу зон вперемежку с делением пополам — несколько подсчётов
    /// (каждый — двоичные поиски по дорожкам и глубинам) вместо десятков.
    fn cut_for(&self, excess: usize, slack: usize) -> u64 {
        let (mut lo, mut hi) = (self.start_ns, self.end_ns.saturating_add(1));
        let (mut n_lo, mut n_hi) = (0usize, self.zones_ending_before(hi));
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
            let n = self.zones_ending_before(t);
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
        let plot_defs = std::mem::take(&mut self.plot_defs);
        let app_info = std::mem::take(&mut self.app_info);
        let mut control = std::mem::take(&mut self.control);
        control.clear_history();
        let generation = self.generation;
        *self = Self::new();
        self.control = control;
        self.info = info;
        self.locations = locations;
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
        (acc.count > 0).then_some(acc)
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
                (set.location, t, th, event)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_points_and_edges() {
        let r = TimeRange::new(50, 60);
        assert_eq!(clip(50, 50, r), Some(0));
        assert_eq!(clip(60, 60, r), None);
        assert_eq!(clip(0, 100, r), Some(10));
        assert_eq!(clip(40, 50, r), None);
        assert_eq!(clip(0, 10, TimeRange::new(5, 5)), None);
    }
}
