//! Анализ и insights на детерминированных синтетических захватах
//! (`analysis::synth`): кадры и фризы, таблица «на кадр», загрузка потоков,
//! «найти зону», накладные расходы, потери, сравнение, правила.

use prof_core::analysis::synth::{SynthConfig, synth_capture, synth_stream};
use prof_core::analysis::{
    CompareMetric, CompareOptions, FindQuery, FrameOptions, FrameTable, GroupBy, GroupKey,
    OverheadFlag, OverheadOptions, PairSource, Verdict, ZoneMatcher, analyze_all_frames,
    analyze_frames, compare, data_loss, exact_percentiles, find_zones, overhead, per_frame_stats,
    resolve_frame_set, thread_stats, thread_usage,
};
use prof_core::insights::{self, Budgets, FrameBudget, InsightKind, Severity, ZoneBudget};
use prof_core::{Capture, LocationId, StatsOrder, TimeRange};

fn id(c: &Capture, name: &str) -> LocationId {
    let i = c
        .locations()
        .iter()
        .position(|l| l.name == name)
        .unwrap_or_else(|| panic!("нет колсайта {name}"));
    LocationId::from_raw(i as u32 + 1)
}

fn small() -> SynthConfig {
    SynthConfig::default()
}

#[test]
fn synth_is_deterministic_and_complete() {
    let cfg = small();
    let a = synth_stream(&cfg);
    assert_eq!(
        a,
        synth_stream(&cfg),
        "одинаковая конфигурация — одинаковые байты"
    );
    let c = synth_capture(&cfg);
    // Главный поток: 231 зона на кадр, рабочие — по 2.
    assert_eq!(c.zone_count(), 600 * (231 + 4));
    assert_eq!(c.main_frames().map(|f| f.len()), Some(600));
    assert!(c.integrity().is_complete());
    assert_eq!(c.lanes().len(), 3);
    assert_eq!(c.info().map(|i| i.zone_pair_ns), Some(20.0));
    // Другой seed — другие байты.
    let other = synth_stream(&SynthConfig { seed: 1, ..cfg });
    assert_ne!(a, other);
}

#[test]
fn hitches_are_found_with_the_right_culprit() {
    let c = synth_capture(&small());
    let set = c.main_frames().unwrap();
    let fa = analyze_frames(
        &c,
        set,
        &FrameOptions {
            budget_ns: Some(20_000_000),
            ..FrameOptions::default()
        },
    );
    let frames: Vec<usize> = fa.hitches.iter().map(|h| h.frame).collect();
    assert_eq!(frames, vec![96, 193, 290, 387, 484, 581]);
    assert_eq!(fa.over_budget, 6);
    assert_eq!(fa.name, "frame");
    let narrow = id(&c, "narrowphase");
    for h in &fa.hitches {
        assert!(h.over_budget && h.over_median, "{h:?}");
        assert!(h.ratio() > 2.5);
        let top = &h.culprits[0];
        assert_eq!(top.location, narrow, "главный виновник — narrowphase");
        assert_eq!(top.count, 4);
        assert_eq!(top.typical_count, 4);
        // ×25 от 1.6 мс на кадр: превышение ≈ 38 мс.
        assert!(top.excess_ns > 30_000_000, "{top:?}");
        assert!(
            top.share_of_excess > 0.8 && top.share_of_excess < 1.3,
            "{top:?}"
        );
        // Остальные виновники не превышают narrowphase.
        assert!(
            h.culprits
                .windows(2)
                .all(|w| w[0].excess_ns >= w[1].excess_ns)
        );
    }
    // Худшие кадры — фризы.
    assert!(fa.worst.iter().take(6).all(|w| frames.contains(w)));
    assert_eq!(fa.stats.count, 600);
    assert!(fa.stats.median_ns > 16_500_000 && fa.stats.median_ns < 16_800_000);
    // 6 фризов на 600 кадров — 1 %: p99 ещё нормальный кадр, max — фриз.
    assert!(fa.stats.p99_ns < 20_000_000);
    assert!(fa.stats.max_ns > 40_000_000);
    assert!(fa.stats.jitter_ns > 0.0);
    assert_eq!(fa.histogram.len(), 600);
    // Без фризов — пусто.
    let quiet = synth_capture(&SynthConfig {
        hitch_every: 0,
        ..small()
    });
    let all = analyze_all_frames(&quiet, &FrameOptions::default());
    assert_eq!(all.len(), 1);
    assert!(all[0].hitches.is_empty());
    assert!(resolve_frame_set(&quiet, "main").is_some());
    assert!(resolve_frame_set(&quiet, "frame").is_some());
    assert!(resolve_frame_set(&quiet, "nope").is_none());
}

