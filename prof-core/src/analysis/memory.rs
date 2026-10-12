//! Отчёт по памяти (SPEC §5.6) для вида «Память», CLI и правил
//! `alloc.*`: сводка окна, колсайты зон («дельта по зоне»), пулы с пиками,
//! утечки с группами, churn по кадрам, распределение размеров, рост без
//! возврата.
//!
//! Определения за окно `range` (конец окна `T` — не дальше конца
//! истории):
//!
//! - **счётчики** выделений и освобождений — события в окне; колсайт —
//!   самая внутренняя открытая зона потока **в момент события** (зона
//!   выделения у выделения, зона освобождения у освобождения); `net` —
//!   выделено − освобождено внутри зоны;
//! - **живые** колсайта — выделенные им в окне и живые на `T`;
//! - **утечки** — выделения окна, живые на `T` (известной судьбы: не
//!   раньше последнего перезапуска учёта до `T`), группами по стеку
//!   (нет стека — по колсайту зоны выделения) и пулу;
//! - **кадры** — кадры набора (по умолчанию главного), пересекающие окно:
//!   выделения и освобождения внутри кадра, минимум и максимум занятой
//!   памяти; churn — среднее, p95 и максимум выделений на кадр;
//! - **рост без возврата** — по последним `leak_frames` кадрам окна: «пол»
//!   кадра — минимум занятой памяти в нём; рост — насколько пол последнего
//!   кадра выше наименьшего пола прогона (то, что не вернулось), и в
//!   скольких кадрах минимум оставшихся полов рос (устойчивость, а не
//!   одна ступенька).
//!
//! Стоимость — `O(событий окна + живых + кадров × log n)`; вьюер зовёт в
//! фоне над снимком.

use std::collections::{HashMap, VecDeque};

use foldhash::fast::FixedState;
use std::sync::Arc;

use crate::capture::{
    Capture, ChunkSlice, FrameSet, MemEvent, MemEventKind, MemSeries, MemTrack, SIZE_BUCKETS,
    SizeHistogram, TimeRange, mem_flags,
};
use crate::location::LocationId;

/// Хэш-таблица анализа (быстрый детерминированный хэш).
type Map<K, V> = HashMap<K, V, FixedState>;

/// Кадров по умолчанию для «роста без возврата» (≈ 2 с при 60 fps).
pub const DEFAULT_LEAK_FRAMES: usize = 120;

/// Что считать в [`memory_report`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MemoryQuery {
    /// Окно.
    pub range: TimeRange,
    /// Набор кадров (колсайт); `None` — главный ([`Capture::main_frames`]).
    pub frame_set: Option<LocationId>,
    /// Только этот пул; `None` — все.
    pub pool: Option<u32>,
    /// Только события этого потока; `None` — все.
    pub thread: Option<u32>,
    /// Кадров для «роста без возврата» (0 — не считать).
    pub leak_frames: usize,
    /// Групп утечек не больше (0 — все).
    pub max_leak_groups: usize,
    /// Группировать утечки (и рост без возврата) по колсайту зоны
    /// выделения даже при стеках (иначе — по стеку, без стека — по
    /// колсайту); стек группы — у старейшего выделения.
    pub by_callsite: bool,
}

impl MemoryQuery {
    /// Окно, главный набор кадров, все пулы и потоки,
    /// [`DEFAULT_LEAK_FRAMES`], все группы.
    #[must_use]
    pub const fn new(range: TimeRange) -> Self {
        Self {
            range,
            frame_set: None,
            pool: None,
            thread: None,
            leak_frames: DEFAULT_LEAK_FRAMES,
            max_leak_groups: 0,
            by_callsite: false,
        }
    }
}

/// Сводка окна.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MemSummary {
    /// Окно (конец — не дальше конца истории).
    pub range: TimeRange,
    /// Выделений (с новыми блоками перевыделений).
    pub allocs: u64,
    /// Освобождений (с прежними блоками перевыделений).
    pub frees: u64,
    /// Перевыделений.
    pub reallocs: u64,
    /// Байт выделено (учётный вес).
    pub alloc_bytes: u64,
    /// Байт освобождено.
    pub free_bytes: u64,
    /// Занятая память на начало окна, байт.
    pub live_start: u64,
    /// Занятая память на конец окна, байт.
    pub live_end: u64,
    /// Пик в окне: `(байт, момент)`.
    pub peak: Option<(u64, u64)>,
    /// Пик за всё время приёма: `(байт, момент)`.
    pub peak_all: Option<(u64, u64)>,
    /// Живых выделений сейчас «неизвестной судьбы» (до перезапуска
    /// учёта): `(штук, байт)`.
    pub uncertain: (u64, u64),
    /// Живых сейчас «судьба неизвестна из-за потерь» (поток терял события
    /// после выделения): `(штук, байт)` — не утечки и не в занятой памяти.
    pub lost: (u64, u64),
    /// Освобождений без выделения в потоке, терявшем события (за всё
    /// время): выделение, вероятно, потеряно.
    pub lost_frees: u64,
    /// Семплинг: числа — оценки.
    pub sampled: bool,
    /// Шаг семплинга, байт (0 — каждое выделение).
    pub sample_bytes: u64,
    /// Освобождений без выделения после начала учёта — аномалия (за всё
    /// время; [`crate::MemIntegrity::unknown_frees`]).
    pub unknown_frees: u64,
    /// Освобождений блоков, выделенных до начала учёта — не аномалия (за
    /// всё время; [`crate::MemIntegrity::pre_start_frees`]).
    pub pre_start_frees: u64,
    /// Потерянных освобождений (за всё время).
    pub missed_frees: u64,
    /// Потери событий в захвате — числа неполные (любые потери, и до
    /// начала учёта памяти; для памяти точнее —
    /// [`MemSummary::dropped_events`] / [`MemSummary::lost_blocks`]).
    pub incomplete: bool,
    /// Событий, потерянных кольцами потоков с начала учёта памяти (за всё
    /// время; [`crate::MemIntegrity::dropped_events`]). Больше нуля —
    /// запись памяти неполная, утечки неточны
    /// ([`MemSummary::recording_complete`]).
    pub dropped_events: u64,
    /// Блоков, потерянных транспортом с начала учёта памяти (за всё
    /// время; [`crate::MemIntegrity::lost_blocks`]).
    pub lost_blocks: u64,
    /// Записей памяти, убранных прореживанием бэклога приёма с начала
    /// учёта ([`crate::MemIntegrity::thinned_events`]): приём не успевал.
    /// Больше нуля — запись памяти неполная, как при потерях.
    pub thinned_events: u64,
}

impl MemSummary {
    /// Запись памяти полная: с начала учёта не потеряно ни одного события
    /// ([`MemSummary::dropped_events`] и [`MemSummary::lost_blocks`] — 0).
    /// `false` — «запись неполная: утечки неточны» (блоки потоков с
    /// потерями — в [`MemSummary::lost`], не в утечках).
    #[must_use]
    pub const fn recording_complete(&self) -> bool {
        self.dropped_events == 0 && self.lost_blocks == 0 && self.thinned_events == 0
    }

    /// Чистый прирост за окно, байт.
    #[must_use]
    pub const fn net(&self) -> i64 {
        self.alloc_bytes as i64 - self.free_bytes as i64
    }
}

/// Колсайт зоны за окно.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CallsiteMemRow {
    /// Колсайт (`NONE` — вне зон).
    pub callsite: LocationId,
    /// Выделений внутри зоны.
    pub allocs: u64,
    /// Байт выделено.
    pub alloc_bytes: u64,
    /// Освобождений внутри зоны.
    pub frees: u64,
    /// Байт освобождено.
    pub free_bytes: u64,
    /// Выделено в окне и живо на его конец: штук.
    pub live: u64,
    /// … байт.
    pub live_bytes: u64,
    /// Наибольшее число выделений в одном кадре.
    pub max_allocs_per_frame: u64,
    /// Кадров, в которых колсайт выделял.
    pub frames_with_allocs: u64,
}

impl CallsiteMemRow {
    /// Выделено − освобождено внутри зоны, байт.
    #[must_use]
    pub const fn net(&self) -> i64 {
        self.alloc_bytes as i64 - self.free_bytes as i64
    }
}

/// Порядок колсайтов ([`MemoryReport::top_callsites`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MemOrder {
    /// По байтам выделений.
    Bytes,
    /// По чистому приросту.
    Net,
    /// По числу выделений.
    Count,
    /// По живым байтам на конец окна.
    Live,
}

/// Пул за окно.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolMemRow {
    /// Пул (0 — общий пул кучи).
    pub pool: u32,
    /// Занятая память на начало окна, байт.
    pub live_start: u64,
    /// На конец, байт.
    pub live_end: u64,
    /// Пик в окне: `(байт, момент)`.
    pub peak: Option<(u64, u64)>,
    /// Пик за всё время: `(байт, момент)`.
    pub peak_all: Option<(u64, u64)>,
    /// Выделений в окне.
    pub allocs: u64,
    /// Байт выделено в окне.
    pub alloc_bytes: u64,
    /// Освобождений в окне.
    pub frees: u64,
    /// Байт освобождено в окне.
    pub free_bytes: u64,
    /// Живых «неизвестной судьбы» сейчас: `(штук, байт)`.
    pub uncertain: (u64, u64),
    /// Живых «судьба неизвестна из-за потерь» сейчас: `(штук, байт)`.
    pub lost: (u64, u64),
}

/// Группа утечек: выделения окна, живые на его конец, с одним стеком
/// (или, без стеков либо при [`MemoryQuery::by_callsite`], одним
/// колсайтом зоны) и пулом.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeakGroup {
    /// Стек выделения (0 — без стека: группа по колсайту); у группы по
    /// колсайту — стек старейшего выделения.
    pub stack: u32,
    /// Колсайт зоны выделения (у группы по стеку — старейшего выделения).
    pub callsite: LocationId,
    /// Пул.
    pub pool: u32,
    /// Выделений.
    pub count: u64,
    /// Байт (учётный вес).
    pub bytes: u64,
    /// Самое раннее выделение группы, нс.
    pub oldest_ns: u64,
    /// Самое позднее, нс.
    pub newest_ns: u64,
    /// Адрес старейшего блока группы (для перехода и проверки).
    pub sample_ptr: u64,
    /// Поток старейшего выделения.
    pub thread: u32,
}

/// Кадр за окно.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameMem {
    /// Номер кадра в наборе.
    pub index: usize,
    /// Окно кадра.
    pub range: TimeRange,
    /// Выделений в кадре.
    pub allocs: u64,
    /// Байт выделено.
    pub alloc_bytes: u64,
    /// Освобождений.
    pub frees: u64,
    /// Байт освобождено.
    pub free_bytes: u64,
    /// Наименьшая занятая память в кадре, байт.
    pub live_min: u64,
    /// Наибольшая, байт.
    pub live_max: u64,
}

/// Churn по кадрам окна.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct ChurnSummary {
    /// Кадров.
    pub frames: usize,
    /// Среднее выделений на кадр.
    pub mean_allocs: f64,
    /// p95 выделений на кадр.
    pub p95_allocs: u64,
    /// Наибольшее выделений на кадр.
    pub max_allocs: u64,
    /// Кадр с наибольшим числом выделений (номер в [`MemoryReport::frames`]).
    pub max_frame: Option<usize>,
    /// Среднее байт выделений на кадр.
    pub mean_bytes: f64,
    /// Наибольшее байт на кадр.
    pub max_bytes: u64,
}

/// Рост занятой памяти без возврата по последним кадрам окна.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Growth {
    /// Кадров в прогоне.
    pub frames: usize,
    /// Первый кадр прогона (номер в наборе).
    pub first_frame: usize,
    /// Последний.
    pub last_frame: usize,
    /// Окно прогона.
    pub range: TimeRange,
    /// Наименьший «пол» (минимум занятой памяти кадра) прогона, байт.
    pub floor_min: u64,
    /// Пол последнего кадра, байт.
    pub floor_end: u64,
    /// Рост без возврата: `floor_end − floor_min`, байт.
    pub retained: u64,
    /// Кадров, в которых минимум оставшихся полов рос (устойчивость).
    pub rising_frames: usize,
    /// Выделения прогона до его последнего кадра, живые на конец прогона
    /// (они держат «полы»), группами по байтам.
    pub groups: Vec<LeakGroup>,
}

