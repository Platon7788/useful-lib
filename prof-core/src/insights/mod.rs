//! Гигиена и insights (SPEC §6): правила поверх анализа захвата.
//!
//! Правило ([`Rule`]) смотрит на [`Capture`] (и, если есть, на базовый
//! захват) и выносит [`Insight`]-ы: что не так, насколько (`metric` против
//! `threshold`), насколько серьёзно ([`Severity`]) и куда смотреть
//! ([`Evidence`]: кадр, колсайт, поток, окно, зона). Один и тот же
//! [`Report`] показывают панель Insights вьюера и `prof check` (код выхода
//! 1 при `Error`).
//!
//! ```
//! use prof_core::analysis::synth::{SynthConfig, synth_capture};
//! use prof_core::insights::{self, Budgets, FrameBudget, InsightKind, Severity};
//!
//! let capture = synth_capture(&SynthConfig { frames: 200, ..SynthConfig::default() });
//! let mut budgets = Budgets::default();
//! budgets.frame.insert("main".into(), FrameBudget { max_ms: Some(20.0), ..Default::default() });
//! let report = insights::run(&capture, &budgets, None);
//! // Фризы синтетики (каждый 97-й кадр ≈ 47 мс) нарушают max ≤ 20 мс.
//! assert!(report.has_errors());
//! assert!(report.insights.iter().any(|i| i.kind == InsightKind::FrameHitch));
//! assert_eq!(report.max_severity(), Some(Severity::Error));
//! ```
//!
//! Встроенные правила — [`builtin_rules`]; свои правила добавляются через
//! [`run_rules`]. Вид `thread.starved` зарезервирован: данных для него нет
//! до `prof-sys`. `lock.*` — блокировки `prof_core::sync`
//! ([`crate::sync`]); `alloc.*` — учёт памяти (`prof-alloc`,
//! [`crate::mem`], [`crate::analysis::memory_report`]).

mod budgets;
mod rules;

use std::sync::OnceLock;

use crate::analysis::{
    CaptureDiff, CompareOptions, DataLoss, FrameAnalysis, FrameOptions, FrameTable,
    OverheadOptions, OverheadReport, analyze_frames, compare, data_loss, frame_set_name, overhead,
};
use crate::capture::{Capture, TimeRange, ZoneRef};
use crate::location::LocationId;

pub use budgets::{
    AllocBudget, Budgets, DataBudget, FrameBudget, HygieneBudget, LockBudget, OverheadBudget,
    RegressionBudget, ThreadBudget, ZoneBudget,
};
pub use rules::{
    AllocRule, DataLossRule, FrameBudgetRule, FrameHitchRule, IdleMainRule, InstrumentationRule,
    LockRule, NoisyRule, ProfilerRule, RegressionRule, RestrictedRule, ZoneBudgetRule,
    builtin_rules,
};

/// Серьёзность.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum Severity {
    /// К сведению.
    #[default]
    Info,
    /// Стоит посмотреть.
    Warn,
    /// Нарушение бюджета: `prof check` падает.
    Error,
}

impl Severity {
    /// Подпись (`info` / `warn` / `error`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// Вид вывода — он же id правила (`frame.hitch`, `zone.budget`, …).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InsightKind {
    /// `frame.hitch` — кадры длиннее бюджета / `k × медиана`, с виновниками.
    FrameHitch,
    /// `frame.budget` — распределение кадра вне бюджета набора.
    FrameBudget,
    /// `zone.budget` — колсайт нарушает бюджет.
    ZoneBudget,
    /// `zone.regression` — значимое ухудшение относительно базы.
    ZoneRegression,
    /// `zone.improvement` — значимое улучшение относительно базы.
    ZoneImprovement,
    /// `zone.noisy` — длинный хвост распределения (p99 ≫ p50).
    ZoneNoisy,
    /// `overhead.instrumentation` — инструментация дорога.
    OverheadInstrumentation,
    /// `overhead.profiler` — потери транспорта/бэклога, порча потока.
    OverheadProfiler,
    /// `data.loss` — потери событий: выводы по неполным данным.
    DataLoss,
    /// `data.restricted` — часть колсайтов намеренно не пишется целиком
    /// (выключены, прорежены, короткие листья отфильтрованы).
    DataRestricted,
    /// `thread.idle_main` — главный поток простаивает внутри кадров.
    ThreadIdleMain,
    /// `thread.starved` — резерв (`prof-sys`).
    ThreadStarved,
    /// `lock.hotspot` — поток долго ждёт блокировку (доля его времени
    /// жизни).
    LockHotspot,
    /// `lock.long_hold` — долгое удержание блокировки, из-за которого
    /// ждали (или дольше бюджета).
    LockLongHold,
    /// `alloc.churn` — выделений (байт) на кадр больше бюджета или порога,
    /// с горячими колсайтами.
    AllocChurn,
    /// `alloc.leak` — занятая память растёт без возврата за N кадров;
    /// живые на выходе программы.
    AllocLeak,
}

