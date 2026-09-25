//! Встроенные правила (SPEC §6).

use std::fmt::Write as _;

use crate::analysis::{
    FindQuery, OverheadFlag, PairSource, Verdict, ZoneMatcher, busy_in, exact_percentiles,
    find_zones, fmt_ns,
};
use crate::capture::{Capture, TimeRange};
use crate::location::LocationId;

use super::{Evidence, Insight, InsightCtx, InsightKind, Rule, Severity, ms_to_ns};

/// Все встроенные правила в порядке отчёта.
#[must_use]
pub fn builtin_rules() -> Vec<Box<dyn Rule>> {
    vec![
        Box::new(DataLossRule),
        Box::new(RestrictedRule),
        Box::new(ProfilerRule),
        Box::new(FrameHitchRule),
        Box::new(FrameBudgetRule),
        Box::new(ZoneBudgetRule),
        Box::new(RegressionRule),
        Box::new(InstrumentationRule),
        Box::new(IdleMainRule),
        Box::new(NoisyRule),
        Box::new(LockRule),
        Box::new(ReservedRule),
    ]
}

/// Длительность со знаком: `+1.20 ms`, `-300 ns`.
fn signed_ns(v: f64) -> String {
    if v > 0.0 {
        format!("+{}", fmt_ns(v))
    } else {
        fmt_ns(v)
    }
}

/// Доля в процентах; малые доли — с тремя знаками (`0.029 %`).
pub(crate) fn pct(v: f64) -> String {
    if v != 0.0 && v.abs() < 0.01 {
        format!("{:.3} %", v * 100.0)
    } else {
        format!("{:.1} %", v * 100.0)
    }
}

fn name_of(capture: &Capture, id: LocationId) -> String {
    capture
        .location(id)
        .map_or_else(|| format!("#{}", id.raw()), |l| l.name.to_string())
}

fn frame_evidence(set: LocationId, index: usize, number: u64, range: TimeRange) -> Evidence {
    Evidence::Frame {
        set: set.raw(),
        index,
        number,
        start_ns: range.start_ns,
        end_ns: range.end_ns,
    }
}

// ── frame.hitch ─────────────────────────────────────────────────────────

/// `frame.hitch`: фризы набора с виновниками. `Warn`; `Error`, если
/// превышены `max_hitches` / `max_hitch_pct` бюджета набора.
#[derive(Copy, Clone, Debug, Default)]
pub struct FrameHitchRule;

impl Rule for FrameHitchRule {
    fn id(&self) -> &'static str {
        InsightKind::FrameHitch.id()
    }

    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let main = capture.main_frames().map(crate::FrameSet::location);
        let mut out = Vec::new();
        for fa in ctx.frames(capture) {
            if fa.hitches.is_empty() {
                continue;
            }
            let budget = ctx.frame_budget(&fa.name, main == Some(fa.set));
            let n = fa.hitches.len();
            let ratio = fa.hitch_ratio();
            let over_count = budget
                .and_then(|b| b.max_hitches)
                .is_some_and(|m| n as u64 > m);
            let over_pct = budget
                .and_then(|b| b.max_hitch_pct)
                .is_some_and(|m| ratio * 100.0 > m);
            let severity = if over_count || over_pct {
                Severity::Error
            } else {
                Severity::Warn
            };
            let mut worst: Vec<&crate::analysis::Hitch> = fa.hitches.iter().collect();
            worst.sort_by_key(|h| std::cmp::Reverse(h.duration_ns));
            let w = worst[0];
            let title = format!(
                "{}: {n} hitch{} in {} frames ({}), worst {} ({:.1}x median)",
                fa.name,
                if n == 1 { "" } else { "es" },
                fa.stats.count,
                pct(ratio),
                fmt_ns(w.duration_ns as f64),
                w.ratio(),
            );
            let mut detail = String::new();
            let _ = writeln!(
                detail,
                "median frame {}, p99 {}, hitch = {}{}x rolling median ({} frames)",
                fmt_ns(fa.stats.median_ns as f64),
                fmt_ns(fa.stats.p99_ns as f64),
                fa.budget_ns
                    .map(|b| format!("> {} or > ", fmt_ns(b as f64)))
                    .unwrap_or_default(),
                budget
                    .and_then(|b| b.hitch_k)
                    .unwrap_or(crate::analysis::FrameOptions::default().hitch_factor),
                crate::analysis::FrameOptions::default().median_window,
            );
            for h in worst.iter().take(3) {
                let _ = write!(
                    detail,
                    "frame #{} {} (median {})",
                    h.number,
                    fmt_ns(h.duration_ns as f64),
                    fmt_ns(h.rolling_median_ns as f64)
                );
                for (i, c) in h.culprits.iter().take(3).enumerate() {
                    let _ = write!(
                        detail,
                        "{} {} +{} self ({} vs typical {})",
                        if i == 0 { ":" } else { "," },
                        name_of(capture, c.location),
                        fmt_ns(c.excess_ns as f64),
                        fmt_ns(c.self_ns as f64),
                        fmt_ns(c.typical_self_ns as f64),
                    );
                }
                detail.push('\n');
            }
            let threshold = budget.and_then(|b| b.max_hitches).map(|m| m as f64);
            let mut insight = Insight::new(InsightKind::FrameHitch, severity, title)
                .detail(detail.trim_end())
                .metric(n as f64, threshold)
                .subject(format!("set:{}", fa.set.raw()));
            for h in worst.iter().take(10) {
                insight = insight.with(frame_evidence(fa.set, h.frame, h.number, h.range));
            }
            for c in w.culprits.iter().take(3) {
                insight = insight.with(Evidence::callsite(capture, c.location));
            }
            out.push(insight);
        }
        out
    }
}