/// Отчёт по памяти за окно (см. модуль).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MemoryReport {
    /// Сводка.
    pub summary: MemSummary,
    /// Колсайты зон с событиями в окне (по байтам выделений).
    pub callsites: Vec<CallsiteMemRow>,
    /// Пулы (по занятой памяти на конец окна).
    pub pools: Vec<PoolMemRow>,
    /// Утечки группами (по байтам); не больше
    /// [`MemoryQuery::max_leak_groups`] — полные итоги в `leak_*_total`.
    pub leaks: Vec<LeakGroup>,
    /// Групп утечек всего — до усечения до
    /// [`MemoryQuery::max_leak_groups`].
    pub leak_groups_total: usize,
    /// Байт утечек всего (все группы, учётный вес).
    pub leak_bytes_total: u64,
    /// Выделений-утечек всего (все группы).
    pub leak_count_total: u64,
    /// Кадры окна.
    pub frames: Vec<FrameMem>,
    /// Churn по кадрам.
    pub churn: ChurnSummary,
    /// Распределение размеров выделений окна.
    pub sizes: SizeHistogram,
    /// Рост без возврата по последним кадрам после последнего
    /// перезапуска учёта (меньше двух кадров — `None`).
    pub growth: Option<Growth>,
    /// Стеки выделений окна (дедупликация по id; 0 — без стека), по
    /// байтам: основа [`StackTree`].
    pub stacks: Vec<StackMemRow>,
}

impl MemoryReport {
    /// Первые `n` колсайтов по порядку `order`.
    #[must_use]
    pub fn top_callsites(&self, order: MemOrder, n: usize) -> Vec<&CallsiteMemRow> {
        let mut rows: Vec<&CallsiteMemRow> = self.callsites.iter().collect();
        match order {
            MemOrder::Bytes => rows.sort_by_key(|r| std::cmp::Reverse((r.alloc_bytes, r.allocs))),
            MemOrder::Net => rows.sort_by_key(|r| std::cmp::Reverse((r.net(), r.alloc_bytes))),
            MemOrder::Count => rows.sort_by_key(|r| std::cmp::Reverse((r.allocs, r.alloc_bytes))),
            MemOrder::Live => rows.sort_by_key(|r| std::cmp::Reverse((r.live_bytes, r.live))),
        }
        rows.truncate(n);
        rows
    }

    /// В захвате не было записей памяти.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.summary.allocs == 0
            && self.summary.frees == 0
            && self.pools.is_empty()
            && self.leaks.is_empty()
    }
}

/// Последний перезапуск учёта не позже `t` (0 — не было).
fn epoch_at(capture: &Capture, t: u64) -> u64 {
    let epochs = capture.mem().epochs();
    let i = epochs.partition_point(|e| e.0 <= t);
    i.checked_sub(1).map_or(0, |i| epochs[i].0)
}

/// Накопитель групп утечек.
#[derive(Default)]
struct Groups {
    map: Map<(u32, u32, u32), LeakGroup>,
    /// Ключ — колсайт зоны даже при стеке ([`MemoryQuery::by_callsite`]).
    by_callsite: bool,
}

impl Groups {
    fn new(by_callsite: bool) -> Self {
        Self {
            map: Map::default(),
            by_callsite,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        stack: u32,
        callsite: LocationId,
        pool: u32,
        bytes: u64,
        time_ns: u64,
        ptr: u64,
        thread: u32,
    ) {
        let key = if stack != 0 && !self.by_callsite {
            (stack, 0, pool)
        } else {
            (0, callsite.raw(), pool)
        };
        let g = self.map.entry(key).or_insert_with(|| LeakGroup {
            stack,
            callsite,
            pool,
            oldest_ns: time_ns,
            newest_ns: time_ns,
            sample_ptr: ptr,
            thread,
            ..LeakGroup::default()
        });
        g.count += 1;
        g.bytes = g.bytes.saturating_add(bytes);
        if time_ns < g.oldest_ns {
            g.oldest_ns = time_ns;
            g.callsite = callsite;
            g.stack = stack;
            g.sample_ptr = ptr;
            g.thread = thread;
        }
        g.newest_ns = g.newest_ns.max(time_ns);
    }

    /// Итоги всех групп до усечения: `(групп, байт, штук)`.
    fn totals(&self) -> (usize, u64, u64) {
        self.map
            .values()
            .fold((self.map.len(), 0u64, 0u64), |(n, b, c), g| {
                (n, b.saturating_add(g.bytes), c + g.count)
            })
    }

    fn finish(self, limit: usize) -> Vec<LeakGroup> {
        let mut v: Vec<LeakGroup> = self.map.into_values().collect();
        v.sort_by(|a, b| {
            b.bytes
                .cmp(&a.bytes)
                .then(b.count.cmp(&a.count))
                .then(a.oldest_ns.cmp(&b.oldest_ns))
                .then(a.stack.cmp(&b.stack))
                .then(a.callsite.raw().cmp(&b.callsite.raw()))
                .then(a.pool.cmp(&b.pool))
        });
        if limit > 0 {
            v.truncate(limit);
        }
        v
    }
}

/// Выделения `[from, until)`, живые на `t ≥ until` (известной судьбы: не
/// до перезапуска учёта и не «судьба неизвестна из-за потерь»):
/// обход живых сейчас и освобождений после `t`. `f(stack, колсайт, пул,
/// байт, момент, адрес, поток)`.
fn live_at(
    capture: &Capture,
    (from, until): (u64, u64),
    t: u64,
    pool: Option<u32>,
    mut f: impl FnMut(u32, LocationId, u32, u64, u64, u64, u32),
) {
    let m = capture.mem();
    let epoch = epoch_at(capture, t);
    let lo = from.max(epoch);
    let until = until.min(t);
    for a in m.live() {
        if a.time_ns >= lo && a.time_ns < until && pool.is_none_or(|p| p == a.pool) && !m.is_lost(a)
        {
            f(
                a.stack, a.callsite, a.pool, a.bytes, a.time_ns, a.ptr, a.thread,
            );
        }
    }
    // Освобождённые после `t`, но живые на `t`.
    for e in m.events_in(TimeRange::new(t, u64::MAX)).iter() {
        if e.is_free()
            && e.alloc_ns >= lo
            && e.alloc_ns < until
            && e.flags & (mem_flags::UNCERTAIN | mem_flags::LOST) == 0
            && pool.is_none_or(|p| p == e.pool)
        {
            f(
                e.stack,
                e.alloc_callsite,
                e.pool,
                e.bytes,
                e.alloc_ns,
                e.ptr,
                e.thread,
            );
        }
    }
}

/// Отчёт по памяти за окно (см. модуль). Полный расчёт; живой вьюер
/// держит [`MemoryReportCache`] — тот же отчёт досчётом новых событий.
#[must_use]
pub fn memory_report(capture: &Capture, query: &MemoryQuery) -> MemoryReport {
    MemoryReportCache::new().report(capture, query)
}

/// Потери потоков по порядку (ключ досчёта).
fn losses_of(m: &MemTrack) -> Vec<(u32, u64, u64)> {
    let mut v: Vec<_> = m.losses().collect();
    v.sort_unstable();
    v
}

/// Окно запроса: конец — не дальше конца истории.
fn effective_range(capture: &Capture, range: TimeRange) -> TimeRange {
    let end = range.end_ns.min(capture.end_ns().saturating_add(1));
    TimeRange::new(range.start_ns, end.max(range.start_ns))
}

/// Ряд занятой памяти пула (`None` — всех пулов).
fn series_of(m: &MemTrack, pool: Option<u32>) -> Option<&MemSeries> {
    match pool {
        Some(p) => m.pool(p).map(|p| p.series()),
        None => Some(m.total()),
    }
}

/// Набор кадров запроса.
fn frame_set_of(capture: &Capture, id: Option<LocationId>) -> Option<&FrameSet> {
    match id {
        Some(id) => capture.frames(id),
        None => capture.main_frames(),
    }
}

/// `(минимум, максимум)` занятой памяти в кадре.
fn frame_live(series: Option<&MemSeries>, r: TimeRange) -> (u64, u64) {
    series
        .and_then(|s| Some((s.min_in(r)?, s.max_in(r)?.0)))
        .unwrap_or_default()
}

/// Фильтр событий запроса.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Filter {
    pool: Option<u32>,
    thread: Option<u32>,
}

impl Filter {
    fn of(query: &MemoryQuery) -> Self {
        Self {
            pool: query.pool,
            thread: query.thread,
        }
    }

    /// Событие считается в сводке, колсайтах, стеках, размерах и кадрах.
    fn keep(self, e: &MemEvent) -> bool {
        self.pool.is_none_or(|p| p == e.pool) && self.thread.is_none_or(|t| t == e.thread)
    }
}

/// Аддитивные счётчики событий (выделения и освобождения).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
struct Counts {
    allocs: u64,
    alloc_bytes: u64,
    frees: u64,
    free_bytes: u64,
}

impl Counts {
    // Байты — по модулю 2⁶⁴: вычитание срезанного обратно сложению
    // (переполнить 2⁶⁴ байт учёт не может).
    fn add(&mut self, e: &MemEvent) {
        if e.is_alloc() {
            self.allocs += 1;
            self.alloc_bytes = self.alloc_bytes.wrapping_add(e.bytes);
        } else {
            self.frees += 1;
            self.free_bytes = self.free_bytes.wrapping_add(e.bytes);
        }
    }

    fn merge(&mut self, o: &Self, sub: bool) {
        if sub {
            self.allocs = self.allocs.wrapping_sub(o.allocs);
            self.alloc_bytes = self.alloc_bytes.wrapping_sub(o.alloc_bytes);
            self.frees = self.frees.wrapping_sub(o.frees);
            self.free_bytes = self.free_bytes.wrapping_sub(o.free_bytes);
        } else {
            self.allocs = self.allocs.wrapping_add(o.allocs);
            self.alloc_bytes = self.alloc_bytes.wrapping_add(o.alloc_bytes);
            self.frees = self.frees.wrapping_add(o.frees);
            self.free_bytes = self.free_bytes.wrapping_add(o.free_bytes);
        }
    }

    fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

fn merge_map(dst: &mut Map<u32, Counts>, src: &Map<u32, Counts>, sub: bool) {
    for (&k, v) in src {
        let d = dst.entry(k).or_default();
        d.merge(v, sub);
        if sub && d.is_zero() {
            dst.remove(&k);
        }
    }
}

/// Аддитивная часть отчёта: всё, что складывается по событиям (и
/// вычитается при срезе начала окна).
#[derive(Clone, Debug, Default)]
struct Agg {
    total: Counts,
    reallocs: u64,
    /// По колсайту зоны события.
    sites: Map<u32, Counts>,
    /// По стеку выделения блока (у освобождения — стек его выделения).
    stacks: Map<u32, Counts>,
    /// По пулу — только фильтр пула (не потока), как у строки пула.
    pools: Map<u32, Counts>,
    sizes: SizeHistogram,
}

impl Agg {
    fn add(&mut self, e: &MemEvent, f: Filter) {
        if f.pool.is_none_or(|p| p == e.pool) {
            self.pools.entry(e.pool).or_default().add(e);
        }
        if !f.keep(e) {
            return;
        }
        self.total.add(e);
        if e.kind == MemEventKind::ReallocAlloc {
            self.reallocs += 1;
        }
        self.sites.entry(e.callsite.raw()).or_default().add(e);
        self.stacks.entry(e.stack).or_default().add(e);
        if e.is_alloc() {
            let b = SizeHistogram::bucket_of(e.size);
            self.sizes.counts[b] += 1;
            self.sizes.bytes[b] = self.sizes.bytes[b].wrapping_add(e.bytes);
        }
    }

