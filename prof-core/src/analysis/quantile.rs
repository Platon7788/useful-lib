//! Точные перцентили по выборке (`select_nth_unstable`, без полной
//! сортировки) — для окна вьюера и проверки гистограмм.

use crate::capture::{Capture, TimeRange};
use crate::location::LocationId;

/// Ранг `q`-квантили в выборке из `n` (1..=n): наименьшее значение, у
/// которого доля не больших значений `>= q` — то же определение, что у
/// [`crate::Histogram::quantile`], поэтому их можно сравнивать напрямую.
#[inline]
fn rank(q: f64, n: usize) -> usize {
    let q = if q.is_nan() { 0.5 } else { q.clamp(0.0, 1.0) };
    ((q * n as f64).ceil() as usize).clamp(1, n)
}

/// Точная `q`-квантиль (`q ∈ [0, 1]`). Переставляет `values`. `0` для
/// пустой выборки. `O(n)` в среднем.
#[must_use]
pub fn quantile_exact(values: &mut [u64], q: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let k = rank(q, values.len()) - 1;
    *values.select_nth_unstable(k).1
}

/// Несколько точных квантилей (ответ — в порядке `qs`). Сортирует
/// `values` один раз, если квантилей больше двух, иначе — выбор.
#[must_use]
pub fn quantiles_exact(values: &mut [u64], qs: &[f64]) -> Vec<u64> {
    if values.is_empty() {
        return vec![0; qs.len()];
    }
    if qs.len() > 2 {
        values.sort_unstable();
        return qs
            .iter()
            .map(|&q| values[rank(q, values.len()) - 1])
            .collect();
    }
    qs.iter().map(|&q| quantile_exact(values, q)).collect()
}

/// Точные квантили полных длительностей закрытых вхождений колсайта,
/// пересекающих окно (все потоки или один). Выборка собирается заново —
/// `O(зон в окне)`; для всей истории дешевле
/// [`Capture::history_histogram`] (ошибка ≤ 3.125 %).
#[must_use]
pub fn exact_percentiles(
    capture: &Capture,
    location: LocationId,
    range: TimeRange,
    thread: Option<u32>,
    qs: &[f64],
) -> Vec<u64> {
    let mut values = Vec::new();
    for lane in capture.lanes() {
        if thread.is_some_and(|t| t != lane.thread_id()) {
            continue;
        }
        for depth in 0..lane.depth_count() {
            values.extend(
                lane.zones_in(depth, range)
                    .iter()
                    .filter(|z| z.location == location && !z.is_open())
                    .map(|z| z.end_ns - z.start_ns),
            );
        }
    }
    quantiles_exact(&mut values, qs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_matches_sorted_definition() {
        let mut v: Vec<u64> = (1..=100).rev().collect();
        assert_eq!(quantile_exact(&mut v, 0.5), 50);
        assert_eq!(quantile_exact(&mut v, 0.0), 1);
        assert_eq!(quantile_exact(&mut v, 1.0), 100);
        assert_eq!(quantile_exact(&mut v, 0.95), 95);
        assert_eq!(quantile_exact(&mut v, 0.951), 96);
        assert_eq!(quantiles_exact(&mut v, &[0.99, 0.5, 0.9]), vec![99, 50, 90]);
        assert_eq!(quantiles_exact(&mut [], &[0.5, 0.9]), vec![0, 0]);
        assert_eq!(quantile_exact(&mut [7], f64::NAN), 7);
    }
}