// ── frame.budget ────────────────────────────────────────────────────────

/// `frame.budget`: распределение кадров вне бюджета набора (`Error` на
/// каждый нарушенный порог); бюджет для несуществующего набора — `Warn`.
#[derive(Copy, Clone, Debug, Default)]
pub struct FrameBudgetRule;

impl Rule for FrameBudgetRule {
    fn id(&self) -> &'static str {
        InsightKind::FrameBudget.id()
    }

    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let mut out = Vec::new();
        let main = capture.main_frames().map(crate::FrameSet::location);
        let frames = ctx.frames(capture);
        for key in ctx.budgets.frame.keys() {
            let known = frames
                .iter()
                .any(|f| &f.name == key || (key == "main" && main == Some(f.set)));
            if !known {
                out.push(
                    Insight::new(
                        InsightKind::FrameBudget,
                        Severity::Warn,
                        format!("budget for unknown frame set '{key}'"),
                    )
                    .detail(
                        "no frame set with this name in the capture; the budget was not checked",
                    )
                    .subject(format!("unknown:{key}")),
                );
            }
        }
        for fa in frames {
            let Some(budget) = ctx.frame_budget(&fa.name, main == Some(fa.set)) else {
                continue;
            };
            if fa.stats.count == 0 {
                continue;
            }
            let checks = [
                ("mean", budget.mean_ms, fa.stats.mean_ns),
                ("p95", budget.p95_ms, fa.stats.p95_ns as f64),
                ("p99", budget.p99_ms, fa.stats.p99_ns as f64),
                ("max", budget.max_ms, fa.stats.max_ns as f64),
            ];
            let worst = fa.worst.first().copied();
            for (label, limit, value) in checks {
                let Some(limit) = limit else { continue };
                let limit_ns = ms_to_ns(limit) as f64;
                if value <= limit_ns {
                    continue;
                }
                let mut insight = Insight::new(
                    InsightKind::FrameBudget,
                    Severity::Error,
                    format!(
                        "frame set '{}': {label} {} > budget {}",
                        fa.name,
                        fmt_ns(value),
                        fmt_ns(limit_ns)
                    ),
                )
                .detail(format!(
                    "{} frames, mean {}, p95 {}, p99 {}, max {}, {} over {}",
                    fa.stats.count,
                    fmt_ns(fa.stats.mean_ns),
                    fmt_ns(fa.stats.p95_ns as f64),
                    fmt_ns(fa.stats.p99_ns as f64),
                    fmt_ns(fa.stats.max_ns as f64),
                    fa.over_budget,
                    fa.budget_ns
                        .map_or_else(|| "budget".to_owned(), |b| fmt_ns(b as f64)),
                ))
                .metric(value, Some(limit_ns))
                .subject(format!("set:{}/{label}", fa.set.raw()));
                if let Some(i) = worst
                    && let Some(set) = capture.frames(fa.set)
                    && let Some(r) = set.frame(i)
                {
                    insight = insight.with(frame_evidence(fa.set, i, set.frame_number(i), r));
                }
                out.push(insight);
            }
        }
        out
    }
}

// ── zone.budget ─────────────────────────────────────────────────────────

/// Колсайты бюджета: по имени, иначе по пути функции.
fn callsites_for(capture: &Capture, key: &str) -> Vec<LocationId> {
    let ids = |pred: &dyn Fn(&crate::Location) -> bool| -> Vec<LocationId> {
        capture
            .locations()
            .iter()
            .enumerate()
            .filter(|(_, l)| pred(l))
            .map(|(i, _)| LocationId::from_raw(u32::try_from(i + 1).unwrap_or(u32::MAX)))
            .filter(|&id| capture.history_acc(id).is_some())
            .collect()
    };
    let by_name = ids(&|l| l.name == key);
    if by_name.is_empty() {
        ids(&|l| l.function == key)
    } else {
        by_name
    }
}

/// `zone.budget`: колсайт нарушает бюджет (`Error` на каждый порог и
/// колсайт); бюджет для колсайта, которого нет в захвате, — `Warn`.
#[derive(Copy, Clone, Debug, Default)]
pub struct ZoneBudgetRule;

