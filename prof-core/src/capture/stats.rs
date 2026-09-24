//! Статистика колсайтов: count / total / self / min / max / перцентили.
//!
//! Перцентили — по компактной лог-линейной гистограмме (16 подкорзин на
//! октаву: ширина корзины ≤ 1/16 её нижней границы, середина корзины
//! ошибается не больше чем на 3.125 % — в пределах 4.5 % SPEC §5.2), а не
//! по сортировке всех длительностей: память на колсайт постоянна
//! (≈ 3.8 КиБ, выделяется при первом значении), вставка и удаление —
//! O(1), поэтому статистика всей истории ведётся инкрементально. Точные
//! перцентили окна — `analysis::quantile_exact` по выборке.
//!
//! Среднее и стандартное отклонение — точные: накопитель хранит сумму
//! длительностей и сумму квадратов в `u128` (переполнение невозможно на
//! любых реальных захватах), удаление вычитает точно.

use crate::location::LocationId;

/// Подкорзин на октаву (степень двойки).
const SUB_BITS: u32 = 4;
const SUB: usize = 1 << SUB_BITS;
/// Значения `< LINEAR` лежат в корзине, равной значению.
const LINEAR: u64 = 2 * SUB as u64;
/// Всего корзин: линейные + по `SUB` на каждую октаву выше.
const BUCKETS: usize = LINEAR as usize + (64 - SUB_BITS as usize - 1) * SUB;

#[inline]
fn bucket_of(v: u64) -> usize {
    if v < LINEAR {
        return v as usize;
    }
    let msb = 63 - v.leading_zeros();
    let shift = msb - SUB_BITS;
    let mantissa = ((v >> shift) as usize) & (SUB - 1);
    LINEAR as usize + (shift as usize - 1) * SUB + mantissa
}

/// Нижняя граница корзины и её ширина.
#[inline]
fn bucket_bounds(b: usize) -> (u64, u64) {
    if b < LINEAR as usize {
        return (b as u64, 1);
    }
    let rel = b - LINEAR as usize;
    let shift = (rel / SUB) as u32 + 1;
    let mantissa = (rel % SUB) as u64;
    let low = ((SUB as u64) | mantissa) << shift;
    (low, 1u64 << shift)
}

/// Гистограмма длительностей.
#[derive(Clone, Debug)]
pub struct Histogram {
    /// Корзины; пусто — ни одного значения (память выделяется при первом
    /// `add`: накопители колсайтов без вхождений ничего не стоят).
    counts: Vec<u32>,
    total: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    /// Пустая.
    #[must_use]
    pub fn new() -> Self {
        Self {
            counts: Vec::new(),
            total: 0,
        }
    }

    /// Добавить значение.
    #[inline]
    pub fn add(&mut self, v: u64) {
        let b = bucket_of(v);
        if self.counts.is_empty() {
            self.counts.resize(BUCKETS, 0);
        }
        self.counts[b] = self.counts[b].saturating_add(1);
        self.total += 1;
    }

    /// Убрать ранее добавленное значение.
    #[inline]
    pub fn remove(&mut self, v: u64) {
        let b = bucket_of(v);
        if let Some(c) = self.counts.get_mut(b)
            && *c > 0
        {
            *c -= 1;
            self.total -= 1;
        }
    }

    /// Очистить.
    pub fn clear(&mut self) {
        if self.total > 0 {
            self.counts.fill(0);
            self.total = 0;
        }
    }

    /// Значений.
    #[inline]
    #[must_use]
    pub fn len(&self) -> u64 {
        self.total
    }

    /// Пусто.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// Квантиль `q ∈ [0, 1]` (середина корзины). `0` для пустой.
    #[must_use]
    pub fn quantile(&self, q: f64) -> u64 {
        if self.total == 0 {
            return 0;
        }
        let q = if q.is_nan() { 0.5 } else { q.clamp(0.0, 1.0) };
        // Ранг 1..=total.
        let rank = ((q * self.total as f64).ceil() as u64).clamp(1, self.total);
        let mut seen = 0u64;
        for (b, &c) in self.counts.iter().enumerate() {
            seen += u64::from(c);
            if seen >= rank {
                let (low, width) = bucket_bounds(b);
                return low + (width - 1) / 2;
            }
        }
        u64::MAX
    }

    /// Нижняя граница первой непустой корзины.
    #[must_use]
    pub fn min_bound(&self) -> u64 {
        self.counts
            .iter()
            .position(|&c| c > 0)
            .map_or(0, |b| bucket_bounds(b).0)
    }

    /// Верхняя граница последней непустой корзины.
    #[must_use]
    pub fn max_bound(&self) -> u64 {
        self.counts.iter().rposition(|&c| c > 0).map_or(0, |b| {
            let (low, width) = bucket_bounds(b);
            low.saturating_add(width - 1)
        })
    }

