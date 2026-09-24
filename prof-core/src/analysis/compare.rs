//! Сравнение двух захватов (SPEC §5.8): «стало медленнее/быстрее» по
//! каждому колсайту со шумовой оценкой.
//!
//! Колсайты сопоставляются по ключу `(имя, файл, функция)` — строка не
//! участвует (устойчивость к правкам выше по файлу); несколько колсайтов
//! с одним ключом сливаются.
//!
//! **Метрика.** Если в обоих захватах есть набор кадров (≥ 2 кадров) —
//! инклюзивное время колсайта **на кадр** (то, что съедает бюджет
//! кадра); иначе — среднее время вызова.
//!
//! **Шум.** Для «на кадр» — bootstrap среднего по кадрам (200 итераций,
//! детерминированный генератор с зерном от ключа — результат
//! воспроизводим); для «на вызов» — стандартная ошибка разности средних
//! (Уэлч) по точным суммам квадратов. `σΔ = √(σ_base² + σ_new²)`.
//!
//! **Значимо**, если `|Δ| > sigma × σΔ`, `|Δ| ≥ min_abs` и
//! `|Δ| / min(base, new) ≥ rel`. Деление на меньшее из двух делает
//! проверку симметричной: `compare(a, b)` и `compare(b, a)` отмечают одни и
//! те же строки с противоположным знаком (регрессия ↔ улучшение), а для
//! регрессии это ровно «относительно базы».

use std::collections::BTreeMap;

use crate::capture::{Capture, Histogram, stddev_from_sums};
use crate::location::LocationId;

use super::SplitMix;
use super::frames::{FrameOptions, FrameStats, analyze_frames, resolve_frame_set};
use super::perframe::FrameTable;

/// Ключ сопоставления колсайтов между захватами.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CallsiteKey {
    /// Имя.
    pub name: String,
    /// Файл.
    pub file: String,
    /// Путь функции.
    pub function: String,
}

impl CallsiteKey {
    /// Ключ колсайта захвата.
    #[must_use]
    pub fn of(capture: &Capture, location: LocationId) -> Option<Self> {
        let l = capture.location(location)?;
        Some(Self {
            name: l.name.to_string(),
            file: l.file.to_string(),
            function: l.function.to_string(),
        })
    }

    /// Стабильный хэш (FNV-1a) — зерно bootstrap.
    fn seed(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for part in [&self.name, &self.file, &self.function] {
            for &b in part.as_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }
}

/// Метрика сравнения.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CompareMetric {
    /// Среднее время вызова, нс.
    MeanPerCall,
    /// Инклюзивное время на кадр (среднее по кадрам), нс.
    TimePerFrame,
}

/// Настройки сравнения.
#[derive(Clone, Debug, PartialEq)]
pub struct CompareOptions {
    /// Порог относительного изменения (0.10 = 10 %).
    pub rel_threshold: f64,
    /// Порог абсолютного изменения метрики, нс.
    pub min_abs_ns: f64,
    /// Сколько σ шума должно быть в изменении.
    pub sigma: f64,
    /// Итераций bootstrap.
    pub bootstrap: usize,
    /// Набор кадров (`"main"` — главный).
    pub frame_set: String,
    /// Метрика; `None` — «на кадр», если кадры есть в обоих захватах.
    pub metric: Option<CompareMetric>,
}

impl Default for CompareOptions {
    /// 10 %, 1 мкс, 3σ, 200 итераций, главный набор, метрика — авто.
    fn default() -> Self {
        Self {
            rel_threshold: 0.10,
            min_abs_ns: 1_000.0,
            sigma: 3.0,
            bootstrap: 200,
            frame_set: "main".to_owned(),
            metric: None,
        }
    }
}