impl Rule for ZoneBudgetRule {
    fn id(&self) -> &'static str {
        InsightKind::ZoneBudget.id()
    }

    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let mut out = Vec::new();
        for (key, budget) in &ctx.budgets.zone {
            let ids = callsites_for(capture, key);
            if ids.is_empty() {
                out.push(
                    Insight::new(
                        InsightKind::ZoneBudget,
                        Severity::Warn,
                        format!("budget for unknown zone '{key}'"),
                    )
                    .detail("no callsite with this name or function path has closed zones; the budget was not checked")
                    .subject(format!("unknown:{key}")),
                );
                continue;
            }
            let per_frame = budget.per_frame_ms.is_some() || budget.calls_per_frame.is_some();
            let table = ctx.main_table(capture);
            if per_frame && table.is_none() {
                // Один вывод на бюджет, а не на каждый его колсайт.
                out.push(
                    Insight::new(
                        InsightKind::ZoneBudget,
                        Severity::Warn,
                        format!("{key}: per-frame budget without frames"),
                    )
                    .detail("the capture has no frame set; per_frame_ms / calls_per_frame were not checked")
                    .subject(format!("no-frames:{key}")),
                );
            }
            for id in ids {
                let Some(acc) = capture.history_acc(id) else {
                    continue;
                };
                let mean = acc.sum as f64 / acc.count.max(1) as f64;
                let q = exact_percentiles(capture, id, TimeRange::all(), None, &[0.95, 0.99, 1.0]);
                let mut checks: Vec<(&str, Option<f64>, f64, f64)> = vec![
                    ("mean", budget.mean_us, mean, 1e3),
                    ("p95", budget.p95_us, q[0] as f64, 1e3),
                    ("p99", budget.p99_us, q[1] as f64, 1e3),
                    ("max", budget.max_us, q[2] as f64, 1e3),
                ];
                if per_frame && let Some(table) = table {
                    let frames = table.frames().max(1) as f64;
                    let cells = table.cells(id);
                    let total: u128 = cells.iter().map(|c| u128::from(c.total_ns)).sum();
                    let calls: u64 = cells.iter().map(|c| u64::from(c.count)).sum();
                    checks.push((
                        "time/frame",
                        budget.per_frame_ms,
                        total as f64 / frames,
                        1e6,
                    ));
                    checks.push((
                        "calls/frame",
                        budget.calls_per_frame,
                        calls as f64 / frames,
                        0.0,
                    ));
                }
                let name = name_of(capture, id);
                for (label, limit, value, scale) in checks {
                    let Some(limit) = limit else { continue };
                    let (limit_v, shown, shown_limit) = if scale == 0.0 {
                        (limit, format!("{value:.1}"), format!("{limit:.1}"))
                    } else {
                        let l = limit * scale;
                        (l, fmt_ns(value), fmt_ns(l))
                    };
                    if value <= limit_v {
                        continue;
                    }
                    let mut insight = Insight::new(
                        InsightKind::ZoneBudget,
                        Severity::Error,
                        format!("{name}: {label} {shown} > budget {shown_limit}"),
                    )
                    .detail(format!(
                        "{} calls, mean {}, p95 {}, p99 {}, max {}",
                        acc.count,
                        fmt_ns(mean),
                        fmt_ns(q[0] as f64),
                        fmt_ns(q[1] as f64),
                        fmt_ns(q[2] as f64),
                    ))
                    .metric(value, Some(limit_v))
                    // Бюджет + колсайт + метрика: у колсайта может быть
                    // несколько нарушенных порогов (и бюджетов — по имени
                    // и по пути функции).
                    .subject(format!("{key}/callsite:{}/{label}", id.raw()))
                    .with(Evidence::callsite(capture, id));
                    // Самый долгий экземпляр — куда смотреть на таймлайне.
                    let found = find_zones(capture, &FindQuery::new(ZoneMatcher::Callsite(id)));
                    if let Some(&i) = found.longest(1).first() {
                        insight = insight.with(Evidence::zone(found.hits[i].zone));
                    }
                    out.push(insight);
                }
            }
        }
        out
    }
}

// ── zone.regression ─────────────────────────────────────────────────────

/// `zone.regression` / `zone.improvement`: значимые изменения относительно
/// базы (нужен `baseline`). Регрессия — серьёзность из бюджета
/// (`Error` по умолчанию), улучшения — `Info` (5 лучших).
#[derive(Copy, Clone, Debug, Default)]
pub struct RegressionRule;