    /// Непустые корзины: `(нижняя граница, ширина, count)` — для
    /// гистограммы «найти зону» во вьюере.
    pub fn buckets(&self) -> impl Iterator<Item = (u64, u64, u32)> + '_ {
        self.counts
            .iter()
            .enumerate()
            .filter(|(_, c)| **c > 0)
            .map(|(b, &c)| {
                let (low, width) = bucket_bounds(b);
                (low, width, c)
            })
    }

    /// Несколько квантилей за один проход (`qs` в любом порядке; ответ —
    /// в порядке `qs`). Монотонно: `q1 <= q2` ⇒ результат не меньше.
    #[must_use]
    pub fn quantiles(&self, qs: &[f64]) -> Vec<u64> {
        qs.iter().map(|&q| self.quantile(q)).collect()
    }

    /// Значений в `[lo, hi]` по корзинам: корзина считается целиком, если её
    /// середина попадает в интервал (для выбора диапазона на гистограмме
    /// «найти зону»; точный счёт — по экземплярам).
    #[must_use]
    pub fn count_between(&self, lo: u64, hi: u64) -> u64 {
        self.buckets()
            .filter(|&(low, width, _)| {
                let mid = low + (width - 1) / 2;
                mid >= lo && mid <= hi
            })
            .map(|(_, _, c)| u64::from(c))
            .sum()
    }

    /// Прибавить все значения другой гистограммы.
    pub fn merge(&mut self, other: &Self) {
        if other.total == 0 {
            return;
        }
        if self.counts.is_empty() {
            self.counts.resize(BUCKETS, 0);
        }
        for (a, &b) in self.counts.iter_mut().zip(&other.counts) {
            *a = a.saturating_add(b);
        }
        self.total += other.total;
    }

    /// Приближённые среднее и стандартное отклонение по серединам корзин
    /// (ошибка ≤ 3.125 % на значение). `(0, 0)` для пустой.
    #[must_use]
    pub fn approx_mean_stddev(&self) -> (f64, f64) {
        if self.total == 0 {
            return (0.0, 0.0);
        }
        let n = self.total as f64;
        let (mut s, mut s2) = (0.0f64, 0.0f64);
        for (low, width, c) in self.buckets() {
            let mid = low as f64 + (width - 1) as f64 / 2.0;
            s += mid * f64::from(c);
            s2 += mid * mid * f64::from(c);
        }
        let mean = s / n;
        (mean, (s2 / n - mean * mean).max(0.0).sqrt())
    }
}

/// Стандартное отклонение (генеральное) по `n`, `Σx`, `Σx²`.
#[inline]
pub(crate) fn stddev_from_sums(n: u64, sum: u128, sum_sq: u128) -> u64 {
    if n < 2 {
        return 0;
    }
    // Точно в целых, пока влезает: n²·σ² = n·Σx² − (Σx)² (без потери
    // точности при σ ≪ среднего); иначе — в f64.
    let exact = u128::from(n)
        .checked_mul(sum_sq)
        .zip(sum.checked_mul(sum))
        .map(|(a, b)| a.saturating_sub(b) as f64 / (n as f64 * n as f64));
    let var = exact.unwrap_or_else(|| {
        let n = n as f64;
        let mean = sum as f64 / n;
        (sum_sq as f64 / n - mean * mean).max(0.0)
    });
    var.sqrt().round() as u64
}

/// Сводка по колсайту.
///
/// `total_ns` и `self_ns` — время **внутри окна** (зоны, частично
/// попавшие в окно, дают перекрытие). `total_ns` у рекурсивного колсайта
/// считает только внешнее вхождение, поэтому `self_ns <= total_ns`,
/// когда внешние вхождения закрыты (открытое внешнее вхождение без
/// `include_open` в статистику не входит, а закрытые внутренние — входят).
/// `count`, `min_ns`, `max_ns` и перцентили — по полным длительностям
/// вхождений, пересекающих окно.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ScopeStats {
    /// Колсайт.
    pub location: LocationId,
    /// Вхождений (включая рекурсивные).
    pub count: u64,
    /// Инклюзивное время (без двойного счёта рекурсии).
    pub total_ns: u64,
    /// Собственное время.
    pub self_ns: u64,
    /// Самое короткое вхождение.
    pub min_ns: u64,
    /// Самое длинное вхождение.
    pub max_ns: u64,
    /// Медиана.
    pub p50_ns: u64,
    /// 90-й перцентиль.
    pub p90_ns: u64,
    /// 95-й перцентиль.
    pub p95_ns: u64,
    /// 99-й перцентиль.
    pub p99_ns: u64,
    /// Стандартное отклонение полной длительности вхождения (точное).
    pub stddev_ns: u64,
}

