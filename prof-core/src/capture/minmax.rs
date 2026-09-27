//! Пирамида минимумов и максимумов ряда `f64` (графики и счётчики,
//! [`super::Series`]): огибающая окна и честный диапазон значений после
//! удержания — `O(log n)` на запрос, а не `O(точек)`.
//!
//! Устройство — как у ряда памяти ([`super::MemSeries`]): уровень `k` —
//! сводки блоков по `16^(k+1)` точек с **абсолютными** номерами (удержание
//! срезает начало, номера не сдвигаются). Запрос `[a, b)` берёт края
//! поштучно до границы блока, середину — блоками уровнем выше. Блок в
//! начале, частично срезанный удержанием, целиком в запросы не попадает
//! (запрос выравнивается по хранимым точкам), поэтому его сводка может
//! включать срезанные точки.

use super::chunked::{ChunkCursor, ChunkSlice, ChunkedVec};

/// Двоичный логарифм ветвления пирамиды (16: края запроса — не больше 15
/// элементов на уровень; огибающая на кадр читает втрое меньше, чем при 64).
const FAN_SHIFT: u32 = 4;
/// Уровней: блоки по 16, 256, 4096, 65 536, 1 048 576, 16 777 216 точек.
const LEVELS: usize = 6;

/// Сдвиг номера точки в номер блока уровня `level`.
#[inline]
const fn block_shift(level: usize) -> u32 {
    FAN_SHIFT * (level as u32 + 1)
}

/// Наименьшее и наибольшее **конечное** значение; пусто — `min > max`
/// (`+∞`, `−∞`).
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct MinMax {
    pub min: f64,
    pub max: f64,
}

impl MinMax {
    pub const EMPTY: Self = Self {
        min: f64::INFINITY,
        max: f64::NEG_INFINITY,
    };

    /// Сводка одной точки (не конечное значение — пусто).
    #[inline]
    pub fn of(v: f64) -> Self {
        if v.is_finite() {
            Self { min: v, max: v }
        } else {
            Self::EMPTY
        }
    }

    #[inline]
    pub fn merge(&mut self, o: Self) {
        self.min = self.min.min(o.min);
        self.max = self.max.max(o.max);
    }

    /// Нет ни одного конечного значения.
    #[inline]
    pub fn is_empty(self) -> bool {
        self.min > self.max
    }
}

/// Курсоры запросов пирамиды ([`MinMaxPyramid::cursor`]).
pub(crate) struct QueryCursor<'a> {
    pts: ChunkCursor<'a, (u64, f64)>,
    levels: [ChunkCursor<'a, MinMax>; LEVELS],
}

/// Уровни сводок ряда; точки хранит сам ряд (передаются в запросы видом).
#[derive(Clone, Debug, Default)]
pub(crate) struct MinMaxPyramid {
    levels: [ChunkedVec<MinMax>; LEVELS],
    /// Абсолютный номер первого блока каждого уровня.
    level_first: [u64; LEVELS],
}

impl MinMaxPyramid {
    /// Учесть новую последнюю точку с абсолютным номером `abs`.
    pub fn extend(&mut self, abs: u64, v: f64) {
        let a = MinMax::of(v);
        for k in 0..LEVELS {
            let block = abs >> block_shift(k);
            let level = &mut self.levels[k];
            if level.is_empty() {
                self.level_first[k] = block;
                level.push(a);
            } else if self.level_first[k] + level.len() as u64 - 1 < block {
                level.push(a);
            } else if let Some(last) = level.last_mut() {
                last.merge(a);
            }
        }
    }

    /// Пересчитать сводки с блоков, содержащих точку `abs` (после вставки
    /// в середину или правки хвоста): уровень 0 — из точек, выше — из
    /// уровня ниже. `O(точек после abs + 64 × уровней)`.
    pub fn rebuild_from(&mut self, abs: u64, points: ChunkSlice<'_, (u64, f64)>, first_abs: u64) {
        let end = first_abs + points.len() as u64;
        for k in 0..LEVELS {
            let shift = block_shift(k);
            let b0 = (abs >> shift).max(self.level_first[k]);
            let keep = usize::try_from(b0 - self.level_first[k]).unwrap_or(usize::MAX);
            self.levels[k].truncate(keep.min(self.levels[k].len()));
            if self.levels[k].is_empty() {
                self.level_first[k] = b0;
            }
            let mut b = b0;
            while b << shift < end {
                let lo = (b << shift).max(first_abs);
                let hi = ((b + 1) << shift).min(end);
                let mut agg = MinMax::EMPTY;
                if k == 0 {
                    let (i0, i1) = ((lo - first_abs) as usize, (hi - first_abs) as usize);
                    for p in points.slice(i0..i1) {
                        agg.merge(MinMax::of(p.1));
                    }
                } else {
                    let sub = block_shift(k - 1);
                    let first = self.level_first[k - 1];
                    let s0 = (lo >> sub).max(first) - first;
                    let s1 = (((hi - 1) >> sub) + 1).max(first) - first;
                    let below = self.levels[k - 1].view();
                    let s1 = (s1 as usize).min(below.len());
                    let s0 = (s0 as usize).min(s1);
                    for x in below.slice(s0..s1) {
                        agg.merge(*x);
                    }
                }
                self.levels[k].push(agg);
                b += 1;
            }
        }
    }