impl Rule for RegressionRule {
    fn id(&self) -> &'static str {
        InsightKind::ZoneRegression.id()
    }

    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let Some(diff) = ctx.diff(capture) else {
            return Vec::new();
        };
        let unit = match diff.metric {
            crate::analysis::CompareMetric::TimePerFrame => "/frame",
            crate::analysis::CompareMetric::MeanPerCall => "/call",
        };
        let describe = |r: &crate::analysis::DiffRow| {
            format!(
                "{} -> {}{unit}; mean/call {}, p95 {}, calls {:+}; noise sigma {} (z = {:.1})",
                fmt_ns(r.base_value),
                fmt_ns(r.new_value),
                signed_ns(r.delta_mean_ns),
                signed_ns(r.delta_p95_ns as f64),
                r.delta_count,
                fmt_ns(r.noise),
                r.z,
            )
        };
        // Предмет — ключ колсайта сравнения (имя, путь функции, файл): он
        // один и тот же в базе и в новой записи.
        let subject = |r: &crate::analysis::DiffRow| {
            format!("{}|{}|{}", r.key.name, r.key.function, r.key.file)
        };
        let evidence = |r: &crate::analysis::DiffRow| {
            r.new
                .as_ref()
                .and_then(|s| s.locations.first())
                .map(|&id| Evidence::callsite(capture, id))
        };
        let mut out = Vec::new();
        let rel_limit = ctx.budgets.regression.rel * 100.0;
        for r in diff.regressions() {
            let rel = if r.rel.is_finite() {
                format!("{:+.1} %", r.rel * 100.0)
            } else {
                "new".to_owned()
            };
            let what = if r.verdict == Verdict::Added {
                "new callsite"
            } else {
                "regression"
            };
            let mut insight = Insight::new(
                InsightKind::ZoneRegression,
                ctx.budgets.regression.severity,
                format!(
                    "{}: {what} {}{unit} ({rel}) vs baseline",
                    r.key.name,
                    signed_ns(r.delta)
                ),
            )
            .detail(describe(r))
            .metric(
                if r.rel.is_finite() {
                    r.rel * 100.0
                } else {
                    f64::MAX
                },
                Some(rel_limit),
            )
            .subject(subject(r));
            if let Some(e) = evidence(r) {
                insight = insight.with(e);
            }
            out.push(insight);
        }
        for r in diff.improvements().take(5) {
            let mut insight = Insight::new(
                InsightKind::ZoneImprovement,
                Severity::Info,
                format!(
                    "{}: improved {}{unit} ({:+.1} %) vs baseline",
                    r.key.name,
                    fmt_ns(r.delta),
                    r.rel * 100.0
                ),
            )
            .detail(describe(r))
            .metric(r.rel * 100.0, Some(-rel_limit))
            .subject(subject(r));
            if let Some(e) = evidence(r) {
                insight = insight.with(e);
            }
            out.push(insight);
        }
        out
    }
}

// ── overhead.instrumentation ────────────────────────────────────────────

/// `overhead.instrumentation`: колсайты, где инструментация дорога
/// (`Warn`, 5 самых дорогих), и превышение общего бюджета (`Error`).
#[derive(Copy, Clone, Debug, Default)]
pub struct InstrumentationRule;

impl Rule for InstrumentationRule {
    fn id(&self) -> &'static str {
        InsightKind::OverheadInstrumentation.id()
    }

    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let report = ctx.overhead(capture);
        if report.source == PairSource::Unknown {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(max) = ctx.budgets.overhead.max_pct
            && report.share_of_busy * 100.0 > max
        {
            out.push(
                Insight::new(
                    InsightKind::OverheadInstrumentation,
                    Severity::Error,
                    format!(
                        "instrumentation ~{} of busy time > budget {max} %",
                        pct(report.share_of_busy)
                    ),
                )
                .detail(format!(
                    "{} zones x {:.1} ns/pair = {} of {} busy",
                    report.zones,
                    report.zone_pair_ns,
                    fmt_ns(report.estimated_ns),
                    fmt_ns(report.busy_ns as f64)
                ))
                .metric(report.share_of_busy * 100.0, Some(max))
                .subject("total"),
            );
        }
        // Уже выключенные и прореженные колсайты совет «в выборку» не
        // получают: он выполнен (их видно в `data.restricted`).
        let open = |c: &&crate::analysis::CallsiteOverhead| {
            capture.callsite_state(c.location) == crate::control::CallsiteState::On
        };
        for c in report.flagged().filter(open).take(5) {
            let why = match c.flag {
                OverheadFlag::ParentShare => "costs a large share of its parent",
                OverheadFlag::CheapZone => "zone is barely longer than the instrumentation",
                _ => {
                    "costs a large share of its parent; zone is barely longer than the instrumentation"
                }
            };
            out.push(
                Insight::new(
                    InsightKind::OverheadInstrumentation,
                    Severity::Warn,
                    format!(
                        "{}: instrumentation ~{} of parent ({} calls, mean {})",
                        name_of(capture, c.location),
                        pct(c.share_of_parent),
                        c.count,
                        fmt_ns(c.mean_ns)
                    ),
                )
                .detail(format!(
                    "{why}: {} calls x {:.1} ns/pair = {}; candidate for sampling or removal",
                    c.count,
                    report.zone_pair_ns,
                    fmt_ns(c.estimated_ns)
                ))
                .metric(
                    c.share_of_parent * 100.0,
                    Some(ctx.budgets.overhead.parent_share_pct),
                )
                .subject(format!("callsite:{}", c.location.raw()))
                .with(Evidence::callsite(capture, c.location)),
            );
        }
        out
    }
}

// ── overhead.profiler ───────────────────────────────────────────────────

/// `overhead.profiler`: потери транспорта/бэклога (разрывы `seq`) и
/// порча потока — сбои самого профайлера (`Warn`).
#[derive(Copy, Clone, Debug, Default)]
pub struct ProfilerRule;