    fn merge(&mut self, o: &Self, sub: bool) {
        self.total.merge(&o.total, sub);
        self.reallocs = if sub {
            self.reallocs.wrapping_sub(o.reallocs)
        } else {
            self.reallocs.wrapping_add(o.reallocs)
        };
        merge_map(&mut self.sites, &o.sites, sub);
        merge_map(&mut self.stacks, &o.stacks, sub);
        merge_map(&mut self.pools, &o.pools, sub);
        for b in 0..SIZE_BUCKETS {
            let (c, y) = (o.sizes.counts[b], o.sizes.bytes[b]);
            if sub {
                self.sizes.counts[b] = self.sizes.counts[b].wrapping_sub(c);
                self.sizes.bytes[b] = self.sizes.bytes[b].wrapping_sub(y);
            } else {
                self.sizes.counts[b] = self.sizes.counts[b].wrapping_add(c);
                self.sizes.bytes[b] = self.sizes.bytes[b].wrapping_add(y);
            }
        }
    }
}

/// Событий в блоке накопителя: срез начала окна пересчитывает не больше
/// одного блока.
const BLOCK_EVENTS: usize = 1 << 16;

/// Блок подряд идущих учтённых событий окна и их сумма.
#[derive(Clone, Debug, Default)]
struct Block {
    len: usize,
    agg: Agg,
}

/// Кадры окна и разнесение событий по ним.
#[derive(Clone, Debug, Default)]
struct FrameAcc {
    /// Кадры окна (номер в наборе — при сборке отчёта).
    frames: VecDeque<FrameMem>,
    /// Номер первого кадра в наборе.
    first_index: usize,
    /// Кадр, в который разносятся события (`frames.len()` — события
    /// после конца последнего кадра ждут следующих кадров).
    cursor: usize,
    /// Выделений колсайтов в кадре `cursor`.
    per_frame: Map<u32, u64>,
    /// Закрытые кадры: `(начало кадра, колсайт, выделений)` по порядку
    /// кадров.
    log: VecDeque<(u64, u32, u64)>,
    /// По журналу: `(наибольшее выделений в кадре, кадров с выделениями)`.
    site_frames: Map<u32, (u64, u64)>,
    /// Учтённых событий окна, уже разнесённых по кадрам.
    assigned: usize,
    /// Кадров с окончательными `live_min`/`live_max` (конец кадра не
    /// позже последнего события истории: новое событие внутри кадра было
    /// бы запоздавшим — полный пересчёт).
    sealed: usize,
}

impl FrameAcc {
    /// Закрыть кадр `cursor`: его выделения по колсайтам — в журнал.
    fn flush(&mut self) {
        let Some(start) = self.frames.get(self.cursor).map(|f| f.range.start_ns) else {
            self.per_frame.clear();
            return;
        };
        let mut entries: Vec<(u32, u64)> = self.per_frame.drain().filter(|e| e.1 > 0).collect();
        entries.sort_unstable();
        for (cs, n) in entries {
            self.log.push_back((start, cs, n));
            let s = self.site_frames.entry(cs).or_default();
            s.0 = s.0.max(n);
            s.1 += 1;
        }
    }

    fn rebuild_site_frames(&mut self) {
        self.site_frames.clear();
        for &(_, cs, n) in &self.log {
            let s = self.site_frames.entry(cs).or_default();
            s.0 = s.0.max(n);
            s.1 += 1;
        }
    }
}

/// Состояние досчёта: учтённый префикс событий окна.
#[derive(Clone, Debug)]
struct State {
    filter: Filter,
    frame_set: Option<LocationId>,
    range: TimeRange,
    late_events: u64,
    last_epoch: u64,
    /// Учтённых событий окна (префикс `events_in(range)`).
    processed: usize,
    /// Потери потоков `(поток, от, до)` по порядку: новая потеря
    /// переносит живые блоки потока в «судьба неизвестна» с момента `до`
    /// — ряд меняется задним числом.
    losses: Vec<(u32, u64, u64)>,
    /// Первая точка ряда занятой памяти (срез удержанием меняет уровень
    /// на начало ранних кадров).
    series_head: Option<(u64, u64)>,
    /// Последнее учтённое событие и сколько учтённых с его моментом —
    /// по ним находится учтённый префикс в новом снимке.
    tail: Option<(MemEvent, usize)>,
    /// Блоки учтённых событий; последний — открытый.
    blocks: VecDeque<Block>,
    /// Сумма всех блоков, кроме последнего.
    sealed: Agg,
    frames: FrameAcc,
}

impl State {
    fn new(
        capture: &Capture,
        filter: Filter,
        frame_set: Option<LocationId>,
        range: TimeRange,
    ) -> Self {
        let m = capture.mem();
        Self {
            filter,
            frame_set,
            range,
            late_events: m.integrity().late_events,
            last_epoch: m.last_epoch(),
            processed: 0,
            losses: losses_of(m),
            series_head: series_of(m, filter.pool).and_then(|s| s.points().first().copied()),
            tail: None,
            blocks: VecDeque::new(),
            sealed: Agg::default(),
            frames: FrameAcc::default(),
        }
    }

    /// Привести к снимку `capture` и окну `range`. `false` — префикс не
    /// узнан (запоздавшие события, окно назад, другие кадры): нужен
    /// полный пересчёт. `scanned` — событий пройдено.
    fn sync(&mut self, capture: &Capture, range: TimeRange, scanned: &mut u64) -> bool {
        let m = capture.mem();
        if range.start_ns < self.range.start_ns
            || range.end_ns < self.range.end_ns
            || m.integrity().late_events != self.late_events
        {
            return false;
        }
        let slice = m.events_in(range);
        let pos = match self.tail {
            None => 0,
            Some((ev, same)) => {
                let lo = slice.partition_point(|e| e.time_ns < ev.time_ns);
                let hi = slice.partition_point(|e| e.time_ns <= ev.time_ns);
                if hi - lo >= same && slice.get(lo + same - 1) == Some(&ev) {
                    lo + same
                } else if lo == 0 && hi == 0 {
                    // Всё учтённое срезано.
                    0
                } else {
                    return false;
                }
            }
        };
        if pos > self.processed {
            return false;
        }
        let cut = self.processed - pos;
        if cut > 0 {
            self.cut_front(cut, slice, scanned);
        }
        self.processed = pos;
        self.frames.assigned = self.frames.assigned.saturating_sub(cut);
        let epoch = m.last_epoch();
        if !self.sync_frames(capture, range, slice, cut, epoch, scanned) {
            return false;
        }
        // Новые события.
        for e in slice.tail(pos).iter() {
            self.push(e);
        }
        *scanned += (slice.len() - pos) as u64;
        self.processed = slice.len();
        self.assign(slice, scanned);
        self.tail = slice.last().map(|&last| {
            let same = slice
                .iter()
                .rev()
                .take_while(|e| e.time_ns == last.time_ns)
                .count();
            (last, same)
        });
        self.range = range;
        self.late_events = m.integrity().late_events;
        self.last_epoch = epoch;
        true
    }

    fn push(&mut self, e: &MemEvent) {
        if self.blocks.back().is_none_or(|b| b.len >= BLOCK_EVENTS) {
            if let Some(b) = self.blocks.back() {
                self.sealed.merge(&b.agg, false);
            }
            self.blocks.push_back(Block::default());
        }
        let b = self.blocks.back_mut().expect("блок есть");
        b.len += 1;
        b.agg.add(e, self.filter);
    }

    /// Срезать `cut` первых учтённых событий: целые блоки вычитаются,
    /// неполный — пересчитывается по оставшимся (`O(блока)`).
    fn cut_front(&mut self, cut: usize, slice: ChunkSlice<'_, MemEvent>, scanned: &mut u64) {
        let mut k = cut;
        while k > 0 {
            let n_blocks = self.blocks.len();
            let Some(len) = self.blocks.front().map(|b| b.len) else {
                break;
            };
            if len <= k {
                k -= len;
                let b = self.blocks.pop_front().expect("блок есть");
                if n_blocks > 1 {
                    self.sealed.merge(&b.agg, true);
                }
            } else {
                let keep = len - k;
                let mut agg = Agg::default();
                for e in slice.slice(0..keep).iter() {
                    agg.add(e, self.filter);
                }
                *scanned += keep as u64;
                let front = self.blocks.front_mut().expect("блок есть");
                if n_blocks > 1 {
                    self.sealed.merge(&front.agg, true);
                    self.sealed.merge(&agg, false);
                }
                front.agg = agg;
                front.len = keep;
                k = 0;
            }
        }
    }

    /// Кадры окна: срез начала, проверка, новые кадры, `live_*` открытых.
    fn sync_frames(
        &mut self,
        capture: &Capture,
        range: TimeRange,
        slice: ChunkSlice<'_, MemEvent>,
        cut: usize,
        epoch: u64,
        scanned: &mut u64,
    ) -> bool {
        let m = capture.mem();
        let set = frame_set_of(capture, self.frame_set);
        let idx = set.map_or(0..0, |s| s.range_in(range));
        let first_start = set
            .filter(|_| !idx.is_empty())
            .and_then(|s| s.frame(idx.start))
            .map(|r| r.start_ns);
        let filter = self.filter;
        let fa = &mut self.frames;
        let mut dropped = 0usize;
        while let Some(f) = fa.frames.front() {
            if first_start.is_some_and(|s| f.range.start_ns >= s) {
                break;
            }
            fa.frames.pop_front();
            dropped += 1;
        }
        if dropped > 0 {
            let keep_from = first_start.unwrap_or(u64::MAX);
            while fa.log.front().is_some_and(|l| l.0 < keep_from) {
                fa.log.pop_front();
            }
            if fa.cursor < dropped {
                fa.per_frame.clear();
                fa.cursor = 0;
            } else {
                fa.cursor -= dropped;
            }
            fa.sealed = fa.sealed.saturating_sub(dropped);
            fa.rebuild_site_frames();
        }
        fa.first_index = idx.start;
        let n = fa.frames.len();
        if n > idx.len() {
            return false;
        }
        let series = series_of(m, filter.pool);
        if let (Some(s), Some(first), Some(last)) = (set, fa.frames.front(), fa.frames.back())
            && (s.frame(idx.start) != Some(first.range)
                || s.frame(idx.start + n - 1) != Some(last.range))
        {
            return false;
        }
        if n > 0 && cut > 0 {
            Self::recount_head(fa, slice, filter, scanned);
        }
        // Начало ряда срезано удержанием — уровень на начало кадров до
        // первой оставшейся точки ряда изменился.
        let head = series.and_then(|s| s.points().first().copied());
        if head != self.series_head {
            let p0 = head.map_or(u64::MAX, |p| p.0);
            for f in fa.frames.iter_mut().take_while(|f| f.range.start_ns <= p0) {
                (f.live_min, f.live_max) = frame_live(series, f.range);
            }
        }
        self.series_head = head;
        // Перезапуск учёта и новые потери меняют ряд с их момента.
        if epoch != self.last_epoch {
            let from = fa.frames.partition_point(|f| f.range.end_ns <= epoch);
            fa.sealed = fa.sealed.min(from);
        }
        let losses = losses_of(m);
        if losses != self.losses {
            let since = losses
                .iter()
                .filter(|l| !self.losses.contains(l))
                .map(|l| l.1.min(l.2))
                .min()
                .unwrap_or(0);
            let from = fa.frames.partition_point(|f| f.range.end_ns <= since);
            fa.sealed = fa.sealed.min(from);
            self.losses = losses;
        }
        if let Some(s) = set {
            for i in idx.start + n..idx.end {
                let Some(r) = s.frame(i) else {
                    return false;
                };
                fa.frames.push_back(FrameMem {
                    range: r,
                    ..FrameMem::default()
                });
            }
        }
        let last_t = m.events().last().map_or(0, |e| e.time_ns);
        for f in fa.frames.iter_mut().skip(fa.sealed) {
            (f.live_min, f.live_max) = frame_live(series, f.range);
        }
        while fa
            .frames
            .get(fa.sealed)
            .is_some_and(|f| f.range.end_ns <= last_t)
        {
            fa.sealed += 1;
        }
        true
    }

