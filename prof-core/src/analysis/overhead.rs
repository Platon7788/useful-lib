//! Накладные расходы инструментации и потери данных (SPEC §5.4, §6).
//!
//! Цена пары begin/end — калибровка профайлера при старте
//! (`StreamInfo::zone_pair_ns`, поле 24 заголовка): медиана пустых пар в
//! изолированном кольце. Оценка на колсайт — `count × zone_pair_ns`;
//! доля считается от инклюзивного времени **родителя** (для корня — от
//! своего), потому что именно родитель «платит» за вызовы детей.
//! Колсайт помечается, если инструментация съедает заметную долю
//! родителя или если его среднее вхождение сравнимо с ценой пары
//! («инструментация дороже работы»).

use crate::capture::{CallTree, Capture, TimeRange};
use crate::location::LocationId;

use super::breakdown::busy_in;

/// Настройки оценки накладных расходов.
#[derive(Clone, Debug, PartialEq)]
pub struct OverheadOptions {
    /// Цена пары begin/end, нс; `None` — из заголовка захвата.
    pub zone_pair_ns: Option<f64>,
    /// Порог доли от родителя (0…1), по умолчанию 5 %.
    pub parent_share: f64,
    /// «Дешёвая» зона: среднее вхождение меньше `cheap_factor × pair`.
    pub cheap_factor: f64,
    /// Дешёвая зона помечается, только если вызовов не меньше.
    pub cheap_min_count: u64,
}

impl Default for OverheadOptions {
    /// Из заголовка, 5 %, `5 × pair`, от 1000 вызовов.
    fn default() -> Self {
        Self {
            zone_pair_ns: None,
            parent_share: 0.05,
            cheap_factor: 5.0,
            cheap_min_count: 1000,
        }
    }
}

/// Откуда взята цена пары.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PairSource {
    /// Калибровка профайлера (заголовок захвата).
    Calibrated,
    /// Задана вызывающим ([`OverheadOptions::zone_pair_ns`]).
    Override,
    /// Не измерялась: оценки нулевые.
    Unknown,
}

/// Почему колсайт помечен.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OverheadFlag {
    /// Не помечен.
    None,
    /// Инструментация > порога доли родителя.
    ParentShare,
    /// Среднее вхождение сравнимо с ценой пары (кандидат на `Sampled`/Off).
    CheapZone,
    /// Оба признака.
    Both,
}

impl OverheadFlag {
    /// Помечен ли колсайт.
    #[must_use]
    pub const fn is_flagged(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Оценка накладных расходов одного колсайта.
#[derive(Clone, Debug, PartialEq)]
pub struct CallsiteOverhead {
    /// Колсайт.
    pub location: LocationId,
    /// Вхождений.
    pub count: u64,
    /// Среднее вхождение, нс.
    pub mean_ns: f64,
    /// Оценка цены инструментации, нс (`count × pair`).
    pub estimated_ns: f64,
    /// Доля от инклюзивного времени родителей (корни — от своего).
    pub share_of_parent: f64,
    /// Доля от занятого времени всех потоков.
    pub share_of_busy: f64,
    /// Признак.
    pub flag: OverheadFlag,
}

/// Накладные расходы захвата.
#[derive(Clone, Debug, PartialEq)]
pub struct OverheadReport {
    /// Цена пары, нс.
    pub zone_pair_ns: f64,
    /// Откуда цена.
    pub source: PairSource,
    /// Зон в захвате.
    pub zones: u64,
    /// Оценка всей инструментации, нс.
    pub estimated_ns: f64,
    /// Занятое время всех потоков (под верхнеуровневыми зонами), нс.
    pub busy_ns: u64,
    /// Длительность захвата × потоков (стеночное время потоков), нс.
    pub wall_ns: u64,
    /// `estimated / busy` — доля инструментации в измеренной работе.
    pub share_of_busy: f64,
    /// `estimated / wall` — оценка доли стеночного времени потоков.
    pub share_of_wall: f64,
    /// Колсайты по убыванию оценки.
    pub callsites: Vec<CallsiteOverhead>,
}

impl OverheadReport {
    /// Помеченные колсайты.
    pub fn flagged(&self) -> impl Iterator<Item = &CallsiteOverhead> {
        self.callsites.iter().filter(|c| c.flag.is_flagged())
    }
}

/// Оценить накладные расходы по всей истории захвата.
#[must_use]
pub fn overhead(capture: &Capture, options: &OverheadOptions) -> OverheadReport {
    let header = capture.info().map_or(0.0, |i| i.zone_pair_ns);
    let (pair, source) = match options.zone_pair_ns {
        Some(p) if p.is_finite() && p >= 0.0 => (p, PairSource::Override),
        _ if header.is_finite() && header > 0.0 => (header, PairSource::Calibrated),
        _ => (0.0, PairSource::Unknown),
    };
    let mut tree = CallTree::new();
    capture.history_tree_into(&mut tree);
    // По колсайту: (вызовов, время родителей).
    let n = capture.locations().len();
    let mut calls = vec![0u64; n];
    let mut parent_total = vec![0u128; n];
    for node in tree.nodes() {
        let Some(i) = node.location.index().filter(|&i| i < n) else {
            continue;
        };
        calls[i] += node.count;
        let denom = tree.node(node.parent).map_or(node.total_ns, |p| p.total_ns);
        parent_total[i] += u128::from(denom);
    }
    let whole = capture.time_range();
    let busy: u64 = capture.lanes().map(|l| busy_in(capture, l, whole)).sum();
    let wall = capture
        .end_ns()
        .saturating_sub(capture.start_ns())
        .saturating_mul(capture.lanes().len() as u64);
    let ratio = |a: f64, b: f64| if b > 0.0 { a / b } else { 0.0 };
    let mut callsites = Vec::new();
    let mut estimated_total = 0.0;
    for (i, &count) in calls.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let location = LocationId::from_raw(u32::try_from(i + 1).unwrap_or(u32::MAX));
        let stats = capture.history_stats_for(location);
        let mean = stats.as_ref().map_or(0.0, |s| {
            if s.count == 0 {
                0.0
            } else {
                s.total_ns as f64 / s.count as f64
            }
        });
        let est = count as f64 * pair;
        estimated_total += est;
        let share_of_parent = ratio(est, parent_total[i] as f64);
        let by_share = pair > 0.0 && share_of_parent > options.parent_share;
        let cheap =
            pair > 0.0 && count >= options.cheap_min_count && mean < options.cheap_factor * pair;
        let flag = match (by_share, cheap) {
            (true, true) => OverheadFlag::Both,
            (true, false) => OverheadFlag::ParentShare,
            (false, true) => OverheadFlag::CheapZone,
            (false, false) => OverheadFlag::None,
        };
        callsites.push(CallsiteOverhead {
            location,
            count,
            mean_ns: mean,
            estimated_ns: est,
            share_of_parent,
            share_of_busy: ratio(est, busy as f64),
            flag,
        });
    }
    callsites.sort_by(|a, b| {
        b.estimated_ns
            .total_cmp(&a.estimated_ns)
            .then(a.location.cmp(&b.location))
    });
    OverheadReport {
        zone_pair_ns: pair,
        source,
        zones: calls.iter().sum(),
        estimated_ns: estimated_total,
        busy_ns: busy,
        wall_ns: wall,
        share_of_busy: ratio(estimated_total, busy as f64),
        share_of_wall: ratio(estimated_total, wall as f64),
        callsites,
    }
}

/// Потери одного потока.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadLoss {
    /// Поток (`stream_id`).
    pub thread_id: u32,
    /// Имя потока.
    pub name: String,
    /// Потеряно событий (кольцо было полно).
    pub dropped_events: u64,
    /// Записей `Gap` этого потока.
    pub gaps: usize,
    /// Время в потерях (сумма `[from, to]` записей `Gap`), нс.
    pub gap_ns: u64,
}

