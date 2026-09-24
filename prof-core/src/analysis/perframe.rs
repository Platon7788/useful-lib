//! Таблица «колсайт × кадр»: сколько раз и сколько времени колсайт занял
//! в каждом кадре набора. Основа статистики «на кадр» (SPEC §5.2),
//! виновников фризов (§5.3), бюджетов `per_frame_ms` и шумовой оценки
//! сравнения (§5.8).
//!
//! Таблица разреженная: у колсайта хранятся только кадры, где он был.
//! Строится одним проходом по зонам: зоны одной глубины одного потока
//! отсортированы и по началу, и по концу, поэтому указатель кадра только
//! растёт.

use crate::capture::{Capture, FrameSet, TimeRange, clip};
use crate::location::LocationId;

/// Вклад колсайта в один кадр.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameCell {
    /// Номер кадра в наборе (индекс [`FrameSet::frame`]).
    pub frame: u32,
    /// Вхождений, начавшихся в кадре (вхождение до первого кадра или в
    /// паузе разрывного набора считается в первом кадре, который задело).
    pub count: u32,
    /// Собственное время внутри кадра.
    pub self_ns: u64,
    /// Инклюзивное время внутри кадра (рекурсия — один раз).
    pub total_ns: u64,
}

/// Разреженная таблица «колсайт × кадр» одного набора кадров.
///
/// Зона, пересекающая границу кадра, делится по кадрам: инклюзивное время
/// — точно по пересечению, собственное — пропорционально доле пересечения
/// (дети зоны внутри кадра не раскладываются). Открытые зоны не входят.
#[derive(Clone, Debug, Default)]
pub struct FrameTable {
    set: LocationId,
    ranges: Vec<TimeRange>,
    first_number: u64,
    /// По `LocationId::index`: ячейки по возрастанию кадра.
    cells: Vec<Vec<FrameCell>>,
}

impl FrameTable {
    /// Таблица по всем потокам.
    #[must_use]
    pub fn build(capture: &Capture, set: &FrameSet) -> Self {
        Self::build_filtered(capture, set, None)
    }

    /// Таблица по одному потоку (`Some`) или по всем (`None`).
    #[must_use]
    pub fn build_filtered(capture: &Capture, set: &FrameSet, thread: Option<u32>) -> Self {
        let ranges: Vec<TimeRange> = (0..set.len()).filter_map(|i| set.frame(i)).collect();
        let mut table = Self {
            set: set.location(),
            first_number: set.frame_number(0),
            cells: Vec::new(),
            ranges,
        };
        if table.ranges.is_empty() {
            return table;
        }
        let mut unsorted: Vec<bool> = Vec::new();
        let span = TimeRange::new(
            table.ranges[0].start_ns,
            table.ranges[table.ranges.len() - 1].end_ns,
        );
        for lane in capture.lanes() {
            if thread.is_some_and(|t| t != lane.thread_id()) {
                continue;
            }
            for depth in 0..lane.depth_count() {
                let zones = lane.zones_in(depth, span);
                let mut fi = 0usize;
                for zone in zones {
                    if zone.is_open() {
                        continue;
                    }
                    let Some(index) = zone.location.index() else {
                        continue;
                    };
                    let (start, end) = (zone.start_ns, zone.end_ns);
                    let duration = end - start;
                    let self_ns = duration.saturating_sub(zone.child_ns);
                    while fi < table.ranges.len() && table.ranges[fi].end_ns <= start {
                        fi += 1;
                    }
                    if index >= table.cells.len() {
                        table.cells.resize_with(index + 1, Vec::new);
                        unsorted.resize(index + 1, false);
                    }
                    let mut counted = false;
                    let mut j = fi;
                    while j < table.ranges.len() && table.ranges[j].start_ns <= end {
                        let r = table.ranges[j];
                        j += 1;
                        let Some(part) = clip(start, end, r) else {
                            continue;
                        };
                        let own = if part == duration {
                            self_ns
                        } else {
                            // Доля пересечения; `part < duration`, без переполнения.
                            ((u128::from(self_ns) * u128::from(part)) / u128::from(duration.max(1)))
                                as u64
                        };
                        let total = if zone.is_recursive() { 0 } else { part };
                        let frame = u32::try_from(j - 1).unwrap_or(u32::MAX);
                        let count = u32::from(!counted);
                        counted = true;
                        let list = &mut table.cells[index];
                        match list.last_mut() {
                            Some(last) if last.frame == frame => {
                                last.count = last.count.saturating_add(count);
                                last.self_ns = last.self_ns.saturating_add(own);
                                last.total_ns = last.total_ns.saturating_add(total);
                            }
                            last => {
                                if last.is_some_and(|l| l.frame > frame) {
                                    unsorted[index] = true;
                                }
                                list.push(FrameCell {
                                    frame,
                                    count,
                                    self_ns: own,
                                    total_ns: total,
                                });
                            }
                        }
                        if start == end {
                            break;
                        }
                    }
                }
            }
        }
        for (list, dirty) in table.cells.iter_mut().zip(unsorted) {
            if dirty {
                list.sort_by_key(|c| c.frame);
                list.dedup_by(|b, a| {
                    if a.frame == b.frame {
                        a.count = a.count.saturating_add(b.count);
                        a.self_ns = a.self_ns.saturating_add(b.self_ns);
                        a.total_ns = a.total_ns.saturating_add(b.total_ns);
                        true
                    } else {
                        false
                    }
                });
            }
        }
        table
    }