#[test]
fn frame_table_matches_history() {
    let c = synth_capture(&small());
    let set = c.main_frames().unwrap();
    let table = FrameTable::build(&c, set);
    assert_eq!(table.frames(), 600);
    // Все зоны лежат внутри кадров: суммы по кадрам = статистика истории.
    for s in c.history_stats(StatsOrder::Location) {
        let cells = table.cells(s.location);
        let total: u64 = cells.iter().map(|x| x.total_ns).sum();
        let own: u64 = cells.iter().map(|x| x.self_ns).sum();
        let count: u64 = cells.iter().map(|x| u64::from(x.count)).sum();
        assert_eq!(total, s.total_ns, "{:?}", s.location);
        assert_eq!(own, s.self_ns, "{:?}", s.location);
        assert_eq!(count, s.count, "{:?}", s.location);
        assert!(cells.windows(2).all(|w| w[0].frame < w[1].frame));
    }
    let per = per_frame_stats(&table);
    let tiny = per.iter().find(|p| p.location == id(&c, "tiny")).unwrap();
    assert!((tiny.calls_mean - 200.0).abs() < 1e-9);
    assert_eq!(tiny.calls_max, 200);
    let draw = per.iter().find(|p| p.location == id(&c, "draw")).unwrap();
    assert_eq!(draw.frames_present, 600);
    assert!(
        (draw.total_mean_ns / 3_000_000.0 - 1.0).abs() < 0.02,
        "{draw:?}"
    );
    // Таблица одного потока — без рабочих колсайтов.
    let main_only = FrameTable::build_filtered(&c, set, Some(1));
    assert!(main_only.cells(id(&c, "decode")).is_empty());
    assert_eq!(
        main_only.cell(id(&c, "update"), 5).map(|x| x.count),
        Some(1)
    );
}

#[test]
fn thread_usage_and_breakdown() {
    let c = synth_capture(&small());
    let usage = thread_usage(&c, TimeRange::all());
    assert_eq!(usage.len(), 3);
    let main = &usage[0];
    assert_eq!(main.name, "main");
    // Работа ≈ 9 мс из 16.7 мс кадра (+ фризы).
    assert!(main.utilization > 0.5 && main.utilization < 0.7, "{main:?}");
    assert_eq!(main.busy_ns + main.idle_ns(), main.window_ns);
    let w = &usage[1];
    assert!(w.utilization > 0.1 && w.utilization < 0.2, "{w:?}");
    assert!(w.exited);
    // Окно внутри одной зоны — загрузка 100 %.
    let upd = c.lane(1).unwrap().zones(0)[3];
    let inside = thread_usage(&c, TimeRange::new(upd.start_ns + 10, upd.end_ns - 10));
    assert_eq!(inside[0].busy_ns, upd.end_ns - upd.start_ns - 20);
    let per_thread = thread_stats(&c, TimeRange::all(), StatsOrder::TotalDesc);
    assert_eq!(per_thread.len(), 3);
    assert!(
        per_thread[1]
            .stats
            .iter()
            .all(|s| s.location == id(&c, "worker_job") || s.location == id(&c, "decode"))
    );
}