impl InsightKind {
    /// Все виды.
    pub const ALL: [Self; 16] = [
        Self::FrameHitch,
        Self::FrameBudget,
        Self::ZoneBudget,
        Self::ZoneRegression,
        Self::ZoneImprovement,
        Self::ZoneNoisy,
        Self::OverheadInstrumentation,
        Self::OverheadProfiler,
        Self::DataLoss,
        Self::DataRestricted,
        Self::ThreadIdleMain,
        Self::ThreadStarved,
        Self::LockHotspot,
        Self::LockLongHold,
        Self::AllocChurn,
        Self::AllocLeak,
    ];

    /// Id правила.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::FrameHitch => "frame.hitch",
            Self::FrameBudget => "frame.budget",
            Self::ZoneBudget => "zone.budget",
            Self::ZoneRegression => "zone.regression",
            Self::ZoneImprovement => "zone.improvement",
            Self::ZoneNoisy => "zone.noisy",
            Self::OverheadInstrumentation => "overhead.instrumentation",
            Self::OverheadProfiler => "overhead.profiler",
            Self::DataLoss => "data.loss",
            Self::DataRestricted => "data.restricted",
            Self::ThreadIdleMain => "thread.idle_main",
            Self::ThreadStarved => "thread.starved",
            Self::LockHotspot => "lock.hotspot",
            Self::LockLongHold => "lock.long_hold",
            Self::AllocChurn => "alloc.churn",
            Self::AllocLeak => "alloc.leak",
        }
    }

    /// Вид из id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.id() == id)
    }

    /// Зарезервирован: данных для правила ещё нет.
    #[must_use]
    pub const fn is_reserved(self) -> bool {
        matches!(self, Self::ThreadStarved)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for InsightKind {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.id())
    }
}

/// Куда смотреть: ссылка для перехода во вьюере / строка отчёта CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[cfg_attr(feature = "serde", serde(tag = "type", rename_all = "snake_case"))]
pub enum Evidence {
    /// Окно времени.
    Range {
        /// Начало, нс.
        start_ns: u64,
        /// Конец, нс.
        end_ns: u64,
    },
    /// Колсайт.
    Callsite {
        /// Сырой id ([`LocationId::raw`]).
        id: u32,
        /// Имя.
        name: String,
    },
    /// Поток.
    Thread {
        /// `stream_id`.
        id: u32,
        /// Имя.
        name: String,
    },
    /// Кадр набора.
    Frame {
        /// Колсайт набора (сырой id).
        set: u32,
        /// Индекс кадра в наборе.
        index: usize,
        /// Номер кадра с начала записи.
        number: u64,
        /// Начало, нс.
        start_ns: u64,
        /// Конец, нс.
        end_ns: u64,
    },
    /// Зона.
    Zone {
        /// Поток.
        thread_id: u32,
        /// Глубина.
        depth: u16,
        /// Начало, нс.
        start_ns: u64,
    },
    /// Стек вызовов (`DefCallstack`): адреса — `Capture::mem().callstack`.
    Callstack {
        /// Id стека.
        id: u32,
        /// Для людей: `модуль+0xсмещение ← …` (первые кадры).
        text: String,
    },
}

impl Evidence {
    /// Колсайт по id захвата.
    #[must_use]
    pub fn callsite(capture: &Capture, id: LocationId) -> Self {
        Self::Callsite {
            id: id.raw(),
            name: capture
                .location(id)
                .map_or_else(|| format!("#{}", id.raw()), |l| l.name.to_string()),
        }
    }

