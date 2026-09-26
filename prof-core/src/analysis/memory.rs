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

use std::collections::HashMap;

use crate::capture::{
    Capture, FrameSet, MemEvent, MemEventKind, SizeHistogram, TimeRange, mem_flags,
};
use crate::location::LocationId;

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
    /// Живых выделений сейчас «неизвестной судьбы»: `(штук, байт)`.
    pub uncertain: (u64, u64),
    /// Семплинг: числа — оценки.
    pub sampled: bool,
    /// Шаг семплинга, байт (0 — каждое выделение).
    pub sample_bytes: u64,
    /// Освобождений неизвестных адресов (за всё время).
    pub unknown_frees: u64,
    /// Потерянных освобождений (за всё время).
    pub missed_frees: u64,
    /// Потери событий в захвате — числа неполные.
    pub incomplete: bool,
}

impl MemSummary {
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
    /// Рост без возврата по последним кадрам (нет кадров — `None`).
    pub growth: Option<Growth>,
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
    map: HashMap<(u32, u32, u32), LeakGroup>,
    /// Ключ — колсайт зоны даже при стеке ([`MemoryQuery::by_callsite`]).
    by_callsite: bool,
}

impl Groups {
    fn new(by_callsite: bool) -> Self {
        Self {
            map: HashMap::new(),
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
        });
        if limit > 0 {
            v.truncate(limit);
        }
        v
    }
}