    /// Кадры, начатые раньше первого оставшегося события окна: срезанные
    /// события могли быть в них — пересчёт по оставшимся (`O(событий
    /// этих кадров)`, обычно один кадр).
    fn recount_head(
        fa: &mut FrameAcc,
        slice: ChunkSlice<'_, MemEvent>,
        filter: Filter,
        scanned: &mut u64,
    ) {
        let t_first = slice.first().map_or(u64::MAX, |e| e.time_ns);
        let upto = fa.assigned.min(slice.len());
        let mut flushed: Vec<(u64, u32, u64)> = Vec::new();
        let mut changed = false;
        let mut i = 0;
        while i < fa.frames.len() && i <= fa.cursor && fa.frames[i].range.start_ns < t_first {
            let r = fa.frames[i].range;
            let a = slice.partition_point(|e| e.time_ns < r.start_ns).min(upto);
            let b = slice
                .partition_point(|e| e.time_ns < r.end_ns)
                .clamp(a, upto.max(a));
            let mut c = Counts::default();
            let mut per: Map<u32, u64> = Map::default();
            for e in slice.slice(a..b).iter() {
                if filter.keep(e) {
                    c.add(e);
                    if e.is_alloc() {
                        *per.entry(e.callsite.raw()).or_default() += 1;
                    }
                }
            }
            *scanned += (b - a) as u64;
            let f = &mut fa.frames[i];
            let old = Counts {
                allocs: f.allocs,
                alloc_bytes: f.alloc_bytes,
                frees: f.frees,
                free_bytes: f.free_bytes,
            };
            if old != c {
                f.allocs = c.allocs;
                f.alloc_bytes = c.alloc_bytes;
                f.frees = c.frees;
                f.free_bytes = c.free_bytes;
                if i == fa.cursor {
                    fa.per_frame = per;
                    i += 1;
                    continue;
                }
                changed = true;
            }
            if i < fa.cursor {
                let mut entries: Vec<(u32, u64)> = per.into_iter().filter(|e| e.1 > 0).collect();
                entries.sort_unstable();
                flushed.extend(entries.into_iter().map(|(cs, n)| (r.start_ns, cs, n)));
            }
            i += 1;
        }
        if !changed {
            return;
        }
        while fa.log.front().is_some_and(|l| l.0 < t_first) {
            fa.log.pop_front();
        }
        for e in flushed.into_iter().rev() {
            fa.log.push_front(e);
        }
        fa.rebuild_site_frames();
    }

    /// Разнести учтённые события по кадрам (события после конца
    /// последнего кадра ждут следующих кадров).
    fn assign(&mut self, slice: ChunkSlice<'_, MemEvent>, scanned: &mut u64) {
        let filter = self.filter;
        let fa = &mut self.frames;
        let n = fa.frames.len();
        let from = fa.assigned;
        let mut i = from;
        for e in slice.slice(from..self.processed).iter() {
            while fa.cursor < n && fa.frames[fa.cursor].range.end_ns <= e.time_ns {
                fa.flush();
                fa.cursor += 1;
            }
            if fa.cursor == n {
                break;
            }
            if filter.keep(e) {
                let f = &mut fa.frames[fa.cursor];
                if f.range.contains(e.time_ns) {
                    if e.is_alloc() {
                        f.allocs += 1;
                        f.alloc_bytes = f.alloc_bytes.wrapping_add(e.bytes);
                        *fa.per_frame.entry(e.callsite.raw()).or_default() += 1;
                    } else {
                        f.frees += 1;
                        f.free_bytes = f.free_bytes.wrapping_add(e.bytes);
                    }
                }
            }
            i += 1;
        }
        *scanned += (i - from) as u64;
        fa.assigned = i;
    }

    /// Отчёт по накопленному (см. модуль): `O(колсайтов + стеков + пулов
    /// + кадров + живых)`.
    #[allow(clippy::too_many_lines)]
    fn finish(&self, capture: &Capture, query: &MemoryQuery, range: TimeRange) -> MemoryReport {
        let m = capture.mem();
        let mut agg = self.sealed.clone();
        if let Some(b) = self.blocks.back() {
            agg.merge(&b.agg, false);
        }
        let mut report = MemoryReport::default();
        let integrity = m.integrity();
        report.summary = MemSummary {
            range,
            allocs: agg.total.allocs,
            frees: agg.total.frees,
            reallocs: agg.reallocs,
            alloc_bytes: agg.total.alloc_bytes,
            free_bytes: agg.total.free_bytes,
            uncertain: match query.pool {
                Some(p) => m.pool(p).map_or((0, 0), |p| p.uncertain()),
                None => m.uncertain(),
            },
            lost: match query.pool {
                Some(p) => m.pool(p).map_or((0, 0), |p| p.lost()),
                None => m.lost(),
            },
            lost_frees: integrity.lost_frees,
            sampled: m.is_sampled(),
            sample_bytes: m.sample_bytes(),
            unknown_frees: integrity.unknown_frees,
            pre_start_frees: integrity.pre_start_frees,
            missed_frees: integrity.missed_frees,
            incomplete: !capture.integrity().is_complete(),
            dropped_events: integrity.dropped_events,
            lost_blocks: integrity.lost_blocks,
            thinned_events: integrity.thinned_events,
            ..MemSummary::default()
        };
        if let Some(s) = series_of(m, query.pool) {
            report.summary.live_start = s.value_at(range.start_ns.saturating_sub(1));
            report.summary.live_end = s.value_at(range.end_ns.saturating_sub(1));
            report.summary.peak = s.max_in(range);
            report.summary.peak_all = s.peak();
        }
        report.sizes = agg.sizes;

        // Кадры.
        let fa = &self.frames;
        report.frames = fa
            .frames
            .iter()
            .enumerate()
            .map(|(i, f)| FrameMem {
                index: fa.first_index + i,
                ..*f
            })
            .collect();

        // Колсайты: счётчики, кадры, живые.
        let mut rows: Map<u32, CallsiteMemRow> = agg
            .sites
            .iter()
            .map(|(&cs, c)| {
                let (max, with) = fa.site_frames.get(&cs).copied().unwrap_or_default();
                (
                    cs,
                    CallsiteMemRow {
                        callsite: LocationId::from_raw(cs),
                        allocs: c.allocs,
                        alloc_bytes: c.alloc_bytes,
                        frees: c.frees,
                        free_bytes: c.free_bytes,
                        max_allocs_per_frame: max,
                        frames_with_allocs: with,
                        ..CallsiteMemRow::default()
                    },
                )
            })
            .collect();
        if fa.cursor < fa.frames.len() {
            for (&cs, &n) in &fa.per_frame {
                if n > 0 {
                    let row = rows.entry(cs).or_insert_with(|| CallsiteMemRow {
                        callsite: LocationId::from_raw(cs),
                        ..CallsiteMemRow::default()
                    });
                    row.max_allocs_per_frame = row.max_allocs_per_frame.max(n);
                    row.frames_with_allocs += 1;
                }
            }
        }
        let mut stacks: Map<u32, StackMemRow> = agg
            .stacks
            .iter()
            .map(|(&st, c)| {
                (
                    st,
                    StackMemRow {
                        stack: st,
                        allocs: c.allocs,
                        alloc_bytes: c.alloc_bytes,
                        frees: c.frees,
                        free_bytes: c.free_bytes,
                        ..StackMemRow::default()
                    },
                )
            })
            .collect();

        // Живые на конец окна: утечки, живые колсайтов и стеков.
        let mut groups = Groups::new(query.by_callsite);
        live_at(
            capture,
            (range.start_ns, range.end_ns),
            range.end_ns,
            query.pool,
            |stack, cs, pool, bytes, t, ptr, thread| {
                if query.thread.is_some_and(|q| q != thread) {
                    return;
                }
                groups.add(stack, cs, pool, bytes, t, ptr, thread);
                let row = rows.entry(cs.raw()).or_insert_with(|| CallsiteMemRow {
                    callsite: cs,
                    ..CallsiteMemRow::default()
                });
                row.live += 1;
                row.live_bytes = row.live_bytes.saturating_add(bytes);
                let s = stacks.entry(stack).or_insert_with(|| StackMemRow {
                    stack,
                    ..StackMemRow::default()
                });
                s.live += 1;
                s.live_bytes = s.live_bytes.saturating_add(bytes);
            },
        );
        (
            report.leak_groups_total,
            report.leak_bytes_total,
            report.leak_count_total,
        ) = groups.totals();
        report.leaks = groups.finish(query.max_leak_groups);
        let mut callsites: Vec<CallsiteMemRow> = rows.into_values().collect();
        callsites.sort_by(|a, b| {
            b.alloc_bytes
                .cmp(&a.alloc_bytes)
                .then(b.allocs.cmp(&a.allocs))
                .then(a.callsite.raw().cmp(&b.callsite.raw()))
        });
        report.callsites = callsites;
        let mut stacks: Vec<StackMemRow> = stacks.into_values().collect();
        stacks.sort_by(|a, b| {
            b.alloc_bytes
                .cmp(&a.alloc_bytes)
                .then(b.live_bytes.cmp(&a.live_bytes))
                .then(a.stack.cmp(&b.stack))
        });
        report.stacks = stacks;

        // Пулы: ряды — `O(log n)`, счётчики — из накопителя.
        for p in m.pools() {
            if query.pool.is_some_and(|q| q != p.id()) {
                continue;
            }
            let s = p.series();
            let c = agg.pools.get(&p.id()).copied().unwrap_or_default();
            report.pools.push(PoolMemRow {
                pool: p.id(),
                live_start: s.value_at(range.start_ns.saturating_sub(1)),
                live_end: s.value_at(range.end_ns.saturating_sub(1)),
                peak: s.max_in(range),
                peak_all: s.peak(),
                allocs: c.allocs,
                alloc_bytes: c.alloc_bytes,
                frees: c.frees,
                free_bytes: c.free_bytes,
                uncertain: p.uncertain(),
                lost: p.lost(),
            });
        }
        report
            .pools
            .sort_by(|a, b| b.live_end.cmp(&a.live_end).then(a.pool.cmp(&b.pool)));

        report.churn = churn(&report.frames);
        if query.leak_frames > 1 {
            report.growth = growth(capture, &report.frames, query, range.end_ns);
        }
        report
    }
}

/// Счётчики [`MemoryReportCache`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryCacheStats {
    /// Полных пересчётов.
    pub rebuilds: u64,
    /// Досчётов по учтённому префиксу.
    pub updates: u64,
    /// Событий пройдено последним вызовом (новые, неполный срезанный
    /// блок, первый кадр после среза).
    pub last_scanned: u64,
    /// Событий пройдено всего.
    pub scanned: u64,
}

/// Инкрементальный [`memory_report`] для живой записи: отчёт по уже
/// учтённому префиксу событий окна плюс досчёт новых.
///
/// Держит суммы учтённых событий блоками по `BLOCK_EVENTS` и кадры
/// окна. Следующий вызов с тем же пулом, потоком и набором кадров и
/// окном, которое не сдвинулось назад, находит учтённый префикс в новом
/// снимке (по последнему учтённому событию) и:
///
/// - срезанное удержанием или сдвигом начала окна вычитает — целые
///   блоки, неполный пересчитывает по оставшимся событиям;
/// - новые события добавляет — `O(новых)`;
/// - кадры дописывает, разнесение событий по кадрам продолжает с места;
/// - сборка отчёта — `O(колсайтов + стеков + пулов + кадров + живых)`.
///
/// Запоздавшие события (вставленные не в конец истории), другой набор
/// кадров, окно назад — полный пересчёт. Результат всегда равен
/// [`memory_report`] (проверяется свойством на случайной ленте).
#[derive(Clone, Debug, Default)]
pub struct MemoryReportCache {
    state: Option<State>,
    stats: MemoryCacheStats,
}

impl MemoryReportCache {
    /// Пустой кэш.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Забыть накопленное (другой захват — необязательно: префикс не
    /// узнается, и следующий вызов пересчитает сам).
    pub fn clear(&mut self) {
        self.state = None;
    }

    /// Счётчики пересчётов и досчётов.
    #[must_use]
    pub const fn stats(&self) -> MemoryCacheStats {
        self.stats
    }

    /// Отчёт, равный [`memory_report`], досчётом по накопленному.
    pub fn report(&mut self, capture: &Capture, query: &MemoryQuery) -> MemoryReport {
        let range = effective_range(capture, query.range);
        let filter = Filter::of(query);
        let mut scanned = 0u64;
        let reused = match &mut self.state {
            Some(s) if s.filter == filter && s.frame_set == query.frame_set => {
                s.sync(capture, range, &mut scanned)
            }
            _ => false,
        };
        if reused {
            self.stats.updates += 1;
        } else {
            self.state = None;
            let mut s = State::new(capture, filter, query.frame_set, range);
            scanned = 0;
            let ok = s.sync(capture, range, &mut scanned);
            debug_assert!(ok, "сборка с нуля всегда проходит");
            self.stats.rebuilds += 1;
            self.state = Some(s);
        }
        self.stats.last_scanned = scanned;
        self.stats.scanned += scanned;
        match &self.state {
            Some(s) => s.finish(capture, query, range),
            None => MemoryReport::default(),
        }
    }
}