impl ScopeStats {
    /// Среднее вхождение (`total / count`). Для рекурсивных колсайтов
    /// меньше средней длительности вызова — см. [`ScopeStats::total_ns`].
    #[inline]
    #[must_use]
    pub const fn mean_ns(&self) -> u64 {
        match self.total_ns.checked_div(self.count) {
            Some(mean) => mean,
            None => 0,
        }
    }
}

/// Накопитель одного колсайта.
#[derive(Clone, Debug, Default)]
pub(crate) struct Acc {
    pub count: u64,
    pub total: u64,
    pub self_ns: u64,
    pub min: u64,
    pub max: u64,
    /// Точные min/max потеряны (удалялись значения) — брать из гистограммы.
    pub approx_minmax: bool,
    /// Сумма полных длительностей (для среднего и отклонения).
    pub sum: u128,
    /// Сумма квадратов полных длительностей.
    pub sum_sq: u128,
    pub hist: Histogram,
}

impl Acc {
    pub fn reset(&mut self) {
        self.count = 0;
        self.total = 0;
        self.self_ns = 0;
        self.min = u64::MAX;
        self.max = 0;
        self.approx_minmax = false;
        self.sum = 0;
        self.sum_sq = 0;
        self.hist.clear();
    }

    #[inline]
    pub fn add(&mut self, duration: u64, total: u64, self_ns: u64) {
        if self.count == 0 {
            self.min = u64::MAX;
            self.max = 0;
        }
        self.count += 1;
        self.total = self.total.saturating_add(total);
        self.self_ns = self.self_ns.saturating_add(self_ns);
        self.min = self.min.min(duration);
        self.max = self.max.max(duration);
        let d = u128::from(duration);
        self.sum = self.sum.saturating_add(d);
        self.sum_sq = self.sum_sq.saturating_add(d * d);
        self.hist.add(duration);
    }

    #[inline]
    pub fn remove(&mut self, duration: u64, total: u64, self_ns: u64) {
        self.count = self.count.saturating_sub(1);
        self.total = self.total.saturating_sub(total);
        self.self_ns = self.self_ns.saturating_sub(self_ns);
        let d = u128::from(duration);
        self.sum = self.sum.saturating_sub(d);
        self.sum_sq = self.sum_sq.saturating_sub(d * d);
        self.hist.remove(duration);
        self.approx_minmax = true;
    }

    pub fn to_stats(&self, location: LocationId) -> ScopeStats {
        let (min, max) = if self.approx_minmax {
            (self.hist.min_bound(), self.hist.max_bound())
        } else {
            (self.min, self.max)
        };
        let clamp = |v: u64| v.clamp(min, max.max(min));
        ScopeStats {
            location,
            count: self.count,
            total_ns: self.total,
            self_ns: self.self_ns,
            min_ns: min,
            max_ns: max,
            p50_ns: clamp(self.hist.quantile(0.50)),
            p90_ns: clamp(self.hist.quantile(0.90)),
            p95_ns: clamp(self.hist.quantile(0.95)),
            p99_ns: clamp(self.hist.quantile(0.99)),
            stddev_ns: stddev_from_sums(self.count, self.sum, self.sum_sq),
        }
    }
}

/// Порядок строк статистики.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum StatsOrder {
    /// По убыванию self-времени (как профайлеры по умолчанию).
    #[default]
    SelfDesc,
    /// По убыванию total.
    TotalDesc,
    /// По убыванию числа вхождений.
    CountDesc,
    /// По id колсайта.
    Location,
}

pub(crate) fn sort_stats(stats: &mut [ScopeStats], order: StatsOrder) {
    let by_loc = |a: &ScopeStats, b: &ScopeStats| a.location.cmp(&b.location);
    match order {
        StatsOrder::SelfDesc => {
            stats.sort_unstable_by(|a, b| b.self_ns.cmp(&a.self_ns).then_with(|| by_loc(a, b)));
        }
        StatsOrder::TotalDesc => {
            stats.sort_unstable_by(|a, b| b.total_ns.cmp(&a.total_ns).then_with(|| by_loc(a, b)));
        }
        StatsOrder::CountDesc => {
            stats.sort_unstable_by(|a, b| b.count.cmp(&a.count).then_with(|| by_loc(a, b)));
        }
        StatsOrder::Location => stats.sort_unstable_by(by_loc),
    }
}

/// Переиспользуемая память для [`super::Capture::stats_into`]: гистограммы
/// колсайтов не выделяются заново на каждый запрос.
#[derive(Debug, Default)]
pub struct StatsScratch {
    /// Индекс накопителя по `LocationId::index`, `u32::MAX` — нет.
    pub(crate) slot: Vec<u32>,
    pub(crate) accs: Vec<(LocationId, Acc)>,
    pub(crate) used: usize,
}