    /// Колсайт набора кадров.
    #[inline]
    #[must_use]
    pub fn set(&self) -> LocationId {
        self.set
    }

    /// Кадров в таблице.
    #[inline]
    #[must_use]
    pub fn frames(&self) -> usize {
        self.ranges.len()
    }

    /// Окно кадра `i`.
    #[inline]
    #[must_use]
    pub fn frame_range(&self, i: usize) -> Option<TimeRange> {
        self.ranges.get(i).copied()
    }

    /// Номер кадра `i` с начала записи ([`FrameSet::frame_number`]).
    #[inline]
    #[must_use]
    pub fn frame_number(&self, i: usize) -> u64 {
        self.first_number + i as u64
    }

    /// Колсайты, у которых есть хоть одна ячейка.
    pub fn callsites(&self) -> impl Iterator<Item = LocationId> + '_ {
        self.cells
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.is_empty())
            .map(|(i, _)| LocationId::from_raw(u32::try_from(i + 1).unwrap_or(u32::MAX)))
    }

    /// Ячейки колсайта по возрастанию кадра.
    #[must_use]
    pub fn cells(&self, location: LocationId) -> &[FrameCell] {
        location
            .index()
            .and_then(|i| self.cells.get(i))
            .map_or(&[], Vec::as_slice)
    }

    /// Ячейка колсайта в кадре (`None` — колсайта в кадре не было).
    #[must_use]
    pub fn cell(&self, location: LocationId, frame: usize) -> Option<FrameCell> {
        let cells = self.cells(location);
        let frame = u32::try_from(frame).ok()?;
        cells
            .binary_search_by_key(&frame, |c| c.frame)
            .ok()
            .map(|i| cells[i])
    }

    /// Все колсайты кадра `frame`: `(колсайт, ячейка)`.
    #[must_use]
    pub fn frame_cells(&self, frame: usize) -> Vec<(LocationId, FrameCell)> {
        self.callsites()
            .filter_map(|loc| self.cell(loc, frame).map(|c| (loc, c)))
            .collect()
    }

    /// Плотный ряд по всем кадрам (нули там, где колсайта не было).
    #[must_use]
    pub fn series(&self, location: LocationId, pick: fn(&FrameCell) -> u64) -> Vec<u64> {
        let mut out = vec![0u64; self.ranges.len()];
        for c in self.cells(location) {
            if let Some(v) = out.get_mut(c.frame as usize) {
                *v = pick(c);
            }
        }
        out
    }
}

/// Статистика колсайта «на кадр» (SPEC §5.2: вызовов на кадр mean/max).
#[derive(Clone, Debug, PartialEq)]
pub struct PerFrameStats {
    /// Колсайт.
    pub location: LocationId,
    /// Кадров, где колсайт был.
    pub frames_present: usize,
    /// Вызовов на кадр, в среднем по **всем** кадрам набора.
    pub calls_mean: f64,
    /// Наибольшее число вызовов в одном кадре.
    pub calls_max: u32,
    /// Инклюзивное время на кадр, среднее по всем кадрам, нс.
    pub total_mean_ns: f64,
    /// Наибольшее инклюзивное время в кадре, нс.
    pub total_max_ns: u64,
    /// Кадр с наибольшим инклюзивным временем.
    pub total_max_frame: usize,
    /// Собственное время на кадр, среднее по всем кадрам, нс.
    pub self_mean_ns: f64,
    /// Наибольшее собственное время в кадре, нс.
    pub self_max_ns: u64,
}

/// Статистика «на кадр» всех колсайтов таблицы, по убыванию среднего
/// инклюзивного времени на кадр.
#[must_use]
pub fn per_frame_stats(table: &FrameTable) -> Vec<PerFrameStats> {
    let frames = table.frames().max(1) as f64;
    let mut out: Vec<PerFrameStats> = table
        .callsites()
        .map(|location| {
            let cells = table.cells(location);
            let mut s = PerFrameStats {
                location,
                frames_present: cells.len(),
                calls_mean: 0.0,
                calls_max: 0,
                total_mean_ns: 0.0,
                total_max_ns: 0,
                total_max_frame: 0,
                self_mean_ns: 0.0,
                self_max_ns: 0,
            };
            let (mut calls, mut total, mut own) = (0u64, 0u128, 0u128);
            for c in cells {
                calls += u64::from(c.count);
                total += u128::from(c.total_ns);
                own += u128::from(c.self_ns);
                s.calls_max = s.calls_max.max(c.count);
                if c.total_ns > s.total_max_ns {
                    s.total_max_ns = c.total_ns;
                    s.total_max_frame = c.frame as usize;
                }
                s.self_max_ns = s.self_max_ns.max(c.self_ns);
            }
            s.calls_mean = calls as f64 / frames;
            s.total_mean_ns = total as f64 / frames;
            s.self_mean_ns = own as f64 / frames;
            s
        })
        .collect();
    out.sort_by(|a, b| {
        b.total_mean_ns
            .total_cmp(&a.total_mean_ns)
            .then(a.location.cmp(&b.location))
    });
    out
}