impl Rule for ProfilerRule {
    fn id(&self) -> &'static str {
        InsightKind::OverheadProfiler.id()
    }

    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let loss = ctx.data_loss(capture);
        if loss.lost_blocks == 0 && loss.malformed_records == 0 {
            return Vec::new();
        }
        vec![
            Insight::new(
                InsightKind::OverheadProfiler,
                Severity::Warn,
                format!(
                    "profiler lost {} block(s), {} malformed record(s)",
                    loss.lost_blocks, loss.malformed_records
                ),
            )
            .detail("blocks lost by the transport or the sink backlog (seq gaps) or corrupted data; open zones at those points were closed as unterminated")
            .metric((loss.lost_blocks + loss.malformed_records) as f64, Some(0.0))
            .subject("transport"),
        ]
    }
}

// ── data.loss ───────────────────────────────────────────────────────────

/// `data.loss`: потерянные события (кольцо было полно). `Warn`; `Error`
/// при превышении `data.max_drop_pct`.
#[derive(Copy, Clone, Debug, Default)]
pub struct DataLossRule;

impl Rule for DataLossRule {
    fn id(&self) -> &'static str {
        InsightKind::DataLoss.id()
    }

    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let loss = ctx.data_loss(capture);
        if loss.dropped_events == 0 && loss.gaps == 0 {
            return Vec::new();
        }
        let limit = ctx.budgets.data.max_drop_pct;
        let severity = if limit.is_some_and(|l| loss.drop_ratio * 100.0 > l) {
            Severity::Error
        } else {
            Severity::Warn
        };
        let mut detail =
            String::from("all other insights are computed on incomplete data; per thread:");
        for t in &loss.threads {
            let _ = write!(
                detail,
                "\n{} (#{}): {} dropped, {} gap(s), {} in gaps",
                t.name,
                t.thread_id,
                t.dropped_events,
                t.gaps,
                fmt_ns(t.gap_ns as f64)
            );
        }
        let mut insight = Insight::new(
            InsightKind::DataLoss,
            severity,
            format!(
                "{} events dropped ({:.3} % of recorded), {} gap(s)",
                loss.dropped_events,
                loss.drop_ratio * 100.0,
                loss.gaps
            ),
        )
        .detail(detail)
        .metric(loss.drop_ratio * 100.0, limit)
        .subject("events");
        for t in loss.threads.iter().take(5) {
            insight = insight.with(Evidence::Thread {
                id: t.thread_id,
                name: t.name.clone(),
            });
        }
        for &(_, r) in loss.gap_ranges.iter().take(5) {
            insight = insight.with(Evidence::range(r));
        }
        vec![insight]
    }
}

// ── data.restricted ─────────────────────────────────────────────────────

/// `data.restricted`: колсайты, которые производитель не пишет целиком
/// (выключены, прорежены — вручную, правилом или авто-приглушением), и
/// зоны, выброшенные фильтром `min_zone_ns`. `Info`: это не сбой, но
/// счётчики вызовов этих колсайтов занижены, а их время — в self-времени
/// родителей.
#[derive(Copy, Clone, Debug, Default)]
pub struct RestrictedRule;

impl Rule for RestrictedRule {
    fn id(&self) -> &'static str {
        InsightKind::DataRestricted.id()
    }

    fn evaluate(&self, capture: &Capture, _ctx: &InsightCtx<'_>) -> Vec<Insight> {
        use crate::control::{CallsiteState, StateReason};

        let mut out = Vec::new();
        let mut restricted: Vec<_> = capture.restricted_callsites().collect();
        if !restricted.is_empty() {
            restricted.sort_by(|a, b| {
                name_of(capture, a.0)
                    .cmp(&name_of(capture, b.0))
                    .then(a.0.raw().cmp(&b.0.raw()))
            });
            let (mut off, mut sampled) = (0usize, 0usize);
            let mut detail = String::from(
                "call counts of these callsites are understated; their time is in the parents' self time:",
            );
            for (id, c) in &restricted {
                let state = match c.state {
                    CallsiteState::Off => {
                        off += 1;
                        "off".to_owned()
                    }
                    CallsiteState::Sampled(n) => {
                        sampled += 1;
                        format!("sampled 1/{n}")
                    }
                    CallsiteState::On => continue,
                };
                let reason = match c.reason {
                    StateReason::Api => "api",
                    StateReason::Rule => "name rule",
                    StateReason::AutoMute => "auto-mute",
                    StateReason::Snapshot => "set before attach",
                };
                let _ = write!(
                    detail,
                    "
{}: {state} ({reason})",
                    name_of(capture, *id)
                );
                if let (Some(rate), Some(mean)) = (c.rate, c.mean_ns) {
                    let _ = write!(detail, ", {rate:.0} calls/s, mean {}", fmt_ns(mean));
                }
            }
            let mut insight = Insight::new(
                InsightKind::DataRestricted,
                Severity::Info,
                format!("{off} callsite(s) off, {sampled} sampled: their statistics are partial"),
            )
            .detail(detail)
            .metric(restricted.len() as f64, None)
            .subject("callsites");
            for (id, _) in restricted.iter().take(10) {
                insight = insight.with(Evidence::callsite(capture, *id));
            }
            out.push(insight);
        }
        let total = capture.filtered_zones_total();
        if total.count > 0 {
            let mut per: Vec<_> = capture.filtered_zones_all().collect();
            per.sort_by(|a, b| b.1.count.cmp(&a.1.count).then(a.0.raw().cmp(&b.0.raw())));
            let threshold = capture.recording_settings().map_or(String::new(), |s| {
                format!(" (min_zone_ns = {})", s.min_zone_ns)
            });
            let mut detail = format!(
                "short leaf zones were not recorded{threshold}; their time is in the parents' self time:"
            );
            for (id, f) in per.iter().take(10) {
                let _ = write!(
                    detail,
                    "
{}: {} zones, {} total, max {}",
                    name_of(capture, *id),
                    f.count,
                    fmt_ns(f.total_ns as f64),
                    fmt_ns(f.max_ns as f64)
                );
            }
            let mut insight = Insight::new(
                InsightKind::DataRestricted,
                Severity::Info,
                format!(
                    "{} short zone(s) filtered out ({} total)",
                    total.count,
                    fmt_ns(total.total_ns as f64)
                ),
            )
            .detail(detail)
            .metric(total.count as f64, None)
            .subject("filtered");
            for (id, _) in per.iter().take(10) {
                insight = insight.with(Evidence::callsite(capture, *id));
            }
            out.push(insight);
        }
        out
    }
}