    /// Окно.
    #[must_use]
    pub const fn range(range: TimeRange) -> Self {
        Self::Range {
            start_ns: range.start_ns,
            end_ns: range.end_ns,
        }
    }

    /// Зона.
    #[must_use]
    pub const fn zone(zone: ZoneRef) -> Self {
        Self::Zone {
            thread_id: zone.thread_id,
            depth: zone.depth,
            start_ns: zone.start_ns,
        }
    }

    /// Окно времени, на которое указывает ссылка (для перехода).
    #[must_use]
    pub fn time_range(&self) -> Option<TimeRange> {
        match *self {
            Self::Range { start_ns, end_ns }
            | Self::Frame {
                start_ns, end_ns, ..
            } => Some(TimeRange::new(start_ns, end_ns)),
            _ => None,
        }
    }

    /// Колсайт, на который указывает ссылка.
    #[must_use]
    pub fn callsite_id(&self) -> Option<LocationId> {
        match *self {
            Self::Callsite { id, .. } => Some(LocationId::from_raw(id)),
            _ => None,
        }
    }
}

/// Один вывод правила.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Insight {
    /// Вид (он же id правила).
    pub kind: InsightKind,
    /// Серьёзность.
    pub severity: Severity,
    /// Заголовок одной строкой.
    pub title: String,
    /// Подробности (многострочно).
    pub detail: String,
    /// Измеренное значение (единицы — в `detail`: нс, %, штуки).
    pub metric: f64,
    /// Порог, с которым сравнивали.
    pub threshold: Option<f64>,
    /// Ссылки.
    pub evidence: Vec<Evidence>,
    /// Вывод сделан по неполным данным (в захвате есть потери).
    pub incomplete: bool,
    /// Предмет вывода внутри правила: что именно нарушено (колсайт и
    /// метрика, набор кадров, блокировка…) **без чисел измерений** —
    /// основа [`Insight::key`]. Пусто — ключ выводится из ссылок.
    #[cfg_attr(feature = "serde", serde(skip))]
    pub subject: String,
}

/// Устойчивый ключ вывода ([`Insight::key`]): вид правила и предмет. Не
/// зависит от измеренных чисел, порядка выводов и имён в заголовке —
/// выделение в UI и сопоставление отчётов переживают пересчёт.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InsightKey {
    /// Вид (id правила).
    pub kind: InsightKind,
    /// Предмет внутри правила (`callsite:12/p95`, `set:3`, `lock:7`…).
    pub subject: String,
}

impl std::fmt::Display for InsightKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}[{}]", self.kind.id(), self.subject)
    }
}

impl Insight {
    /// Новый вывод без ссылок.
    #[must_use]
    pub fn new(kind: InsightKind, severity: Severity, title: impl Into<String>) -> Self {
        Self {
            kind,
            severity,
            title: title.into(),
            detail: String::new(),
            metric: 0.0,
            threshold: None,
            evidence: Vec::new(),
            incomplete: false,
            subject: String::new(),
        }
    }

    /// С предметом (см. [`Insight::subject`]): для правил, которые выносят
    /// несколько выводов одного вида, — чтобы [`Insight::key`] их различал.
    #[must_use]
    pub fn subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = subject.into();
        self
    }

    /// Устойчивый ключ: вид + предмет. Встроенные правила задают предмет
    /// явно (колсайт и метрика бюджета, набор кадров, блокировка, поток) —
    /// ключ не меняется, когда меняются числа, и различает выводы одного
    /// правила. Без явного предмета — первая ссылка на колсайт или поток,
    /// иначе заголовок (своим правилам с числами в заголовке стоит
    /// задавать [`Insight::subject`]).
    #[must_use]
    pub fn key(&self) -> InsightKey {
        let subject = if self.subject.is_empty() {
            self.evidence
                .iter()
                .find_map(|e| match e {
                    Evidence::Callsite { id, .. } => Some(format!("callsite:{id}")),
                    Evidence::Thread { id, .. } => Some(format!("thread:{id}")),
                    Evidence::Callstack { id, .. } => Some(format!("stack:{id}")),
                    _ => None,
                })
                .unwrap_or_else(|| self.title.clone())
        } else {
            self.subject.clone()
        };
        InsightKey {
            kind: self.kind,
            subject,
        }
    }

    /// Id правила.
    #[must_use]
    pub const fn rule(&self) -> &'static str {
        self.kind.id()
    }

    /// С подробностями.
    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    /// С метрикой и порогом.
    #[must_use]
    pub fn metric(mut self, metric: f64, threshold: Option<f64>) -> Self {
        self.metric = metric;
        self.threshold = threshold;
        self
    }

    /// Со ссылкой.
    #[must_use]
    pub fn with(mut self, evidence: Evidence) -> Self {
        self.evidence.push(evidence);
        self
    }
}