impl StatsScratch {
    /// Пустой.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn begin(&mut self, locations: usize) {
        for (loc, _) in &self.accs[..self.used] {
            if let Some(i) = loc.index()
                && let Some(s) = self.slot.get_mut(i)
            {
                *s = u32::MAX;
            }
        }
        if self.slot.len() < locations {
            self.slot.resize(locations, u32::MAX);
        }
        self.used = 0;
    }

    #[inline]
    pub(crate) fn acc(&mut self, location: LocationId) -> Option<&mut Acc> {
        let index = location.index()?;
        if index >= super::MAX_CALLSITE_INDEX {
            return None;
        }
        if index >= self.slot.len() {
            self.slot.resize(index + 1, u32::MAX);
        }
        let mut slot = self.slot[index];
        if slot == u32::MAX {
            slot = u32::try_from(self.used).ok()?;
            if self.used == self.accs.len() {
                self.accs.push((location, Acc::default()));
            }
            let entry = &mut self.accs[self.used];
            entry.0 = location;
            entry.1.reset();
            self.used += 1;
            self.slot[index] = slot;
        }
        Some(&mut self.accs[slot as usize].1)
    }

    pub(crate) fn finish(&self, order: StatsOrder, out: &mut Vec<ScopeStats>) {
        out.clear();
        out.extend(
            self.accs[..self.used]
                .iter()
                .map(|(loc, acc)| acc.to_stats(*loc)),
        );
        sort_stats(out, order);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_cover_every_value_and_are_monotonic() {
        let mut last = 0usize;
        for v in (0u64..5000).chain([u64::MAX / 3, u64::MAX - 1, u64::MAX]) {
            let b = bucket_of(v);
            assert!(b < BUCKETS, "v={v} b={b}");
            let (low, width) = bucket_bounds(b);
            assert!(low <= v && v - low < width, "v={v} low={low} width={width}");
            if v < 5000 {
                assert!(b >= last);
                last = b;
            }
        }
    }

    #[test]
    fn quantiles_are_within_bucket_error() {
        let mut h = Histogram::new();
        for v in 1..=10_000u64 {
            h.add(v * 1000);
        }
        let p50 = h.quantile(0.5) as f64;
        let p99 = h.quantile(0.99) as f64;
        assert!((p50 / 5_000_000.0 - 1.0).abs() < 0.045, "{p50}");
        assert!((p99 / 9_900_000.0 - 1.0).abs() < 0.045, "{p99}");
        for v in 1..=10_000u64 {
            h.remove(v * 1000);
        }
        assert!(h.is_empty());
        assert_eq!(h.quantile(0.5), 0);
    }

    #[test]
    fn bucket_midpoint_error_is_within_spec() {
        // Для любого значения середина его корзины отличается не больше
        // чем на 1/32 (SPEC §5.2 требует ≤ 4.5 %).
        let mut v = 1u64;
        while v < u64::MAX / 3 {
            for x in [v, v + v / 3, v + v / 2, v * 2 - 1] {
                let (low, width) = bucket_bounds(bucket_of(x));
                let mid = low + (width - 1) / 2;
                let err = (mid as f64 - x as f64).abs() / x as f64;
                assert!(err <= 1.0 / 32.0 + 1e-12, "x={x} mid={mid} err={err}");
            }
            v *= 3;
        }
    }

    #[test]
    fn merge_mean_and_between() {
        let mut a = Histogram::new();
        let mut b = Histogram::new();
        for v in 1..=100u64 {
            a.add(v * 100);
            b.add(v * 100 + 50_000);
        }
        a.merge(&b);
        assert_eq!(a.len(), 200);
        let (mean, sd) = a.approx_mean_stddev();
        assert!((mean / 30_050.0 - 1.0).abs() < 0.035, "{mean}");
        assert!(sd > 20_000.0 && sd < 30_000.0, "{sd}");
        assert_eq!(a.count_between(0, 20_000), 100);
        assert_eq!(
            a.quantiles(&[0.0, 1.0]),
            vec![a.quantile(0.0), a.quantile(1.0)]
        );
        a.merge(&Histogram::new());
        assert_eq!(a.len(), 200);
    }

    #[test]
    fn stddev_is_exact_after_removals() {
        let mut acc = Acc::default();
        acc.reset();
        for v in [10u64, 20, 30, 1000] {
            acc.add(v, v, v);
        }
        acc.remove(1000, 1000, 1000);
        let s = acc.to_stats(LocationId::from_raw(1));
        // Генеральное σ для {10, 20, 30} = √(200/3) ≈ 8.165.
        assert_eq!(s.stddev_ns, 8);
        assert_eq!(s.count, 3);
    }
}