/// Churn по кадрам.
fn churn(frames: &[FrameMem]) -> ChurnSummary {
    if frames.is_empty() {
        return ChurnSummary::default();
    }
    let n = frames.len();
    let mut allocs: Vec<u64> = frames.iter().map(|f| f.allocs).collect();
    let (max_i, max_f) = frames
        .iter()
        .enumerate()
        .max_by_key(|(i, f)| (f.allocs, std::cmp::Reverse(*i)))
        .map_or((None, 0), |(i, f)| (Some(i), f.allocs));
    let sum_allocs: u64 = allocs.iter().sum();
    let sum_bytes: u64 = frames.iter().map(|f| f.alloc_bytes).sum();
    let k = ((n as f64 * 0.95).ceil() as usize).clamp(1, n) - 1;
    let (_, p95, _) = allocs.select_nth_unstable(k);
    ChurnSummary {
        frames: n,
        mean_allocs: sum_allocs as f64 / n as f64,
        p95_allocs: *p95,
        max_allocs: max_f,
        max_frame: max_i,
        mean_bytes: sum_bytes as f64 / n as f64,
        max_bytes: frames.iter().map(|f| f.alloc_bytes).max().unwrap_or(0),
    }
}

/// Рост без возврата по последним `query.leak_frames` кадрам — только
/// кадрам после последнего перезапуска учёта до конца окна `end`: на
/// перезапуске живые уходят в «неизвестной судьбы», ряд проседает, и
/// «пол» до перезапуска ниже пола после — это не рост. Меньше двух таких
/// кадров — `None`.
fn growth(capture: &Capture, frames: &[FrameMem], query: &MemoryQuery, end: u64) -> Option<Growth> {
    let epoch = epoch_at(capture, end);
    let frames = &frames[frames.partition_point(|f| f.range.start_ns < epoch)..];
    let n = query.leak_frames.min(frames.len());
    if n < 2 {
        return None;
    }
    let run = &frames[frames.len() - n..];
    let floors: Vec<u64> = run.iter().map(|f| f.live_min).collect();
    // Минимум оставшихся полов (не убывает) и сколько раз он рос.
    let mut suffix = vec![0u64; n];
    let mut cur = u64::MAX;
    for i in (0..n).rev() {
        cur = cur.min(floors[i]);
        suffix[i] = cur;
    }
    let rising = suffix.windows(2).filter(|w| w[1] > w[0]).count();
    let floor_min = suffix[0];
    let floor_end = floors[n - 1];
    let first = run[0];
    let last = run[n - 1];
    let window = TimeRange::new(first.range.start_ns, last.range.end_ns);
    // Причина роста — выделения прогона до его последнего кадра, живые
    // на конец: они держат «полы» кадров. Выделенное в последнем кадре
    // (ещё не прожившее ни одной границы кадра) — не рост.
    let mut groups = Groups::new(query.by_callsite);
    live_at(
        capture,
        (window.start_ns, last.range.start_ns),
        window.end_ns,
        query.pool,
        |stack, cs, pool, bytes, t, ptr, thread| {
            if query.thread.is_none_or(|q| q == thread) {
                groups.add(stack, cs, pool, bytes, t, ptr, thread);
            }
        },
    );
    Some(Growth {
        frames: n,
        first_frame: first.index,
        last_frame: last.index,
        range: window,
        floor_min,
        floor_end,
        retained: floor_end.saturating_sub(floor_min),
        rising_frames: rising,
        groups: groups.finish(query.max_leak_groups.max(16)),
    })
}

// ── Дерево стеков выделений ────────────────────────────────────────────

/// Имена кадров стека по адресу. `None` — имени нет: кадр подписывается
/// `модуль+0xсмещение`. Любое замыкание `Fn(u64) -> Option<Arc<str>>` —
/// резолвер; без символов — [`NoSymbols`]. Символизация PDB/DWARF —
/// крейт `prof-symbols` (`CaptureSymbols` — синхронно, `ServiceNames` —
/// фоновым потоком для UI); адреса стеков — адреса возврата.
pub trait FrameNames {
    /// Имя кадра по адресу.
    fn name(&self, addr: u64) -> Option<Arc<str>>;
}

impl<F: Fn(u64) -> Option<Arc<str>>> FrameNames for F {
    fn name(&self, addr: u64) -> Option<Arc<str>> {
        self(addr)
    }
}

/// Резолвер без символов: все кадры — `модуль+0xсмещение`.
#[derive(Copy, Clone, Debug, Default)]
pub struct NoSymbols;

impl FrameNames for NoSymbols {
    fn name(&self, _addr: u64) -> Option<Arc<str>> {
        None
    }
}

/// Подпись кадра в `out` (дописывает): имя резолвера, иначе
/// `модуль+0xсмещение`, вне модулей — `0xадрес`.
pub fn write_frame_label(out: &mut String, capture: &Capture, addr: u64, names: &dyn FrameNames) {
    use std::fmt::Write as _;
    if let Some(name) = names.name(addr) {
        out.push_str(&name);
        return;
    }
    let _ = match capture.mem().module_of(addr) {
        Some((m, off)) => write!(out, "{}+0x{off:X}", m.file_name()),
        None => write!(out, "0x{addr:X}"),
    };
}

/// Стек выделений за окно (дедупликация: одна строка на id стека).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct StackMemRow {
    /// Стек выделения (0 — без стека).
    pub stack: u32,
    /// Выделений в окне (с этим стеком).
    pub allocs: u64,
    /// Байт выделено.
    pub alloc_bytes: u64,
    /// Освобождений в окне блоков этого стека.
    pub frees: u64,
    /// Байт освобождено.
    pub free_bytes: u64,
    /// Выделено в окне и живо на его конец: штук.
    pub live: u64,
    /// … байт.
    pub live_bytes: u64,
}

impl StackMemRow {
    /// Выделено − освобождено (блоков этого стека) за окно, байт.
    #[must_use]
    pub const fn net(&self) -> i64 {
        self.alloc_bytes as i64 - self.free_bytes as i64
    }

    fn add(&mut self, o: &Self) {
        self.allocs += o.allocs;
        self.alloc_bytes = self.alloc_bytes.saturating_add(o.alloc_bytes);
        self.frees += o.frees;
        self.free_bytes = self.free_bytes.saturating_add(o.free_bytes);
        self.live += o.live;
        self.live_bytes = self.live_bytes.saturating_add(o.live_bytes);
    }
}

/// Нет узла (родитель корня дерева стеков).
pub const NO_STACK_NODE: u32 = u32::MAX;

/// Узел дерева стеков: путь кадров от корня; числа — включительно (все
/// стеки через узел).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct StackNode {
    /// Адрес кадра; у узла «без стека» — 0.
    pub frame: u64,
    /// Родитель ([`NO_STACK_NODE`] у корня).
    pub parent: u32,
    /// Глубина (корень — 0).
    pub depth: u32,
    /// Узел «без стека» (выделения без записанного стека).
    pub no_stack: bool,
    /// Стек-образец через узел (первый по порядку строк).
    pub stack: u32,
    /// Стеков через узел.
    pub stacks: u32,
    /// Сумма стеков через узел.
    pub mem: StackMemRow,
    /// Стеки, кончающиеся на узле («своё»): выделений.
    pub self_allocs: u64,
    /// … байт.
    pub self_bytes: u64,
    /// … живых байт.
    pub self_live_bytes: u64,
}

/// Параметры [`StackTree::build`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct StackTreeOptions {
    /// Снизу вверх: корень — место выделения, дети — вызывающие (иначе
    /// сверху вниз: корень — внешний кадр, лист — место выделения).
    pub bottom_up: bool,
    /// Только живые на конец окна (порядок — по живым байтам).
    pub live_only: bool,
}

/// Дерево стеков выделений (top-down или bottom-up) из дедуплицированных
/// стеков [`MemoryReport::stacks`]: `O(стеков × глубина)` на сборку,
/// дети по убыванию байт (живых байт при [`StackTreeOptions::live_only`]).
/// Сумма корней равна итогу строк (каждый стек — ровно в одном корне).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StackTree {
    nodes: Vec<StackNode>,
    /// Дети узла `i` — `kids[child_start[i]..child_start[i + 1]]`.
    child_start: Vec<u32>,
    kids: Vec<u32>,
    roots: Vec<u32>,
    options: StackTreeOptions,
    total: StackMemRow,
}

impl StackTree {
    /// Собрать по строкам стеков отчёта.
    #[must_use]
    pub fn build(capture: &Capture, stacks: &[StackMemRow], options: StackTreeOptions) -> Self {
        let m = capture.mem();
        let mut nodes: Vec<StackNode> = Vec::new();
        let mut index: Map<(u32, u64, bool), u32> = Map::default();
        let mut total = StackMemRow::default();
        for row in stacks {
            if options.live_only && row.live == 0 {
                continue;
            }
            total.add(row);
            let frames = m.callstack(row.stack).unwrap_or(&[]);
            let mut parent = NO_STACK_NODE;
            let mut visit = |addr: u64, no_stack: bool, parent: &mut u32| {
                let depth = if *parent == NO_STACK_NODE {
                    0
                } else {
                    nodes[*parent as usize].depth + 1
                };
                let id = *index.entry((*parent, addr, no_stack)).or_insert_with(|| {
                    nodes.push(StackNode {
                        frame: addr,
                        parent: *parent,
                        depth,
                        no_stack,
                        stack: row.stack,
                        ..StackNode::default()
                    });
                    (nodes.len() - 1) as u32
                });
                let n = &mut nodes[id as usize];
                n.mem.add(row);
                n.stacks += 1;
                *parent = id;
            };
            if frames.is_empty() {
                visit(0, true, &mut parent);
            } else if options.bottom_up {
                for &a in frames {
                    visit(a, false, &mut parent);
                }
            } else {
                for &a in frames.iter().rev() {
                    visit(a, false, &mut parent);
                }
            }
            let leaf = &mut nodes[parent as usize];
            leaf.self_allocs += row.allocs;
            leaf.self_bytes = leaf.self_bytes.saturating_add(row.alloc_bytes);
            leaf.self_live_bytes = leaf.self_live_bytes.saturating_add(row.live_bytes);
        }
        // Дети — плоским списком по родителю, по убыванию веса.
        let key = |n: &StackNode| {
            if options.live_only {
                (n.mem.live_bytes, n.mem.live, n.mem.alloc_bytes)
            } else {
                (n.mem.alloc_bytes, n.mem.allocs, n.mem.live_bytes)
            }
        };
        let mut order: Vec<u32> = (0..nodes.len() as u32).collect();
        order.sort_by(|&a, &b| {
            let (x, y) = (&nodes[a as usize], &nodes[b as usize]);
            x.parent
                .cmp(&y.parent)
                .then(key(y).cmp(&key(x)))
                .then(x.no_stack.cmp(&y.no_stack))
                .then(x.frame.cmp(&y.frame))
        });
        // Корни (`parent == NO_STACK_NODE` — наибольший) — в конце порядка.
        let split = order.partition_point(|&i| nodes[i as usize].parent != NO_STACK_NODE);
        let roots = order[split..].to_vec();
        let kids = order[..split].to_vec();
        let mut child_start = vec![0u32; nodes.len() + 1];
        for &k in &kids {
            child_start[nodes[k as usize].parent as usize + 1] += 1;
        }
        for i in 0..nodes.len() {
            child_start[i + 1] += child_start[i];
        }
        Self {
            nodes,
            child_start,
            kids,
            roots,
            options,
            total,
        }
    }

    /// Параметры сборки.
    #[must_use]
    pub const fn options(&self) -> StackTreeOptions {
        self.options
    }

    /// Узлов.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Нет узлов.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Корни по убыванию веса.
    #[must_use]
    pub fn roots(&self) -> &[u32] {
        &self.roots
    }

    /// Узел.
    #[must_use]
    pub fn node(&self, id: u32) -> Option<&StackNode> {
        self.nodes.get(id as usize)
    }

    /// Дети узла по убыванию веса.
    #[must_use]
    pub fn children(&self, id: u32) -> &[u32] {
        let i = id as usize;
        match (self.child_start.get(i), self.child_start.get(i + 1)) {
            (Some(&a), Some(&b)) => &self.kids[a as usize..b as usize],
            _ => &[],
        }
    }

    /// Итог учтённых строк (= сумма корней).
    #[must_use]
    pub const fn total(&self) -> StackMemRow {
        self.total
    }