#[test]
fn find_zone_hits_groups_and_navigation() {
    let c = synth_capture(&small());
    let r = find_zones(&c, &FindQuery::new(ZoneMatcher::Name("draw".into())));
    assert_eq!(r.hits.len(), 600 * 20);
    assert_eq!(r.summary.count, r.hits.len());
    assert!(
        r.hits
            .windows(2)
            .all(|w| w[0].start_ns() <= w[1].start_ns())
    );
    assert!(r.summary.p50_ns <= r.summary.p90_ns && r.summary.p90_ns <= r.summary.p99_ns);
    // Навигация.
    let t = r.hits[100].start_ns();
    assert_eq!(r.next_after(t), Some(101));
    assert_eq!(r.prev_before(t), Some(99));
    assert_eq!(r.prev_before(0), None);
    let longest = r.longest(3);
    assert_eq!(longest.len(), 3);
    assert!(r.hits[longest[0]].duration_ns >= r.hits[longest[2]].duration_ns);
    assert_eq!(r.hits[longest[0]].duration_ns, r.summary.max_ns);
    // Выбор диапазона гистограммы.
    let sel = r.with_duration(0, r.summary.p50_ns);
    assert!(sel.len() >= r.hits.len() / 2);
    let lin = r.linear_histogram(10);
    assert_eq!(lin.iter().map(|b| b.2).sum::<usize>(), r.hits.len());
    // Группы: по тексту (d % 7 == 0 → opaque/alpha), по родителю, потоку.
    let by_text = r.group_by(&c, GroupBy::Text);
    let keys: Vec<&GroupKey> = by_text.iter().map(|g| &g.key).collect();
    assert!(keys.contains(&&GroupKey::Text("opaque".into())));
    assert!(keys.contains(&&GroupKey::Text("alpha".into())));
    assert_eq!(by_text.iter().map(|g| g.count).sum::<usize>(), r.hits.len());
    let by_parent = r.group_by(&c, GroupBy::Parent);
    assert_eq!(by_parent.len(), 1);
    assert_eq!(by_parent[0].key, GroupKey::Parent(Some(id(&c, "render"))));
    let by_thread = r.group_by(&c, GroupBy::Thread);
    assert_eq!(by_thread[0].key, GroupKey::Thread(1));
    // Фильтры.
    let text = find_zones(
        &c,
        &FindQuery {
            text_contains: Some("opaque".into()),
            ..FindQuery::new(ZoneMatcher::Callsite(id(&c, "draw")))
        },
    );
    assert_eq!(
        text.hits.len(),
        by_text
            .iter()
            .find(|g| g.key == GroupKey::Text("opaque".into()))
            .unwrap()
            .count
    );
    let sub = find_zones(
        &c,
        &FindQuery::new(ZoneMatcher::NameContains("PHASE".into())),
    );
    assert_eq!(sub.hits.len(), 600 * 5); // broadphase + narrowphase ×4
    let none = find_zones(&c, &FindQuery::new(ZoneMatcher::Name("nope".into())));
    assert!(none.hits.is_empty() && none.linear_histogram(4).is_empty());
    // Точные перцентили окна против сводки.
    let q = exact_percentiles(&c, id(&c, "draw"), TimeRange::all(), None, &[0.5, 0.99]);
    assert_eq!(q, vec![r.summary.p50_ns, r.summary.p99_ns]);
}

#[test]
fn overhead_flags_tiny_zones() {
    let c = synth_capture(&small());
    let o = overhead(&c, &OverheadOptions::default());
    assert_eq!(o.source, PairSource::Calibrated);
    assert_eq!(o.zone_pair_ns, 20.0);
    assert_eq!(o.zones, c.zone_count() as u64);
    let tiny = o
        .callsites
        .iter()
        .find(|x| x.location == id(&c, "tiny"))
        .unwrap();
    assert_eq!(tiny.flag, OverheadFlag::CheapZone);
    assert!(tiny.mean_ns < 40.0);
    assert!((tiny.estimated_ns - 600.0 * 200.0 * 20.0).abs() < 1e-6);
    // Остальные не помечены.
    assert_eq!(o.flagged().count(), 1);
    assert!(o.share_of_busy > 0.0 && o.share_of_busy < 0.01);
    // Без калибровки — оценок нет; с порогом доли родителя 0 — все помечены.
    let forced = overhead(
        &c,
        &OverheadOptions {
            zone_pair_ns: Some(1_000.0),
            parent_share: 0.0,
            ..OverheadOptions::default()
        },
    );
    assert_eq!(forced.source, PairSource::Override);
    assert!(forced.flagged().count() >= 10);
    let unknown = synth_capture(&SynthConfig {
        zone_pair_ns: 0.0,
        ..small()
    });
    let u = overhead(&unknown, &OverheadOptions::default());
    assert_eq!(u.source, PairSource::Unknown);
    assert_eq!(u.flagged().count(), 0);
}

