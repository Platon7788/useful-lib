//! Команды `info`, `stats`, `hitches`, `find`, `diff`, `export-chrome`.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};

use prof_core::analysis::{
    CompareMetric, CompareOptions, DiffRow, FindQuery, FrameAnalysis, FrameOptions, FrameTable,
    GroupBy, GroupKey, LockSummary, MemOrder, MemoryQuery, MemoryReport, OverheadOptions,
    PairSource, ZoneMatcher, analyze_frames, callstack_text_with, compare, data_loss, find_zones,
    fmt_bytes, frame_set_name, lock_report, memory_report, overhead, per_frame_stats, pool_name,
    resolve_frame_set, thread_usage,
};
use prof_core::{Capture, LocationId, ScopeStats, StatsOrder, StatsQuery, StatsScratch, TimeRange};
use serde_json::{Value, json};

use crate::symbols::{Names, SymbolArgs, symbolized_json, symbols_line};
use crate::table::{Table, at, bar, bytes, fmt_ns, kv, pct, signed_ns};
use crate::{Fail, Group, Metric, Output, SortBy, load};

fn name_of(c: &Capture, id: LocationId) -> String {
    c.location(id)
        .map_or_else(|| format!("#{}", id.raw()), |l| l.name.to_string())
}

fn callsite_json(c: &Capture, id: LocationId) -> Value {
    match c.location(id) {
        Some(l) => json!({
            "id": id.raw(),
            "name": l.name,
            "function": l.function,
            "file": l.file,
            "line": l.line,
        }),
        None => json!({ "id": id.raw() }),
    }
}

fn to_json(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_default();
    s.push('\n');
    s
}

// ── блокировки ──────────────────────────────────────────────────────────

/// Сколько блокировок показывает `info` (по убыванию ожидания).
const INFO_TOP_LOCKS: usize = 5;

/// Блокировки `prof_core::sync` за окно (SPEC §5.5): сводки по имени
/// (колсайту создания) по убыванию суммарного ожидания и итоги по всем.
struct LockOverview {
    by_name: Vec<LockSummary>,
    /// Экземпляров, активных в окне.
    instances: u64,
    acquisitions: u64,
    shared: u64,
    contended: u64,
    wait_total_ns: u64,
    wait_max_ns: u64,
    /// Сумма по экземплярам (у каждого экземпляра — время, когда его
    /// держал хоть кто-то; два экземпляра, занятые одновременно, дают
    /// вдвое — как `LockSummary::hold_total_ns` по имени).
    hold_total_ns: u64,
    hold_max_ns: u64,
    /// Удержаний, начатых в окне, с потерянным концом (потеря событий
    /// или выход потока, не отпустившего блокировку).
    lost_ends: u64,
}

/// `None` — в окне блокировок нет (тогда `info`/`stats` о них молчат).
fn lock_overview(c: &Capture, range: TimeRange) -> Option<LockOverview> {
    if c.locks().is_empty() {
        return None;
    }
    let by_name = lock_report(c, range, true);
    if by_name.is_empty() {
        return None;
    }
    let lost_ends = c
        .locks()
        .iter()
        .flat_map(|t| t.holds_in(range))
        .filter(|h| h.lost_end && range.contains(h.start_ns))
        .count() as u64;
    let mut o = LockOverview {
        instances: 0,
        acquisitions: 0,
        shared: 0,
        contended: 0,
        wait_total_ns: 0,
        wait_max_ns: 0,
        hold_total_ns: 0,
        hold_max_ns: 0,
        lost_ends,
        by_name: Vec::new(),
    };
    for s in &by_name {
        o.instances += u64::from(s.instances);
        o.acquisitions += s.acquisitions;
        o.shared += s.shared_acquisitions;
        o.contended += s.contended;
        o.wait_total_ns += s.wait_total_ns;
        o.wait_max_ns = o.wait_max_ns.max(s.wait_max_ns);
        o.hold_total_ns += s.hold_total_ns;
        o.hold_max_ns = o.hold_max_ns.max(s.hold_max_ns);
    }
    o.by_name = by_name;
    Some(o)
}

fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

/// Строка-итог: экземпляры и имена, захваты, конкуренция, ожидание и
/// удержание.
fn locks_line(o: &LockOverview) -> String {
    let mut line = format!(
        "{} instance(s) of {} lock(s); {} acquisitions ({} shared), {} contended ({}); \
         wait {} total, {} max; held {} total, {} max",
        o.instances,
        o.by_name.len(),
        o.acquisitions,
        o.shared,
        o.contended,
        pct(ratio(o.contended, o.acquisitions)),
        fmt_ns(o.wait_total_ns as f64),
        fmt_ns(o.wait_max_ns as f64),
        fmt_ns(o.hold_total_ns as f64),
        fmt_ns(o.hold_max_ns as f64),
    );
    if o.lost_ends > 0 {
        let _ = write!(line, "; {} hold(s) with lost end", o.lost_ends);
    }
    line
}

/// Таблица первых `top` блокировок по ожиданию.
fn locks_table(c: &Capture, o: &LockOverview, top: usize, out: &mut String) {
    let _ = writeln!(
        out,
        "\nlocks (top {} of {} by wait)",
        top.min(o.by_name.len()),
        o.by_name.len()
    );
    let mut t = Table::new(
        &[
            "name",
            "inst",
            "acq",
            "contended",
            "cont%",
            "wait",
            "max wait",
            "held",
            "max hold",
            "top wait site",
        ],
        &[9],
    );
    for s in o.by_name.iter().take(top) {
        t.row(vec![
            name_of(c, s.key.lock),
            s.instances.to_string(),
            s.acquisitions.to_string(),
            s.contended.to_string(),
            pct(s.contention_ratio()),
            fmt_ns(s.wait_total_ns as f64),
            fmt_ns(s.wait_max_ns as f64),
            fmt_ns(s.hold_total_ns as f64),
            fmt_ns(s.hold_max_ns as f64),
            s.sites
                .first()
                .map_or_else(|| "-".to_owned(), |&(site, _, _)| name_of(c, site)),
        ]);
    }
    t.render(out, 2);
    if o.by_name.len() > top {
        let _ = writeln!(out, "  … {} more", o.by_name.len() - top);
    }
}