/// Сводка колсайта (ключа) в одном захвате.
#[derive(Clone, Debug, PartialEq)]
pub struct SideStats {
    /// Колсайты захвата с этим ключом.
    pub locations: Vec<LocationId>,
    /// Вызовов.
    pub count: u64,
    /// Инклюзивное время (рекурсия — один раз), нс.
    pub total_ns: u64,
    /// Собственное время, нс.
    pub self_ns: u64,
    /// Среднее время вызова, нс.
    pub mean_ns: f64,
    /// Стандартное отклонение времени вызова, нс.
    pub stddev_ns: u64,
    /// Медиана вызова (гистограмма), нс.
    pub p50_ns: u64,
    /// 95-й перцентиль вызова (гистограмма), нс.
    pub p95_ns: u64,
    /// 99-й перцентиль вызова (гистограмма), нс.
    pub p99_ns: u64,
    /// Самый долгий вызов, нс.
    pub max_ns: u64,
    /// Вызовов на кадр (0 без кадров).
    pub calls_per_frame: f64,
    /// Инклюзивного времени на кадр, нс (0 без кадров).
    pub time_per_frame_ns: f64,
}

/// Вывод по строке.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verdict {
    /// Значимо хуже.
    Regression,
    /// Значимо лучше.
    Improvement,
    /// Изменение в пределах шума или порогов.
    Unchanged,
    /// Только в новом захвате (значимо, если метрика ≥ `min_abs`).
    Added,
    /// Только в базовом.
    Removed,
}

/// Строка сравнения.
#[derive(Clone, Debug, PartialEq)]
pub struct DiffRow {
    /// Ключ.
    pub key: CallsiteKey,
    /// База (`None` — колсайта не было).
    pub base: Option<SideStats>,
    /// Новый (`None` — колсайт пропал).
    pub new: Option<SideStats>,
    /// Метрика в базе, нс.
    pub base_value: f64,
    /// Метрика в новом, нс.
    pub new_value: f64,
    /// `new − base`, нс.
    pub delta: f64,
    /// `delta / base` (бесконечность, если база 0).
    pub rel: f64,
    /// Шум разности (σ), нс.
    pub noise: f64,
    /// `delta / noise` (бесконечность при нулевом шуме и ненулевой Δ).
    pub z: f64,
    /// Δ среднего времени вызова, нс.
    pub delta_mean_ns: f64,
    /// Δ p95 вызова, нс.
    pub delta_p95_ns: i64,
    /// Δ числа вызовов.
    pub delta_count: i64,
    /// Изменение значимо.
    pub significant: bool,
    /// Вывод.
    pub verdict: Verdict,
}

/// Сравнение распределений кадров.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameDiff {
    /// Имя набора.
    pub name: String,
    /// База.
    pub base: FrameStats,
    /// Новый.
    pub new: FrameStats,
    /// Фризов (`k × медиана`, k = 2) в базе.
    pub base_hitches: usize,
    /// Фризов в новом.
    pub new_hitches: usize,
}

impl FrameDiff {
    /// Δ среднего кадра, нс.
    #[must_use]
    pub fn delta_mean_ns(&self) -> f64 {
        self.new.mean_ns - self.base.mean_ns
    }

    /// Δ p95 кадра, нс.
    #[must_use]
    pub fn delta_p95_ns(&self) -> i64 {
        signed_delta(self.base.p95_ns, self.new.p95_ns)
    }

    /// Δ p99 кадра, нс.
    #[must_use]
    pub fn delta_p99_ns(&self) -> i64 {
        signed_delta(self.base.p99_ns, self.new.p99_ns)
    }
}

/// Результат сравнения.
#[derive(Clone, Debug)]
pub struct CaptureDiff {
    /// Метрика строк.
    pub metric: CompareMetric,
    /// Строки: по убыванию Δ (сначала худшие регрессии, в конце — лучшие
    /// улучшения).
    pub rows: Vec<DiffRow>,
    /// Сравнение кадров (если набор есть в обоих).
    pub frames: Option<FrameDiff>,
    /// Настройки, с которыми сравнивали.
    pub options: CompareOptions,
}

