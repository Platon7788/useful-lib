//! Разрезы статистики по потокам и загрузка потоков (SPEC §5.2, §5.7).
//!
//! Загрузка без `prof-sys` — покрытие окна верхнеуровневыми зонами потока:
//! что не покрыто зонами глубины 0, считается простоем (ожидание,
//! неинструментированный код). Сумма считается префиксными суммами
//! дорожки ([`crate::Lane::duration_sum`]) — `O(log n + 64)` на поток,
//! без прохода по зонам.

use crate::capture::{Capture, ScopeStats, StatsOrder, StatsQuery, StatsScratch, TimeRange};

/// Загрузка одного потока в окне.
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadUsage {
    /// Поток (`stream_id`).
    pub thread_id: u32,
    /// Имя потока.
    pub name: String,
    /// Зон потока (всех глубин, вся история).
    pub zones: usize,
    /// Время под верхнеуровневыми зонами в окне, нс.
    pub busy_ns: u64,
    /// Длина окна (обрезанного историей захвата), нс.
    pub window_ns: u64,
    /// Жизнь потока в окне: от первой зоны (или начала окна) до последнего
    /// события (или конца окна), нс.
    pub lifetime_ns: u64,
    /// `busy / window` (0…1).
    pub utilization: f64,
    /// `busy / lifetime` (0…1) — без учёта того, что поток родился позже
    /// или завершился раньше.
    pub active_utilization: f64,
    /// Потеряно событий потоком.
    pub dropped_events: u64,
    /// Поток завершился.
    pub exited: bool,
}

impl ThreadUsage {
    /// Простой в окне, нс.
    #[must_use]
    pub fn idle_ns(&self) -> u64 {
        self.window_ns.saturating_sub(self.busy_ns)
    }
}

/// Время под зонами глубины 0 потока внутри окна, нс.
pub(crate) fn busy_in(capture: &Capture, lane: &crate::Lane, range: TimeRange) -> u64 {
    let now = capture.last_event_ns();
    let zones = lane.zones(0);
    let r = lane.zone_range(0, range);
    if r.is_empty() {
        return 0;
    }
    let mut sum = lane.duration_sum(0, r.clone(), now);
    let first = &zones[r.start];
    if first.start_ns < range.start_ns {
        sum = sum.saturating_sub((range.start_ns - first.start_ns).min(first.duration_or(now)));
    }
    let last = &zones[r.end - 1];
    let last_end = last.end_or(now);
    if last_end > range.end_ns {
        sum = sum.saturating_sub((last_end - range.end_ns).min(last.duration_or(now)));
    }
    sum
}

/// Загрузка всех потоков в окне (в порядке [`Capture::lanes`]).
#[must_use]
pub fn thread_usage(capture: &Capture, range: TimeRange) -> Vec<ThreadUsage> {
    // Не `time_range()`: здесь меряется время, и лишняя наносекунда за
    // последним событием была бы простоем.
    let window = TimeRange::new(
        range.start_ns.max(capture.start_ns()),
        range.end_ns.min(capture.end_ns()),
    );
    capture
        .lanes()
        .map(|lane| {
            let busy = if window.is_empty() {
                0
            } else {
                busy_in(capture, lane, window)
            };
            let born = lane
                .zones(0)
                .first()
                .map_or(window.start_ns, |z| z.start_ns)
                .max(window.start_ns);
            let died = if lane.is_exited() {
                lane.last_ns().min(window.end_ns)
            } else {
                window.end_ns
            };
            let lifetime = died.saturating_sub(born).max(busy);
            let ratio = |d: u64| {
                if d == 0 {
                    0.0
                } else {
                    (busy as f64 / d as f64).min(1.0)
                }
            };
            ThreadUsage {
                thread_id: lane.thread_id(),
                name: lane.name().to_owned(),
                zones: lane.zone_count(),
                busy_ns: busy,
                window_ns: window.len(),
                lifetime_ns: lifetime,
                utilization: ratio(window.len()),
                active_utilization: ratio(lifetime),
                dropped_events: lane.dropped_events(),
                exited: lane.is_exited(),
            }
        })
        .collect()
}

/// Статистика колсайтов одного потока.
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadStats {
    /// Поток (`stream_id`).
    pub thread_id: u32,
    /// Имя потока.
    pub name: String,
    /// Колсайты потока в порядке `order`.
    pub stats: Vec<ScopeStats>,
}

/// Статистика окна по каждому потоку отдельно (закрытые зоны).
#[must_use]
pub fn thread_stats(capture: &Capture, range: TimeRange, order: StatsOrder) -> Vec<ThreadStats> {
    let mut scratch = StatsScratch::new();
    capture
        .lanes()
        .map(|lane| {
            let mut query = StatsQuery::new(range);
            query.thread = Some(lane.thread_id());
            query.order = order;
            let mut stats = Vec::new();
            capture.stats_into(&query, &mut scratch, &mut stats);
            ThreadStats {
                thread_id: lane.thread_id(),
                name: lane.name().to_owned(),
                stats,
            }
        })
        .filter(|t| !t.stats.is_empty())
        .collect()
}
