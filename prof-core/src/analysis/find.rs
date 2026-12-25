//! «Найти зону» (SPEC §5.8): все экземпляры колсайта или имени, их
//! распределение, группировки и переходы между экземплярами.

use std::collections::HashMap;

use foldhash::fast::FixedState;

use crate::capture::{Capture, Histogram, TimeRange, ZoneRef, stddev_from_sums};
use crate::location::LocationId;

use super::quantile::quantiles_exact;

/// Что искать.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZoneMatcher {
    /// Один колсайт.
    Callsite(LocationId),
    /// Колсайты с таким именем (точно).
    Name(String),
    /// Колсайты, чьё имя или путь функции содержит подстроку (без учёта
    /// регистра ASCII).
    NameContains(String),
}

/// Запрос «найти зону».
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindQuery {
    /// Что искать.
    pub matcher: ZoneMatcher,
    /// Окно (экземпляры, пересекающие окно).
    pub range: TimeRange,
    /// Только этот поток.
    pub thread: Option<u32>,
    /// Только экземпляры не короче, нс.
    pub min_ns: Option<u64>,
    /// Только экземпляры не длиннее, нс (выбор диапазона гистограммы).
    pub max_ns: Option<u64>,
    /// Только экземпляры, чей текст (аргумент) содержит подстроку.
    pub text_contains: Option<String>,
    /// Открытые зоны (тянутся до `now_ns`).
    pub include_open: bool,
    /// «Сейчас» для открытых зон.
    pub now_ns: u64,
}

impl FindQuery {
    /// Все экземпляры по всей оси, все потоки, без открытых зон.
    #[must_use]
    pub fn new(matcher: ZoneMatcher) -> Self {
        Self {
            matcher,
            range: TimeRange::all(),
            thread: None,
            min_ns: None,
            max_ns: None,
            text_contains: None,
            include_open: false,
            now_ns: 0,
        }
    }
}

/// Один найденный экземпляр.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ZoneHit {
    /// Устойчивая ссылка (переход на таймлайне, [`Capture::find`]).
    pub zone: ZoneRef,
    /// Колсайт.
    pub location: LocationId,
    /// Индекс в [`crate::Lane::zones`] глубины (до удержания истории).
    pub index: usize,
    /// Длительность, нс.
    pub duration_ns: u64,
    /// Собственное время, нс.
    pub self_ns: u64,
    /// Зона ещё открыта.
    pub open: bool,
}

impl ZoneHit {
    /// Начало, нс.
    #[inline]
    #[must_use]
    pub fn start_ns(&self) -> u64 {
        self.zone.start_ns
    }

    /// Окно зоны.
    #[inline]
    #[must_use]
    pub fn range(&self) -> TimeRange {
        TimeRange::new(self.zone.start_ns, self.zone.start_ns + self.duration_ns)
    }
}

/// Сводка по найденным экземплярам (точная).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FindSummary {
    /// Экземпляров.
    pub count: usize,
    /// Сумма длительностей, нс.
    pub total_ns: u64,
    /// Сумма собственного времени, нс.
    pub self_ns: u64,
    /// Минимум, нс.
    pub min_ns: u64,
    /// Максимум, нс.
    pub max_ns: u64,
    /// Среднее, нс.
    pub mean_ns: f64,
    /// Стандартное отклонение, нс.
    pub stddev_ns: u64,
    /// Медиана, нс.
    pub p50_ns: u64,
    /// 90-й перцентиль, нс.
    pub p90_ns: u64,
    /// 95-й перцентиль, нс.
    pub p95_ns: u64,
    /// 99-й перцентиль, нс.
    pub p99_ns: u64,
}

/// Ключ группировки.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GroupKey {
    /// Поток.
    Thread(u32),
    /// Колсайт родителя (`None` — корневая зона).
    Parent(Option<LocationId>),
    /// Текст (аргумент) зоны; пустой — без текста.
    Text(String),
    /// Сам колсайт (поиск по имени задевает несколько).
    Callsite(LocationId),
}

/// Как группировать экземпляры.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GroupBy {
    /// По потоку.
    Thread,
    /// По колсайту родителя.
    Parent,
    /// По тексту зоны.
    Text,
    /// По колсайту.
    Callsite,
}

/// Группа экземпляров.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindGroup {
    /// Ключ.
    pub key: GroupKey,
    /// Экземпляров.
    pub count: usize,
    /// Сумма длительностей, нс.
    pub total_ns: u64,
    /// Самый длинный, нс.
    pub max_ns: u64,
    /// Индексы в [`FindResult::hits`].
    pub hits: Vec<usize>,
}