    /// Путь узлов стека `stack` от корня (пусто — стека нет в дереве).
    #[must_use]
    pub fn path_of(&self, capture: &Capture, stack: u32) -> Vec<u32> {
        let frames = capture.mem().callstack(stack).unwrap_or(&[]);
        let keys: Vec<(u64, bool)> = if frames.is_empty() {
            vec![(0, true)]
        } else if self.options.bottom_up {
            frames.iter().map(|&a| (a, false)).collect()
        } else {
            frames.iter().rev().map(|&a| (a, false)).collect()
        };
        let mut path = Vec::new();
        let mut level: &[u32] = &self.roots;
        for (addr, no_stack) in keys {
            let Some(&id) = level.iter().find(|&&i| {
                let n = &self.nodes[i as usize];
                n.frame == addr && n.no_stack == no_stack
            }) else {
                break;
            };
            path.push(id);
            level = self.children(id);
        }
        path
    }
}

// ── Список выделений ───────────────────────────────────────────────────

/// Выделение ещё живо на конец истории ([`AllocRow::freed_ns`]).
pub const ALLOC_LIVE: u64 = u64::MAX;

/// Что показать в [`alloc_list`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct AllocListQuery {
    /// Окно (выделения в нём).
    pub range: TimeRange,
    /// Только пул; `None` — все.
    pub pool: Option<u32>,
    /// Только поток выделения; `None` — все.
    pub thread: Option<u32>,
    /// Только живые на конец окна (известной судьбы).
    pub live_only: bool,
    /// Размер не меньше, байт.
    pub min_size: u64,
}

impl AllocListQuery {
    /// Все выделения окна.
    #[must_use]
    pub const fn new(range: TimeRange) -> Self {
        Self {
            range,
            pool: None,
            thread: None,
            live_only: false,
            min_size: 0,
        }
    }
}

/// Строка списка: выделение — индекс события в
/// [`MemTrack::events`](crate::capture::MemTrack::events) снимка, по
/// которому считали (сами события не копируются).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AllocRow {
    /// Индекс события выделения в `capture.mem().events()`.
    pub event: usize,
    /// Момент освобождения, нс; [`ALLOC_LIVE`] — живо на конец истории.
    pub freed_ns: u64,
    /// Судьба неизвестна: выделено до перезапуска учёта или поток терял
    /// события после выделения — «живо» может значить «освобождение
    /// потеряно».
    pub unknown_fate: bool,
}

impl AllocRow {
    /// Живо в момент `t`.
    #[must_use]
    pub const fn is_live_at(&self, t: u64) -> bool {
        self.freed_ns >= t
    }
}

/// Список выделений окна по времени.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AllocList {
    /// Строки по времени выделения.
    pub rows: Vec<AllocRow>,
    /// Окно (конец — не дальше конца истории).
    pub range: TimeRange,
    /// Последний перезапуск учёта до конца окна: выделения раньше —
    /// «неизвестной судьбы».
    pub epoch_ns: u64,
    /// Событий пройдено.
    pub scanned: usize,
}

/// Выделения окна с моментом освобождения — индексы событий, `O(событий
/// от начала окна до конца истории)` в фоне; таблица вьюера рисует
/// `O(видимых строк)` по индексу.
#[must_use]
pub fn alloc_list(capture: &Capture, query: &AllocListQuery) -> AllocList {
    let m = capture.mem();
    let range = effective_range(capture, query.range);
    let all = m.events();
    let from = all.partition_point(|e| e.time_ns < range.start_ns);
    let to = all.partition_point(|e| e.time_ns < range.end_ns).max(from);
    let epoch_ns = epoch_at(capture, range.end_ns);
    let mut rows = Vec::new();
    // Ключи строк `(момент, адрес, пространство)` — по времени, как строки:
    // блок освобождения ищется двоичным поиском, без хэш-таблицы.
    let mut keys: Vec<(u64, u64, u32)> = Vec::new();
    for (i, e) in all.slice(from..to).iter().enumerate() {
        if e.is_alloc()
            && e.size >= query.min_size
            && query.pool.is_none_or(|p| p == e.pool)
            && query.thread.is_none_or(|t| t == e.thread)
        {
            keys.push((e.time_ns, e.ptr, e.space()));
            rows.push(AllocRow {
                event: from + i,
                freed_ns: ALLOC_LIVE,
                unknown_fate: e.time_ns < epoch_ns,
            });
        }
    }
    let at = |t: u64, ptr: u64, space: u32| -> Option<usize> {
        let i = keys.partition_point(|k| k.0 < t);
        keys[i..]
            .iter()
            .take_while(|k| k.0 == t)
            .position(|k| k.1 == ptr && k.2 == space)
            .map(|j| i + j)
    };
    // Освобождения блоков окна — до конца истории.
    if !rows.is_empty() {
        for e in all.tail(from).iter() {
            if e.is_free()
                && e.alloc_ns >= range.start_ns
                && e.alloc_ns < range.end_ns
                && let Some(r) = at(e.alloc_ns, e.ptr, e.space())
            {
                rows[r].freed_ns = e.time_ns;
                rows[r].unknown_fate |= e.flags & (mem_flags::UNCERTAIN | mem_flags::LOST) != 0;
            }
        }
    }
    // Живые на конец истории: судьба — по живому множеству.
    for a in m.live() {
        if a.time_ns >= range.start_ns
            && a.time_ns < range.end_ns
            && let Some(r) = at(a.time_ns, a.ptr, a.space)
            && rows[r].freed_ns == ALLOC_LIVE
            && m.is_fate_unknown(a)
        {
            rows[r].unknown_fate = true;
        }
    }
    if query.live_only {
        rows.retain(|r| r.freed_ns >= range.end_ns && !r.unknown_fate);
    }
    AllocList {
        rows,
        range,
        epoch_ns,
        scanned: all.len() - from,
    }
}

/// Строка стека для людей: адреса как `модуль+0xсмещение`; первые `max`
/// кадров. С символами — [`callstack_text_with`].
#[must_use]
pub fn callstack_text(capture: &Capture, stack: u32, max: usize) -> String {
    callstack_text_with(capture, stack, max, &NoSymbols)
}

/// Строка стека для людей с резолвером имён (`prof-symbols`:
/// `функция (файл:строка)`); кадр без имени — `модуль+0xсмещение`, вне
/// модулей — `0xадрес`; первые `max` кадров через ` ← `.
#[must_use]
pub fn callstack_text_with(
    capture: &Capture,
    stack: u32,
    max: usize,
    names: &dyn FrameNames,
) -> String {
    let Some(frames) = capture.mem().callstack(stack) else {
        return String::new();
    };
    let mut out = String::new();
    for (i, &addr) in frames.iter().take(max).enumerate() {
        if i > 0 {
            out.push_str(" ← ");
        }
        write_frame_label(&mut out, capture, addr, names);
    }
    if frames.len() > max {
        use std::fmt::Write as _;
        if !out.is_empty() {
            out.push_str(" ← ");
        }
        let _ = write!(out, "… +{}", frames.len() - max);
    }
    out
}

/// Имя пула (`0` — «heap»).
#[must_use]
pub fn pool_name(capture: &Capture, pool: u32) -> String {
    if pool == 0 {
        return "heap".into();
    }
    capture
        .location(LocationId::from_raw(pool))
        .map_or_else(|| format!("pool #{pool}"), |l| l.name.to_string())
}

