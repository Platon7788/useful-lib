//! Интеграционные тесты бинаря `prof`: эталонные текстовые выводы
//! (`tests/snapshots/*.txt`), коды выхода `check`/`diff`, JSON, экспорт.
//!
//! Захваты — детерминированные синтетические (`analysis::synth`), поэтому
//! выводы побайтно стабильны. Обновить эталоны после намеренной правки
//! вывода: `UPDATE_SNAPSHOTS=1 cargo test -p prof-cli`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use prof_core::analysis::synth::{SynthConfig, synth_stream};
use serde_json::Value;

const BUDGETS_OK: &str = r#"
[frame.main]
budget_ms = 60
p99_ms = 30
max_hitches = 10

[zone.draw]
p95_us = 1000
per_frame_ms = 5

[regression]
rel = 0.10
min_abs_us = 50

[data]
max_drop_pct = 1.0
"#;

const BUDGETS_BAD: &str = r#"
[frame.main]
budget_ms = 20
max_ms = 30
max_hitches = 2

[zone.draw]
p95_us = 100
calls_per_frame = 10

[zone."game::render::submit"]
mean_us = 500

[zone.ghost]
max_us = 1

[overhead]
max_pct = 0.01

[regression]
rel = 0.10
min_abs_us = 50
"#;

/// Бюджет учёта памяти: churn синтетики (26 выделений на кадр) в
/// пределах, рост без возврата (≈ 120 КиБ за 120 кадров) — нет.
const BUDGETS_ALLOC: &str = r#"
[alloc]
per_frame_max = 100
leak_min_bytes = 65536
"#;

const BUDGETS_TYPO: &str = r#"
[frame.main]
budjet_ms = 16
"#;

/// Захват с ограничениями записи (SPEC §4.6): фильтр коротких зон и
/// выключенный колсайт.
fn restricted_capture() -> Vec<u8> {
    use prof_core::{
        CallsiteState, Capture, ClockSource, Location, LocationSlot, Profiler, set_callsite_state,
    };
    let at = |name: &'static str| Location::new(name, file!(), line!(), "cli");
    let p = Profiler::builder()
        .clock(ClockSource::Manual)
        .min_zone_ns(100)
        .enabled(true)
        .build();
    let (root, leaf, off) = (
        LocationSlot::new(),
        LocationSlot::new(),
        LocationSlot::new(),
    );
    let off_id = off.get_or_intern(|| at("cli.off"));
    set_callsite_state(off_id, CallsiteState::Off);
    {
        let _r = p.zone(&root, at("cli.root"));
        for _ in 0..3 {
            let _l = p.zone(&leaf, at("cli.leaf"));
            p.advance(10);
        }
        p.advance(1_000);
    }
    let mut c = Capture::new();
    c.ingest(&p.sync());
    set_callsite_state(off_id, CallsiteState::On);
    let mut bytes = Vec::new();
    prof_core::export::save_capture(&c, &mut bytes).unwrap();
    bytes
}

/// Вся история — один момент: зона нулевой длины.
fn moment_capture() -> Vec<u8> {
    use prof_core::{Capture, Location, LocationSlot, Profiler};
    let p = Profiler::manual();
    p.set_enabled(true);
    p.advance(1_000);
    let zone = LocationSlot::new();
    drop(p.zone(&zone, Location::new("cli.moment", file!(), line!(), "cli")));
    let mut c = Capture::new();
    c.ingest(&p.sync());
    let mut bytes = Vec::new();
    prof_core::export::save_capture(&c, &mut bytes).unwrap();
    bytes
}