    /// Курсоры чтения точек и уровней для серии запросов по
    /// возрастающим отрезкам (огибающая): чтение внутри уже найденной
    /// части хранилища — без спуска по очереди кусков.
    pub fn cursor<'a>(&'a self, points: ChunkSlice<'a, (u64, f64)>) -> QueryCursor<'a> {
        QueryCursor {
            pts: points.cursor(),
            levels: std::array::from_fn(|k| self.levels[k].view().cursor()),
        }
    }

    /// Сводка хранимых точек `[from, to)` (номера от первой хранимой).
    pub fn query(
        &self,
        points: ChunkSlice<'_, (u64, f64)>,
        first_abs: u64,
        from: usize,
        to: usize,
    ) -> MinMax {
        let mut c = self.cursor(points);
        self.query_with(&mut c, first_abs, from, to)
    }

    /// [`Self::query`] через курсоры `c` (серия запросов).
    pub fn query_with(
        &self,
        c: &mut QueryCursor<'_>,
        first_abs: u64,
        from: usize,
        to: usize,
    ) -> MinMax {
        let to = to.min(c.pts.view().len());
        let mut acc = MinMax::EMPTY;
        if from >= to {
            return acc;
        }
        let mut points = |acc: &mut MinMax, i0: usize, i1: usize| {
            for i in i0..i1 {
                if let Some(p) = c.pts.get(i) {
                    acc.merge(MinMax::of(p.1));
                }
            }
        };
        // Короткий отрезок — подряд (дешевле краёв пирамиды).
        if to - from <= 2 << FAN_SHIFT {
            points(&mut acc, from, to);
            return acc;
        }
        let (mut a, mut b) = (first_abs + from as u64, first_abs + to as u64);
        // Уровень точек: до границ блоков уровня 0.
        let unit0 = 1u64 << block_shift(0);
        let a_up = a.next_multiple_of(unit0).min(b);
        let b_dn = (b & !(unit0 - 1)).max(a_up);
        let rel = |x: u64| (x - first_abs) as usize;
        points(&mut acc, rel(a), rel(a_up));
        points(&mut acc, rel(b_dn), rel(b));
        a = a_up;
        b = b_dn;
        for k in 0..LEVELS {
            if a >= b {
                break;
            }
            let shift = block_shift(k);
            let top = k + 1 == LEVELS;
            let (a_up, b_dn) = if top {
                (b, b)
            } else {
                let next = 1u64 << block_shift(k + 1);
                let a_up = a.next_multiple_of(next).min(b);
                (a_up, (b & !(next - 1)).max(a_up))
            };
            let first = self.level_first[k];
            let cur = &mut c.levels[k];
            let mut take = |x0: u64, x1: u64| {
                if x0 >= x1 {
                    return;
                }
                let i0 = ((x0 >> shift).max(first) - first) as usize;
                let i1 = ((x1 >> shift).max(first) - first) as usize;
                for i in i0..i1 {
                    if let Some(s) = cur.get(i) {
                        acc.merge(*s);
                    }
                }
            };
            take(a, a_up);
            take(b_dn, b);
            a = a_up;
            b = b_dn;
        }
        acc
    }

    /// Точки до абсолютного номера `first_abs` срезаны: блоки целиком до
    /// него — долой (блок с первой хранимой точкой остаётся).
    pub fn retain(&mut self, first_abs: u64) {
        for k in 0..LEVELS {
            let first_block = first_abs >> block_shift(k);
            let drop = first_block.saturating_sub(self.level_first[k]) as usize;
            let drop = drop.min(self.levels[k].len());
            if drop > 0 {
                self.levels[k].drain_front(drop);
                self.level_first[k] += drop as u64;
            }
        }
    }

    /// Оценка кучи уровней, байт.
    pub fn heap_bytes(&self) -> usize {
        self.levels.iter().map(ChunkedVec::heap_bytes).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive(points: &[(u64, f64)], from: usize, to: usize) -> MinMax {
        let mut m = MinMax::EMPTY;
        for p in &points[from..to] {
            m.merge(MinMax::of(p.1));
        }
        m
    }

    #[test]
    fn query_matches_naive_after_appends_rebuilds_and_retention() {
        let mut pts: ChunkedVec<(u64, f64)> = ChunkedVec::default();
        let mut pyr = MinMaxPyramid::default();
        let mut first_abs = 0u64;
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for i in 0..300_000u64 {
            let v = if i % 9973 == 0 {
                f64::NAN
            } else {
                (next() % 1_000_000) as f64 - 500_000.0
            };
            pyr.extend(first_abs + pts.len() as u64, v);
            pts.push((i * 10, v));
        }
        // Правка хвоста (как вставка в середину) и пересчёт.
        let at = 250_123usize;
        let mut k = at;
        pts.update_while(at, |_, &(t, v)| {
            k += 1;
            Some((t, if k.is_multiple_of(2) { v + 1.0 } else { v }))
        });
        pyr.rebuild_from(first_abs + at as u64, pts.view(), first_abs);
        // Удержание.
        let cut = 70_001usize;
        pts.drain_front(cut);
        first_abs += cut as u64;
        pyr.retain(first_abs);
        let flat = pts.view().to_vec();
        for &(a, b) in &[
            (0, flat.len()),
            (0, 1),
            (5, 70),
            (63, 4097),
            (1000, 200_000),
            (flat.len() - 3, flat.len()),
            (12_345, 12_345 + 262_144.min(flat.len() - 12_345)),
        ] {
            assert_eq!(
                pyr.query(pts.view(), first_abs, a, b),
                naive(&flat, a, b),
                "[{a}, {b})"
            );
        }
    }
}