// ── thread.idle_main ────────────────────────────────────────────────────

/// `thread.idle_main`: главный поток (пишущий главный набор кадров)
/// простаивает внутри кадров — время не под зонами. `Info` выше
/// `thread.info_idle_main_pct`, `Error` выше `thread.max_idle_main_pct`.
#[derive(Copy, Clone, Debug, Default)]
pub struct IdleMainRule;

impl Rule for IdleMainRule {
    fn id(&self) -> &'static str {
        InsightKind::ThreadIdleMain.id()
    }

    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let Some(set) = capture.main_frames() else {
            return Vec::new();
        };
        if set.is_empty() {
            return Vec::new();
        }
        // Главный поток — тот, кто чаще пишет кадры набора.
        let mut counts: Vec<(u32, usize)> = Vec::new();
        for i in 0..set.len() {
            if let Some(t) = set.frame_thread(i) {
                match counts.iter_mut().find(|(id, _)| *id == t) {
                    Some(c) => c.1 += 1,
                    None => counts.push((t, 1)),
                }
            }
        }
        let Some(&(thread, _)) = counts
            .iter()
            .max_by_key(|(id, n)| (*n, std::cmp::Reverse(*id)))
        else {
            return Vec::new();
        };
        let Some(lane) = capture.lane(thread) else {
            return Vec::new();
        };
        let span = match (set.frame(0), set.frame(set.len() - 1)) {
            (Some(a), Some(b)) => TimeRange::new(a.start_ns, b.end_ns),
            _ => return Vec::new(),
        };
        if span.is_empty() {
            return Vec::new();
        }
        let busy = busy_in(capture, lane, span);
        let idle = 1.0 - busy as f64 / span.len() as f64;
        let t = &ctx.budgets.thread;
        let severity = if t.max_idle_main_pct.is_some_and(|m| idle * 100.0 > m) {
            Severity::Error
        } else if idle * 100.0 > t.info_idle_main_pct {
            Severity::Info
        } else {
            return Vec::new();
        };
        vec![
            Insight::new(
                InsightKind::ThreadIdleMain,
                severity,
                format!(
                    "{}: main thread idle {} of frame time",
                    lane.name(),
                    pct(idle)
                ),
            )
            .detail(format!(
                "{} of {} inside frames is not covered by top-level zones (waiting, vsync or uninstrumented code)",
                fmt_ns(span.len().saturating_sub(busy) as f64),
                fmt_ns(span.len() as f64)
            ))
            .metric(
                idle * 100.0,
                Some(t.max_idle_main_pct.unwrap_or(t.info_idle_main_pct)),
            )
            .subject(format!("thread:{}", lane.thread_id()))
            .with(Evidence::Thread {
                id: lane.thread_id(),
                name: lane.name().to_owned(),
            })
            .with(Evidence::range(span)),
        ]
    }
}

// ── zone.noisy ──────────────────────────────────────────────────────────

/// `zone.noisy`: колсайты с длинным хвостом (`p99 / p50 ≥ noisy_ratio`),
/// заметные по времени (`Info`, 5 самых заметных) — кандидаты на
/// разбор выбросов через «найти зону».
#[derive(Copy, Clone, Debug, Default)]
pub struct NoisyRule;