impl CaptureDiff {
    /// Значимые регрессии (и значимые новые колсайты), по убыванию Δ.
    pub fn regressions(&self) -> impl Iterator<Item = &DiffRow> {
        self.rows.iter().filter(|r| r.significant && r.delta > 0.0)
    }

    /// Значимые улучшения (и значимо пропавшие), по убыванию |Δ|.
    pub fn improvements(&self) -> impl Iterator<Item = &DiffRow> {
        self.rows
            .iter()
            .rev()
            .filter(|r| r.significant && r.delta < 0.0)
    }

    /// Строка по имени колсайта.
    #[must_use]
    pub fn row(&self, name: &str) -> Option<&DiffRow> {
        self.rows.iter().find(|r| r.key.name == name)
    }
}

fn signed_delta(base: u64, new: u64) -> i64 {
    let d = i128::from(new) - i128::from(base);
    i64::try_from(d).unwrap_or(if d > 0 { i64::MAX } else { i64::MIN })
}

/// Накопитель ключа на одной стороне.
#[derive(Default)]
struct Side {
    locations: Vec<LocationId>,
    count: u64,
    total: u64,
    self_ns: u64,
    sum: u128,
    sum_sq: u128,
    max: u64,
    hist: Histogram,
}

fn collect_side(capture: &Capture) -> BTreeMap<CallsiteKey, Side> {
    let mut map: BTreeMap<CallsiteKey, Side> = BTreeMap::new();
    for i in 0..capture.locations().len() {
        let location = LocationId::from_raw(u32::try_from(i + 1).unwrap_or(u32::MAX));
        let Some(acc) = capture.history_acc(location) else {
            continue;
        };
        let Some(key) = CallsiteKey::of(capture, location) else {
            continue;
        };
        let side = map.entry(key).or_default();
        let stats = acc.to_stats(location);
        side.locations.push(location);
        side.count += acc.count;
        side.total = side.total.saturating_add(acc.total);
        side.self_ns = side.self_ns.saturating_add(acc.self_ns);
        side.sum = side.sum.saturating_add(acc.sum);
        side.sum_sq = side.sum_sq.saturating_add(acc.sum_sq);
        side.max = side.max.max(stats.max_ns);
        side.hist.merge(&acc.hist);
    }
    map
}

/// Ряд «время ключа на кадр» по всем кадрам.
fn frame_series(table: &FrameTable, side: &Side) -> Vec<u64> {
    let mut out = vec![0u64; table.frames()];
    for &loc in &side.locations {
        for c in table.cells(loc) {
            if let Some(v) = out.get_mut(c.frame as usize) {
                *v = v.saturating_add(c.total_ns);
            }
        }
    }
    out
}

fn frame_calls(table: &FrameTable, side: &Side) -> u64 {
    side.locations
        .iter()
        .flat_map(|&l| table.cells(l))
        .map(|c| u64::from(c.count))
        .sum()
}

/// Стандартная ошибка среднего ряда: bootstrap (если дёшево) или
/// аналитически `sd / √n`.
fn mean_noise(series: &[u64], iterations: usize, seed: u64) -> f64 {
    let n = series.len();
    if n < 2 {
        return 0.0;
    }
    if iterations >= 2 && n.saturating_mul(iterations) <= 8_000_000 {
        let mut rng = SplitMix(seed);
        let means: Vec<f64> = (0..iterations)
            .map(|_| {
                let s: u128 = (0..n).map(|_| u128::from(series[rng.below(n)])).sum();
                s as f64 / n as f64
            })
            .collect();
        let m = means.iter().sum::<f64>() / means.len() as f64;
        return (means.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (means.len() - 1) as f64)
            .sqrt();
    }
    let m = series.iter().map(|&v| v as f64).sum::<f64>() / n as f64;
    let var = series.iter().map(|&v| (v as f64 - m).powi(2)).sum::<f64>() / (n - 1) as f64;
    (var / n as f64).sqrt()
}