fn locks_json(c: &Capture, o: &LockOverview, top: usize) -> Value {
    json!({
        "instances": o.instances,
        "names": o.by_name.len(),
        "acquisitions": o.acquisitions,
        "shared_acquisitions": o.shared,
        "contended": o.contended,
        "contention_ratio": ratio(o.contended, o.acquisitions),
        "wait_total_ns": o.wait_total_ns,
        "wait_max_ns": o.wait_max_ns,
        "hold_total_ns": o.hold_total_ns,
        "hold_max_ns": o.hold_max_ns,
        "lost_end_holds": o.lost_ends,
        "top": o.by_name.iter().take(top).map(|s| json!({
            "lock": callsite_json(c, s.key.lock),
            "instances": s.instances,
            "acquisitions": s.acquisitions,
            "shared_acquisitions": s.shared_acquisitions,
            "contended": s.contended,
            "contention_ratio": s.contention_ratio(),
            "wait_total_ns": s.wait_total_ns, "wait_max_ns": s.wait_max_ns,
            "hold_total_ns": s.hold_total_ns, "hold_max_ns": s.hold_max_ns,
            "sites": s.sites.iter().map(|&(site, waits, ns)| json!({
                "callsite": callsite_json(c, site), "waits": waits, "wait_ns": ns,
            })).collect::<Vec<_>>(),
            "waiters": s.waiters.iter().map(|&(thread, ns)| json!({
                "thread": thread, "wait_ns": ns,
            })).collect::<Vec<_>>(),
            "blockers": s.blockers.iter().map(|&(thread, ns)| json!({
                "thread": thread, "wait_ns": ns,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

// ── память ──────────────────────────────────────────────────────────────

/// Сколько строк памяти показывает `info` (колсайты, утечки).
const INFO_TOP_MEMORY: usize = 5;

/// Групп утечек в отчёте `info`/`stats` (таблица — первые `top`; итоги —
/// по всем группам, `leak_*_total`).
const MEMORY_LEAK_GROUPS: usize = 64;

/// Учёт памяти за окно (SPEC §5.6). `None` — записей памяти нет (тогда
/// `info`/`stats` о ней молчат).
fn memory_overview(c: &Capture, range: TimeRange) -> Option<MemoryReport> {
    if c.mem().is_empty() {
        return None;
    }
    Some(memory_report(
        c,
        &MemoryQuery {
            max_leak_groups: MEMORY_LEAK_GROUPS,
            ..MemoryQuery::new(range)
        },
    ))
}

/// Символизатор для стеков памяти (`--symbols`); без записей памяти —
/// `None`.
fn memory_symbols(c: &Capture, args: &SymbolArgs) -> Option<prof_symbols::Symbolizer> {
    if c.mem().is_empty() {
        return None;
    }
    args.symbolizer(c)
}

fn mem_site(c: &Capture, id: LocationId) -> String {
    if id.is_none() {
        "(outside zones)".to_owned()
    } else {
        name_of(c, id)
    }
}

/// Строка-итог: выделения, освобождения, живое, пик, пулы, утечки.
fn memory_line(c: &Capture, r: &MemoryReport) -> String {
    let s = &r.summary;
    let est = if s.sampled { "~" } else { "" };
    let mut line = format!(
        "{} allocations ({est}{}), {} frees ({est}{}), net {est}{}; live {est}{} at end, \
         peak {est}{}",
        s.allocs,
        fmt_bytes(s.alloc_bytes as f64),
        s.frees,
        fmt_bytes(s.free_bytes as f64),
        fmt_bytes(s.net() as f64),
        fmt_bytes(s.live_end as f64),
        s.peak.map_or_else(
            || "-".to_owned(),
            |p| format!("{} at {}", fmt_bytes(p.0 as f64), at(p.1, c.start_ns()))
        ),
    );
    let _ = write!(
        line,
        "; {} pool(s), {} leak group(s) ({est}{})",
        r.pools.len(),
        r.leak_groups_total,
        fmt_bytes(r.leak_bytes_total as f64)
    );
    if s.sampled {
        let _ = write!(
            line,
            "; sampled every ~{}",
            fmt_bytes(s.sample_bytes as f64)
        );
    }
    if s.uncertain.0 > 0 {
        let _ = write!(
            line,
            "; {} block(s) ({}) of unknown fate (restarted)",
            s.uncertain.0,
            fmt_bytes(s.uncertain.1 as f64)
        );
    }
    if s.lost.0 > 0 {
        let _ = write!(
            line,
            "; {} block(s) ({}) of unknown fate (events lost)",
            s.lost.0,
            fmt_bytes(s.lost.1 as f64)
        );
    }
    if s.unknown_frees + s.missed_frees > 0 {
        let _ = write!(
            line,
            "; {} free(s) without an allocation after start, {} lost free(s)",
            s.unknown_frees, s.missed_frees
        );
    }
    if s.pre_start_frees > 0 {
        let _ = write!(
            line,
            "; {} free(s) of blocks allocated before start",
            s.pre_start_frees
        );
    }
    if s.lost_frees > 0 {
        let _ = write!(line, "; {} free(s) after event loss", s.lost_frees);
    }
    line
}

/// Таблицы: колсайты по байтам, утечки, пулы (если их больше одного).
fn memory_tables(c: &Capture, r: &MemoryReport, top: usize, names: &Names<'_>, out: &mut String) {
    let rows = r.top_callsites(MemOrder::Bytes, top);
    if !rows.is_empty() {
        let _ = writeln!(
            out,
            "\nmemory by zone (top {} of {} by bytes)",
            rows.len(),
            r.callsites.len()
        );
        let mut t = Table::new(
            &[
                "zone",
                "allocs",
                "bytes",
                "frees",
                "net",
                "live",
                "max/frame",
            ],
            &[0],
        );
        for row in rows {
            t.row(vec![
                mem_site(c, row.callsite),
                row.allocs.to_string(),
                fmt_bytes(row.alloc_bytes as f64),
                row.frees.to_string(),
                fmt_bytes(row.net() as f64),
                fmt_bytes(row.live_bytes as f64),
                row.max_allocs_per_frame.to_string(),
            ]);
        }
        t.render(out, 2);
    }
    if !r.leaks.is_empty() {
        let _ = writeln!(
            out,
            "\nlive at end (top {} of {} groups, {} in {} blocks)",
            top.min(r.leaks.len()),
            r.leak_groups_total,
            fmt_bytes(r.leak_bytes_total as f64),
            r.leak_count_total
        );
        let mut t = Table::new(&["bytes", "blocks", "zone", "pool", "stack"], &[2, 3, 4]);
        for g in r.leaks.iter().take(top) {
            t.row(vec![
                fmt_bytes(g.bytes as f64),
                g.count.to_string(),
                mem_site(c, g.callsite),
                pool_name(c, g.pool),
                if g.stack == 0 {
                    "-".to_owned()
                } else {
                    callstack_text_with(c, g.stack, 3, names)
                },
            ]);
        }
        t.render(out, 2);
    }
    if r.pools.len() > 1 {
        out.push_str("\npools\n");
        let mut t = Table::new(&["pool", "live", "peak", "allocs", "frees"], &[0]);
        for p in &r.pools {
            t.row(vec![
                pool_name(c, p.pool),
                fmt_bytes(p.live_end as f64),
                p.peak
                    .map_or_else(|| "-".to_owned(), |x| fmt_bytes(x.0 as f64)),
                p.allocs.to_string(),
                p.frees.to_string(),
            ]);
        }
        t.render(out, 2);
    }
}

fn memory_json(
    c: &Capture,
    r: &MemoryReport,
    top: usize,
    sym: Option<&prof_symbols::Symbolizer>,
) -> Value {
    let names = Names::new(c, sym);
    let s = &r.summary;
    let peak = |p: Option<(u64, u64)>| p.map(|(bytes, ns)| json!({ "bytes": bytes, "at_ns": ns }));
    json!({
        "allocs": s.allocs, "frees": s.frees, "reallocs": s.reallocs,
        "alloc_bytes": s.alloc_bytes, "free_bytes": s.free_bytes, "net_bytes": s.net(),
        "live_start_bytes": s.live_start, "live_end_bytes": s.live_end,
        "peak": peak(s.peak), "peak_all": peak(s.peak_all),
        "sampled": s.sampled, "sample_bytes": s.sample_bytes,
        "uncertain": { "blocks": s.uncertain.0, "bytes": s.uncertain.1 },
        "lost": { "blocks": s.lost.0, "bytes": s.lost.1 },
        "unknown_frees": s.unknown_frees, "pre_start_frees": s.pre_start_frees,
        "missed_frees": s.missed_frees,
        "lost_frees": s.lost_frees,
        "leak_groups_total": r.leak_groups_total,
        "leak_bytes_total": r.leak_bytes_total,
        "leak_count_total": r.leak_count_total,
        "churn": {
            "frames": r.churn.frames, "mean_allocs": r.churn.mean_allocs,
            "p95_allocs": r.churn.p95_allocs, "max_allocs": r.churn.max_allocs,
            "mean_bytes": r.churn.mean_bytes, "max_bytes": r.churn.max_bytes,
        },
        "growth": r.growth.as_ref().map(|g| json!({
            "frames": g.frames, "retained_bytes": g.retained, "rising_frames": g.rising_frames,
            "floor_min_bytes": g.floor_min, "floor_end_bytes": g.floor_end,
        })),
        "top_callsites": r.top_callsites(MemOrder::Bytes, top).iter().map(|x| json!({
            "callsite": callsite_json(c, x.callsite),
            "allocs": x.allocs, "alloc_bytes": x.alloc_bytes,
            "frees": x.frees, "free_bytes": x.free_bytes, "net_bytes": x.net(),
            "live": x.live, "live_bytes": x.live_bytes,
            "max_allocs_per_frame": x.max_allocs_per_frame,
        })).collect::<Vec<_>>(),
        "leaks": r.leaks.iter().take(top).map(|g| json!({
            "bytes": g.bytes, "blocks": g.count, "callsite": callsite_json(c, g.callsite),
            "pool": pool_name(c, g.pool), "stack": g.stack,
            "frames": c.mem().callstack(g.stack).map(|f| f.iter().map(|a| format!("0x{a:X}")).collect::<Vec<_>>()),
            "where": callstack_text_with(c, g.stack, 8, &names),
            "symbolized": sym.and_then(|sym| symbolized_json(c, sym, g.stack)),
            "oldest_ns": g.oldest_ns, "newest_ns": g.newest_ns,
        })).collect::<Vec<_>>(),
        "pools": r.pools.iter().map(|p| json!({
            "pool": pool_name(c, p.pool), "id": p.pool,
            "live_start_bytes": p.live_start, "live_end_bytes": p.live_end,
            "peak": peak(p.peak), "allocs": p.allocs, "frees": p.frees,
        })).collect::<Vec<_>>(),
        "sizes": r.sizes.buckets().map(|(lo, hi, n, bytes)| json!({
            "from": lo, "to": hi, "allocs": n, "bytes": bytes,
        })).collect::<Vec<_>>(),
    })
}

// ── info ────────────────────────────────────────────────────────────────

/// Строка `recording`: настройки записи и то, что намеренно не пишется
/// (SPEC §4.6). `None` — производитель ничего не ограничивал.
fn recording_line(c: &Capture) -> Option<String> {
    let settings = c.recording_settings();
    let (off, sampled) = restricted_counts(c);
    let filtered = c.filtered_zones_total();
    let mut parts = Vec::new();
    if let Some(s) = settings {
        if s.min_zone_ns > 0 {
            parts.push(format!("min zone {}", fmt_ns(s.min_zone_ns as f64)));
        }
        if s.on_demand {
            parts.push("on demand".to_owned());
        }
        if s.auto_mute.is_some() {
            parts.push("auto-mute".to_owned());
        }
    }
    if off + sampled > 0 {
        parts.push(format!("{off} callsite(s) off, {sampled} sampled"));
    }
    if filtered.count > 0 {
        parts.push(format!(
            "{} short zone(s) filtered ({})",
            filtered.count,
            fmt_ns(filtered.total_ns as f64)
        ));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

fn restricted_counts(c: &Capture) -> (usize, usize) {
    c.restricted_callsites()
        .fold((0, 0), |(off, sampled), (_, ctl)| match ctl.state {
            prof_core::CallsiteState::Off => (off + 1, sampled),
            prof_core::CallsiteState::Sampled(_) => (off, sampled + 1),
            prof_core::CallsiteState::On => (off, sampled),
        })
}

fn recording_json(c: &Capture) -> Value {
    let settings = c.recording_settings();
    let filtered = c.filtered_zones_total();
    let mut restricted: Vec<_> = c.restricted_callsites().collect();
    restricted.sort_by_key(|(id, _)| id.raw());
    json!({
        "min_zone_ns": settings.map(|s| s.min_zone_ns),
        "on_demand": settings.map(|s| s.on_demand),
        "auto_mute": settings.map(|s| s.auto_mute.is_some()),
        "restricted": restricted.iter().map(|(id, ctl)| json!({
            "callsite": callsite_json(c, *id),
            "state": match ctl.state {
                prof_core::CallsiteState::Off => "off".to_owned(),
                prof_core::CallsiteState::Sampled(n) => format!("sampled 1/{n}"),
                prof_core::CallsiteState::On => "on".to_owned(),
            },
            "reason": format!("{:?}", ctl.reason).to_lowercase(),
            "since_ns": ctl.since_ns, "rate": ctl.rate, "mean_ns": ctl.mean_ns,
        })).collect::<Vec<_>>(),
        "filtered_zones": { "count": filtered.count, "total_ns": filtered.total_ns },
    })
}

pub(crate) fn info(path: &Path, as_json: bool, symbols: &SymbolArgs) -> Result<Output, Fail> {
    let (c, size) = load::capture(path)?;
    let sym = memory_symbols(&c, symbols);
    let header = c.info().cloned().unwrap_or_default();
    let usage = thread_usage(&c, TimeRange::all());
    let loss = data_loss(&c);
    let oh = overhead(&c, &OverheadOptions::default());
    let frame_options = FrameOptions {
        culprits: 0,
        ..FrameOptions::default()
    };
    let frames: Vec<FrameAnalysis> = c
        .frame_sets()
        .iter()
        .map(|s| analyze_frames(&c, s, &frame_options))
        .collect();
    let callsites = c.history_stats(StatsOrder::Location).len();
    let messages: usize = c.lanes().map(|l| l.messages().len()).sum();
    let span = c.time_range();
    let locks = lock_overview(&c, TimeRange::all());
    let memory = memory_overview(&c, TimeRange::all());
    if as_json {
        let mut v = json!({
            "file": path.display().to_string(),
            "bytes": size,
            "app": {
                "name": header.app_name, "version": header.app_version, "info": header.app_info,
                "extra_info": c.app_info(), "pid": header.pid, "exe": header.exe_path,
                "cmdline": header.cmdline,
            },
            "system": {
                "host": header.host, "os": header.os, "cpu": header.cpu_brand,
                "logical_cores": header.logical_cores,
            },
            "clock": {
                "kind": format!("{:?}", header.clock).to_lowercase(),
                "ns_per_tick": header.ns_per_tick, "invariant_tsc": header.invariant_tsc,
                "calibration_points": c.clock_calibration().len(),
            },
            "span_ns": span.len(),
            "zones": c.zone_count(),
            "callsites": callsites,
            "max_depth": c.max_depth(),
            "messages": messages,
            "series": c.series().len(),
            "annotations": c.annotations().len(),
            "frame_sets": frames.iter().map(|f| json!({
                "name": f.name, "discontinuous": f.discontinuous, "frames": f.stats.count,
                "mean_ns": f.stats.mean_ns, "median_ns": f.stats.median_ns,
                "p95_ns": f.stats.p95_ns, "p99_ns": f.stats.p99_ns, "max_ns": f.stats.max_ns,
                "hitches": f.hitches.len(),
            })).collect::<Vec<_>>(),
            "threads": usage.iter().map(|u| json!({
                "id": u.thread_id, "name": u.name, "zones": u.zones, "busy_ns": u.busy_ns,
                "utilization": u.utilization, "dropped_events": u.dropped_events,
                "exited": u.exited,
            })).collect::<Vec<_>>(),
            "integrity": {
                "complete": loss.is_complete(), "dropped_events": loss.dropped_events,
                "drop_ratio": loss.drop_ratio, "gaps": loss.gaps,
                "lost_blocks": loss.lost_blocks, "malformed_records": loss.malformed_records,
                "orphan_zones": loss.orphan_zones, "unmatched_ends": loss.unmatched_ends,
            },
            "recording": recording_json(&c),
            "overhead": {
                "zone_pair_ns": oh.zone_pair_ns,
                "source": format!("{:?}", oh.source).to_lowercase(),
                "estimated_ns": oh.estimated_ns, "share_of_busy": oh.share_of_busy,
                "flagged": oh.flagged().map(|x| json!({
                    "callsite": callsite_json(&c, x.location), "count": x.count,
                    "mean_ns": x.mean_ns, "estimated_ns": x.estimated_ns,
                    "share_of_parent": x.share_of_parent,
                    "flag": format!("{:?}", x.flag),
                })).collect::<Vec<_>>(),
            },
        });
        if let Some(o) = &locks {
            v["locks"] = locks_json(&c, o, INFO_TOP_LOCKS);
        }
        if let Some(r) = &memory {
            v["memory"] = memory_json(&c, r, INFO_TOP_MEMORY, sym.as_ref());
            if let Some(sym) = &sym {
                v["symbols"] = crate::symbols::symbols_json(sym);
            }
        }
        return Ok(Output::ok(to_json(&v)));
    }
    let mut out = String::new();
    kv(
        &mut out,
        "file",
        format!("{} ({})", path.display(), bytes(size)),
    );
    let app = [header.app_name.as_ref(), header.app_version.as_ref()]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    kv(
        &mut out,
        "app",
        format!(
            "{} (pid {})",
            if app.is_empty() { "?" } else { &app },
            header.pid
        ),
    );
    for line in std::iter::once(header.app_info.as_ref())
        .chain(c.app_info().iter().map(String::as_str))
        .filter(|s| !s.is_empty())
    {
        kv(&mut out, "info", line);
    }
    let system = [
        header.host.as_ref(),
        header.os.as_ref(),
        header.cpu_brand.as_ref(),
    ]
    .iter()
    .filter(|s| !s.is_empty())
    .copied()
    .collect::<Vec<_>>()
    .join(", ");
    kv(
        &mut out,
        "system",
        format!(
            "{}{} logical cores",
            if system.is_empty() {
                String::new()
            } else {
                format!("{system}, ")
            },
            header.logical_cores
        ),
    );
    kv(
        &mut out,
        "clock",
        format!(
            "{}, {:.3} ns/tick{}",
            format!("{:?}", header.clock).to_lowercase(),
            header.ns_per_tick,
            if c.clock_calibration().is_empty() {
                String::new()
            } else {
                format!(", {} calibration points", c.clock_calibration().len())
            }
        ),
    );
    let oh_line = match oh.source {
        PairSource::Unknown => "zone pair cost not calibrated".to_owned(),
        _ => format!(
            "zone pair {:.1} ns; instrumentation ~{} of busy time ({}), {} flagged callsite(s)",
            oh.zone_pair_ns,
            pct(oh.share_of_busy),
            fmt_ns(oh.estimated_ns),
            oh.flagged().count()
        ),
    };
    kv(&mut out, "overhead", oh_line);
    kv(&mut out, "span", fmt_ns(span.len() as f64));
    kv(
        &mut out,
        "zones",
        format!(
            "{} in {} threads, {callsites} zone callsites, max depth {}",
            c.zone_count(),
            usage.len(),
            c.max_depth()
        ),
    );
    kv(
        &mut out,
        "other",
        format!(
            "{messages} messages, {} series, {} annotations",
            c.series().len(),
            c.annotations().len()
        ),
    );
    let integrity = if loss.is_complete() {
        "complete".to_owned()
    } else {
        format!(
            "INCOMPLETE: {} events dropped ({:.3} %), {} gap(s), {} lost block(s), {} malformed, {} orphan zone(s)",
            loss.dropped_events,
            loss.drop_ratio * 100.0,
            loss.gaps,
            loss.lost_blocks,
            loss.malformed_records,
            loss.orphan_zones
        )
    };
    kv(&mut out, "integrity", integrity);
    if let Some(line) = recording_line(&c) {
        kv(&mut out, "recording", line);
    }
    if let Some(o) = &locks {
        kv(&mut out, "locks", locks_line(o));
    }
    if let Some(r) = &memory {
        kv(&mut out, "memory", memory_line(&c, r));
    }
    if let Some(sym) = &sym {
        kv(&mut out, "symbols", symbols_line(sym));
    }
    if !frames.is_empty() {
        out.push_str("\nframe sets\n");
        let mut t = Table::new(
            &[
                "name", "kind", "frames", "mean", "p50", "p95", "p99", "max", "hitches",
            ],
            &[1],
        );
        for f in &frames {
            t.row(vec![
                f.name.clone(),
                if f.discontinuous {
                    "discontinuous"
                } else {
                    "continuous"
                }
                .into(),
                f.stats.count.to_string(),
                fmt_ns(f.stats.mean_ns),
                fmt_ns(f.stats.median_ns as f64),
                fmt_ns(f.stats.p95_ns as f64),
                fmt_ns(f.stats.p99_ns as f64),
                fmt_ns(f.stats.max_ns as f64),
                f.hitches.len().to_string(),
            ]);
        }
        t.render(&mut out, 2);
    }
    out.push_str("\nthreads\n");
    let mut t = Table::new(
        &["id", "name", "zones", "busy", "util", "dropped", "state"],
        &[1, 6],
    );
    for u in &usage {
        t.row(vec![
            u.thread_id.to_string(),
            u.name.clone(),
            u.zones.to_string(),
            fmt_ns(u.busy_ns as f64),
            pct(u.utilization),
            u.dropped_events.to_string(),
            if u.exited { "exited" } else { "alive" }.into(),
        ]);
    }
    // Первая колонка — числа: выравниваем её по правому краю вручную нельзя,
    // таблица держит первую колонку слева — для id это нормально.
    t.render(&mut out, 2);
    if let Some(o) = &locks {
        locks_table(&c, o, INFO_TOP_LOCKS, &mut out);
    }
    if let Some(r) = &memory {
        memory_tables(
            &c,
            r,
            INFO_TOP_MEMORY,
            &Names::new(&c, sym.as_ref()),
            &mut out,
        );
    }
    Ok(Output::ok(out))
}

// ── stats ───────────────────────────────────────────────────────────────

pub(crate) struct StatsArgs {
    pub file: PathBuf,
    pub top: usize,
    pub thread: bool,
    pub sort: SortBy,
    pub frame: String,
    pub range: Option<String>,
    pub json: bool,
    pub symbols: SymbolArgs,
}

/// Окно `START..END` в мс от начала захвата.
fn parse_range(c: &Capture, spec: Option<&str>) -> Result<TimeRange, Fail> {
    let Some(spec) = spec else {
        return Ok(TimeRange::all());
    };
    let (a, b) = spec
        .split_once("..")
        .ok_or_else(|| Fail::input(format!("--range {spec}: expected START..END (ms)")))?;
    let ms = |s: &str, default: u64| -> Result<u64, Fail> {
        if s.trim().is_empty() {
            return Ok(default);
        }
        let v: f64 = s
            .trim()
            .parse()
            .map_err(|_| Fail::input(format!("--range {spec}: bad number '{s}'")))?;
        if !v.is_finite() || v < 0.0 {
            return Err(Fail::input(format!("--range {spec}: bad number '{s}'")));
        }
        Ok(c.start_ns() + (v * 1e6).round() as u64)
    };
    let range = TimeRange::new(ms(a, c.start_ns())?, ms(b, c.end_ns().saturating_add(1))?);
    if range.is_empty() {
        return Err(Fail::input(format!("--range {spec}: empty window")));
    }
    Ok(range)
}

fn sort_stats(stats: &mut [ScopeStats], by: SortBy) {
    let key = |s: &ScopeStats| match by {
        SortBy::SelfTime => s.self_ns,
        SortBy::Total => s.total_ns,
        SortBy::Count => s.count,
        SortBy::Mean => s.mean_ns(),
        SortBy::P95 => s.p95_ns,
        SortBy::Max => s.max_ns,
    };
    stats.sort_by(|a, b| key(b).cmp(&key(a)).then(a.location.cmp(&b.location)));
}

fn stats_table(
    c: &Capture,
    stats: &[ScopeStats],
    top: usize,
    calls: &HashMap<LocationId, f64>,
    out: &mut String,
) {
    let self_sum: u64 = stats.iter().map(|s| s.self_ns).sum();
    let with_frames = !calls.is_empty();
    let mut headers = vec![
        "name", "count", "total", "self", "self%", "mean", "p50", "p95", "p99", "max",
    ];
    if with_frames {
        headers.push("calls/frame");
    }
    let mut t = Table::new(&headers, &[]);
    for s in stats.iter().take(top) {
        let mut row = vec![
            name_of(c, s.location),
            s.count.to_string(),
            fmt_ns(s.total_ns as f64),
            fmt_ns(s.self_ns as f64),
            pct(if self_sum == 0 {
                0.0
            } else {
                s.self_ns as f64 / self_sum as f64
            }),
            fmt_ns(s.mean_ns() as f64),
            fmt_ns(s.p50_ns as f64),
            fmt_ns(s.p95_ns as f64),
            fmt_ns(s.p99_ns as f64),
            fmt_ns(s.max_ns as f64),
        ];
        if with_frames {
            row.push(
                calls
                    .get(&s.location)
                    .map_or_else(|| "0".into(), |v| format!("{v:.1}")),
            );
        }
        t.row(row);
    }
    t.render(out, 2);
    if stats.len() > top {
        let _ = writeln!(out, "  … {} more", stats.len() - top);
    }
}

fn stats_json(
    c: &Capture,
    stats: &[ScopeStats],
    top: usize,
    calls: &HashMap<LocationId, f64>,
) -> Value {
    Value::Array(
        stats
            .iter()
            .take(top)
            .map(|s| {
                json!({
                    "callsite": callsite_json(c, s.location),
                    "count": s.count, "total_ns": s.total_ns, "self_ns": s.self_ns,
                    "mean_ns": s.mean_ns(), "min_ns": s.min_ns, "p50_ns": s.p50_ns,
                    "p90_ns": s.p90_ns, "p95_ns": s.p95_ns, "p99_ns": s.p99_ns,
                    "max_ns": s.max_ns, "stddev_ns": s.stddev_ns,
                    "calls_per_frame": calls.get(&s.location),
                })
            })
            .collect(),
    )
}

pub(crate) fn stats(a: &StatsArgs) -> Result<Output, Fail> {
    let (c, _) = load::capture(&a.file)?;
    let range = parse_range(&c, a.range.as_deref())?;
    let set = resolve_frame_set(&c, &a.frame);
    let calls_for = |thread: Option<u32>| -> HashMap<LocationId, f64> {
        set.filter(|s| !s.is_empty())
            .map_or_else(HashMap::new, |s| {
                per_frame_stats(&FrameTable::build_filtered(&c, s, thread))
                    .into_iter()
                    .map(|p| (p.location, p.calls_mean))
                    .collect()
            })
    };
    let query = |thread: Option<u32>| {
        let mut q = StatsQuery::new(range);
        q.thread = thread;
        q.order = StatsOrder::Location;
        let mut out = Vec::new();
        c.stats_into(&q, &mut StatsScratch::new(), &mut out);
        sort_stats(&mut out, a.sort);
        out
    };
    let window = if a.range.is_some() {
        format!(
            "window {} .. {}",
            at(range.start_ns, c.start_ns()),
            at(range.end_ns.min(c.end_ns()), c.start_ns())
        )
    } else {
        "whole capture".to_owned()
    };
    let locks = lock_overview(&c, range);
    let memory = memory_overview(&c, range);
    let sym = memory_symbols(&c, &a.symbols);
    if a.json {
        let mut v = if a.thread {
            json!({
                "file": a.file.display().to_string(),
                "window": { "start_ns": range.start_ns, "end_ns": range.end_ns.min(c.end_ns()) },
                "threads": c.lanes().map(|l| {
                    let s = query(Some(l.thread_id()));
                    json!({
                        "id": l.thread_id(), "name": l.name(),
                        "callsites": stats_json(&c, &s, a.top, &calls_for(Some(l.thread_id()))),
                    })
                }).collect::<Vec<_>>(),
            })
        } else {
            let s = query(None);
            json!({
                "file": a.file.display().to_string(),
                "window": { "start_ns": range.start_ns, "end_ns": range.end_ns.min(c.end_ns()) },
                "zones": c.zone_count(),
                "callsites": stats_json(&c, &s, a.top, &calls_for(None)),
            })
        };
        if let Some(o) = &locks {
            v["locks"] = locks_json(&c, o, a.top);
        }
        if let Some(r) = &memory {
            v["memory"] = memory_json(&c, r, a.top, sym.as_ref());
            if let Some(sym) = &sym {
                v["symbols"] = crate::symbols::symbols_json(sym);
            }
        }
        return Ok(Output::ok(to_json(&v)));
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{}: {} zones, {} threads, {window}, sorted by {}{}",
        a.file.display(),
        c.zone_count(),
        c.lanes().len(),
        match a.sort {
            SortBy::SelfTime => "self",
            SortBy::Total => "total",
            SortBy::Count => "count",
            SortBy::Mean => "mean",
            SortBy::P95 => "p95",
            SortBy::Max => "max",
        },
        set.map(|s| format!(", calls/frame of '{}'", frame_set_name(&c, s)))
            .unwrap_or_default()
    );
    if a.thread {
        for l in c.lanes() {
            let s = query(Some(l.thread_id()));
            if s.is_empty() {
                continue;
            }
            let _ = writeln!(out, "\nthread {} '{}'", l.thread_id(), l.name());
            stats_table(&c, &s, a.top, &calls_for(Some(l.thread_id())), &mut out);
        }
    } else {
        out.push('\n');
        stats_table(&c, &query(None), a.top, &calls_for(None), &mut out);
    }
    if let Some(o) = &locks {
        let _ = writeln!(out, "\nlocks: {}", locks_line(o));
        locks_table(&c, o, a.top, &mut out);
    }
    if let Some(r) = &memory {
        let _ = writeln!(out, "\nmemory: {}", memory_line(&c, r));
        if let Some(sym) = &sym {
            let _ = writeln!(out, "symbols: {}", symbols_line(sym));
        }
        memory_tables(&c, r, a.top, &Names::new(&c, sym.as_ref()), &mut out);
    }
    Ok(Output::ok(out))
}

// ── hitches ─────────────────────────────────────────────────────────────

pub(crate) struct HitchArgs {
    pub file: PathBuf,
    pub frame: String,
    pub budget_ms: Option<f64>,
    pub k: f64,
    pub window: usize,
    pub top: usize,
    pub culprits: usize,
    pub json: bool,
}

pub(crate) fn hitches(a: &HitchArgs) -> Result<Output, Fail> {
    let (c, _) = load::capture(&a.file)?;
    let Some(set) = resolve_frame_set(&c, &a.frame) else {
        return Err(Fail::input(format!(
            "{}: no frame set '{}' (sets: {})",
            a.file.display(),
            a.frame,
            c.frame_sets()
                .iter()
                .map(|s| frame_set_name(&c, s))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    };
    if a.budget_ms.is_some_and(|b| !b.is_finite() || b < 0.0) || !a.k.is_finite() {
        return Err(Fail::input(
            "--budget-ms and --k must be finite, non-negative",
        ));
    }
    let options = FrameOptions {
        budget_ns: a.budget_ms.map(|ms| (ms * 1e6).round() as u64),
        hitch_factor: a.k,
        median_window: a.window,
        worst: a.top,
        culprits: a.culprits,
        max_detailed_hitches: a.top.max(1),
        ..FrameOptions::default()
    };
    let fa = analyze_frames(&c, set, &options);
    let mut shown: Vec<&prof_core::analysis::Hitch> = fa.hitches.iter().collect();
    shown.sort_by_key(|h| std::cmp::Reverse(h.duration_ns));
    shown.truncate(a.top);
    let start = c.start_ns();
    if a.json {
        let v = json!({
            "file": a.file.display().to_string(),
            "frame_set": fa.name,
            "discontinuous": fa.discontinuous,
            "budget_ns": fa.budget_ns,
            "hitch_factor": a.k,
            "median_window": a.window,
            "stats": {
                "frames": fa.stats.count, "mean_ns": fa.stats.mean_ns,
                "median_ns": fa.stats.median_ns, "p90_ns": fa.stats.p90_ns,
                "p95_ns": fa.stats.p95_ns, "p99_ns": fa.stats.p99_ns,
                "min_ns": fa.stats.min_ns, "max_ns": fa.stats.max_ns,
                "stddev_ns": fa.stats.stddev_ns, "jitter_ns": fa.stats.jitter_ns,
                "fps_mean": fa.stats.fps_mean,
            },
            "hitch_count": fa.hitches.len(),
            "over_budget": fa.over_budget,
            "hitches": shown.iter().map(|h| json!({
                "frame": h.frame, "number": h.number,
                "start_ns": h.range.start_ns, "end_ns": h.range.end_ns,
                "duration_ns": h.duration_ns, "rolling_median_ns": h.rolling_median_ns,
                "ratio": h.ratio(), "over_budget": h.over_budget, "over_median": h.over_median,
                "culprits": h.culprits.iter().map(|x| json!({
                    "callsite": callsite_json(&c, x.location),
                    "self_ns": x.self_ns, "typical_self_ns": x.typical_self_ns,
                    "excess_ns": x.excess_ns, "total_ns": x.total_ns,
                    "typical_total_ns": x.typical_total_ns, "count": x.count,
                    "typical_count": x.typical_count, "share_of_excess": x.share_of_excess,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "worst_frames": fa.worst.iter().map(|&i| json!({
                "frame": i, "number": set.frame_number(i), "duration_ns": fa.durations[i],
            })).collect::<Vec<_>>(),
        });
        return Ok(Output::ok(to_json(&v)));
    }
    let mut out = String::new();
    let s = &fa.stats;
    let _ = writeln!(
        out,
        "frame set '{}' ({}): {} frames, mean {} ({:.1} fps), median {}, p95 {}, p99 {}, max {}, jitter {}",
        fa.name,
        if fa.discontinuous {
            "discontinuous"
        } else {
            "continuous"
        },
        s.count,
        fmt_ns(s.mean_ns),
        s.fps_mean,
        fmt_ns(s.median_ns as f64),
        fmt_ns(s.p95_ns as f64),
        fmt_ns(s.p99_ns as f64),
        fmt_ns(s.max_ns as f64),
        fmt_ns(s.jitter_ns),
    );
    let _ = writeln!(
        out,
        "hitch: {}> {:.1}x rolling median of {} previous frames",
        fa.budget_ns
            .map(|b| format!("> budget {} or ", fmt_ns(b as f64)))
            .unwrap_or_default(),
        a.k,
        a.window
    );
    let _ = writeln!(
        out,
        "{} hitch(es) ({}){}",
        fa.hitches.len(),
        pct(fa.hitch_ratio()),
        fa.budget_ns
            .map(|_| format!(", {} frame(s) over budget", fa.over_budget))
            .unwrap_or_default()
    );
    if shown.is_empty() {
        out.push_str("\nworst frames\n");
        let mut t = Table::new(&["frame", "start", "duration"], &[]);
        for &i in &fa.worst {
            let r = set.frame(i).unwrap_or(TimeRange::new(0, 0));
            t.row(vec![
                format!("#{}", set.frame_number(i)),
                at(r.start_ns, start),
                fmt_ns(fa.durations[i] as f64),
            ]);
        }
        t.render(&mut out, 2);
        return Ok(Output::ok(out));
    }
    for h in &shown {
        let _ = writeln!(
            out,
            "\nframe #{} at {}: {} ({:.2}x median {}){}",
            h.number,
            at(h.range.start_ns, start),
            fmt_ns(h.duration_ns as f64),
            h.ratio(),
            fmt_ns(h.rolling_median_ns as f64),
            if h.over_budget { ", over budget" } else { "" }
        );
        if h.culprits.is_empty() {
            out.push_str("  (no callsite above its typical time)\n");
            continue;
        }
        let mut t = Table::new(
            &[
                "culprit", "excess", "self", "typical", "total", "typical", "calls", "typical",
            ],
            &[],
        );
        for x in &h.culprits {
            t.row(vec![
                name_of(&c, x.location),
                signed_ns(x.excess_ns as f64),
                fmt_ns(x.self_ns as f64),
                fmt_ns(x.typical_self_ns as f64),
                fmt_ns(x.total_ns as f64),
                fmt_ns(x.typical_total_ns as f64),
                x.count.to_string(),
                x.typical_count.to_string(),
            ]);
        }
        t.render(&mut out, 2);
    }
    if fa.hitches.len() > shown.len() {
        let _ = writeln!(out, "\n… {} more hitch(es)", fa.hitches.len() - shown.len());
    }
    Ok(Output::ok(out))
}

// ── find ────────────────────────────────────────────────────────────────

pub(crate) struct FindArgs {
    pub file: PathBuf,
    pub name: String,
    pub contains: bool,
    pub thread: Option<u32>,
    pub group: Option<Group>,
    pub top: usize,
    pub json: bool,
}

fn group_label(c: &Capture, key: &GroupKey) -> String {
    match key {
        GroupKey::Thread(t) => c
            .lane(*t)
            .map_or_else(|| format!("thread {t}"), |l| format!("{} ({t})", l.name())),
        GroupKey::Parent(None) => "(root)".to_owned(),
        GroupKey::Parent(Some(p)) | GroupKey::Callsite(p) => name_of(c, *p),
        GroupKey::Text(t) if t.is_empty() => "(no text)".to_owned(),
        GroupKey::Text(t) => t.clone(),
    }
}

pub(crate) fn find(a: &FindArgs) -> Result<Output, Fail> {
    let (c, _) = load::capture(&a.file)?;
    let matcher = if a.contains {
        ZoneMatcher::NameContains(a.name.clone())
    } else {
        ZoneMatcher::Name(a.name.clone())
    };
    let r = find_zones(
        &c,
        &FindQuery {
            thread: a.thread,
            ..FindQuery::new(matcher)
        },
    );
    let groups = a.group.map(|g| {
        r.group_by(
            &c,
            match g {
                Group::Thread => GroupBy::Thread,
                Group::Parent => GroupBy::Parent,
                Group::Text => GroupBy::Text,
                Group::Callsite => GroupBy::Callsite,
            },
        )
    });
    let longest = r.longest(a.top);
    let start = c.start_ns();
    let s = &r.summary;
    if a.json {
        let v = json!({
            "file": a.file.display().to_string(),
            "query": a.name, "contains": a.contains, "thread": a.thread,
            "summary": {
                "count": s.count, "total_ns": s.total_ns, "self_ns": s.self_ns,
                "min_ns": s.min_ns, "max_ns": s.max_ns, "mean_ns": s.mean_ns,
                "stddev_ns": s.stddev_ns, "p50_ns": s.p50_ns, "p90_ns": s.p90_ns,
                "p95_ns": s.p95_ns, "p99_ns": s.p99_ns,
            },
            "histogram": r.histogram.buckets().map(|(lo, w, n)| json!({
                "low_ns": lo, "width_ns": w, "count": n,
            })).collect::<Vec<_>>(),
            "groups": groups.as_ref().map(|g| g.iter().map(|x| json!({
                "key": group_label(&c, &x.key), "count": x.count,
                "total_ns": x.total_ns, "max_ns": x.max_ns,
            })).collect::<Vec<_>>()),
            "longest": longest.iter().map(|&i| {
                let h = &r.hits[i];
                json!({
                    "callsite": callsite_json(&c, h.location),
                    "thread": h.zone.thread_id, "depth": h.zone.depth,
                    "start_ns": h.zone.start_ns, "duration_ns": h.duration_ns,
                    "self_ns": h.self_ns,
                })
            }).collect::<Vec<_>>(),
        });
        return Ok(Output::ok(to_json(&v)));
    }
    let mut out = String::new();
    if r.hits.is_empty() {
        let _ = writeln!(
            out,
            "{}: no zones match {}'{}'",
            a.file.display(),
            if a.contains { "*" } else { "" },
            a.name
        );
        return Ok(Output::ok(out));
    }
    let _ = writeln!(
        out,
        "{}: {} instance(s) of {}'{}', total {}, self {}",
        a.file.display(),
        s.count,
        if a.contains { "*" } else { "" },
        a.name,
        fmt_ns(s.total_ns as f64),
        fmt_ns(s.self_ns as f64)
    );
    let _ = writeln!(
        out,
        "min {}  mean {}  p50 {}  p90 {}  p95 {}  p99 {}  max {}  stddev {}",
        fmt_ns(s.min_ns as f64),
        fmt_ns(s.mean_ns),
        fmt_ns(s.p50_ns as f64),
        fmt_ns(s.p90_ns as f64),
        fmt_ns(s.p95_ns as f64),
        fmt_ns(s.p99_ns as f64),
        fmt_ns(s.max_ns as f64),
        fmt_ns(s.stddev_ns as f64)
    );
    out.push_str("\nhistogram (log buckets)\n");
    let buckets: Vec<(u64, u64, u32)> = r.histogram.buckets().collect();
    // Не больше 24 строк: соседние корзины сливаются.
    let per = buckets.len().div_ceil(24).max(1);
    let merged: Vec<(u64, u64, u64)> = buckets
        .chunks(per)
        .map(|ch| {
            let lo = ch[0].0;
            let last = ch[ch.len() - 1];
            (lo, last.0 + last.1, ch.iter().map(|b| u64::from(b.2)).sum())
        })
        .collect();
    let peak = merged.iter().map(|b| b.2).max().unwrap_or(0);
    let mut t = Table::new(&["from", "to", "count", ""], &[3]);
    for (lo, hi, n) in merged {
        t.row(vec![
            fmt_ns(lo as f64),
            fmt_ns(hi as f64),
            n.to_string(),
            bar(n, peak, 40),
        ]);
    }
    t.render(&mut out, 2);
    if let Some(groups) = &groups {
        out.push_str("\ngroups\n");
        let mut t = Table::new(&["group", "count", "total", "max"], &[]);
        for g in groups.iter().take(a.top.max(1)) {
            t.row(vec![
                group_label(&c, &g.key),
                g.count.to_string(),
                fmt_ns(g.total_ns as f64),
                fmt_ns(g.max_ns as f64),
            ]);
        }
        t.render(&mut out, 2);
    }
    if !longest.is_empty() {
        out.push_str("\nlongest\n");
        let mut t = Table::new(
            &["zone", "thread", "depth", "start", "duration", "self"],
            &[],
        );
        for &i in &longest {
            let h = &r.hits[i];
            t.row(vec![
                name_of(&c, h.location),
                h.zone.thread_id.to_string(),
                h.zone.depth.to_string(),
                at(h.zone.start_ns, start),
                fmt_ns(h.duration_ns as f64),
                fmt_ns(h.self_ns as f64),
            ]);
        }
        t.render(&mut out, 2);
    }
    Ok(Output::ok(out))
}

// ── diff ────────────────────────────────────────────────────────────────

pub(crate) struct DiffArgs {
    pub base: PathBuf,
    pub new: PathBuf,
    pub top: usize,
    pub all: bool,
    pub rel: f64,
    pub min_abs_us: f64,
    pub sigma: f64,
    pub metric: Metric,
    pub frame: String,
    pub fail_on_regression: bool,
    pub json: bool,
}

fn verdict_label(r: &DiffRow) -> &'static str {
    use prof_core::analysis::Verdict;
    match r.verdict {
        Verdict::Regression => "REGRESSION",
        Verdict::Improvement => "improvement",
        Verdict::Unchanged => "",
        Verdict::Added if r.significant => "NEW",
        Verdict::Added => "new",
        Verdict::Removed => "removed",
    }
}

fn rel_label(r: &DiffRow) -> String {
    if r.rel.is_finite() {
        format!("{:+.1} %", r.rel * 100.0)
    } else {
        "new".to_owned()
    }
}

fn z_label(z: f64) -> String {
    if z.is_finite() {
        format!("{z:.1}")
    } else if z > 0.0 {
        "inf".into()
    } else if z < 0.0 {
        "-inf".into()
    } else {
        "0".into()
    }
}

fn diff_table<'a>(rows: impl Iterator<Item = &'a DiffRow>, top: usize, out: &mut String) {
    let mut t = Table::new(
        &[
            "name", "base", "new", "delta", "rel", "z", "calls", "verdict",
        ],
        &[7],
    );
    let mut more = 0usize;
    for (i, r) in rows.enumerate() {
        if i >= top {
            more += 1;
            continue;
        }
        t.row(vec![
            r.key.name.clone(),
            fmt_ns(r.base_value),
            fmt_ns(r.new_value),
            signed_ns(r.delta),
            rel_label(r),
            z_label(r.z),
            format!("{:+}", r.delta_count),
            verdict_label(r).to_owned(),
        ]);
    }
    if t.is_empty() {
        out.push_str("  (none)\n");
    } else {
        t.render(out, 2);
    }
    if more > 0 {
        let _ = writeln!(out, "  … {more} more");
    }
}

fn row_json(r: &DiffRow) -> Value {
    let side = |s: &Option<prof_core::analysis::SideStats>| {
        s.as_ref().map(|s| {
            json!({
                "count": s.count, "total_ns": s.total_ns, "self_ns": s.self_ns,
                "mean_ns": s.mean_ns, "p50_ns": s.p50_ns, "p95_ns": s.p95_ns,
                "p99_ns": s.p99_ns, "max_ns": s.max_ns, "stddev_ns": s.stddev_ns,
                "calls_per_frame": s.calls_per_frame, "time_per_frame_ns": s.time_per_frame_ns,
            })
        })
    };
    let finite = |v: f64| if v.is_finite() { json!(v) } else { Value::Null };
    json!({
        "name": r.key.name, "function": r.key.function, "file": r.key.file,
        "base": side(&r.base), "new": side(&r.new),
        "base_value": r.base_value, "new_value": r.new_value, "delta": r.delta,
        "rel": finite(r.rel), "noise": r.noise, "z": finite(r.z),
        "delta_mean_ns": r.delta_mean_ns, "delta_p95_ns": r.delta_p95_ns,
        "delta_count": r.delta_count, "significant": r.significant,
        "verdict": format!("{:?}", r.verdict).to_lowercase(),
    })
}

pub(crate) fn diff(a: &DiffArgs) -> Result<Output, Fail> {
    let (base, _) = load::capture(&a.base)?;
    let (new, _) = load::capture(&a.new)?;
    for (name, v) in [
        ("--rel", a.rel),
        ("--min-abs-us", a.min_abs_us),
        ("--sigma", a.sigma),
    ] {
        if !v.is_finite() || v < 0.0 {
            return Err(Fail::input(format!("{name} must be finite, non-negative")));
        }
    }
    let options = CompareOptions {
        rel_threshold: a.rel,
        min_abs_ns: a.min_abs_us * 1e3,
        sigma: a.sigma,
        frame_set: a.frame.clone(),
        metric: match a.metric {
            Metric::Auto => None,
            Metric::Frame => Some(CompareMetric::TimePerFrame),
            Metric::Call => Some(CompareMetric::MeanPerCall),
        },
        ..CompareOptions::default()
    };
    let d = compare(&base, &new, &options);
    let regressions = d.regressions().count();
    let code = u8::from(a.fail_on_regression && regressions > 0);
    let metric = match d.metric {
        CompareMetric::TimePerFrame => "time per frame",
        CompareMetric::MeanPerCall => "mean per call",
    };
    if a.json {
        let v = json!({
            "base": a.base.display().to_string(),
            "new": a.new.display().to_string(),
            "metric": match d.metric {
                CompareMetric::TimePerFrame => "time_per_frame",
                CompareMetric::MeanPerCall => "mean_per_call",
            },
            "thresholds": { "rel": a.rel, "min_abs_ns": a.min_abs_us * 1e3, "sigma": a.sigma },
            "frames": d.frames.as_ref().map(|f| json!({
                "name": f.name,
                "base": { "frames": f.base.count, "mean_ns": f.base.mean_ns,
                          "p95_ns": f.base.p95_ns, "p99_ns": f.base.p99_ns, "hitches": f.base_hitches },
                "new": { "frames": f.new.count, "mean_ns": f.new.mean_ns,
                         "p95_ns": f.new.p95_ns, "p99_ns": f.new.p99_ns, "hitches": f.new_hitches },
            })),
            "regressions": d.regressions().take(a.top).map(row_json).collect::<Vec<_>>(),
            "improvements": d.improvements().take(a.top).map(row_json).collect::<Vec<_>>(),
            "rows": if a.all { Some(d.rows.iter().map(row_json).collect::<Vec<_>>()) } else { None },
        });
        return Ok(Output {
            text: to_json(&v),
            code,
        });
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "base {} -> new {}; metric: {metric}; significant = |delta| > {:.1} sigma, > {} and > {:.0} %",
        a.base.display(),
        a.new.display(),
        a.sigma,
        fmt_ns(a.min_abs_us * 1e3),
        a.rel * 100.0
    );
    if let Some(f) = &d.frames {
        let _ = writeln!(
            out,
            "frames '{}': mean {} -> {} ({}), p95 {} -> {}, p99 {} -> {}, hitches {} -> {}",
            f.name,
            fmt_ns(f.base.mean_ns),
            fmt_ns(f.new.mean_ns),
            signed_ns(f.delta_mean_ns()),
            fmt_ns(f.base.p95_ns as f64),
            fmt_ns(f.new.p95_ns as f64),
            fmt_ns(f.base.p99_ns as f64),
            fmt_ns(f.new.p99_ns as f64),
            f.base_hitches,
            f.new_hitches
        );
    }
    let _ = writeln!(out, "\nregressions ({regressions})");
    diff_table(d.regressions(), a.top, &mut out);
    let _ = writeln!(out, "\nimprovements ({})", d.improvements().count());
    diff_table(d.improvements(), a.top, &mut out);
    if a.all {
        let _ = writeln!(out, "\nall callsites ({})", d.rows.len());
        diff_table(d.rows.iter(), usize::MAX, &mut out);
    }
    Ok(Output { text: out, code })
}

// ── export ──────────────────────────────────────────────────────────────

pub(crate) fn export_chrome(path: &Path, out_path: &Path) -> Result<Output, Fail> {
    let (c, _) = load::capture(path)?;
    let file = std::fs::File::create(out_path)
        .map_err(|e| Fail::input(format!("{}: {e}", out_path.display())))?;
    let mut w = BufWriter::new(file);
    prof_core::export::write_chrome_trace(&c, &mut w)
        .and_then(|()| w.flush())
        .map_err(|e| Fail::input(format!("{}: {e}", out_path.display())))?;
    let size = std::fs::metadata(out_path).map_or(0, |m| m.len());
    Ok(Output::ok(format!(
        "wrote {} ({}, {} zones)\n",
        out_path.display(),
        bytes(size),
        c.zone_count()
    )))
}