/// Отчёт о потерях и целостности (правила `data.loss`,
/// `overhead.profiler`).
#[derive(Clone, Debug, PartialEq)]
pub struct DataLoss {
    /// Потеряно событий производителями.
    pub dropped_events: u64,
    /// Оценка записанных событий (2 на зону + сообщения + отсчёты
    /// графиков + отметки кадров).
    pub recorded_events: u64,
    /// `dropped / (dropped + recorded)` (0…1).
    pub drop_ratio: f64,
    /// Блоков, потерянных транспортом/бэклогом (разрывы `seq`).
    pub lost_blocks: u64,
    /// Испорченных записей.
    pub malformed_records: u64,
    /// Зон без своего конца.
    pub orphan_zones: u64,
    /// Концов без пары.
    pub unmatched_ends: u64,
    /// Записей `Gap`.
    pub gaps: usize,
    /// По потокам (только потоки с потерями).
    pub threads: Vec<ThreadLoss>,
    /// Первые окна потерь (для переходов), не больше 64.
    pub gap_ranges: Vec<(u32, TimeRange)>,
}

impl DataLoss {
    /// Потерь и порчи нет.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.dropped_events == 0
            && self.lost_blocks == 0
            && self.malformed_records == 0
            && self.gaps == 0
    }
}

/// Потери и целостность захвата.
#[must_use]
pub fn data_loss(capture: &Capture) -> DataLoss {
    let integrity = capture.integrity();
    let mut recorded = 0u64;
    for lane in capture.lanes() {
        recorded += 2 * lane.zone_count() as u64 + lane.messages().len() as u64;
    }
    for s in capture.series() {
        recorded += s.points().len() as u64;
    }
    for f in capture.frame_sets() {
        recorded += f.marks().len() as u64 + 2 * f.spans().len() as u64;
    }
    let dropped = integrity.dropped_events;
    let mut threads: Vec<ThreadLoss> = capture
        .lanes()
        .map(|l| ThreadLoss {
            thread_id: l.thread_id(),
            name: l.name().to_owned(),
            dropped_events: l.dropped_events(),
            gaps: 0,
            gap_ns: 0,
        })
        .collect();
    for g in capture.gaps() {
        if let Some(t) = threads.iter_mut().find(|t| t.thread_id == g.thread_id) {
            t.gaps += 1;
            t.gap_ns = t.gap_ns.saturating_add(g.to_ns.saturating_sub(g.from_ns));
        }
    }
    threads.retain(|t| t.dropped_events > 0 || t.gaps > 0);
    let total = dropped.saturating_add(recorded);
    DataLoss {
        dropped_events: dropped,
        recorded_events: recorded,
        drop_ratio: if total == 0 {
            0.0
        } else {
            dropped as f64 / total as f64
        },
        lost_blocks: integrity.lost_blocks,
        malformed_records: integrity.malformed_records,
        orphan_zones: integrity.orphan_zones,
        unmatched_ends: integrity.unmatched_ends,
        gaps: capture.gaps().len(),
        threads,
        gap_ranges: capture
            .gaps()
            .iter()
            .take(64)
            .map(|g| {
                (
                    g.thread_id,
                    TimeRange::new(g.from_ns, g.to_ns.max(g.from_ns + 1)),
                )
            })
            .collect(),
    }
}