/// Результат поиска: экземпляры по времени начала.
#[derive(Clone, Debug, Default)]
pub struct FindResult {
    /// Экземпляры по возрастанию начала.
    pub hits: Vec<ZoneHit>,
    /// Гистограмма длительностей (лог-корзины, для «лог»-вида).
    pub histogram: Histogram,
    /// Точная сводка.
    pub summary: FindSummary,
}

impl FindResult {
    /// Первый экземпляр, начавшийся строго после `t` (переход «дальше»).
    #[must_use]
    pub fn next_after(&self, t: u64) -> Option<usize> {
        let i = self.hits.partition_point(|h| h.start_ns() <= t);
        (i < self.hits.len()).then_some(i)
    }

    /// Последний экземпляр, начавшийся строго до `t` (переход «назад»).
    #[must_use]
    pub fn prev_before(&self, t: u64) -> Option<usize> {
        self.hits
            .partition_point(|h| h.start_ns() < t)
            .checked_sub(1)
    }

    /// Индексы `n` самых длинных экземпляров, по убыванию.
    #[must_use]
    pub fn longest(&self, n: usize) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..self.hits.len()).collect();
        let key = |i: &usize| (std::cmp::Reverse(self.hits[*i].duration_ns), *i);
        if n < idx.len() {
            idx.select_nth_unstable_by_key(n, key);
            idx.truncate(n);
        }
        idx.sort_by_key(key);
        idx
    }

    /// Индексы экземпляров с длительностью в `[lo, hi]` (выбор диапазона
    /// гистограммы).
    #[must_use]
    pub fn with_duration(&self, lo: u64, hi: u64) -> Vec<usize> {
        (0..self.hits.len())
            .filter(|&i| (lo..=hi).contains(&self.hits[i].duration_ns))
            .collect()
    }

    /// Линейная гистограмма: `bins` равных корзин от минимума до максимума
    /// `(нижняя граница, верхняя граница (искл.), count)`.
    #[must_use]
    pub fn linear_histogram(&self, bins: usize) -> Vec<(u64, u64, usize)> {
        let bins = bins.max(1);
        if self.hits.is_empty() {
            return Vec::new();
        }
        let (lo, hi) = (self.summary.min_ns, self.summary.max_ns);
        let width = ((hi - lo) / bins as u64).max(1);
        let mut out: Vec<(u64, u64, usize)> = (0..bins as u64)
            .map(|b| (lo + b * width, lo + (b + 1) * width, 0))
            .collect();
        if let Some(last) = out.last_mut() {
            last.1 = last.1.max(hi + 1);
        }
        for h in &self.hits {
            let b = (((h.duration_ns - lo) / width) as usize).min(bins - 1);
            out[b].2 += 1;
        }
        out
    }

    /// Группы экземпляров по убыванию суммарного времени.
    #[must_use]
    pub fn group_by(&self, capture: &Capture, by: GroupBy) -> Vec<FindGroup> {
        let mut map: HashMap<GroupKey, FindGroup, FixedState> = HashMap::default();
        for (i, h) in self.hits.iter().enumerate() {
            let key = match by {
                GroupBy::Thread => GroupKey::Thread(h.zone.thread_id),
                GroupBy::Callsite => GroupKey::Callsite(h.location),
                GroupBy::Parent => GroupKey::Parent(parent_of(capture, h)),
                GroupBy::Text => GroupKey::Text(
                    capture
                        .find(h.zone)
                        .and_then(|(lane, z)| lane.arg(z))
                        .unwrap_or("")
                        .to_owned(),
                ),
            };
            let g = map.entry(key.clone()).or_insert_with(|| FindGroup {
                key,
                count: 0,
                total_ns: 0,
                max_ns: 0,
                hits: Vec::new(),
            });
            g.count += 1;
            g.total_ns = g.total_ns.saturating_add(h.duration_ns);
            g.max_ns = g.max_ns.max(h.duration_ns);
            g.hits.push(i);
        }
        let mut out: Vec<FindGroup> = map.into_values().collect();
        out.sort_by(|a, b| b.total_ns.cmp(&a.total_ns).then_with(|| a.key.cmp(&b.key)));
        out
    }
}