#[test]
fn data_loss_is_reported() {
    let clean = synth_capture(&small());
    assert!(data_loss(&clean).is_complete());
    let c = synth_capture(&SynthConfig {
        drop_at_frame: Some(10),
        ..small()
    });
    let loss = data_loss(&c);
    assert_eq!(loss.dropped_events, 2_000);
    assert_eq!(loss.gaps, 1);
    assert_eq!(loss.threads.len(), 1);
    assert_eq!(loss.threads[0].name, "worker 0");
    assert_eq!(loss.threads[0].gap_ns, 3_000_000);
    assert!(loss.drop_ratio > 0.0 && loss.drop_ratio < 0.02);
    assert!(!loss.is_complete());
    assert_eq!(c.gaps().len(), 1);
    // Правило: Warn без бюджета, Error при бюджете 0.01 %.
    let r = insights::run(&c, &Budgets::default(), None);
    assert!(r.incomplete);
    let i = r.of_kind(InsightKind::DataLoss).next().unwrap();
    assert_eq!(i.severity, Severity::Warn);
    assert!(r.insights.iter().all(|i| i.incomplete));
    let mut b = Budgets::default();
    b.data.max_drop_pct = Some(0.01);
    let r = insights::run(&c, &b, None);
    assert_eq!(
        r.of_kind(InsightKind::DataLoss).next().unwrap().severity,
        Severity::Error
    );
    assert_eq!(r.exit_code(), 1);
}

fn slow(name: &str, factor: f64, seed: u64) -> Capture {
    synth_capture(&SynthConfig {
        seed,
        slow: vec![(name.to_owned(), factor)],
        ..small()
    })
}

#[test]
fn compare_finds_the_regression_only() {
    let base = synth_capture(&small());
    let new = slow("draw", 1.5, 99);
    let d = compare(&base, &new, &CompareOptions::default());
    assert_eq!(d.metric, CompareMetric::TimePerFrame);
    let reg: Vec<&str> = d.regressions().map(|r| r.key.name.as_str()).collect();
    // draw и его родитель render (инклюзивно); больше ничего.
    assert_eq!(reg, vec!["render", "draw"], "{:#?}", d.rows);
    assert_eq!(d.improvements().count(), 0);
    let draw = d.row("draw").unwrap();
    assert_eq!(draw.verdict, Verdict::Regression);
    assert!((draw.rel - 0.5).abs() < 0.05, "{draw:?}");
    assert!(draw.z > 3.0);
    assert!(draw.delta_mean_ns > 0.0);
    assert_eq!(draw.delta_count, 0);
    let fd = d.frames.as_ref().unwrap();
    assert_eq!(fd.base_hitches, fd.new_hitches);
    // Сам с собой (другой seed) — без значимых изменений.
    let same = compare(
        &base,
        &synth_capture(&SynthConfig { seed: 7, ..small() }),
        &CompareOptions::default(),
    );
    assert_eq!(same.regressions().count(), 0, "{:#?}", same.rows);
    assert_eq!(same.improvements().count(), 0);
    // Метрика «на вызов».
    let per_call = compare(
        &base,
        &new,
        &CompareOptions {
            metric: Some(CompareMetric::MeanPerCall),
            ..CompareOptions::default()
        },
    );
    assert_eq!(per_call.metric, CompareMetric::MeanPerCall);
    let reg: Vec<&str> = per_call
        .regressions()
        .map(|r| r.key.name.as_str())
        .collect();
    assert_eq!(
        reg,
        vec!["render", "draw"],
        "на вызов: render +1.5 мс, draw +75 мкс"
    );
}

