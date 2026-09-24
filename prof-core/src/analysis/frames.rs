//! Кадры: распределение времени кадра, фризы и их виновники (SPEC §5.3).
//!
//! **Фриз (hitch)** — кадр длиннее бюджета набора **или** длиннее
//! `k × скользящая медиана` предыдущих кадров (`k = 2`, окно 120 кадров).
//! **Виновники** фриза — колсайты, чьё собственное время в этом кадре
//! сильнее всего превышает их медиану по нормальным (не фризовым) кадрам;
//! инклюзивное превышение показывается рядом.

use crate::capture::{Capture, FrameSet, Histogram, TimeRange};
use crate::location::LocationId;

use super::perframe::FrameTable;
use super::quantile::quantiles_exact;

/// Настройки анализа кадров.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameOptions {
    /// Бюджет кадра, нс (`None` — только относительный критерий).
    pub budget_ns: Option<u64>,
    /// `k`: кадр длиннее `k × скользящая медиана` — фриз. `0` или не
    /// конечное — критерий выключен.
    pub hitch_factor: f64,
    /// Окно скользящей медианы, кадров (предыдущих).
    pub median_window: usize,
    /// Сколько худших кадров вернуть.
    pub worst: usize,
    /// Виновников на фриз.
    pub culprits: usize,
    /// Для скольких фризов (самых длинных) искать виновников; у остальных
    /// список пуст. Ограничивает стоимость на захватах с тысячами фризов.
    pub max_detailed_hitches: usize,
    /// Виновник должен объяснять не меньше этой доли превышения кадра над
    /// медианой (0…1): отсекает шум соседних колсайтов.
    pub min_culprit_share: f64,
}

impl Default for FrameOptions {
    /// Без бюджета, `k = 2`, окно 120, 10 худших, 5 виновников, детали
    /// для 64 фризов, виновник — от 2 % превышения кадра.
    fn default() -> Self {
        Self {
            budget_ns: None,
            hitch_factor: 2.0,
            median_window: 120,
            worst: 10,
            culprits: 5,
            max_detailed_hitches: 64,
            min_culprit_share: 0.02,
        }
    }
}

/// Распределение длительности кадров набора.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrameStats {
    /// Кадров.
    pub count: usize,
    /// Суммарное время кадров, нс.
    pub total_ns: u64,
    /// Среднее, нс.
    pub mean_ns: f64,
    /// Медиана (точная), нс.
    pub median_ns: u64,
    /// 90-й перцентиль (точный), нс.
    pub p90_ns: u64,
    /// 95-й перцентиль (точный), нс.
    pub p95_ns: u64,
    /// 99-й перцентиль (точный), нс.
    pub p99_ns: u64,
    /// Самый короткий кадр, нс.
    pub min_ns: u64,
    /// Самый длинный кадр, нс.
    pub max_ns: u64,
    /// Стандартное отклонение, нс.
    pub stddev_ns: f64,
    /// «Дрожание»: стандартное отклонение разностей соседних кадров, нс.
    pub jitter_ns: f64,
    /// Кадров в секунду по среднему кадру.
    pub fps_mean: f64,
}

impl FrameStats {
    /// Статистика по длительностям кадров.
    #[must_use]
    pub fn from_durations(durations: &[u64]) -> Self {
        if durations.is_empty() {
            return Self::default();
        }
        let n = durations.len() as f64;
        let total: u128 = durations.iter().map(|&d| u128::from(d)).sum();
        let mean = total as f64 / n;
        let var = durations
            .iter()
            .map(|&d| (d as f64 - mean).powi(2))
            .sum::<f64>()
            / n;
        let jitter = if durations.len() > 1 {
            let diffs: Vec<f64> = durations
                .windows(2)
                .map(|w| w[1] as f64 - w[0] as f64)
                .collect();
            let m = diffs.iter().sum::<f64>() / diffs.len() as f64;
            (diffs.iter().map(|d| (d - m).powi(2)).sum::<f64>() / diffs.len() as f64).sqrt()
        } else {
            0.0
        };
        let mut sorted = durations.to_vec();
        let q = quantiles_exact(&mut sorted, &[0.5, 0.9, 0.95, 0.99]);
        Self {
            count: durations.len(),
            total_ns: u64::try_from(total).unwrap_or(u64::MAX),
            mean_ns: mean,
            median_ns: q[0],
            p90_ns: q[1],
            p95_ns: q[2],
            p99_ns: q[3],
            min_ns: sorted[0],
            max_ns: sorted[sorted.len() - 1],
            stddev_ns: var.sqrt(),
            jitter_ns: jitter,
            fps_mean: if mean > 0.0 { 1e9 / mean } else { 0.0 },
        }
    }
}