/// Захват с блокировками `prof_core::sync` (SPEC §5.5), тики = нс:
/// `assets` — одно ожидание 1,6 мкс на месте `load_site`; `cache` — два
/// экземпляра, разделяемый захват и удержание, которое поток не отпустил
/// до выхода (`lost_end`).
fn locks_capture() -> Vec<u8> {
    use prof_core::export::{Compression, RecorderOptions, StreamRecorder};
    use prof_core::format::{BlockMeta, BlockWriter, ClockKind, LockOp, Role, StreamInfo};
    use prof_core::{Location, LocationId};
    let id = LocationId::from_raw;
    let info = StreamInfo {
        clock: ClockKind::Manual,
        ns_per_tick: 1.0,
        app_name: "locks".into(),
        app_version: "1.0".into(),
        pid: 7,
        ..StreamInfo::default()
    };
    let mut rec = StreamRecorder::with_writer(
        Vec::new(),
        &info,
        RecorderOptions {
            compression: Compression::None,
            flush_interval: std::time::Duration::MAX,
        },
    )
    .unwrap();
    let mut w = BlockWriter::new();
    let put = |rec: &mut StreamRecorder, stream: u32, bytes: Vec<u8>| {
        rec.write_block(stream, &bytes, BlockMeta::scan(&bytes));
    };
    let at = |name: &'static str, role| Location::new(name, "src/app.rs", 1, "app").with_role(role);
    w.begin(Vec::new(), 0, 0, 0);
    w.def_callsite(id(1), &at("assets", Role::Lock));
    w.def_callsite(id(2), &at("load_site", Role::Lock));
    w.def_callsite(id(3), &at("cache", Role::Lock));
    w.def_callsite(id(4), &at("work", Role::Zone));
    w.def_thread(1, 101, "main");
    w.def_thread(2, 102, "loader");
    put(&mut rec, 0, w.finish());

    w.begin(Vec::new(), 1, 0, 0);
    w.zone_begin(0, id(4));
    w.lock(LockOp::Obtain { shared: false }, 100, id(1), 1);
    w.lock(LockOp::Release, 2100, id(1), 1);
    w.lock(LockOp::Obtain { shared: true }, 3000, id(3), 1);
    w.lock(LockOp::Release, 3200, id(3), 1);
    w.lock(LockOp::Obtain { shared: false }, 3300, id(3), 2);
    w.lock(LockOp::Release, 3400, id(3), 2);
    w.zone_end(10_000, false);
    put(&mut rec, 1, w.finish());

    w.begin(Vec::new(), 2, 0, 0);
    w.zone_begin(50, id(4));
    w.lock(LockOp::Wait, 500, id(1), 1);
    w.lock(LockOp::Mark { site: id(2) }, 500, id(1), 1);
    w.lock(LockOp::Obtain { shared: false }, 2100, id(1), 1);
    w.lock(LockOp::Release, 2600, id(1), 1);
    w.lock(LockOp::Obtain { shared: false }, 5000, id(3), 1);
    w.zone_end(9000, false);
    w.thread_exit(2);
    put(&mut rec, 2, w.finish());
    rec.finish().unwrap()
}

/// Каталог с файлами тестов (создаётся один раз).
fn fixtures() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("prof-cli-fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, bytes: &[u8]| std::fs::write(dir.join(name), bytes).unwrap();
        write("base.prof", &synth_stream(&SynthConfig::default()));
        write(
            "slow.prof",
            &synth_stream(&SynthConfig {
                seed: 99,
                slow: vec![("draw".into(), 1.5)],
                ..SynthConfig::default()
            }),
        );
        write(
            "loss.prof",
            &synth_stream(&SynthConfig {
                drop_at_frame: Some(10),
                hitch_every: 0,
                ..SynthConfig::default()
            }),
        );
        write("junk.prof", b"definitely not a capture");
        write("restricted.prof", &restricted_capture());
        write("locks.prof", &locks_capture());
        write("moment.prof", &moment_capture());
        write(
            "memory.prof",
            &synth_stream(&SynthConfig {
                frames: 200,
                memory: true,
                ..SynthConfig::default()
            }),
        );
        write("budgets_ok.toml", BUDGETS_OK.as_bytes());
        write("budgets_bad.toml", BUDGETS_BAD.as_bytes());
        write("budgets_typo.toml", BUDGETS_TYPO.as_bytes());
        write("budgets_alloc.toml", BUDGETS_ALLOC.as_bytes());
        dir
    })
}