#[test]
fn compare_is_antisymmetric() {
    let a = synth_capture(&small());
    let b = slow("ai", 1.4, 3);
    let ab = compare(&a, &b, &CompareOptions::default());
    let ba = compare(&b, &a, &CompareOptions::default());
    assert_eq!(ab.rows.len(), ba.rows.len());
    for r in &ab.rows {
        let s = ba.rows.iter().find(|x| x.key == r.key).unwrap();
        assert!((r.delta + s.delta).abs() < 1e-6, "{r:?} {s:?}");
        assert_eq!(r.significant, s.significant, "{}", r.key.name);
        assert!((r.noise - s.noise).abs() < 1e-6);
        let flipped = match r.verdict {
            Verdict::Regression => Verdict::Improvement,
            Verdict::Improvement => Verdict::Regression,
            Verdict::Added => Verdict::Removed,
            Verdict::Removed => Verdict::Added,
            Verdict::Unchanged => Verdict::Unchanged,
        };
        assert_eq!(s.verdict, flipped, "{}", r.key.name);
    }
    assert_eq!(ab.regressions().count(), ba.improvements().count());
}

#[test]
fn insights_budgets_and_regressions() {
    let c = synth_capture(&small());
    // Щедрые бюджеты — ошибок нет.
    let mut ok = Budgets::default();
    ok.frame.insert(
        "main".into(),
        FrameBudget {
            budget_ms: Some(60.0),
            p99_ms: Some(60.0),
            ..FrameBudget::default()
        },
    );
    ok.zone.insert(
        "draw".into(),
        ZoneBudget {
            p95_us: Some(1_000.0),
            per_frame_ms: Some(5.0),
            ..ZoneBudget::default()
        },
    );
    let r = insights::run(&c, &ok, Some(&c));
    assert!(!r.has_errors(), "{:#?}", r.insights);
    assert_eq!(r.exit_code(), 0);
    assert!(r.of_kind(InsightKind::OverheadInstrumentation).count() == 1);
    // Фризы есть (k × медиана), но бюджет 60 мс их не считает превышением.
    assert_eq!(
        r.of_kind(InsightKind::FrameHitch).next().unwrap().severity,
        Severity::Warn
    );
    assert!(r.rules.contains(&"frame.hitch"));

    // Нарушения.
    let mut bad = Budgets::default();
    bad.frame.insert(
        "frame".into(),
        FrameBudget {
            max_ms: Some(20.0),
            max_hitches: Some(2),
            ..FrameBudget::default()
        },
    );
    bad.frame.insert("nope".into(), FrameBudget::default());
    bad.zone.insert(
        "draw".into(),
        ZoneBudget {
            p95_us: Some(100.0),
            calls_per_frame: Some(10.0),
            ..ZoneBudget::default()
        },
    );
    bad.zone.insert("ghost".into(), ZoneBudget::default());
    let base = synth_capture(&small());
    let new = slow("submit", 2.0, 5);
    let r = insights::run(&new, &bad, Some(&base));
    assert!(r.has_errors());
    let kinds = |k: InsightKind| r.of_kind(k).collect::<Vec<_>>();
    let fb = kinds(InsightKind::FrameBudget);
    assert!(
        fb.iter()
            .any(|i| i.severity == Severity::Error && i.title.contains("frame set 'frame': max"))
    );
    assert!(
        fb.iter()
            .any(|i| i.severity == Severity::Warn && i.title.contains("'nope'"))
    );
    let zb = kinds(InsightKind::ZoneBudget);
    assert!(
        zb.iter()
            .any(|i| i.severity == Severity::Error && i.title.starts_with("draw: p95"))
    );
    assert!(
        zb.iter()
            .any(|i| i.severity == Severity::Error && i.title.starts_with("draw: calls/frame"))
    );
    assert!(
        zb.iter()
            .any(|i| i.severity == Severity::Warn && i.title.contains("'ghost'"))
    );
    // Ссылка на самый долгий экземпляр draw.
    assert!(
        zb[0]
            .evidence
            .iter()
            .any(|e| matches!(e, insights::Evidence::Zone { .. }))
    );
    let reg = kinds(InsightKind::ZoneRegression);
    let names: Vec<&str> = reg
        .iter()
        .map(|i| i.title.split(':').next().unwrap())
        .collect();
    assert!(names.contains(&"submit"), "{names:?}");
    assert!(reg.iter().all(|i| i.severity == Severity::Error));
    assert_eq!(kinds(InsightKind::FrameHitch)[0].severity, Severity::Error);
    // Сортировка: сначала Error.
    assert!(
        r.insights
            .windows(2)
            .all(|w| w[0].severity >= w[1].severity)
    );
    // Бюджет alloc задан, а записей памяти нет — Warn «нечего проверять»
    // (не молча «в бюджете»).
    let alloc = Budgets {
        alloc: Some(insights::AllocBudget::default()),
        ..Budgets::default()
    };
    let r = insights::run(&c, &alloc, None);
    let none = r.of_kind(InsightKind::AllocChurn).next().unwrap();
    assert_eq!(none.severity, Severity::Warn);
    assert_eq!(none.key().subject, "alloc:none");
}

