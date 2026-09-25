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
//! больше `1/LOD_MAX_RATIO` от **живых** зон глубины), отключается и
//! освобождает память: там зоны разрежены, и обход по зонам дёшев сам по
//! себе. Отключённый уровень продолжает вести растущий участок и считать
//! участки, которые закончил бы (проба, без памяти); когда нагрузка
//! уплотнилась настолько, что уровень заведомо пройдёт проверку на живых
//! зонах, он включается — участки пересобираются по живым зонам
//! ([`Lod::rebuild`], `O(живых зон)`, редко). Запас между порогами
//! (оценка сверху при включении) исключает дребезг.
//!
//! # Снимки
//!
//! Участки уровня — кусочное хранилище под `Arc`: клон дорожки их не
//! копирует, а уровень, не закончивший с публикации ни одного участка
//! (грубые уровни на плотных данных), не копируется и при приёме.
//! Удержание не правит участок на границе среза: он укорачивается при
//! чтении ([`Lod::trim`]) — срез не копирует куски, которые держит снимок.

use std::sync::Arc;

use super::chunked::{ChunkSlice, ChunkedVec};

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
    /// Законченные участки (у отключённого — пусто); первый может
    /// начинаться до `Lod::base` — см. [`Lod::trim`].
    runs: Arc<ChunkedVec<Run>>,
    /// Растущий участок — ведётся и у отключённого уровня (проба).
    cur: Option<Cur>,
    enabled: bool,
    /// Отключённый: с какой зоны (логический номер) идёт проба...
    probe_from: u64,
    /// ...и сколько участков уровень закончил бы с неё.
    probe_runs: u64,
    /// Включить с пересборкой ([`Lod::rebuild`]).
    rebuild: bool,
}

/// Уровни одной глубины.
#[derive(Clone, Debug)]
pub(crate) struct Lod {
    levels: Vec<Level>,
    /// Зон принято (логический номер следующей).
    seen: u64,
    /// Логический номер первой живой зоны (удержание).
    base: u64,
    /// Конец последней принятой зоны.
    last_end: u64,
    /// Начало первой живой зоны после последнего удержания (участок на
    /// границе среза начинается не раньше).
    trim_start: u64,
}