struct Run {
    stdout: String,
    stderr: String,
    code: i32,
}

fn prof(args: &[&str]) -> Run {
    let out = Command::new(env!("CARGO_BIN_EXE_prof"))
        .args(args)
        .current_dir(fixtures())
        .output()
        .expect("запуск prof");
    Run {
        stdout: String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        code: out.status.code().unwrap_or(-1),
    }
}

/// Сравнить с эталоном `tests/snapshots/<name>.txt`.
fn snapshot(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("snapshots")
        .join(format!("{name}.txt"));
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() || !path.exists() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap()
        .replace("\r\n", "\n");
    assert!(
        expected == actual,
        "вывод отличается от эталона {}\n--- ожидалось ---\n{expected}\n--- получено ---\n{actual}",
        path.display()
    );
}

fn ok(args: &[&str]) -> String {
    let r = prof(args);
    assert_eq!(r.code, 0, "prof {args:?}: {}\n{}", r.stderr, r.stdout);
    r.stdout
}

#[test]
fn info_text() {
    snapshot("info", &ok(&["info", "base.prof"]));
    let loss = ok(&["info", "loss.prof"]);
    assert!(loss.contains("INCOMPLETE: 2000 events dropped"), "{loss}");
    assert!(!loss.contains("recording"), "без ограничений строки нет");
    let restricted = ok(&["info", "restricted.prof"]);
    assert!(
        restricted.contains(
            "recording  min zone 100 ns; 1 callsite(s) off, 0 sampled; 3 short zone(s) filtered (30 ns)"
        ),
        "{restricted}"
    );
    let v: Value = serde_json::from_str(&ok(&["info", "restricted.prof", "--json"])).unwrap();
    assert_eq!(v["recording"]["min_zone_ns"], 100);
    assert_eq!(v["recording"]["filtered_zones"]["count"], 3);
    assert_eq!(v["recording"]["restricted"][0]["state"], "off");
}

/// Длительность записи — между её краями, без наносекунды, на которую
/// `time_range` длиннее.
#[test]
fn span_is_the_time_between_the_first_and_the_last_event() {
    for (file, zones) in [("base.prof", None), ("moment.prof", Some(1))] {
        let c = prof_core::export::load_capture(&std::fs::read(fixtures().join(file)).unwrap());
        let c = c.unwrap();
        let v: Value = serde_json::from_str(&ok(&["info", file, "--json"])).unwrap();
        assert_eq!(v["span_ns"], c.end_ns() - c.start_ns(), "{file}");
        if let Some(zones) = zones {
            assert_eq!((&v["span_ns"], &v["zones"]), (&0.into(), &zones.into()));
        }
    }
}