/// Колсайт, раздувший фризовый кадр.
#[derive(Clone, Debug, PartialEq)]
pub struct Culprit {
    /// Колсайт.
    pub location: LocationId,
    /// Собственное время в фризовом кадре, нс.
    pub self_ns: u64,
    /// Медиана собственного времени по нормальным кадрам (кадры без
    /// колсайта — нули), нс.
    pub typical_self_ns: u64,
    /// Превышение собственного времени над медианой, нс (> 0).
    pub excess_ns: u64,
    /// Инклюзивное время в фризовом кадре, нс.
    pub total_ns: u64,
    /// Медиана инклюзивного времени по нормальным кадрам, нс.
    pub typical_total_ns: u64,
    /// Вызовов в фризовом кадре.
    pub count: u32,
    /// Медиана вызовов по нормальным кадрам.
    pub typical_count: u32,
    /// Доля превышения от превышения кадра над его медианой (0…1+).
    pub share_of_excess: f64,
}

/// Фриз.
#[derive(Clone, Debug, PartialEq)]
pub struct Hitch {
    /// Индекс кадра в наборе ([`FrameSet::frame`]).
    pub frame: usize,
    /// Номер кадра с начала записи.
    pub number: u64,
    /// Окно кадра.
    pub range: TimeRange,
    /// Длительность, нс.
    pub duration_ns: u64,
    /// Скользящая медиана предыдущих кадров, нс.
    pub rolling_median_ns: u64,
    /// Длиннее бюджета.
    pub over_budget: bool,
    /// Длиннее `k × медиана`.
    pub over_median: bool,
    /// Виновники по убыванию превышения (пусто, если кадр вне
    /// [`FrameOptions::max_detailed_hitches`]).
    pub culprits: Vec<Culprit>,
}

impl Hitch {
    /// Во сколько раз кадр длиннее скользящей медианы.
    #[must_use]
    pub fn ratio(&self) -> f64 {
        if self.rolling_median_ns == 0 {
            0.0
        } else {
            self.duration_ns as f64 / self.rolling_median_ns as f64
        }
    }
}

/// Результат анализа одного набора кадров.
#[derive(Clone, Debug)]
pub struct FrameAnalysis {
    /// Колсайт набора.
    pub set: LocationId,
    /// Имя набора.
    pub name: String,
    /// Разрывный набор.
    pub discontinuous: bool,
    /// Бюджет, с которым считали, нс.
    pub budget_ns: Option<u64>,
    /// Распределение длительностей.
    pub stats: FrameStats,
    /// Гистограмма длительностей (лог-корзины).
    pub histogram: Histogram,
    /// Кадров длиннее бюджета.
    pub over_budget: usize,
    /// Фризы по времени.
    pub hitches: Vec<Hitch>,
    /// Индексы худших кадров по убыванию длительности.
    pub worst: Vec<usize>,
    /// Длительности всех кадров по порядку.
    pub durations: Vec<u64>,
}

impl FrameAnalysis {
    /// Доля фризовых кадров (0…1).
    #[must_use]
    pub fn hitch_ratio(&self) -> f64 {
        if self.stats.count == 0 {
            0.0
        } else {
            self.hitches.len() as f64 / self.stats.count as f64
        }
    }
}

/// Имя набора кадров (имя колсайта или `set #id`).
#[must_use]
pub fn frame_set_name(capture: &Capture, set: &FrameSet) -> String {
    capture.location(set.location()).map_or_else(
        || format!("set #{}", set.location().raw()),
        |l| l.name.to_string(),
    )
}