/// Контекст правил: бюджеты, базовый захват и общие результаты анализа
/// (считаются один раз на прогон, лениво).
pub struct InsightCtx<'a> {
    /// Бюджеты.
    pub budgets: &'a Budgets,
    /// Базовый захват (для регрессий).
    pub baseline: Option<&'a Capture>,
    frames: OnceLock<Vec<FrameAnalysis>>,
    main_table: OnceLock<Option<FrameTable>>,
    diff: OnceLock<Option<CaptureDiff>>,
    loss: OnceLock<DataLoss>,
    overhead: OnceLock<OverheadReport>,
}

impl std::fmt::Debug for InsightCtx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InsightCtx")
            .field("budgets", &self.budgets)
            .field("baseline", &self.baseline.is_some())
            .finish_non_exhaustive()
    }
}

impl<'a> InsightCtx<'a> {
    /// Контекст прогона.
    #[must_use]
    pub fn new(budgets: &'a Budgets, baseline: Option<&'a Capture>) -> Self {
        Self {
            budgets,
            baseline,
            frames: OnceLock::new(),
            main_table: OnceLock::new(),
            diff: OnceLock::new(),
            loss: OnceLock::new(),
            overhead: OnceLock::new(),
        }
    }

    /// Бюджет набора кадров: по имени набора, для главного — ещё `"main"`.
    #[must_use]
    pub fn frame_budget(&self, set_name: &str, is_main: bool) -> Option<&FrameBudget> {
        self.budgets
            .frame
            .get(set_name)
            .or_else(|| is_main.then(|| self.budgets.frame.get("main")).flatten())
    }

    /// Анализ всех наборов кадров с их бюджетами (порядок —
    /// [`Capture::frame_sets`]).
    pub fn frames(&self, capture: &Capture) -> &[FrameAnalysis] {
        self.frames.get_or_init(|| {
            let main = capture.main_frames().map(crate::FrameSet::location);
            capture
                .frame_sets()
                .iter()
                .map(|set| {
                    let name = frame_set_name(capture, set);
                    let budget = self.frame_budget(&name, main == Some(set.location()));
                    let options = FrameOptions {
                        budget_ns: budget.and_then(|b| b.budget_ms).map(ms_to_ns),
                        hitch_factor: budget
                            .and_then(|b| b.hitch_k)
                            .unwrap_or(FrameOptions::default().hitch_factor),
                        ..FrameOptions::default()
                    };
                    analyze_frames(capture, set, &options)
                })
                .collect()
        })
    }

    /// Таблица «колсайт × кадр» главного набора.
    pub fn main_table(&self, capture: &Capture) -> Option<&FrameTable> {
        self.main_table
            .get_or_init(|| capture.main_frames().map(|s| FrameTable::build(capture, s)))
            .as_ref()
    }

    /// Сравнение с базой (если база есть).
    pub fn diff(&self, capture: &Capture) -> Option<&CaptureDiff> {
        self.diff
            .get_or_init(|| {
                let base = self.baseline?;
                let r = &self.budgets.regression;
                let options = CompareOptions {
                    rel_threshold: r.rel,
                    min_abs_ns: r.min_abs_us * 1_000.0,
                    sigma: r.sigma,
                    ..CompareOptions::default()
                };
                Some(compare(base, capture, &options))
            })
            .as_ref()
    }

    /// Потери.
    pub fn data_loss(&self, capture: &Capture) -> &DataLoss {
        self.loss.get_or_init(|| data_loss(capture))
    }