/// Выделения `[from, until)`, живые на `t ≥ until` (известной судьбы):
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
        if a.time_ns >= lo && a.time_ns < until && pool.is_none_or(|p| p == a.pool) {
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
            && e.flags & mem_flags::UNCERTAIN == 0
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

/// Отчёт по памяти за окно (см. модуль).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn memory_report(capture: &Capture, query: &MemoryQuery) -> MemoryReport {
    let m = capture.mem();
    let end = query.range.end_ns.min(capture.end_ns().saturating_add(1));
    let range = TimeRange::new(query.range.start_ns, end.max(query.range.start_ns));
    let mut report = MemoryReport::default();
    let series = |pool: Option<u32>| match pool {
        Some(p) => m.pool(p).map(|p| p.series()),
        None => Some(m.total()),
    };
    let integrity = m.integrity();
    report.summary = MemSummary {
        range,
        uncertain: match query.pool {
            Some(p) => m.pool(p).map_or((0, 0), |p| p.uncertain()),
            None => m.uncertain(),
        },
        sampled: m.is_sampled(),
        sample_bytes: m.sample_bytes(),
        unknown_frees: integrity.unknown_frees,
        missed_frees: integrity.missed_frees,
        incomplete: !capture.integrity().is_complete(),
        ..MemSummary::default()
    };
    if let Some(s) = series(query.pool) {
        report.summary.live_start = s.value_at(range.start_ns.saturating_sub(1));
        report.summary.live_end = s.value_at(range.end_ns.saturating_sub(1));
        report.summary.peak = s.max_in(range);
        report.summary.peak_all = s.peak();
    }
    let keep = |e: &MemEvent| {
        query.pool.is_none_or(|p| p == e.pool) && query.thread.is_none_or(|t| t == e.thread)
    };

    // Кадры окна.
    let set: Option<&FrameSet> = match query.frame_set {
        Some(id) => capture.frames(id),
        None => capture.main_frames(),
    };
    let frame_idx = set.map_or(0..0, |s| s.range_in(range));
    for i in frame_idx.clone() {
        let Some(r) = set.and_then(|s| s.frame(i)) else {
            continue;
        };
        let (live_min, live_max) = series(query.pool)
            .and_then(|s| Some((s.min_in(r)?, s.max_in(r)?.0)))
            .unwrap_or_default();
        report.frames.push(FrameMem {
            index: i,
            range: r,
            live_min,
            live_max,
            ..FrameMem::default()
        });
    }

    // События окна: сводка, колсайты, кадры, размеры.
    let mut rows: HashMap<u32, CallsiteMemRow> = HashMap::new();
    let mut frame_cursor = 0usize;
    let mut per_frame: HashMap<u32, u64> = HashMap::new();
    let flush_frame = |per_frame: &mut HashMap<u32, u64>,
                       rows: &mut HashMap<u32, CallsiteMemRow>| {
        for (cs, n) in per_frame.drain() {
            let row = rows.entry(cs).or_default();
            row.max_allocs_per_frame = row.max_allocs_per_frame.max(n);
            row.frames_with_allocs += 1;
        }
    };
    for e in m.events_in(range).iter().filter(|e| keep(e)) {
        let row = rows
            .entry(e.callsite.raw())
            .or_insert_with(|| CallsiteMemRow {
                callsite: e.callsite,
                ..CallsiteMemRow::default()
            });
        let s = &mut report.summary;
        if e.is_alloc() {
            s.allocs += 1;
            s.alloc_bytes = s.alloc_bytes.saturating_add(e.bytes);
            if e.kind == MemEventKind::ReallocAlloc {
                s.reallocs += 1;
            }
            row.allocs += 1;
            row.alloc_bytes = row.alloc_bytes.saturating_add(e.bytes);
            report.sizes.add(e.size, e.bytes);
        } else {
            s.frees += 1;
            s.free_bytes = s.free_bytes.saturating_add(e.bytes);
            row.frees += 1;
            row.free_bytes = row.free_bytes.saturating_add(e.bytes);
        }
        // Кадр события (кадры и события — по времени).
        while frame_cursor < report.frames.len()
            && report.frames[frame_cursor].range.end_ns <= e.time_ns
        {
            flush_frame(&mut per_frame, &mut rows);
            frame_cursor += 1;
        }
        if let Some(f) = report.frames.get_mut(frame_cursor)
            && f.range.contains(e.time_ns)
        {
            if e.is_alloc() {
                f.allocs += 1;
                f.alloc_bytes = f.alloc_bytes.saturating_add(e.bytes);
                *per_frame.entry(e.callsite.raw()).or_default() += 1;
            } else {
                f.frees += 1;
                f.free_bytes = f.free_bytes.saturating_add(e.bytes);
            }
        }
    }
    flush_frame(&mut per_frame, &mut rows);

    // Живые на конец окна: утечки и живые колсайтов.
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

    // Пулы.
    for p in m.pools() {
        if query.pool.is_some_and(|q| q != p.id()) {
            continue;
        }
        let s = p.series();
        let mut row = PoolMemRow {
            pool: p.id(),
            live_start: s.value_at(range.start_ns.saturating_sub(1)),
            live_end: s.value_at(range.end_ns.saturating_sub(1)),
            peak: s.max_in(range),
            peak_all: s.peak(),
            uncertain: p.uncertain(),
            ..PoolMemRow::default()
        };
        for e in m.events_in(range).iter().filter(|e| e.pool == p.id()) {
            if e.is_alloc() {
                row.allocs += 1;
                row.alloc_bytes = row.alloc_bytes.saturating_add(e.bytes);
            } else {
                row.frees += 1;
                row.free_bytes = row.free_bytes.saturating_add(e.bytes);
            }
        }
        report.pools.push(row);
    }
    report
        .pools
        .sort_by(|a, b| b.live_end.cmp(&a.live_end).then(a.pool.cmp(&b.pool)));

    // Churn.
    report.churn = churn(&report.frames);

    // Рост без возврата.
    if query.leak_frames > 1 && report.frames.len() >= 2 {
        report.growth = Some(growth(capture, &report.frames, query));
    }
    report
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

/// Рост без возврата по последним `query.leak_frames` кадрам.
fn growth(capture: &Capture, frames: &[FrameMem], query: &MemoryQuery) -> Growth {
    let n = query.leak_frames.min(frames.len());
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
    Growth {
        frames: n,
        first_frame: first.index,
        last_frame: last.index,
        range: window,
        floor_min,
        floor_end,
        retained: floor_end.saturating_sub(floor_min),
        rising_frames: rising,
        groups: groups.finish(query.max_leak_groups.max(16)),
    }
}

/// Строка стека для людей: адреса как `модуль+0xсмещение` (символизация —
/// вьюер, фаза 5b); первые `max` кадров.
#[must_use]
pub fn callstack_text(capture: &Capture, stack: u32, max: usize) -> String {
    let m = capture.mem();
    let Some(frames) = m.callstack(stack) else {
        return String::new();
    };
    let mut out = Vec::new();
    for &addr in frames.iter().take(max) {
        out.push(match m.module_of(addr) {
            Some((module, off)) => format!("{}+0x{off:X}", module.file_name()),
            None => format!("0x{addr:X}"),
        });
    }
    if frames.len() > max {
        out.push(format!("… +{}", frames.len() - max));
    }
    out.join(" ← ")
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
        w.begin(Vec::new(), 1, 100, 0);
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

    #[test]
    fn bytes_are_human() {
        assert_eq!(fmt_bytes(512.0), "512 B");
        assert_eq!(fmt_bytes(1536.0), "1.50 KiB");
        assert_eq!(fmt_bytes(12.0 * 1024.0 * 1024.0), "12.0 MiB");
    }
}