impl Rule for NoisyRule {
    fn id(&self) -> &'static str {
        InsightKind::ZoneNoisy.id()
    }

    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let h = &ctx.budgets.hygiene;
        let whole = capture.time_range();
        let busy: u64 = capture.lanes().map(|l| busy_in(capture, l, whole)).sum();
        if busy == 0 {
            return Vec::new();
        }
        let mut noisy: Vec<(f64, crate::ScopeStats)> = capture
            .history_stats(crate::StatsOrder::SelfDesc)
            .into_iter()
            .filter(|s| s.count >= h.noisy_min_count && s.p50_ns > 0)
            .filter(|s| s.self_ns as f64 / busy as f64 * 100.0 >= h.noisy_min_share_pct)
            .map(|s| (s.p99_ns as f64 / s.p50_ns as f64, s))
            .filter(|(r, _)| *r >= h.noisy_ratio)
            .collect();
        noisy.sort_by_key(|x| std::cmp::Reverse(x.1.self_ns));
        noisy
            .into_iter()
            .take(5)
            .map(|(ratio, s)| {
                Insight::new(
                    InsightKind::ZoneNoisy,
                    Severity::Info,
                    format!(
                        "{}: long tail, p99 {} = {ratio:.1}x median {}",
                        name_of(capture, s.location),
                        fmt_ns(s.p99_ns as f64),
                        fmt_ns(s.p50_ns as f64)
                    ),
                )
                .detail(format!(
                    "{} calls, max {}, stddev {}; inspect outliers with find-zone",
                    s.count,
                    fmt_ns(s.max_ns as f64),
                    fmt_ns(s.stddev_ns as f64)
                ))
                .metric(ratio, Some(h.noisy_ratio))
                .subject(format!("callsite:{}", s.location.raw()))
                .with(Evidence::callsite(capture, s.location))
            })
            .collect()
    }
}

// ── lock.* ──────────────────────────────────────────────────────────────

/// Порог `lock.hotspot` без бюджета: поток ждёт блокировку не меньше
/// 5 % своего времени жизни.
const LOCK_WAIT_PCT: f64 = 5.0;
/// Порог `lock.long_hold` без бюджета: удержание, из-за которого кто-то
/// ждал, дольше кадра (16 мс).
const LOCK_LONG_HOLD_NS: u64 = 16_000_000;

/// Порог бюджета годен: конечное число ≥ 0.
fn valid_limit(v: f64) -> bool {
    v.is_finite() && v >= 0.0
}

/// `lock.hotspot` и `lock.long_hold` (`prof_core::sync`), по имени
/// блокировки за всю историю.
///
/// - `lock.hotspot` — доля ожидания самого ждущего потока от **его
///   времени жизни** в истории ([`crate::analysis::thread_lifetimes`]):
///   ≥ `wait_total_pct` бюджета — `Error`, без бюджета ≥ 5 % — `Warn`;
/// - `lock.long_hold` — с бюджетом: самое долгое удержание ≥
///   `max_hold_us` — `Error`; без бюджета: самое долгое удержание, **из-за
///   которого ждали** ([`crate::analysis::LockSummary::longest_blocking_hold`]),
///   дольше кадра (16 мс) — `Warn`. Долгое удержание без конкуренции само
///   по себе не вывод.
///
/// Бюджеты — `[lock."имя"]`; неверный порог (отрицательный, не число)
/// не применяется — `Warn` об этом ([`super::Budgets::validate`] отвергает
/// его при загрузке).
#[derive(Copy, Clone, Debug, Default)]
pub struct LockRule;