fn side_stats(side: &Side, table: Option<&FrameTable>) -> SideStats {
    let (calls_per_frame, time_per_frame_ns) = match table {
        Some(t) if t.frames() > 0 => {
            let series = frame_series(t, side);
            let total: u128 = series.iter().map(|&v| u128::from(v)).sum();
            (
                frame_calls(t, side) as f64 / t.frames() as f64,
                total as f64 / t.frames() as f64,
            )
        }
        _ => (0.0, 0.0),
    };
    SideStats {
        locations: side.locations.clone(),
        count: side.count,
        total_ns: side.total,
        self_ns: side.self_ns,
        mean_ns: if side.count == 0 {
            0.0
        } else {
            side.sum as f64 / side.count as f64
        },
        stddev_ns: stddev_from_sums(side.count, side.sum, side.sum_sq),
        p50_ns: side.hist.quantile(0.5).min(side.max),
        p95_ns: side.hist.quantile(0.95).min(side.max),
        p99_ns: side.hist.quantile(0.99).min(side.max),
        max_ns: side.max,
        calls_per_frame,
        time_per_frame_ns,
    }
}

/// Сравнить два захвата: `new` относительно `base`.
#[must_use]
pub fn compare(base: &Capture, new: &Capture, options: &CompareOptions) -> CaptureDiff {
    let base_set = resolve_frame_set(base, &options.frame_set).filter(|s| s.len() >= 2);
    let new_set = resolve_frame_set(new, &options.frame_set).filter(|s| s.len() >= 2);
    let metric = options
        .metric
        .unwrap_or(if base_set.is_some() && new_set.is_some() {
            CompareMetric::TimePerFrame
        } else {
            CompareMetric::MeanPerCall
        });
    let tables = match (base_set, new_set) {
        (Some(a), Some(b)) => Some((FrameTable::build(base, a), FrameTable::build(new, b))),
        _ => None,
    };
    let frames = match (base_set, new_set) {
        (Some(a), Some(b)) => {
            let fo = FrameOptions {
                culprits: 0,
                worst: 0,
                ..FrameOptions::default()
            };
            let fa = analyze_frames(base, a, &fo);
            let fb = analyze_frames(new, b, &fo);
            Some(FrameDiff {
                name: fb.name.clone(),
                base_hitches: fa.hitches.len(),
                new_hitches: fb.hitches.len(),
                base: fa.stats,
                new: fb.stats,
            })
        }
        _ => None,
    };
    let metric = if metric == CompareMetric::TimePerFrame && tables.is_none() {
        CompareMetric::MeanPerCall
    } else {
        metric
    };
    let a = collect_side(base);
    let b = collect_side(new);
    let empty = Side::default();
    let mut keys: Vec<&CallsiteKey> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut rows = Vec::with_capacity(keys.len());
    for key in keys {
        let sa = a.get(key);
        let sb = b.get(key);
        let base_stats = sa.map(|s| side_stats(s, tables.as_ref().map(|t| &t.0)));
        let new_stats = sb.map(|s| side_stats(s, tables.as_ref().map(|t| &t.1)));
        let value = |s: Option<&SideStats>| {
            s.map_or(0.0, |s| match metric {
                CompareMetric::MeanPerCall => s.mean_ns,
                CompareMetric::TimePerFrame => s.time_per_frame_ns,
            })
        };
        let (va, vb) = (value(base_stats.as_ref()), value(new_stats.as_ref()));
        let delta = vb - va;
        let rel = if va > 0.0 {
            delta / va
        } else if delta == 0.0 {
            0.0
        } else {
            f64::INFINITY
        };
        let lo = va.min(vb);
        let rel_sym = if lo > 0.0 {
            delta.abs() / lo
        } else if delta == 0.0 {
            0.0
        } else {
            f64::INFINITY
        };
        let gates = delta.abs() >= options.min_abs_ns && rel_sym >= options.rel_threshold;
        // Шум — только там, где изменение вообще может пройти пороги.
        let noise = if !gates {
            0.0
        } else {
            match metric {
                CompareMetric::MeanPerCall => {
                    let se = |s: &Side| {
                        if s.count < 2 {
                            return 0.0;
                        }
                        let sd = stddev_from_sums(s.count, s.sum, s.sum_sq) as f64;
                        sd * sd / s.count as f64
                    };
                    (se(sa.unwrap_or(&empty)) + se(sb.unwrap_or(&empty))).sqrt()
                }
                CompareMetric::TimePerFrame => tables.as_ref().map_or(0.0, |(ta, tb)| {
                    let seed = key.seed();
                    let na = mean_noise(
                        &frame_series(ta, sa.unwrap_or(&empty)),
                        options.bootstrap,
                        seed,
                    );
                    let nb = mean_noise(
                        &frame_series(tb, sb.unwrap_or(&empty)),
                        options.bootstrap,
                        seed,
                    );
                    (na * na + nb * nb).sqrt()
                }),
            }
        };
        let z = if noise > 0.0 {
            delta / noise
        } else if delta == 0.0 {
            0.0
        } else {
            delta.signum() * f64::INFINITY
        };
        // По одному вызову с каждой стороны шум не оценить — не значимо.
        let too_few = metric == CompareMetric::MeanPerCall
            && sa.is_some_and(|s| s.count < 2)
            && sb.is_some_and(|s| s.count < 2);
        let significant = gates && !too_few && z.abs() > options.sigma;
        let verdict = match (&base_stats, &new_stats) {
            (None, Some(_)) => Verdict::Added,
            (Some(_), None) => Verdict::Removed,
            _ if significant && delta > 0.0 => Verdict::Regression,
            _ if significant && delta < 0.0 => Verdict::Improvement,
            _ => Verdict::Unchanged,
        };
        let mean = |s: &Option<SideStats>| s.as_ref().map_or(0.0, |s| s.mean_ns);
        let p95 = |s: &Option<SideStats>| s.as_ref().map_or(0, |s| s.p95_ns);
        let count = |s: &Option<SideStats>| s.as_ref().map_or(0, |s| s.count);
        rows.push(DiffRow {
            key: key.clone(),
            delta_mean_ns: mean(&new_stats) - mean(&base_stats),
            delta_p95_ns: signed_delta(p95(&base_stats), p95(&new_stats)),
            delta_count: signed_delta(count(&base_stats), count(&new_stats)),
            base: base_stats,
            new: new_stats,
            base_value: va,
            new_value: vb,
            delta,
            rel,
            noise,
            z,
            significant,
            verdict,
        });
    }
    rows.sort_by(|x, y| y.delta.total_cmp(&x.delta).then_with(|| x.key.cmp(&y.key)));
    CaptureDiff {
        metric,
        rows,
        frames,
        options: options.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_noise_is_deterministic_and_sane() {
        let series: Vec<u64> = (0..500).map(|i| 1000 + (i * 7919 % 200)).collect();
        let a = mean_noise(&series, 200, 42);
        let b = mean_noise(&series, 200, 42);
        assert_eq!(a.to_bits(), b.to_bits());
        // Аналитическая стандартная ошибка ≈ sd/√n ≈ 57.7/22.4 ≈ 2.6.
        let analytic = mean_noise(&series, 0, 0);
        assert!((a / analytic - 1.0).abs() < 0.35, "{a} vs {analytic}");
        assert_eq!(mean_noise(&[5], 200, 1), 0.0);
    }

    #[test]
    fn rng_below_is_in_range() {
        let mut r = SplitMix(7);
        for n in [1usize, 2, 3, 1000] {
            for _ in 0..100 {
                assert!(r.below(n) < n);
            }
        }
    }
}