/// Байты для людей: `512 B`, `1.50 KiB`, `12.0 MiB`, `3.25 GiB`.
#[must_use]
pub fn fmt_bytes(bytes: f64) -> String {
    let a = bytes.abs();
    let (v, unit) = if a < 1024.0 {
        return format!("{bytes:.0} B");
    } else if a < 1024.0 * 1024.0 {
        (bytes / 1024.0, "KiB")
    } else if a < 1024.0 * 1024.0 * 1024.0 {
        (bytes / (1024.0 * 1024.0), "MiB")
    } else {
        (bytes / (1024.0 * 1024.0 * 1024.0), "GiB")
    };
    let digits = if v.abs() >= 100.0 {
        0
    } else if v.abs() >= 10.0 {
        1
    } else {
        2
    };
    format!("{v:.digits$} {unit}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{AllocRecord, BlockWriter};

    fn id(raw: u32) -> LocationId {
        LocationId::from_raw(raw)
    }

    /// Кадры по 1000 нс; в каждом — `churn` выделений-освобождений в зоне
    /// 2 и одна утечка 100 байт в зоне 3 со стеком 1.
    fn capture(frames: u64, churn: u64) -> Capture {
        let mut c = Capture::new();
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 0, 0);
        w.def_callsite(
            id(1),
            &crate::Location::new("frame", "f.rs", 1, "f").with_role(crate::Role::Frame),
        );
        w.def_callsite(id(2), &crate::Location::new("churn", "f.rs", 2, "f"));
        w.def_callsite(id(3), &crate::Location::new("leak", "f.rs", 3, "f"));
        w.def_callstack(1, &[0x10, 0x20]);
        c.ingest_block(&w.finish());
        let mut ptr = 0x1000u64;
        for f in 0..frames {
            w.begin(Vec::new(), 1, f, 0);
            let t0 = f * 1000;
            w.frame_mark(t0, id(1));
            w.zone_begin(t0 + 1, id(2));
            for k in 0..churn {
                let p = 0x100 + k * 16;
                w.mem_alloc(
                    t0 + 2 + k * 2,
                    &AllocRecord {
                        ptr: p,
                        size: 16,
                        align: 8,
                        ..AllocRecord::default()
                    },
                );
                w.mem_free(t0 + 3 + k * 2, p, 0, 0);
            }
            w.zone_end(t0 + 500, false);
            w.zone_begin(t0 + 600, id(3));
            w.mem_alloc(
                t0 + 601,
                &AllocRecord {
                    ptr,
                    size: 100,
                    align: 8,
                    callstack: 1,
                    ..AllocRecord::default()
                },
            );
            ptr += 0x100;
            w.zone_end(t0 + 700, false);
            if f + 1 == frames {
                w.frame_mark(t0 + 1000, id(1));
            }
            c.ingest_block(&w.finish());
        }
        c
    }

    #[test]
    fn report_counts_churn_leaks_and_growth() {
        let c = capture(10, 5);
        let r = memory_report(&c, &MemoryQuery::new(TimeRange::all()));
        assert_eq!(r.summary.allocs, 10 * 6);
        assert_eq!(r.summary.frees, 10 * 5);
        assert_eq!(r.summary.live_end, 1000);
        assert_eq!(r.frames.len(), 10);
        assert_eq!(r.churn.max_allocs, 6);
        assert!((r.churn.mean_allocs - 6.0).abs() < 1e-9);
        let top = r.top_callsites(MemOrder::Count, 1)[0];
        assert_eq!((top.callsite, top.allocs, top.net()), (id(2), 50, 0));
        let leak = r.top_callsites(MemOrder::Live, 1)[0];
        assert_eq!((leak.callsite, leak.live_bytes), (id(3), 1000));
        assert_eq!(r.leaks.len(), 1);
        assert_eq!(
            (r.leak_groups_total, r.leak_bytes_total, r.leak_count_total),
            (1, 1000, 10)
        );
        assert_eq!(
            (r.leaks[0].stack, r.leaks[0].count, r.leaks[0].bytes),
            (1, 10, 1000)
        );
        let g = r.growth.unwrap();
        assert_eq!(g.frames, 10);
        assert_eq!(g.rising_frames, 9, "пол растёт каждый кадр");
        assert_eq!(g.retained, 900);
        assert_eq!(g.groups[0].stack, 1);
        assert_eq!(callstack_text(&c, 1, 8), "0x10 ← 0x20");
        // Окно: только кадры 2..5, живые на конец окна — выделенные в нём.
        let w = memory_report(&c, &MemoryQuery::new(TimeRange::new(2_000, 5_000)));
        assert_eq!(w.frames.len(), 3);
        assert_eq!(w.leaks[0].count, 3);
        assert_eq!(w.summary.live_start, 200);
        assert_eq!(w.summary.live_end, 500);
    }

    #[test]
    fn leaks_group_by_callsite_on_request() {
        let mut c = capture(4, 1);
        // Та же зона 3, другой стек: по стеку — две группы, по зоне — одна.
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 1, 0);
        w.def_callstack(2, &[0x30]);
        c.ingest_block(&w.finish());
        // Следующий блок потока 1 (разрыв `seq` — потеря событий).
        w.begin(Vec::new(), 1, 4, 0);
        w.zone_begin(4_100, id(3));
        w.mem_alloc(
            4_101,
            &AllocRecord {
                ptr: 0x9000,
                size: 50,
                align: 8,
                callstack: 2,
                ..AllocRecord::default()
            },
        );
        w.zone_end(4_200, false);
        c.ingest_block(&w.finish());
        let by_stack = memory_report(&c, &MemoryQuery::new(TimeRange::all()));
        assert_eq!(by_stack.leaks.len(), 2);
        // Усечение групп не трогает полных итогов.
        let cut = memory_report(
            &c,
            &MemoryQuery {
                max_leak_groups: 1,
                ..MemoryQuery::new(TimeRange::all())
            },
        );
        assert_eq!(cut.leaks.len(), 1);
        assert_eq!(
            (
                cut.leak_groups_total,
                cut.leak_bytes_total,
                cut.leak_count_total
            ),
            (2, 450, 5)
        );
        let q = MemoryQuery {
            by_callsite: true,
            ..MemoryQuery::new(TimeRange::all())
        };
        let by_site = memory_report(&c, &q);
        assert_eq!(by_site.leaks.len(), 1, "{:?}", by_site.leaks);
        let g = &by_site.leaks[0];
        assert_eq!((g.callsite, g.count, g.bytes), (id(3), 5, 450));
        assert_eq!(g.stack, 1, "стек группы — у старейшего выделения");
        assert_eq!(g.oldest_ns, 601);
    }

    /// Перезапуск учёта посреди прогона: живые уходят в «неизвестной
    /// судьбы», ряд проседает, после — приложение выделяет столько же
    /// заново. Прежний расчёт видел «рост» от провала до нового уровня.
    #[test]
    fn growth_after_accounting_restart_is_not_false() {
        let build = |restart: bool| {
            let mut c = Capture::new();
            let mut w = BlockWriter::new();
            w.begin(Vec::new(), 0, 0, 0);
            w.def_callsite(
                id(1),
                &crate::Location::new("frame", "f.rs", 1, "f").with_role(crate::Role::Frame),
            );
            c.ingest_block(&w.finish());
            let alloc = |w: &mut BlockWriter, t: u64, ptr: u64| {
                w.mem_alloc(
                    t,
                    &AllocRecord {
                        ptr,
                        size: 1000,
                        align: 8,
                        ..AllocRecord::default()
                    },
                );
            };
            for f in 0..10u64 {
                w.begin(Vec::new(), 1, f, 0);
                let t0 = f * 1000;
                w.frame_mark(t0, id(1));
                if f == 0 {
                    alloc(&mut w, t0 + 5, 0xA000);
                }
                if f == 5 {
                    if restart {
                        w.mem_sample_mark(t0 + 500, 0);
                    }
                    alloc(&mut w, t0 + 600, 0xB000);
                }
                if f == 9 {
                    w.frame_mark(t0 + 1000, id(1));
                }
                c.ingest_block(&w.finish());
            }
            c
        };
        // Без перезапуска оба выделения — настоящий рост (от пустого
        // начала первого кадра).
        let r = memory_report(&build(false), &MemoryQuery::new(TimeRange::all()));
        assert_eq!(r.growth.expect("рост").retained, 2000);
        // С перезапуском: судим только о кадрах после него — роста нет.
        let r = memory_report(&build(true), &MemoryQuery::new(TimeRange::all()));
        let g = r.growth.expect("кадров после перезапуска хватает");
        assert_eq!(g.retained, 0, "{g:?}");
        assert_eq!(g.rising_frames, 0);
        assert_eq!(g.first_frame, 6, "кадр с перезапуском — не в прогоне");
    }

    #[test]
    fn pools_come_from_the_same_pass() {
        let c = synth_mem(30);
        let r = memory_report(&c, &MemoryQuery::new(TimeRange::all()));
        assert!(r.pools.len() >= 2, "{:?}", r.pools);
        let m = c.mem();
        for p in &r.pools {
            let (mut a, mut f) = (0u64, 0u64);
            for e in m.events().iter().filter(|e| e.pool == p.pool) {
                if e.is_alloc() {
                    a += 1;
                } else {
                    f += 1;
                }
            }
            assert_eq!((p.allocs, p.frees), (a, f), "пул {}", p.pool);
        }
    }

    // ── Лента для свойств ──────────────────────────────────────────────

    /// Операция ленты.
    #[derive(Clone, Debug)]
    enum Op {
        /// Выделение: поток, зона (0 — вне зон), пул (1 — свой), стек,
        /// размер.
        Alloc(u8, u8, u8, u8, u16),
        /// Освобождение живого блока (индекс по модулю живых), поток.
        Free(u16, u8),
        /// Перевыделение живого блока.
        Realloc(u16, u16),
        /// Отметка кадра.
        Frame,
        /// Слив партии в захват.
        Flush,
        /// Удержание: срезать историю до доли (%) от начала.
        Retain(u8),
        /// Перезапуск учёта.
        Epoch,
        /// Потеря блока потока (разрыв `seq`).
        Gap(u8),
    }

    fn op() -> impl proptest::strategy::Strategy<Value = Op> {
        use proptest::prelude::*;
        prop_oneof![
            8 => (1u8..4, 0u8..4, 0u8..2, 0u8..4, 1u16..512)
                .prop_map(|(t, z, p, s, n)| Op::Alloc(t, z, p, s, n)),
            5 => (any::<u16>(), 1u8..4).prop_map(|(i, t)| Op::Free(i, t)),
            1 => (any::<u16>(), 1u16..900).prop_map(|(i, n)| Op::Realloc(i, n)),
            2 => Just(Op::Frame),
            3 => Just(Op::Flush),
            1 => (1u8..100).prop_map(Op::Retain),
            1 => Just(Op::Epoch),
            1 => (1u8..4).prop_map(Op::Gap),
        ]
    }

    /// Проигрыватель ленты: захват, блоки потоков, живые адреса.
    struct Tape {
        cap: Capture,
        t: u64,
        seq: [u64; 4],
        blocks: [Option<BlockWriter>; 4],
        live: Vec<u64>,
        next_ptr: u64,
    }

    impl Tape {
        fn new() -> Self {
            let mut cap = Capture::new();
            let mut w = BlockWriter::new();
            w.begin(Vec::new(), 0, 0, 0);
            w.def_callsite(
                id(1),
                &crate::Location::new("frame", "f.rs", 1, "f").with_role(crate::Role::Frame),
            );
            for z in 2..=4 {
                w.def_callsite(id(z), &crate::Location::new("zone", "f.rs", z, "f"));
            }
            w.def_callsite(
                id(5),
                &crate::Location::new("pool", "f.rs", 5, "f").with_role(crate::Role::Pool),
            );
            w.def_callstack(1, &[0x10, 0x20, 0x30]);
            w.def_callstack(2, &[0x11, 0x20, 0x30]);
            w.def_callstack(3, &[0x12, 0x21]);
            cap.ingest_block(&w.finish());
            Self {
                cap,
                t: 100,
                seq: [1; 4],
                blocks: [None, None, None, None],
                live: Vec::new(),
                next_ptr: 0x1000,
            }
        }

        fn w(&mut self, thread: u8) -> &mut BlockWriter {
            let i = usize::from(thread);
            if self.blocks[i].is_none() {
                let mut w = BlockWriter::new();
                w.begin(Vec::new(), u32::from(thread), self.seq[i], 0);
                self.seq[i] += 1;
                self.blocks[i] = Some(w);
            }
            self.blocks[i].as_mut().expect("блок")
        }

        /// Блоки — по порядку потоков; время растёт между сливами.
        fn flush(&mut self) {
            let mut bytes = Vec::new();
            for b in &mut self.blocks {
                if let Some(mut w) = b.take() {
                    bytes.push(w.finish());
                }
            }
            for b in bytes {
                self.cap.ingest_block(&b);
            }
        }

        fn tick(&mut self) -> u64 {
            self.t += 7;
            self.t
        }

        fn apply(&mut self, op: &Op) {
            match *op {
                Op::Alloc(thread, zone, pool, stack, size) => {
                    let t = self.tick();
                    let ptr = self.next_ptr;
                    self.next_ptr += 0x100;
                    let w = self.w(thread);
                    if zone > 0 {
                        w.zone_begin(t, id(1 + u32::from(zone.min(3))));
                    }
                    w.mem_alloc(
                        t + 1,
                        &AllocRecord {
                            ptr,
                            size: u64::from(size),
                            align: 8,
                            pool: if pool == 1 { 5 } else { 0 },
                            callstack: u32::from(stack),
                            ..AllocRecord::default()
                        },
                    );
                    if zone > 0 {
                        w.zone_end(t + 2, false);
                    }
                    self.t += 3;
                    self.live.push(ptr);
                }
                Op::Free(i, thread) => {
                    if self.live.is_empty() {
                        return;
                    }
                    let ptr = self.live.swap_remove(usize::from(i) % self.live.len());
                    let t = self.tick();
                    self.w(thread).mem_free(t, ptr, 0, 0);
                }
                Op::Realloc(i, size) => {
                    if self.live.is_empty() {
                        return;
                    }
                    let k = usize::from(i) % self.live.len();
                    let old = self.live[k];
                    let new = self.next_ptr;
                    self.next_ptr += 0x100;
                    self.live[k] = new;
                    let t = self.tick();
                    self.w(1).mem_realloc(
                        t,
                        &crate::format::ReallocRecord {
                            old_ptr: old,
                            new_ptr: new,
                            new_size: u64::from(size),
                            align: 8,
                            ..crate::format::ReallocRecord::default()
                        },
                    );
                }
                Op::Frame => {
                    let t = self.tick();
                    self.w(1).frame_mark(t, id(1));
                }
                Op::Flush => self.flush(),
                Op::Retain(pct) => {
                    self.flush();
                    let (a, b) = (self.cap.start_ns(), self.cap.end_ns());
                    let cut = a + b.saturating_sub(a) * u64::from(pct) / 100;
                    self.cap.retain_since(cut);
                }
                Op::Epoch => {
                    let t = self.tick();
                    self.w(1).mem_sample_mark(t, 0);
                }
                Op::Gap(thread) => {
                    self.flush();
                    self.seq[usize::from(thread)] += 1;
                }
            }
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig {
            cases: 96,
            ..proptest::prelude::ProptestConfig::default()
        })]

        /// Досчёт кэша равен полному пересчёту на каждом шаге случайной
        /// ленты (удержание, перезапуски, кадры, окно, фильтры).
        #[test]
        fn incremental_report_equals_full_recompute(
            ops in proptest::collection::vec(op(), 1..160),
            pool in proptest::option::of(0u32..2),
            thread in proptest::option::of(1u32..4),
            window in proptest::option::of((0u64..400, 200u64..2000)),
            leak_frames in 0usize..6,
        ) {
            let mut tape = Tape::new();
            let mut cache = MemoryReportCache::new();
            let pool = pool.map(|p| if p == 1 { 5 } else { 0 });
            for (step, op) in ops.iter().enumerate() {
                tape.apply(op);
                if !matches!(op, Op::Flush | Op::Retain(_)) && step + 1 != ops.len() {
                    continue;
                }
                tape.flush();
                let cap = tape.cap.clone();
                // Окно ползёт вперёд вместе с историей.
                let range = window.map_or(TimeRange::all(), |(lag, len)| {
                    let end = cap.end_ns().saturating_sub(lag);
                    TimeRange::new(end.saturating_sub(len), end)
                });
                let q = MemoryQuery {
                    pool,
                    thread,
                    leak_frames,
                    max_leak_groups: 3,
                    ..MemoryQuery::new(range)
                };
                let inc = cache.report(&cap, &q);
                let full = memory_report(&cap, &q);
                proptest::prop_assert_eq!(&inc, &full, "шаг {}", step);
            }
        }
    }

    #[test]
    fn cache_reuses_the_prefix_and_scans_only_new_events() {
        let mut tape = Tape::new();
        let mut cache = MemoryReportCache::new();
        let q = MemoryQuery::new(TimeRange::all());
        for k in 0..4000u16 {
            tape.apply(&Op::Alloc(
                1 + (k % 3) as u8,
                (k % 4) as u8,
                0,
                (k % 4) as u8,
                k % 500 + 1,
            ));
            if k % 3 == 0 {
                tape.apply(&Op::Free(k, 1));
            }
            if k % 50 == 0 {
                tape.apply(&Op::Frame);
            }
        }
        tape.flush();
        let _ = cache.report(&tape.cap, &q);
        assert_eq!(cache.stats().rebuilds, 1);
        for _ in 0..10 {
            tape.apply(&Op::Alloc(1, 1, 0, 1, 64));
        }
        tape.flush();
        let n = tape.cap.mem().events().len();
        let inc = cache.report(&tape.cap, &q);
        assert_eq!(cache.stats().rebuilds, 1, "префикс узнан");
        assert_eq!(cache.stats().updates, 1);
        assert!(
            cache.stats().last_scanned < 200,
            "досчёт — новые события и хвост после последнего кадра, не {n}: {:?}",
            cache.stats()
        );
        assert_eq!(inc, memory_report(&tape.cap, &q));
        // Удержание срезало начало: вычитание, не полный пересчёт.
        let (a, b) = (tape.cap.start_ns(), tape.cap.end_ns());
        tape.cap.retain_since(a + (b - a) / 3);
        let inc = cache.report(&tape.cap, &q);
        assert_eq!(cache.stats().rebuilds, 1, "срез начала — досчёт");
        assert_eq!(inc, memory_report(&tape.cap, &q));
    }

    #[test]
    fn late_event_forces_rebuild_and_stays_exact() {
        let mut tape = Tape::new();
        let mut cache = MemoryReportCache::new();
        let q = MemoryQuery::new(TimeRange::all());
        for k in 0..50u16 {
            tape.apply(&Op::Alloc(1, 1, 0, 1, k + 1));
        }
        tape.flush();
        let _ = cache.report(&tape.cap, &q);
        // Поток 2 присылает событие из прошлого.
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 2, 1, 0);
        w.mem_alloc(
            150,
            &AllocRecord {
                ptr: 0xF_0000,
                size: 32,
                align: 8,
                ..AllocRecord::default()
            },
        );
        tape.cap.ingest_block(&w.finish());
        let inc = cache.report(&tape.cap, &q);
        assert_eq!(inc, memory_report(&tape.cap, &q));
        if tape.cap.mem().integrity().late_events > 0 {
            assert_eq!(cache.stats().rebuilds, 2, "запоздавшее — полный пересчёт");
        }
    }

    // ── Дерево стеков и список выделений ───────────────────────────────

    fn synth_mem(frames: u32) -> Capture {
        crate::analysis::synth::synth_capture(&crate::analysis::synth::SynthConfig {
            frames,
            memory: true,
            ..crate::analysis::synth::SynthConfig::default()
        })
    }

    /// Узел = дети + своё; дети — по убыванию веса.
    fn check_node(t: &StackTree, id: u32, live_only: bool) {
        let n = t.node(id).expect("узел");
        let kids = t.children(id);
        let (mut a, mut b, mut l) = (n.self_allocs, n.self_bytes, n.self_live_bytes);
        for &k in kids {
            let c = t.node(k).expect("ребёнок");
            assert_eq!(c.parent, id);
            assert_eq!(c.depth, n.depth + 1);
            a += c.mem.allocs;
            b += c.mem.alloc_bytes;
            l += c.mem.live_bytes;
            check_node(t, k, live_only);
        }
        assert_eq!(
            (a, b, l),
            (n.mem.allocs, n.mem.alloc_bytes, n.mem.live_bytes)
        );
        let w = |i: u32| {
            let m = t.node(i).expect("узел").mem;
            if live_only {
                m.live_bytes
            } else {
                m.alloc_bytes
            }
        };
        assert!(kids.windows(2).all(|p| w(p[0]) >= w(p[1])));
    }

    #[test]
    fn stack_tree_sums_equal_totals_both_directions() {
        let c = synth_mem(40);
        let r = memory_report(&c, &MemoryQuery::new(TimeRange::all()));
        assert!(!r.stacks.is_empty());
        let mut all = StackMemRow::default();
        for s in &r.stacks {
            all.add(s);
        }
        // Итоги стеков = сводка.
        assert_eq!(all.allocs, r.summary.allocs);
        assert_eq!(all.alloc_bytes, r.summary.alloc_bytes);
        assert_eq!(all.live_bytes, r.leak_bytes_total);
        for bottom_up in [false, true] {
            for live_only in [false, true] {
                let o = StackTreeOptions {
                    bottom_up,
                    live_only,
                };
                let t = StackTree::build(&c, &r.stacks, o);
                let mut roots = StackMemRow::default();
                for &id in t.roots() {
                    roots.add(&t.node(id).expect("корень").mem);
                    check_node(&t, id, live_only);
                }
                assert_eq!(roots, t.total(), "{o:?}");
                if live_only {
                    assert_eq!(t.total().live_bytes, r.leak_bytes_total);
                } else {
                    assert_eq!(t.total(), all, "{o:?}");
                }
                // Путь стека ведёт к узлу с его кадром.
                let s = r
                    .stacks
                    .iter()
                    .find(|s| s.stack != 0 && (!live_only || s.live > 0));
                if let Some(s) = s {
                    let path = t.path_of(&c, s.stack);
                    let frames = c.mem().callstack(s.stack).expect("стек");
                    assert_eq!(path.len(), frames.len());
                    let leaf = t.node(*path.last().expect("путь")).expect("узел");
                    let want = if bottom_up {
                        frames[frames.len() - 1]
                    } else {
                        frames[0]
                    };
                    assert_eq!(leaf.frame, want);
                }
            }
        }
        // Подпись: резолвер подставляет имя, без него — модуль+смещение.
        let t = StackTree::build(&c, &r.stacks, StackTreeOptions::default());
        let n = t.node(t.roots()[0]).expect("корень");
        let mut s = String::new();
        write_frame_label(&mut s, &c, n.frame, &NoSymbols);
        assert!(s.contains("+0x") || s.starts_with("0x"), "{s}");
        s.clear();
        let frame = n.frame;
        let names = move |a: u64| (a == frame).then(|| Arc::<str>::from("main"));
        write_frame_label(&mut s, &c, n.frame, &names);
        assert_eq!(s, "main");
    }

    #[test]
    fn alloc_list_filters_and_lifetimes() {
        let c = synth_mem(40);
        let m = c.mem();
        let ev = m.events();
        let all = alloc_list(&c, &AllocListQuery::new(TimeRange::all()));
        let allocs = ev.iter().filter(|e| e.is_alloc()).count();
        assert_eq!(all.rows.len(), allocs);
        // По времени; освобождение — не раньше выделения.
        assert!(all.rows.windows(2).all(|w| w[0].event < w[1].event));
        for r in &all.rows {
            let e = ev.get(r.event).expect("событие");
            assert!(e.is_alloc());
            assert!(r.freed_ns == ALLOC_LIVE || r.freed_ns >= e.time_ns);
        }
        // Живые на конец = утечки отчёта.
        let live = alloc_list(
            &c,
            &AllocListQuery {
                live_only: true,
                ..AllocListQuery::new(TimeRange::all())
            },
        );
        let r = memory_report(&c, &MemoryQuery::new(TimeRange::all()));
        assert_eq!(live.rows.len() as u64, r.leak_count_total);
        // Пул и размер.
        let pool = r.pools.iter().find(|p| p.pool != 0).expect("пул").pool;
        let l = alloc_list(
            &c,
            &AllocListQuery {
                pool: Some(pool),
                min_size: 1024,
                ..AllocListQuery::new(TimeRange::all())
            },
        );
        assert!(!l.rows.is_empty());
        for row in &l.rows {
            let e = ev.get(row.event).expect("событие");
            assert!(e.pool == pool && e.size >= 1024);
        }
        // Поток.
        let thread = ev.get(all.rows[0].event).expect("событие").thread;
        let l = alloc_list(
            &c,
            &AllocListQuery {
                thread: Some(thread),
                ..AllocListQuery::new(TimeRange::all())
            },
        );
        assert!(!l.rows.is_empty());
        assert!(
            l.rows
                .iter()
                .all(|r| ev.get(r.event).is_some_and(|e| e.thread == thread))
        );
        // Окно: только его выделения.
        let w = TimeRange::new(c.start_ns() + (c.end_ns() - c.start_ns()) / 2, c.end_ns());
        let l = alloc_list(&c, &AllocListQuery::new(w));
        assert!(!l.rows.is_empty() && l.rows.len() < all.rows.len());
        assert!(
            l.rows
                .iter()
                .all(|r| ev.get(r.event).is_some_and(|e| w.contains(e.time_ns)))
        );
    }

    /// Лента на `n` событий: выделения, половина освобождается, кадры.
    fn big(n: usize) -> Tape {
        let mut tape = Tape::new();
        let mut k = 0usize;
        while k < n {
            let s = (k % 4) as u8;
            tape.apply(&Op::Alloc(1 + (k % 3) as u8, s, (k % 2) as u8, s, 64));
            tape.apply(&Op::Free(0, 1 + (k % 3) as u8));
            k += 2;
            if k.is_multiple_of(2_000) {
                tape.apply(&Op::Frame);
            }
            if k.is_multiple_of(20_000) {
                tape.flush();
            }
        }
        tape.flush();
        tape
    }

    /// Замер: полный отчёт против досчёта, дерево и список на 2 млн
    /// событий (`cargo test --release -p prof-core --lib memory_perf --
    /// --ignored --nocapture`).
    #[test]
    #[ignore = "замер"]
    fn memory_perf_two_million_events() {
        use std::time::Instant;
        let mut tape = big(2_000_000);
        let n = tape.cap.mem().events().len();
        let q = MemoryQuery {
            max_leak_groups: 10_000,
            ..MemoryQuery::new(TimeRange::all())
        };
        let t = Instant::now();
        let _ = memory_report(&tape.cap, &q);
        let full_t = t.elapsed();
        let mut cache = MemoryReportCache::new();
        let _ = cache.report(&tape.cap, &q);
        // ~2 с живой записи: +20 000 событий.
        for k in 0..10_000u32 {
            tape.apply(&Op::Alloc(1, 1, 0, (k % 4) as u8, 64));
            tape.apply(&Op::Free(0, 1));
            if k % 1_000 == 0 {
                tape.apply(&Op::Frame);
            }
        }
        tape.flush();
        let t = Instant::now();
        let inc = cache.report(&tape.cap, &q);
        let inc_t = t.elapsed();
        let t = Instant::now();
        let again = memory_report(&tape.cap, &q);
        let full2_t = t.elapsed();
        assert_eq!(inc, again);
        // Удержание срезало 1 % начала.
        let (a, b) = (tape.cap.start_ns(), tape.cap.end_ns());
        tape.cap.retain_since(a + (b - a) / 100);
        let t = Instant::now();
        let cut = cache.report(&tape.cap, &q);
        let cut_t = t.elapsed();
        assert_eq!(cut, memory_report(&tape.cap, &q));
        // Дерево: 20 000 стеков глубиной 24 (общие внешние кадры).
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 1, 0);
        let mut rows = Vec::new();
        for k in 0..20_000u32 {
            let frames: Vec<u64> = (0..24u64)
                .map(|d| 0x1000 + d * 0x100 + u64::from(k % (d as u32 * 7 + 1)))
                .collect();
            w.def_callstack(100 + k, &frames);
            rows.push(StackMemRow {
                stack: 100 + k,
                allocs: 10,
                alloc_bytes: 640,
                live: 1,
                live_bytes: 64,
                ..StackMemRow::default()
            });
        }
        tape.cap.ingest_block(&w.finish());
        let t = Instant::now();
        let tree = StackTree::build(&tape.cap, &rows, StackTreeOptions::default());
        let up = StackTree::build(
            &tape.cap,
            &rows,
            StackTreeOptions {
                bottom_up: true,
                live_only: false,
            },
        );
        let tree_t = t.elapsed() / 2;
        assert_eq!(tree.total(), up.total());
        let t = Instant::now();
        let list = alloc_list(&tape.cap, &AllocListQuery::new(TimeRange::all()));
        let list_t = t.elapsed();
        println!(
            "событий {n}: полный {full_t:?} / {full2_t:?}, досчёт +20000 {inc_t:?}, \
             срез 1 % {cut_t:?} ({:?}); дерево 20 000 × 24 {tree_t:?} ({} узлов), список {list_t:?} \
             ({} строк)",
            cache.stats(),
            tree.len(),
            list.rows.len()
        );
        assert!(
            inc_t * 5 < full2_t,
            "досчёт быстрее полного: {inc_t:?} / {full2_t:?}"
        );
    }

    #[test]
    fn bytes_are_human() {
        assert_eq!(fmt_bytes(512.0), "512 B");
        assert_eq!(fmt_bytes(1536.0), "1.50 KiB");
        assert_eq!(fmt_bytes(12.0 * 1024.0 * 1024.0), "12.0 MiB");
    }
}