impl Rule for LockRule {
    fn id(&self) -> &'static str {
        "lock"
    }

    #[allow(clippy::too_many_lines)]
    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let span = capture.time_range();
        let report = crate::analysis::lock_report(capture, span, true);
        let mut out = Vec::new();
        // Неверные пороги — сказать и не применять.
        for (name, b) in &ctx.budgets.lock {
            for (field, v) in [
                ("wait_total_pct", b.wait_total_pct),
                ("max_hold_us", b.max_hold_us),
            ] {
                if let Some(v) = v
                    && !valid_limit(v)
                {
                    out.push(
                        Insight::new(
                            InsightKind::LockHotspot,
                            Severity::Warn,
                            format!(
                                "[lock.\"{name}\"] {field} = {v}: not a finite number ≥ 0, ignored"
                            ),
                        )
                        .detail("fix the budget file; Budgets::validate rejects it on load")
                        .subject(format!("budget:{name}/{field}")),
                    );
                }
            }
        }
        let lifetimes = if report.iter().any(|s| !s.waiters.is_empty()) {
            crate::analysis::thread_lifetimes(capture)
        } else {
            std::collections::HashMap::new()
        };
        let now = capture.end_ns();
        for s in report {
            let name = name_of(capture, s.key.lock);
            let budget = ctx.budgets.lock.get(&name);
            // lock.hotspot: поток с наибольшей долей ожидания от своего
            // времени жизни.
            let worst = s
                .waiters
                .iter()
                .map(|&(thread, waited)| {
                    let life = lifetimes.get(&thread).map_or(span, |r| {
                        TimeRange::new(r.start_ns.max(span.start_ns), r.end_ns.min(span.end_ns))
                    });
                    let share = waited as f64 / life.len().max(1) as f64 * 100.0;
                    (thread, waited, share.min(100.0))
                })
                .max_by(|a, b| a.2.total_cmp(&b.2).then(b.0.cmp(&a.0)));
            if let Some((thread, waited, share)) = worst {
                let (limit, severity) = match budget
                    .and_then(|b| b.wait_total_pct)
                    .filter(|&v| valid_limit(v))
                {
                    Some(l) => (l, Severity::Error),
                    None => (LOCK_WAIT_PCT, Severity::Warn),
                };
                if share >= limit {
                    let mut detail = format!(
                        "{} of {} acquisitions waited, total wait {}, longest {}; \
                         {} waited {} in total",
                        s.contended,
                        s.acquisitions,
                        fmt_ns(s.wait_total_ns as f64),
                        fmt_ns(s.wait_max_ns as f64),
                        thread_name(capture, thread),
                        fmt_ns(waited as f64)
                    );
                    for (site, n, ns) in s.sites.iter().take(5) {
                        let _ = write!(
                            detail,
                            "\nwaited at {}: {n}×, {}",
                            site_text(capture, *site),
                            fmt_ns(*ns as f64)
                        );
                    }
                    for (holder, ns) in s.blockers.iter().take(3) {
                        let _ = write!(
                            detail,
                            "\nheld by {}: others waited {}",
                            thread_name(capture, *holder),
                            fmt_ns(*ns as f64)
                        );
                    }
                    let mut insight = Insight::new(
                        InsightKind::LockHotspot,
                        severity,
                        format!(
                            "lock {name}: {} waits {} of its lifetime",
                            thread_name(capture, thread),
                            pct(share / 100.0)
                        ),
                    )
                    .detail(detail)
                    .metric(share, Some(limit))
                    .subject(format!("lock:{}", s.key.lock.raw()))
                    .with(Evidence::callsite(capture, s.key.lock));
                    if let Some(w) = s.worst_wait {
                        insight =
                            insight.with(Evidence::range(TimeRange::new(w.start_ns, w.end_ns)));
                    }
                    insight = insight.with(Evidence::Thread {
                        id: thread,
                        name: thread_name(capture, thread),
                    });
                    out.push(insight);
                }
            }
            // lock.long_hold.
            let hold_budget = budget
                .and_then(|b| b.max_hold_us)
                .filter(|&v| valid_limit(v));
            let (hold, limit_ns, severity) = match hold_budget {
                // `as` насыщается: огромный порог — u64::MAX.
                Some(us) => (s.longest_hold, (us * 1_000.0) as u64, Severity::Error),
                None => (s.longest_blocking_hold, LOCK_LONG_HOLD_NS, Severity::Warn),
            };
            let Some(h) = hold else { continue };
            let held = h.duration_or(now);
            if held < limit_ns {
                continue;
            }
            let why = if hold_budget.is_some() {
                ""
            } else {
                "; others waited for this hold"
            };
            out.push(
                Insight::new(
                    InsightKind::LockLongHold,
                    severity,
                    format!(
                        "lock {name}: held {} by {}",
                        fmt_ns(held as f64),
                        thread_name(capture, h.thread_id)
                    ),
                )
                .detail(format!(
                    "{} acquisitions, held {} in total; {} of them waited{why}",
                    s.acquisitions,
                    fmt_ns(s.hold_total_ns as f64),
                    s.contended
                ))
                .metric(held as f64 / 1_000.0, Some(limit_ns as f64 / 1_000.0))
                .subject(format!("lock:{}", s.key.lock.raw()))
                .with(Evidence::callsite(capture, s.key.lock))
                .with(Evidence::range(TimeRange::new(
                    h.start_ns,
                    h.start_ns.saturating_add(held),
                )))
                .with(Evidence::Thread {
                    id: h.thread_id,
                    name: thread_name(capture, h.thread_id),
                }),
            );
        }
        // Бюджет на блокировку, которой нет в записи, — сказать, а не
        // молча считать выполненным.
        for name in ctx.budgets.lock.keys() {
            let known = capture.locks().iter().any(|t| {
                capture
                    .location(t.key().lock)
                    .is_some_and(|l| l.name == name.as_str())
            });
            if !known {
                out.push(
                    Insight::new(
                        InsightKind::LockHotspot,
                        Severity::Warn,
                        format!("[lock.\"{name}\"] budget: no such lock in the capture"),
                    )
                    .detail("use prof_core::sync::{Mutex, RwLock}::named with this name")
                    .subject(format!("unknown:{name}")),
                );
            }
        }
        out
    }
}

fn site_text(capture: &Capture, site: LocationId) -> String {
    capture.location(site).map_or_else(
        || format!("#{}", site.raw()),
        |l| format!("{}:{}", l.file, l.line),
    )
}

fn thread_name(capture: &Capture, thread: u32) -> String {
    capture.lane(thread).map_or_else(
        || format!("thread #{thread}"),
        |l| format!("{} (#{thread})", l.name()),
    )
}

// ── резерв ──────────────────────────────────────────────────────────────

/// Зарезервированные виды (`alloc.*`): данных для них нет, но если
/// бюджет задан — `Info`, что он не проверен (CI не должен молча считать
/// его выполненным).
#[derive(Copy, Clone, Debug, Default)]
pub struct ReservedRule;

impl Rule for ReservedRule {
    fn id(&self) -> &'static str {
        "reserved"
    }

    fn evaluate(&self, _capture: &Capture, ctx: &InsightCtx<'_>) -> Vec<Insight> {
        let mut out = Vec::new();
        if ctx.budgets.alloc.is_some() {
            out.push(
                Insight::new(
                    InsightKind::AllocChurn,
                    Severity::Info,
                    "[alloc] budget not evaluated: allocation tracking (prof-alloc) is not implemented yet",
                )
                .detail("reserved rule kinds alloc.churn / alloc.leak (SPEC §6, phase 6)")
                .subject("alloc"),
            );
        }
        out
    }
}
