//! LOD-пирамида глубины (SPEC §5.1): для каждого уровня `k` — «слитые
//! участки» зон при ширине `W_k = LOD_BASE_NS · 4^k`.
//!
//! Участок растёт, пока следующая зона короткая (`< 2·W_k`) и начинается
//! меньше чем через `W_k` после конца участка. Длинная зона (`≥ 2·W_k`)
//! — отдельный участок из одной зоны, к ней ничего не прилипает. Таймлайн
//! при масштабе `ns_per_px` берёт самый грубый уровень с
//! `2·W_k ≤ lod_px · ns_per_px`: слитые зоны на нём заведомо уже `lod_px`
//! пикселей, а длинные рисуются как есть. Обход окна — последовательное
//! чтение короткого массива участков вместо прыжков по зонам (история в
//! сотни мегабайт — промах кэша на каждый прыжок).
//!
//! # Цена приёма
//!
//! Зоны глубины не пересекаются и идут по порядку, поэтому растущий
//! участок любого уровня — это все зоны от его первой до последней
//! принятой: его конец — конец последней зоны, число зон — `seen −
//! first`. Хранить и обновлять их не нужно. Прилипание на уровне `k`
//! зависит только от длины зоны, от того, длинен ли растущий участок, и
//! от промежутка после предыдущей зоны — и монотонно по `k` (прилипла на
//! `k` — прилипнет и на всех грубее). Поэтому `on_close` идёт от мелкого
//! уровня до первого, где зона прилипла, и начинает участки только ниже
//! него: на плотных данных — одна проверка и ни одной записи.
//!
//! Удержание срезает начало. Уровень, который почти не сливает (участков
//! больше `1/LOD_MAX_RATIO` от зон), отключается и освобождает память:
//! там зоны разрежены, и обход по зонам дёшев сам по себе.

use std::collections::VecDeque;

/// Ширина уровня 0, нс.
pub(crate) const LOD_BASE_NS: u64 = 1_000;
/// Уровней: `1 мкс · 4^k`, `k = 0..LOD_LEVELS` (до ≈ 17 мин).
pub(crate) const LOD_LEVELS: usize = 11;
/// Уровень отключается, если участков больше `зон / LOD_MAX_RATIO`.
const LOD_MAX_RATIO: u64 = 16;
/// Проверка отключения — раз в столько зон (и не раньше).
const LOD_WARMUP: u64 = 4_096;

/// Слитый участок уровня.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    pub start_ns: u64,
    pub end_ns: u64,
    /// Логический номер первой зоны.
    pub first: u64,
    pub count: u64,
    /// Одна длинная зона (`≥ 2·W`): к ней не прилипают соседи.
    pub long: bool,
}

/// Растущий участок: конец и число зон — из общего состояния [`Lod`].
#[derive(Copy, Clone, Debug)]
struct Cur {
    start_ns: u64,
    first: u64,
    long: bool,
}

#[derive(Clone, Debug)]
struct Level {
    width: u64,
    /// Законченные участки.
    runs: VecDeque<Run>,
    cur: Option<Cur>,
    enabled: bool,
}

/// Уровни одной глубины.
#[derive(Clone, Debug)]
pub(crate) struct Lod {
    levels: Vec<Level>,
    /// Зон принято (логический номер следующей).
    seen: u64,
    /// Конец последней принятой зоны.
    last_end: u64,
}

impl Default for Lod {
    fn default() -> Self {
        Self {
            levels: (0..LOD_LEVELS)
                .map(|k| Level {
                    width: LOD_BASE_NS << (2 * k),
                    runs: VecDeque::new(),
                    cur: None,
                    enabled: true,
                })
                .collect(),
            seen: 0,
            last_end: 0,
        }
    }
}

impl Lod {
    /// Растущий участок уровня как законченный.
    #[inline]
    fn close_cur(&self, cur: Cur) -> Run {
        Run {
            start_ns: cur.start_ns,
            end_ns: self.last_end,
            first: cur.first,
            count: self.seen - cur.first,
            long: cur.long,
        }
    }