#[test]
fn budgets_validate() {
    let mut b = Budgets::default();
    assert!(b.validate().is_ok());
    b.zone.insert(
        "x".into(),
        ZoneBudget {
            p95_us: Some(-1.0),
            ..ZoneBudget::default()
        },
    );
    let e = b.validate().unwrap_err();
    assert!(e.contains("zone.\"x\".p95_us"), "{e}");
}

#[test]
fn retain_toward_in_steps_equals_retain_since_at_once() {
    use prof_core::Retention;
    let base = synth_capture(&SynthConfig {
        frames: 120,
        ..SynthConfig::default()
    });
    let cut = base.start_ns() + (base.end_ns() - base.start_ns()) * 2 / 3;
    let mut once = base.clone();
    once.retain_since(cut);
    let mut steps = base.clone();
    let mut n = 0;
    loop {
        let before = steps.zone_count();
        let done = steps.retain_toward(cut, 500);
        n += 1;
        let removed = before - steps.zone_count();
        assert!(removed <= 1_000, "шаг ≤ двух порций: {removed}");
        if done {
            break;
        }
        assert!(removed > 0, "каждый шаг продвигается");
    }
    assert!(n > 10, "срез шёл частями: {n}");
    assert_eq!(steps.zone_count(), once.zone_count());
    assert_eq!(steps.start_ns(), once.start_ns());
    assert_eq!(
        steps.history_stats(StatsOrder::Location),
        once.history_stats(StatsOrder::Location),
        "статистика истории та же"
    );
    // Политика: срез без удаления и затем шагами — как `enforce`.
    let retention = Retention {
        max_age_ns: None,
        max_zones: Some(base.zone_count() / 3),
    };
    let mut enforced = base.clone();
    let target = enforced
        .retention_cut(&retention)
        .expect("есть что удалять");
    assert_eq!(
        enforced.zone_count(),
        base.zone_count(),
        "retention_cut не удаляет"
    );
    let mut stepped = base.clone();
    while !stepped.retain_toward(target, 1_000) {}
    enforced.enforce(&retention);
    assert_eq!(stepped.zone_count(), enforced.zone_count());
    assert!(stepped.zone_count() <= base.zone_count() / 3);
    // Порция в одну зону — шаг всё равно продвигается.
    let before = stepped.zone_count();
    assert!(!stepped.retain_toward(stepped.end_ns() + 1, 1));
    assert!(
        (1..=2).contains(&(before - stepped.zone_count())),
        "маленький шаг"
    );
}