/// Найти набор кадров по имени: `"main"` (или пустое) — главный набор
/// ([`Capture::main_frames`]), иначе — по имени колсайта набора.
#[must_use]
pub fn resolve_frame_set<'a>(capture: &'a Capture, name: &str) -> Option<&'a FrameSet> {
    if name.is_empty() || name == "main" {
        return capture.main_frames();
    }
    capture.frame_sets().iter().find(|s| {
        capture
            .location(s.location())
            .is_some_and(|l| l.name == name)
    })
}

/// Скользящая медиана `window` **предыдущих** значений; для первого
/// значения (истории нет) — медиана всего ряда.
fn rolling_medians(values: &[u64], window: usize, fallback: u64) -> Vec<u64> {
    let window = window.max(1);
    let mut out = Vec::with_capacity(values.len());
    let mut sorted: Vec<u64> = Vec::with_capacity(window + 1);
    for (i, &v) in values.iter().enumerate() {
        out.push(if sorted.is_empty() {
            fallback
        } else {
            // Нижняя медиана: то же определение ранга, что в quantile_exact.
            sorted[sorted.len().div_ceil(2) - 1]
        });
        let at = sorted.partition_point(|&x| x < v);
        sorted.insert(at, v);
        if sorted.len() > window {
            let old = values[i + 1 - sorted.len()];
            if let Ok(at) = sorted.binary_search(&old) {
                sorted.remove(at);
            }
        }
    }
    out
}

/// Медиана ряда, где `present` — значения там, где колсайт был, а в
/// остальных `zeros` кадрах — ноль.
fn median_with_zeros(present: &mut [u64], zeros: usize) -> u64 {
    let n = present.len() + zeros;
    if n == 0 {
        return 0;
    }
    let rank = n.div_ceil(2); // 1..=n, нижняя медиана
    if rank <= zeros {
        return 0;
    }
    quantile_exact_rank(present, rank - zeros)
}

fn quantile_exact_rank(values: &mut [u64], rank: usize) -> u64 {
    let k = rank.clamp(1, values.len()) - 1;
    *values.select_nth_unstable(k).1
}

/// Анализ одного набора кадров.
#[must_use]
pub fn analyze_frames(capture: &Capture, set: &FrameSet, options: &FrameOptions) -> FrameAnalysis {
    let durations: Vec<u64> = set.durations().collect();
    let stats = FrameStats::from_durations(&durations);
    let mut histogram = Histogram::new();
    for &d in &durations {
        histogram.add(d);
    }
    let medians = rolling_medians(&durations, options.median_window, stats.median_ns);
    let k = if options.hitch_factor.is_finite() && options.hitch_factor > 0.0 {
        Some(options.hitch_factor)
    } else {
        None
    };
    let mut hitches = Vec::new();
    let mut over_budget = 0usize;
    for (i, (&d, &m)) in durations.iter().zip(&medians).enumerate() {
        let ob = options.budget_ns.is_some_and(|b| d > b);
        over_budget += usize::from(ob);
        let om = k.is_some_and(|k| m > 0 && d as f64 > k * m as f64);
        if ob || om {
            hitches.push(Hitch {
                frame: i,
                number: set.frame_number(i),
                range: set.frame(i).unwrap_or(TimeRange::new(0, 0)),
                duration_ns: d,
                rolling_median_ns: m,
                over_budget: ob,
                over_median: om,
                culprits: Vec::new(),
            });
        }
    }
    let worst = set.worst(options.worst);
    if !hitches.is_empty() && options.culprits > 0 && options.max_detailed_hitches > 0 {
        find_culprits(capture, set, &mut hitches, &durations, options);
    }
    FrameAnalysis {
        set: set.location(),
        name: frame_set_name(capture, set),
        discontinuous: set.is_discontinuous(),
        budget_ns: options.budget_ns,
        stats,
        histogram,
        over_budget,
        hitches,
        worst,
        durations,
    }
}

/// Анализ всех наборов кадров с одними настройками.
#[must_use]
pub fn analyze_all_frames(capture: &Capture, options: &FrameOptions) -> Vec<FrameAnalysis> {
    capture
        .frame_sets()
        .iter()
        .map(|set| analyze_frames(capture, set, options))
        .collect()
}