#[test]
fn memory_in_info_stats_and_check() {
    // Без записей памяти — ни строки, ни таблиц, ни ключа JSON.
    assert!(!ok(&["info", "base.prof"]).contains("memory"));
    let v: Value = serde_json::from_str(&ok(&["info", "base.prof", "--json"])).unwrap();
    assert!(v.get("memory").is_none());

    snapshot("info_memory", &ok(&["info", "memory.prof"]));
    snapshot("stats_memory", &ok(&["stats", "memory.prof", "--top", "4"]));

    let v: Value = serde_json::from_str(&ok(&["info", "memory.prof", "--json"])).unwrap();
    let m = &v["memory"];
    // 200 кадров: churn 24 в кадр, утечка 1 в кадр, текстура 1 в кадр.
    assert_eq!(m["allocs"], 200 * 26);
    assert_eq!(m["live_end_bytes"], 200 * 1024 + (256 << 10));
    // Самая тяжёлая группа — живая текстура (256 КиБ), затем утечка `ai`.
    assert_eq!(m["leaks"][0]["callsite"]["name"], "decode");
    assert_eq!(m["leaks"][0]["pool"], "textures");
    let ai = &m["leaks"][1];
    assert_eq!(ai["callsite"]["name"], "ai");
    assert_eq!(
        (ai["bytes"].as_u64(), ai["blocks"].as_u64()),
        (Some(200 * 1024), Some(200))
    );
    assert_eq!(
        ai["where"],
        "synth.exe+0x12340 ← synth.exe+0x20010 ← synth.exe+0x30100 ← ntdll.dll+0x51234"
    );
    assert_eq!(m["top_callsites"][0]["callsite"]["name"], "decode");
    assert_eq!(m["churn"]["max_allocs"], 26);
    assert!(m["growth"]["retained_bytes"].as_u64().unwrap() >= 100 * 1024);
    let pools: Vec<&str> = m["pools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["pool"].as_str().unwrap())
        .collect();
    assert_eq!(pools, ["textures", "heap"]);
    // Итоги утечек — по всем группам (таблица и группы JSON — первые).
    assert_eq!(m["leak_groups_total"], 2);
    assert_eq!(m["leak_bytes_total"], 200 * 1024 + (256 << 10));
    assert_eq!(m["leak_count_total"], 201);

    // Окно: только его события.
    let v: Value = serde_json::from_str(&ok(&[
        "stats",
        "memory.prof",
        "--range",
        "0..100",
        "--json",
    ]))
    .unwrap();
    let allocs = v["memory"]["allocs"].as_u64().unwrap();
    assert!(allocs > 0 && allocs < 200 * 26, "{allocs}");

    // Без бюджета утечка 1 КиБ/кадр (≈ 120 КиБ за 120 кадров) ниже
    // порога по умолчанию (1 МиБ): выводов alloc.* нет, код 0.
    let r = prof(&["check", "memory.prof", "--format", "json"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    let kinds = |v: &Value| -> Vec<String> {
        v["report"]["insights"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["kind"].as_str().unwrap().to_owned())
            .filter(|k| k.starts_with("alloc."))
            .collect()
    };
    assert!(kinds(&v).is_empty(), "{:?}", kinds(&v));
    // С бюджетом `[alloc]`: рост без возврата — Error, churn в пределах.
    let r = prof(&[
        "check",
        "memory.prof",
        "--budgets",
        "budgets_alloc.toml",
        "--format",
        "json",
    ]);
    assert_eq!(r.code, 1, "{}", r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(kinds(&v), ["alloc.leak"]);
    let leak = &v["report"]["insights"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "alloc.leak")
        .unwrap()
        .clone();
    assert_eq!(leak["severity"], "error");
    assert!(
        leak["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "callstack" && e["id"] == 1),
        "{leak}"
    );
    snapshot(
        "check_memory",
        &prof(&["check", "memory.prof", "--budgets", "budgets_alloc.toml"]).stdout,
    );
}

/// `--symbols` на записи, чьих модулей нет на машине (`C:\games\synth.exe`)
/// или они другой сборки (`ntdll.dll` с другим размером образа): стеки
/// остаются `модуль+смещение`, строка `symbols` называет причины. Эталон
/// не зависит от путей машины (печатаются только имена модулей); на
/// Windows — `ntdll.dll` есть, но не тот.
#[cfg(windows)]
#[test]
fn memory_symbols_without_module_files() {
    snapshot(
        "info_memory_symbols",
        &ok(&["info", "memory.prof", "--symbols"]),
    );
    let plain = ok(&["stats", "memory.prof", "--top", "4"]);
    let sym = ok(&[
        "stats",
        "memory.prof",
        "--top",
        "4",
        "--symbol-path",
        "nowhere",
    ]);
    // Та же таблица, плюс строка `symbols`.
    let without: Vec<&str> = sym
        .lines()
        .filter(|l| !l.starts_with("symbols: "))
        .collect();
    assert_eq!(without, plain.lines().collect::<Vec<_>>());
    let v: Value =
        serde_json::from_str(&ok(&["info", "memory.prof", "--json", "--symbols"])).unwrap();
    let mods = v["symbols"]["modules"].as_array().unwrap();
    assert_eq!(mods.len(), 2);
    assert_eq!(mods[0]["module"], "synth.exe");
    assert_eq!(mods[0]["state"], "failed");
    let leak = &v["memory"]["leaks"][0];
    assert_eq!(leak["symbolized"][0]["module"], "synth.exe");
    assert_eq!(leak["symbolized"][0]["error"], "module file not found");
    assert!(leak["frames"][0].as_str().unwrap().starts_with("0x"));
}

#[test]
fn locks_in_info_and_stats() {
    // Без блокировок — ни строки, ни таблицы, ни ключа JSON.
    assert!(!ok(&["info", "base.prof"]).contains("locks"));
    assert!(!ok(&["stats", "base.prof", "--top", "3"]).contains("locks"));
    let v: Value = serde_json::from_str(&ok(&["info", "base.prof", "--json"])).unwrap();
    assert!(v.get("locks").is_none());

    snapshot("info_locks", &ok(&["info", "locks.prof"]));
    snapshot("stats_locks", &ok(&["stats", "locks.prof", "--top", "5"]));

    let v: Value = serde_json::from_str(&ok(&["info", "locks.prof", "--json"])).unwrap();
    let l = &v["locks"];
    assert_eq!(l["instances"], 3);
    assert_eq!(l["names"], 2);
    assert_eq!(l["acquisitions"], 5);
    assert_eq!(l["shared_acquisitions"], 1);
    assert_eq!(l["contended"], 1);
    assert_eq!(l["wait_total_ns"], 1600);
    assert_eq!(l["lost_end_holds"], 1);
    let top = &l["top"][0];
    assert_eq!(top["lock"]["name"], "assets");
    assert_eq!(top["hold_total_ns"], 2500);
    assert_eq!(top["sites"][0]["callsite"]["name"], "load_site");
    assert_eq!(top["waiters"][0]["thread"], 2);
    assert_eq!(top["blockers"][0]["thread"], 1);
    // Удержание, не отпущенное до выхода потока, закрыто его последним
    // моментом (9000): 5000..9000 плюс 3000..3200 и 3300..3400.
    assert_eq!(l["top"][1]["hold_total_ns"], 4300);

    // Окно `stats --range` считает только своё: до ожидания — без
    // конкуренции.
    let v: Value = serde_json::from_str(&ok(&[
        "stats",
        "locks.prof",
        "--json",
        "--range",
        "..0.0004",
    ]))
    .unwrap();
    assert_eq!(v["locks"]["contended"], 0);
    assert_eq!(v["locks"]["acquisitions"], 1);
    let v: Value =
        serde_json::from_str(&ok(&["stats", "locks.prof", "--json", "--thread"])).unwrap();
    assert_eq!(v["locks"]["contended"], 1);
}

#[test]
fn stats_text() {
    snapshot("stats", &ok(&["stats", "base.prof", "--top", "8"]));
    snapshot(
        "stats_thread",
        &ok(&[
            "stats",
            "base.prof",
            "--thread",
            "--top",
            "3",
            "--sort",
            "total",
        ]),
    );
    let win = ok(&["stats", "base.prof", "--range", "..100", "--top", "3"]);
    assert!(win.contains("window 0.000 s .. 0.100 s"), "{win}");
}

#[test]
fn hitches_text() {
    snapshot(
        "hitches",
        &ok(&["hitches", "base.prof", "--budget-ms", "20", "--top", "2"]),
    );
    let none = ok(&["hitches", "loss.prof", "--top", "3"]);
    assert!(
        none.contains("0 hitch(es)") && none.contains("worst frames"),
        "{none}"
    );
}

#[test]
fn find_text() {
    snapshot(
        "find",
        &ok(&["find", "base.prof", "draw", "--group", "text", "--top", "3"]),
    );
    let sub = ok(&[
        "find",
        "base.prof",
        "phase",
        "--contains",
        "--group",
        "callsite",
    ]);
    assert!(sub.contains("3000 instance(s)"), "{sub}");
    let none = ok(&["find", "base.prof", "nope"]);
    assert!(none.contains("no zones match"), "{none}");
}

#[test]
fn diff_text_and_exit_code() {
    snapshot("diff", &ok(&["diff", "base.prof", "slow.prof"]));
    let r = prof(&["diff", "base.prof", "slow.prof", "--fail-on-regression"]);
    assert_eq!(r.code, 1);
    let same = prof(&["diff", "base.prof", "base.prof", "--fail-on-regression"]);
    assert_eq!(same.code, 0, "{}", same.stdout);
    assert!(same.stdout.contains("regressions (0)"));
}

#[test]
fn check_passes_and_fails() {
    let pass = prof(&["check", "base.prof", "--budgets", "budgets_ok.toml"]);
    assert_eq!(pass.code, 0, "{}", pass.stdout);
    snapshot("check_ok", &pass.stdout);
    let fail = prof(&[
        "check",
        "slow.prof",
        "--budgets",
        "budgets_bad.toml",
        "--baseline",
        "base.prof",
    ]);
    assert_eq!(fail.code, 1, "{}", fail.stdout);
    snapshot("check_fail", &fail.stdout);
    for rule in [
        "frame.budget",
        "zone.budget",
        "zone.regression",
        "frame.hitch",
    ] {
        assert!(fail.stdout.contains(rule), "{rule}");
    }
    // Бюджет по пути функции.
    assert!(fail.stdout.contains("submit: mean"), "{}", fail.stdout);
    // Регрессия без бюджетов — тоже Error (порог по умолчанию 10 %).
    let reg = prof(&["check", "slow.prof", "--baseline", "base.prof"]);
    assert_eq!(reg.code, 1, "{}", reg.stdout);
    // Без бюджетов и базы синтетика чиста от Error.
    assert_eq!(prof(&["check", "base.prof"]).code, 0);
    // Потери: Warn без бюджета, Error при max_drop_pct.
    let loss = prof(&["check", "loss.prof"]);
    assert_eq!(loss.code, 0);
    assert!(loss.stdout.contains("data.loss"));
}

#[test]
fn check_formats() {
    let args = [
        "check",
        "slow.prof",
        "--budgets",
        "budgets_bad.toml",
        "--baseline",
        "base.prof",
    ];
    let md = prof(&[&args[..], &["--format", "md"]].concat());
    assert_eq!(md.code, 1);
    snapshot("check_md", &md.stdout);
    let junit = prof(&[&args[..], &["--format", "junit"]].concat());
    assert_eq!(junit.code, 1);
    snapshot("check_junit", &junit.stdout);
    assert!(junit.stdout.contains("<failure message="));
    let json = prof(&[&args[..], &["--json"]].concat());
    assert_eq!(json.code, 1);
    let v: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(v["ok"], Value::Bool(false));
    assert!(v["errors"].as_u64().unwrap() >= 4);
    let insights = v["report"]["insights"].as_array().unwrap();
    assert!(
        insights
            .iter()
            .any(|i| i["kind"] == "zone.regression" && i["severity"] == "error")
    );
    assert!(insights.iter().all(|i| i["evidence"].is_array()));
}

#[test]
fn read_errors_exit_2() {
    let missing = prof(&["info", "missing.prof"]);
    assert_eq!(missing.code, 2);
    assert!(missing.stderr.contains("missing.prof"));
    let junk = prof(&["stats", "junk.prof"]);
    assert_eq!(junk.code, 2);
    assert!(
        junk.stderr.contains("not a readable prof capture"),
        "{}",
        junk.stderr
    );
    let typo = prof(&["check", "base.prof", "--budgets", "budgets_typo.toml"]);
    assert_eq!(typo.code, 2);
    assert!(typo.stderr.contains("budjet_ms"), "{}", typo.stderr);
    let base = prof(&["check", "base.prof", "--baseline", "missing.prof"]);
    assert_eq!(base.code, 2);
    let frame = prof(&["hitches", "base.prof", "--frame", "nope"]);
    assert_eq!(frame.code, 2);
    assert!(frame.stderr.contains("sets: frame"));
    let range = prof(&["stats", "base.prof", "--range", "5..1"]);
    assert_eq!(range.code, 2);
    // Ошибка аргументов (clap) — тоже 2.
    assert_eq!(prof(&["stats"]).code, 2);
}

#[test]
fn json_outputs_parse() {
    for args in [
        vec!["info", "base.prof", "--json"],
        vec!["stats", "base.prof", "--json", "--top", "5"],
        vec!["stats", "base.prof", "--json", "--thread"],
        vec!["hitches", "base.prof", "--json"],
        vec!["find", "base.prof", "draw", "--json", "--group", "parent"],
        vec!["diff", "base.prof", "slow.prof", "--json", "--all"],
    ] {
        let out = ok(&args);
        let v: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        assert!(v.is_object(), "{args:?}");
    }
    let v: Value = serde_json::from_str(&ok(&["info", "base.prof", "--json"])).unwrap();
    assert_eq!(v["zones"], 141_000);
    assert_eq!(v["frame_sets"][0]["hitches"], 6);
    assert_eq!(v["overhead"]["flagged"][0]["callsite"]["name"], "tiny");
    let v: Value = serde_json::from_str(&ok(&["hitches", "base.prof", "--json"])).unwrap();
    assert_eq!(v["hitch_count"], 6);
    assert_eq!(
        v["hitches"][0]["culprits"][0]["callsite"]["name"],
        "narrowphase"
    );
    let v: Value =
        serde_json::from_str(&ok(&["diff", "base.prof", "slow.prof", "--json"])).unwrap();
    assert_eq!(v["metric"], "time_per_frame");
    let names: Vec<&str> = v["regressions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["render", "draw"]);
}

#[test]
fn export_chrome_writes_json() {
    let out = ok(&["export-chrome", "base.prof", "trace.json"]);
    assert!(out.starts_with("wrote trace.json"), "{out}");
    let text = std::fs::read_to_string(fixtures().join("trace.json")).unwrap();
    let v: Value = serde_json::from_str(&text).unwrap();
    let events = v["traceEvents"].as_array().unwrap();
    assert!(events.len() > 141_000);
    assert!(events.iter().any(|e| e["ph"] == "C"), "графики");
    // Форма SPEC.
    let out = ok(&["export", "base.prof", "--chrome", "trace2.json"]);
    assert!(out.starts_with("wrote trace2.json"));
}

/// Пример бюджетов из README читается (документация = реальность).
#[test]
fn readme_budgets_parse() {
    let readme =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md")).unwrap();
    let start = readme.find("```toml\n").expect("toml-блок в README") + "```toml\n".len();
    let len = readme[start..].find("```").unwrap();
    std::fs::write(
        fixtures().join("readme_budgets.toml"),
        &readme[start..start + len],
    )
    .unwrap();
    let r = prof(&["check", "base.prof", "--budgets", "readme_budgets.toml"]);
    assert_ne!(r.code, 2, "{}", r.stderr);
    // Резервные секции [alloc]/[lock] — Info «не проверено».
    assert!(
        r.stdout.contains("alloc.churn") && r.stdout.contains("lock.hotspot"),
        "{}",
        r.stdout
    );
}