/// Колсайт родителя экземпляра (зона глубины `d − 1`, содержащая начало).
fn parent_of(capture: &Capture, hit: &ZoneHit) -> Option<LocationId> {
    let depth = usize::from(hit.zone.depth).checked_sub(1)?;
    let lane = capture.lane(hit.zone.thread_id)?;
    lane.zone_at(depth, hit.zone.start_ns, capture.last_event_ns())
        .map(|(_, z)| z.location)
}

/// Подходит ли колсайт под запрос (маска по индексам колсайтов).
fn matching_callsites(capture: &Capture, matcher: &ZoneMatcher) -> Vec<bool> {
    let locations = capture.locations();
    let mut mask = vec![false; locations.len()];
    match matcher {
        ZoneMatcher::Callsite(id) => {
            if let Some(slot) = id.index().and_then(|i| mask.get_mut(i)) {
                *slot = true;
            }
        }
        ZoneMatcher::Name(name) => {
            for (m, l) in mask.iter_mut().zip(locations) {
                *m = l.name == name.as_str();
            }
        }
        ZoneMatcher::NameContains(needle) => {
            let needle = needle.to_ascii_lowercase();
            for (m, l) in mask.iter_mut().zip(locations) {
                *m = l.name.to_ascii_lowercase().contains(&needle)
                    || l.function.to_ascii_lowercase().contains(&needle);
            }
        }
    }
    mask
}

/// Найти экземпляры. `O(зон в окне)`.
#[must_use]
pub fn find_zones(capture: &Capture, query: &FindQuery) -> FindResult {
    let mask = matching_callsites(capture, &query.matcher);
    let mut hits = Vec::new();
    if mask.iter().any(|&m| m) && !query.range.is_empty() {
        for lane in capture.lanes() {
            if query.thread.is_some_and(|t| t != lane.thread_id()) {
                continue;
            }
            for depth in 0..lane.depth_count() {
                let range = lane.zone_range(depth, query.range);
                let zones = lane.zones(depth);
                for index in range {
                    let z = &zones[index];
                    if !z
                        .location
                        .index()
                        .is_some_and(|i| mask.get(i) == Some(&true))
                    {
                        continue;
                    }
                    if z.is_open() && !query.include_open {
                        continue;
                    }
                    let duration = z.duration_or(query.now_ns);
                    if query.min_ns.is_some_and(|m| duration < m)
                        || query.max_ns.is_some_and(|m| duration > m)
                    {
                        continue;
                    }
                    if let Some(needle) = &query.text_contains
                        && !lane.arg(z).is_some_and(|t| t.contains(needle.as_str()))
                    {
                        continue;
                    }
                    hits.push(ZoneHit {
                        zone: ZoneRef {
                            thread_id: lane.thread_id(),
                            depth: u16::try_from(depth).unwrap_or(u16::MAX),
                            start_ns: z.start_ns,
                        },
                        location: z.location,
                        index,
                        duration_ns: duration,
                        self_ns: z.self_ns(query.now_ns),
                        open: z.is_open(),
                    });
                }
            }
        }
    }
    // Ключ уникален (поток, глубина, начало) — устойчивая сортировка не нужна.
    hits.sort_unstable_by_key(|h| (h.zone.start_ns, h.zone.thread_id, h.zone.depth));
    let mut histogram = Histogram::new();
    let mut durations: Vec<u64> = Vec::with_capacity(hits.len());
    let (mut total, mut own, mut sum, mut sum_sq) = (0u64, 0u64, 0u128, 0u128);
    for h in &hits {
        histogram.add(h.duration_ns);
        durations.push(h.duration_ns);
        total = total.saturating_add(h.duration_ns);
        own = own.saturating_add(h.self_ns);
        let d = u128::from(h.duration_ns);
        sum += d;
        sum_sq += d * d;
    }
    let q = quantiles_exact(&mut durations, &[0.5, 0.9, 0.95, 0.99]);
    let n = hits.len();
    let summary = FindSummary {
        count: n,
        total_ns: total,
        self_ns: own,
        min_ns: durations.first().copied().unwrap_or(0),
        max_ns: durations.last().copied().unwrap_or(0),
        mean_ns: if n == 0 { 0.0 } else { sum as f64 / n as f64 },
        stddev_ns: stddev_from_sums(n as u64, sum, sum_sq),
        p50_ns: q[0],
        p90_ns: q[1],
        p95_ns: q[2],
        p99_ns: q[3],
    };
    FindResult {
        hits,
        histogram,
        summary,
    }
}