    /// Закрылась следующая по порядку зона глубины. На плотных данных —
    /// одна проверка уровня 0 (см. модуль).
    #[inline]
    pub(crate) fn on_close(&mut self, start_ns: u64, end_ns: u64) {
        let index = self.seen;
        let len = end_ns.saturating_sub(start_ns);
        let gap = start_ns.saturating_sub(self.last_end);
        for k in 0..self.levels.len() {
            let level = &self.levels[k];
            if !level.enabled {
                continue;
            }
            let w = level.width;
            let merges = len < 2 * w && gap < w && level.cur.is_some_and(|c| !c.long);
            if merges {
                break;
            }
            let done = level.cur.map(|c| self.close_cur(c));
            let level = &mut self.levels[k];
            if let Some(run) = done {
                level.runs.push_back(run);
            }
            level.cur = Some(Cur {
                start_ns,
                first: index,
                long: len >= 2 * w,
            });
        }
        self.seen = index + 1;
        self.last_end = self.last_end.max(end_ns);
        if self.seen.is_multiple_of(LOD_WARMUP) {
            self.prune();
        }
    }

    /// Снять уровни, которые почти не сливают (участков больше
    /// `зон / LOD_MAX_RATIO`).
    fn prune(&mut self) {
        let seen = self.seen;
        for level in &mut self.levels {
            if level.enabled && (level.runs.len() as u64 + 1) * LOD_MAX_RATIO > seen {
                level.enabled = false;
                level.runs = VecDeque::new();
                level.cur = None;
            }
        }
    }

    /// Удалены зоны до логического номера `base`; `first_start` — начало
    /// новой первой зоны (участок на границе укорачивается до неё).
    pub(crate) fn on_drain(&mut self, base: u64, first_start: Option<u64>) {
        let seen = self.seen;
        for level in &mut self.levels {
            while level
                .runs
                .front()
                .is_some_and(|r| r.first + r.count <= base)
            {
                level.runs.pop_front();
            }
            if let Some(run) = level.runs.front_mut() {
                if run.first < base {
                    run.count -= base - run.first;
                    run.first = base;
                    if let Some(s) = first_start {
                        run.start_ns = run.start_ns.max(s);
                    }
                }
            } else if let Some(cur) = &mut level.cur
                && cur.first < base
            {
                if seen <= base {
                    level.cur = None;
                } else {
                    cur.first = base;
                    if let Some(s) = first_start {
                        cur.start_ns = cur.start_ns.max(s);
                    }
                }
            }
        }
    }

    /// Участки самого грубого уровня с `2·W_k ≤ max_merged_ns` (слитые
    /// зоны на нём короче `max_merged_ns`): законченные и растущий. `None`
    /// — такого уровня нет (мелкий масштаб) или он отключён.
    pub(crate) fn level_for(&self, max_merged_ns: u64) -> Option<(&VecDeque<Run>, Option<Run>)> {
        let k = self
            .levels
            .iter()
            .rposition(|l| 2 * l.width <= max_merged_ns)?;
        // Отключённый уровень не заменяется более мелким: раз грубый
        // почти не сливает, мелкий тем более — обход по зонам дешевле.
        let level = &self.levels[k];
        level
            .enabled
            .then(|| (&level.runs, level.cur.map(|c| self.close_cur(c))))
    }