    /// Накладные расходы.
    pub fn overhead(&self, capture: &Capture) -> &OverheadReport {
        self.overhead.get_or_init(|| {
            overhead(
                capture,
                &OverheadOptions {
                    parent_share: self.budgets.overhead.parent_share_pct / 100.0,
                    ..OverheadOptions::default()
                },
            )
        })
    }
}

/// Миллисекунды → наносекунды.
pub(crate) fn ms_to_ns(ms: f64) -> u64 {
    (ms * 1e6).round().max(0.0) as u64
}

/// Правило.
pub trait Rule: Send + Sync {
    /// Id (для отчёта и фильтров); обычно `InsightKind::id`.
    fn id(&self) -> &'static str;
    /// Вывести insights.
    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight>;
}

/// Итог прогона правил.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Report {
    /// Выводы: по убыванию серьёзности, затем по виду.
    pub insights: Vec<Insight>,
    /// В захвате есть потери: выводы по неполным данным.
    pub incomplete: bool,
    /// Какие правила отработали.
    pub rules: Vec<&'static str>,
}

impl Report {
    /// Наибольшая серьёзность (`None` — выводов нет).
    #[must_use]
    pub fn max_severity(&self) -> Option<Severity> {
        self.insights.iter().map(|i| i.severity).max()
    }

    /// Есть `Error`.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.max_severity() == Some(Severity::Error)
    }

    /// Выводов данной серьёзности.
    #[must_use]
    pub fn count(&self, severity: Severity) -> usize {
        self.insights
            .iter()
            .filter(|i| i.severity == severity)
            .count()
    }

    /// Выводы вида.
    pub fn of_kind(&self, kind: InsightKind) -> impl Iterator<Item = &Insight> {
        self.insights.iter().filter(move |i| i.kind == kind)
    }

    /// Код выхода CLI: 1 — есть `Error`, иначе 0.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        i32::from(self.has_errors())
    }
}

/// Прогнать встроенные правила ([`builtin_rules`]).
#[must_use]
pub fn run(capture: &Capture, budgets: &Budgets, baseline: Option<&Capture>) -> Report {
    let rules = builtin_rules();
    let refs: Vec<&dyn Rule> = rules.iter().map(AsRef::as_ref).collect();
    run_rules(capture, &InsightCtx::new(budgets, baseline), &refs)
}