impl Default for Lod {
    fn default() -> Self {
        Self {
            levels: (0..LOD_LEVELS)
                .map(|k| Level {
                    width: LOD_BASE_NS << (2 * k),
                    runs: Arc::default(),
                    cur: None,
                    enabled: true,
                    probe_from: 0,
                    probe_runs: 0,
                    rebuild: false,
                })
                .collect(),
            seen: 0,
            base: 0,
            last_end: 0,
            trim_start: 0,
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
    /// одна проверка уровня 0 (см. модуль). `true` — уровень просится
    /// включиться: вызывающий зовёт [`Lod::rebuild`] с живыми зонами.
    #[inline]
    #[must_use]
    pub(crate) fn on_close(&mut self, start_ns: u64, end_ns: u64) -> bool {
        let index = self.seen;
        let len = end_ns.saturating_sub(start_ns);
        let gap = start_ns.saturating_sub(self.last_end);
        for k in 0..self.levels.len() {
            let level = &self.levels[k];
            let w = level.width;
            let merges = len < 2 * w && gap < w && level.cur.is_some_and(|c| !c.long);
            if merges {
                break;
            }
            // Отключённый уровень только считает участки (проба).
            let done = if level.enabled {
                level.cur.map(|c| self.close_cur(c))
            } else {
                None
            };
            let level = &mut self.levels[k];
            if let Some(run) = done {
                Arc::make_mut(&mut level.runs).push(run);
            } else if !level.enabled && level.cur.is_some() {
                level.probe_runs += 1;
            }
            level.cur = Some(Cur {
                start_ns,
                first: index,
                long: len >= 2 * w,
            });
        }
        self.seen = index + 1;
        self.last_end = self.last_end.max(end_ns);
        self.seen.is_multiple_of(LOD_WARMUP) && self.review()
    }

    /// Пересмотр уровней (раз в [`LOD_WARMUP`] зон): снять те, что почти
    /// не сливают живые зоны (участков больше `живых / LOD_MAX_RATIO`), и
    /// отметить к включению отключённые, у которых оценка сверху числа
    /// участков на живых зонах уже проходит этот порог. `true` — есть
    /// отмеченные.
    fn review(&mut self) -> bool {
        let (seen, base) = (self.seen, self.base);
        let live = seen - base;
        let mut want = false;
        for level in &mut self.levels {
            if level.enabled {
                if live >= LOD_WARMUP && (level.runs.len() as u64 + 1) * LOD_MAX_RATIO > live {
                    level.enabled = false;
                    level.runs = Arc::default();
                    level.probe_from = seen;
                    level.probe_runs = 0;
                }
                continue;
            }
            // Оценка сверху: участки пробы плюс по участку на каждую живую
            // зону до пробы (и два на границы).
            let window = seen - level.probe_from.max(base);
            let estimate = level.probe_runs + (live - window) + 2;
            if window >= LOD_WARMUP && estimate * LOD_MAX_RATIO <= live {
                level.rebuild = true;
                want = true;
            } else if level.probe_from < base {
                // Начало пробы ушло с удержанием: её счёт завышает
                // участки на живых зонах — начать заново.
                level.probe_from = seen;
                level.probe_runs = 0;
            }
        }
        want
    }

    /// Включить отмеченные уровни, пересобрав их участки по живым
    /// закрытым зонам `zones` (`(начало, конец)` с логического номера
    /// `base`, по порядку). `O(живых зон)` на уровень; отмечаются уровни
    /// редко (см. [`Lod::review`]).
    pub(crate) fn rebuild<I>(&mut self, zones: I)
    where
        I: Iterator<Item = (u64, u64)> + Clone,
    {
        let base = self.base;
        for level in &mut self.levels {
            if !std::mem::take(&mut level.rebuild) {
                continue;
            }
            // Растущий участок уже ведётся (проба): пересобираются только
            // законченные — зоны до его начала. Поток и пересборка с
            // этого места совпадают: растущий участок начался там, где
            // зона не прилипла бы и при пересборке.
            let upto = level.cur.map_or(self.seen, |c| c.first.max(base));
            let w = level.width;
            let mut runs = ChunkedVec::default();
            let mut cur: Option<Cur> = None;
            let mut last_end = 0u64;
            let mut index = base;
            for (start_ns, end_ns) in zones.clone() {
                if index >= upto {
                    break;
                }
                let len = end_ns.saturating_sub(start_ns);
                let gap = start_ns.saturating_sub(last_end);
                let merges = len < 2 * w && gap < w && cur.is_some_and(|c| !c.long);
                if !merges {
                    if let Some(c) = cur {
                        runs.push(Run {
                            start_ns: c.start_ns,
                            end_ns: last_end,
                            first: c.first,
                            count: index - c.first,
                            long: c.long,
                        });
                    }
                    cur = Some(Cur {
                        start_ns,
                        first: index,
                        long: len >= 2 * w,
                    });
                }
                last_end = last_end.max(end_ns);
                index += 1;
            }
            match (cur, level.cur) {
                (Some(c), Some(_)) => runs.push(Run {
                    start_ns: c.start_ns,
                    end_ns: last_end,
                    first: c.first,
                    count: index - c.first,
                    long: c.long,
                }),
                // Растущего не было (пробе нечего было вести) — им
                // становится последний пересобранный.
                (Some(c), None) => level.cur = Some(c),
                (None, _) => {}
            }
            level.runs = Arc::new(runs);
            level.enabled = true;
            level.probe_runs = 0;
        }
    }

    /// Удалены зоны до логического номера `base`; `first_start` — начало
    /// новой первой зоны (участок на границе укорачивается до неё — при
    /// чтении, [`Lod::trim`]).
    pub(crate) fn on_drain(&mut self, base: u64, first_start: Option<u64>) {
        self.base = base;
        if let Some(s) = first_start {
            self.trim_start = self.trim_start.max(s);
        }
        let seen = self.seen;
        for level in &mut self.levels {
            // Участки идут подряд по номерам зон: целиком ушедшие — префикс.
            let gone = level
                .runs
                .view()
                .partition_point(|r| r.first + r.count <= base);
            if gone > 0 {
                Arc::make_mut(&mut level.runs).drain_front(gone);
            }
            if !level.runs.is_empty() {
                continue;
            }
            if let Some(cur) = &mut level.cur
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

    /// Участок, укороченный до живых зон: первый участок уровня после
    /// удержания может начинаться с удалённой зоны.
    #[inline]
    pub(crate) fn trim(&self, run: Run) -> Run {
        if run.first >= self.base {
            return run;
        }
        Run {
            start_ns: run.start_ns.max(self.trim_start),
            count: run.count.saturating_sub(self.base - run.first),
            first: self.base,
            ..run
        }
    }

    /// Участки самого грубого уровня с `2·W_k ≤ max_merged_ns` (слитые
    /// зоны на нём короче `max_merged_ns`): законченные (первый — через
    /// [`Lod::trim`]) и растущий. `None` — такого уровня нет (мелкий
    /// масштаб) или он отключён.
    pub(crate) fn level_for(
        &self,
        max_merged_ns: u64,
    ) -> Option<(ChunkSlice<'_, Run>, Option<Run>)> {
        let k = self
            .levels
            .iter()
            .rposition(|l| 2 * l.width <= max_merged_ns)?;
        // Отключённый уровень не заменяется более мелким: раз грубый
        // почти не сливает, мелкий тем более — обход по зонам дешевле.
        let level = &self.levels[k];
        level
            .enabled
            .then(|| (level.runs.view(), level.cur.map(|c| self.close_cur(c))))
    }

    /// Память участков, байт.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.levels.capacity() * std::mem::size_of::<Level>()
            + self
                .levels
                .iter()
                .map(|l| l.runs.heap_bytes())
                .sum::<usize>()
    }

    /// Те же участки всех уровней, что у `other` (без копий) — для тестов.
    #[cfg(test)]
    pub(crate) fn shares_with(&self, other: &Self) -> bool {
        self.levels
            .iter()
            .zip(&other.levels)
            .all(|(a, b)| Arc::ptr_eq(&a.runs, &b.runs))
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
            .view()
            .iter()
            .map(|&r| self.trim(r))
            .chain(level.cur.map(|c| self.close_cur(c)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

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
                assert!(level.runs.is_empty(), "отключённый уровень {k} пуст");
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
            assert!(!lod.on_close(t, t + len), "характер нагрузки не менялся");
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

    /// Принять зону (она уже в конце `zones`, с логического номера
    /// `base`), с пересборкой по требованию — как `DepthSums::on_close`.
    fn close(lod: &mut Lod, zones: &VecDeque<(u64, u64)>) {
        let &(s, e) = zones.back().unwrap();
        if lod.on_close(s, e) {
            lod.rebuild(zones.iter().copied());
        }
    }

    #[test]
    fn level_turns_back_on_when_load_gets_dense() {
        let mut lod = Lod::default();
        let mut zones = VecDeque::new();
        let mut t = 0u64;
        // Разрежено: зона 100 мкс раз в 1 мс — мелкие уровни сняты.
        for _ in 0..8_192 {
            zones.push_back((t, t + 100_000));
            close(&mut lod, &zones);
            t += 1_000_000;
        }
        assert_eq!(lod.runs_per_level()[0], None);
        // Плотно: зоны по 100 нс почти вплотную — уровень 0 сливает всё.
        let mut back_on = None;
        for i in 0..200_000u64 {
            zones.push_back((t, t + 100));
            close(&mut lod, &zones);
            t += 150;
            if back_on.is_none() && lod.runs_per_level()[0].is_some() {
                back_on = Some(i);
            }
        }
        let back_on = back_on.expect("уровень 0 снова включён");
        assert!(
            back_on < 150_000,
            "включён, когда плотное преобладает: {back_on}"
        );
        check(&lod, zones.make_contiguous(), 0);
        let fine = lod.runs_per_level()[0].unwrap();
        assert!(fine * 16 <= zones.len(), "уровень сливает: {fine}");
    }

    #[test]
    fn retention_turns_off_levels_that_stopped_merging() {
        let mut lod = Lod::default();
        let mut zones = VecDeque::new();
        let mut base = 0u64;
        let mut t = 0u64;
        let keep = 8_192;
        let retain = |lod: &mut Lod, zones: &mut VecDeque<(u64, u64)>, base: &mut u64| {
            if zones.len() > keep + 1_000 {
                let k = zones.len() - keep;
                zones.drain(..k);
                *base += k as u64;
                lod.on_drain(*base, zones.front().map(|z| z.0));
            }
        };
        // Плотно — уровень 0 ведётся.
        for _ in 0..200_000 {
            zones.push_back((t, t + 100));
            close(&mut lod, &zones);
            retain(&mut lod, &mut zones, &mut base);
            t += 150;
        }
        assert!(lod.runs_per_level()[0].is_some());
        // Разрежено, удержание ~8 Ki зон: живые зоны уровень 0 не
        // сливает — снять (по числу зон за всю сессию он жил бы вечно).
        for _ in 0..30_000 {
            zones.push_back((t, t + 100_000));
            close(&mut lod, &zones);
            retain(&mut lod, &mut zones, &mut base);
            t += 1_000_000;
        }
        assert_eq!(lod.runs_per_level()[0], None, "уровень снят по живым зонам");
        check(&lod, zones.make_contiguous(), base);
        // И снова плотно — включается, пересобран по живым зонам.
        for _ in 0..60_000 {
            zones.push_back((t, t + 100));
            close(&mut lod, &zones);
            retain(&mut lod, &mut zones, &mut base);
            t += 150;
        }
        assert!(lod.runs_per_level()[0].is_some(), "включён снова");
        check(&lod, zones.make_contiguous(), base);
    }

    #[test]
    fn sparse_depth_turns_fine_levels_off() {
        let mut lod = Lod::default();
        // Зона 100 мкс раз в 1 мс: мелкие уровни не сливают ничего.
        for i in 0..10_000u64 {
            let s = i * 1_000_000;
            assert!(!lod.on_close(s, s + 100_000));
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