    /// Память участков, байт.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.levels.capacity() * std::mem::size_of::<Level>()
            + self
                .levels
                .iter()
                .map(|l| l.runs.capacity() * std::mem::size_of::<Run>())
                .sum::<usize>()
    }

    /// Участков по уровням (для тестов).
    #[cfg(test)]
    pub(crate) fn runs_per_level(&self) -> Vec<Option<usize>> {
        self.levels
            .iter()
            .map(|l| {
                l.enabled
                    .then_some(l.runs.len() + usize::from(l.cur.is_some()))
            })
            .collect()
    }

    /// Все участки уровня `k` по порядку (для тестов).
    #[cfg(test)]
    fn all_runs(&self, k: usize) -> Vec<Run> {
        let level = &self.levels[k];
        level
            .runs
            .iter()
            .copied()
            .chain(level.cur.map(|c| self.close_cur(c)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng(mut s: u64) -> impl FnMut() -> u64 {
        move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        }
    }

    /// Проверить инварианты всех включённых уровней против списка зон
    /// `(start, end)` с логического номера `base`.
    fn check(lod: &Lod, zones: &[(u64, u64)], base: u64) {
        for (k, level) in lod.levels.iter().enumerate() {
            if !level.enabled {
                assert!(
                    level.runs.is_empty() && level.cur.is_none(),
                    "отключённый уровень {k} пуст"
                );
                continue;
            }
            let w = level.width;
            let mut next = base;
            let mut prev_end = 0;
            for r in &lod.all_runs(k) {
                assert_eq!(r.first, next, "уровень {k}: участки идут подряд");
                assert!(r.count > 0);
                next = r.first + r.count;
                let span = &zones[(r.first - base) as usize..(next - base) as usize];
                assert_eq!(r.start_ns, span[0].0, "уровень {k}: начало — первая зона");
                assert_eq!(r.end_ns, span.iter().map(|z| z.1).max().unwrap());
                assert!(
                    r.start_ns >= prev_end,
                    "уровень {k}: участки не пересекаются"
                );
                prev_end = r.end_ns;
                if r.long {
                    assert_eq!(r.count, 1, "длинная зона — одна");
                    assert!(span[0].1 - span[0].0 >= 2 * w);
                } else {
                    for z in span {
                        assert!(z.1 - z.0 < 2 * w, "уровень {k}: слитая зона короче 2W");
                    }
                    for pair in span.windows(2) {
                        let run_end = pair[0].1;
                        assert!(
                            pair[1].0.saturating_sub(run_end) < w,
                            "уровень {k}: промежуток < W"
                        );
                    }
                }
            }
            assert_eq!(
                next,
                base + zones.len() as u64,
                "уровень {k}: покрыты все зоны"
            );
        }
    }

    #[test]
    fn runs_cover_every_zone_once_and_respect_widths() {
        let mut next = rng(0xC0FF_EE00_1234_5678);
        let mut lod = Lod::default();
        let mut zones = Vec::new();
        let mut t = 0u64;
        for i in 0..20_000u64 {
            // Плотные пачки коротких зон, редкие длинные, паузы разной длины.
            let len = match next() % 100 {
                0 => 5_000_000 + next() % 50_000_000,
                1..=5 => 50_000 + next() % 500_000,
                _ => next() % 3_000,
            };
            let gap = if i % 500 == 0 {
                2_000_000
            } else {
                next() % 2_000
            };
            zones.push((t, t + len));
            lod.on_close(t, t + len);
            t += len + gap;
        }
        check(&lod, &zones, 0);
        assert!(
            lod.runs_per_level().iter().flatten().count() >= 3,
            "грубые уровни сливают и ведутся: {:?}",
            lod.runs_per_level()
        );
        // Удержание: посреди участков и целыми участками.
        for k in [7usize, 1_000, 5_555] {
            let base = lod.seen - zones.len() as u64 + k as u64;
            zones.drain(..k);
            lod.on_drain(base, zones.first().map(|z| z.0));
            check(&lod, &zones, base);
        }
    }

    #[test]
    fn sparse_depth_turns_fine_levels_off() {
        let mut lod = Lod::default();
        // Зона 100 мкс раз в 1 мс: мелкие уровни не сливают ничего.
        for i in 0..10_000u64 {
            let s = i * 1_000_000;
            lod.on_close(s, s + 100_000);
        }
        let levels = lod.runs_per_level();
        assert_eq!(levels[0], None, "1 мкс: участок на зону — уровень снят");
        assert_eq!(levels[3], None, "64 мкс: зоны длинные (≥ 2W) — снят");
        let coarse = levels[6].expect("4 мс: пачки по несколько зон");
        assert!(coarse * 16 <= 10_000, "{levels:?}");
        assert!(
            lod.level_for(1_000).is_none(),
            "мельче уровня 0 — пирамиды нет"
        );
    }
}