/// Прогнать заданные правила.
#[must_use]
pub fn run_rules(capture: &Capture, ctx: &InsightCtx<'_>, rules: &[&dyn Rule]) -> Report {
    let incomplete = !capture.integrity().is_complete() || !capture.gaps().is_empty();
    let mut insights = Vec::new();
    for rule in rules {
        insights.extend(rule.evaluate(capture, ctx));
    }
    for i in &mut insights {
        i.incomplete = incomplete;
    }
    insights.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then(a.kind.cmp(&b.kind))
            .then(b.metric.total_cmp(&a.metric))
            .then_with(|| a.title.cmp(&b.title))
    });
    Report {
        insights,
        incomplete,
        rules: rules.iter().map(|r| r.id()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_roundtrip_ids() {
        for k in InsightKind::ALL {
            assert_eq!(InsightKind::from_id(k.id()), Some(k));
        }
        assert_eq!(InsightKind::from_id("nope"), None);
        assert!(!InsightKind::AllocLeak.is_reserved());
        assert!(InsightKind::ThreadStarved.is_reserved());
        assert!(!InsightKind::FrameHitch.is_reserved());
        assert!(Severity::Error > Severity::Warn && Severity::Warn > Severity::Info);
    }

    /// Бюджеты, которые synth-захват нарушает многими выводами: несколько
    /// порогов на колсайт и на набор кадров, неизвестные бюджеты.
    fn strict_budgets() -> Budgets {
        let mut b = Budgets::default();
        b.frame.insert(
            "main".into(),
            FrameBudget {
                p95_ms: Some(1.0),
                max_ms: Some(1.0),
                max_hitches: Some(0),
                ..FrameBudget::default()
            },
        );
        b.frame.insert("nope".into(), FrameBudget::default());
        b.zone.insert(
            "draw".into(),
            ZoneBudget {
                mean_us: Some(0.001),
                p95_us: Some(0.001),
                max_us: Some(0.001),
                calls_per_frame: Some(0.5),
                ..ZoneBudget::default()
            },
        );
        b.zone.insert("ghost".into(), ZoneBudget::default());
        b
    }

    fn synth(seed: u64, slow: f64) -> Capture {
        use crate::analysis::synth::{SynthConfig, synth_capture};
        synth_capture(&SynthConfig {
            seed,
            frames: 150,
            slow: vec![("draw".to_owned(), slow)],
            ..SynthConfig::default()
        })
    }

    #[test]
    fn keys_are_unique_within_a_report() {
        let base = synth(1, 1.0);
        let c = synth(2, 1.6);
        let r = run(&c, &strict_budgets(), Some(&base));
        assert!(r.insights.len() > 8, "{:#?}", r.insights);
        let mut keys: Vec<InsightKey> = r.insights.iter().map(Insight::key).collect();
        keys.sort();
        let n = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), n, "повторяющиеся ключи: {keys:#?}");
        // Несколько порогов одного колсайта — разные ключи.
        let draw: Vec<InsightKey> = r
            .of_kind(InsightKind::ZoneBudget)
            .filter(|i| i.title.starts_with("draw:"))
            .map(Insight::key)
            .collect();
        assert!(draw.len() >= 3, "{draw:#?}");
        assert!(draw.iter().all(|k| k.subject.starts_with("draw/callsite:")));
        // Во всех ключах встроенных правил предмет задан явно.
        assert!(r.insights.iter().all(|i| !i.subject.is_empty()));
    }

    #[test]
    fn keys_survive_changed_measurements() {
        let b = strict_budgets();
        let base = synth(1, 1.0);
        let a = run(&synth(2, 1.6), &b, Some(&base));
        let z = run(&synth(3, 1.9), &b, Some(&base));
        let keys = |r: &Report| {
            let mut k: Vec<InsightKey> = r
                .insights
                .iter()
                .filter(|i| {
                    matches!(
                        i.kind,
                        InsightKind::ZoneBudget
                            | InsightKind::FrameBudget
                            | InsightKind::FrameHitch
                    )
                })
                .map(Insight::key)
                .collect();
            k.sort();
            k
        };
        // Числа (и заголовки) другие, ключи — те же.
        assert_eq!(keys(&a), keys(&z));
        let title = |r: &Report, k: &InsightKey| {
            r.insights
                .iter()
                .find(|i| i.key() == *k)
                .map(|i| (i.title.clone(), i.metric.to_bits()))
        };
        let changed = keys(&a)
            .iter()
            .filter(|k| title(&a, k) != title(&z, k))
            .count();
        assert!(changed > 0, "числа должны отличаться");
        // Ключ не содержит чисел измерений: только id колсайта/набора.
        for k in keys(&a) {
            assert!(
                !k.subject.contains(" ms") && !k.subject.contains('.'),
                "{k}"
            );
        }
    }

    #[test]
    fn key_falls_back_to_evidence_then_title() {
        let i = Insight::new(InsightKind::ZoneNoisy, Severity::Info, "x: 1.2 ms").with(
            Evidence::Callsite {
                id: 7,
                name: "x".into(),
            },
        );
        assert_eq!(i.key().subject, "callsite:7");
        let t = Insight::new(InsightKind::DataLoss, Severity::Warn, "t").with(Evidence::Thread {
            id: 3,
            name: "w".into(),
        });
        assert_eq!(t.key().subject, "thread:3");
        let plain = Insight::new(InsightKind::DataLoss, Severity::Warn, "title");
        assert_eq!(plain.key().subject, "title");
        let explicit = plain.clone().subject("events");
        assert_eq!(
            explicit.key(),
            InsightKey {
                kind: InsightKind::DataLoss,
                subject: "events".into()
            }
        );
        assert_eq!(explicit.key().to_string(), "data.loss[events]");
    }

    #[test]
    fn empty_capture_is_clean() {
        let c = Capture::new();
        let r = run(&c, &Budgets::default(), None);
        assert!(r.insights.is_empty(), "{:?}", r.insights);
        assert_eq!(r.exit_code(), 0);
        assert!(!r.incomplete);
    }
}