fn find_culprits(
    capture: &Capture,
    set: &FrameSet,
    hitches: &mut [Hitch],
    durations: &[u64],
    options: &FrameOptions,
) {
    let table = FrameTable::build(capture, set);
    let mut is_hitch = vec![false; durations.len()];
    for h in hitches.iter() {
        is_hitch[h.frame] = true;
    }
    let normal = is_hitch.iter().filter(|&&h| !h).count();
    // Детали — для самых длинных фризов.
    let mut order: Vec<usize> = (0..hitches.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(hitches[i].duration_ns));
    order.truncate(options.max_detailed_hitches);
    // Медианы колсайтов по нормальным кадрам — лениво, один раз на колсайт.
    let mut typical: Vec<Option<(u64, u64, u32)>> = Vec::new();
    let mut scratch = Vec::new();
    for &hi in &order {
        let frame = hitches[hi].frame;
        let frame_excess = hitches[hi]
            .duration_ns
            .saturating_sub(hitches[hi].rolling_median_ns)
            .max(1);
        let mut culprits: Vec<Culprit> = Vec::new();
        for (location, cell) in table.frame_cells(frame) {
            let Some(index) = location.index() else {
                continue;
            };
            if index >= typical.len() {
                typical.resize(index + 1, None);
            }
            let (t_self, t_total, t_count) = *typical[index].get_or_insert_with(|| {
                let cells = table.cells(location);
                let mut med = |pick: fn(&super::FrameCell) -> u64| {
                    scratch.clear();
                    scratch.extend(
                        cells
                            .iter()
                            .filter(|c| !is_hitch[c.frame as usize])
                            .map(pick),
                    );
                    let zeros = normal - scratch.len();
                    median_with_zeros(&mut scratch, zeros)
                };
                let s = med(|c| c.self_ns);
                let t = med(|c| c.total_ns);
                let n = med(|c| u64::from(c.count));
                (s, t, u32::try_from(n).unwrap_or(u32::MAX))
            });
            let excess = cell.self_ns.saturating_sub(t_self);
            if excess == 0 || (excess as f64) < options.min_culprit_share * frame_excess as f64 {
                continue;
            }
            culprits.push(Culprit {
                location,
                self_ns: cell.self_ns,
                typical_self_ns: t_self,
                excess_ns: excess,
                total_ns: cell.total_ns,
                typical_total_ns: t_total,
                count: cell.count,
                typical_count: t_count,
                share_of_excess: excess as f64 / frame_excess as f64,
            });
        }
        culprits.sort_by(|a, b| {
            b.excess_ns
                .cmp(&a.excess_ns)
                .then(a.location.cmp(&b.location))
        });
        culprits.truncate(options.culprits);
        hitches[hi].culprits = culprits;
    }
}

/// Медиана ряда (точная, нижняя).
#[cfg(test)]
fn median(values: &[u64]) -> u64 {
    let mut v = values.to_vec();
    super::quantile::quantile_exact(&mut v, 0.5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_median_uses_previous_frames_only() {
        let v = [10, 10, 10, 50, 10, 10];
        let m = rolling_medians(&v, 3, 99);
        assert_eq!(m, vec![99, 10, 10, 10, 10, 10]);
        let m = rolling_medians(&[1, 2, 3, 4, 5], 2, 0);
        // Окно из двух предыдущих: нижняя медиана = меньший.
        assert_eq!(m, vec![0, 1, 1, 2, 3]);
    }

    #[test]
    fn median_with_zero_frames() {
        assert_eq!(median_with_zeros(&mut [5, 7], 3), 0);
        assert_eq!(median_with_zeros(&mut [5, 7, 9], 2), 5);
        assert_eq!(median_with_zeros(&mut [], 0), 0);
        assert_eq!(median(&[3, 1, 2]), 2);
    }

    #[test]
    fn frame_stats_basic() {
        let s = FrameStats::from_durations(&[10, 20, 30, 40]);
        assert_eq!(s.count, 4);
        assert_eq!(s.median_ns, 20);
        assert_eq!(s.max_ns, 40);
        assert!((s.mean_ns - 25.0).abs() < 1e-9);
        assert!(s.jitter_ns.abs() < 1e-9, "постоянный шаг — без дрожания");
        assert_eq!(FrameStats::from_durations(&[]), FrameStats::default());
    }
}
