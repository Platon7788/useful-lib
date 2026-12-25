//! `prof info/stats --symbols` на настоящей записи: `prof-alloc` —
//! глобальный аллокатор теста, утечка в известной функции; стек в таблице
//! «live at end» и в `--json` символизирован по PDB теста (рядом с его
//! exe). Проверки — по именам функций и файлов, не по путям машины.

#![cfg(all(windows, target_env = "msvc"))]

#[path = "../../prof-symbols/tests/common/mod.rs"]
mod common;

use std::alloc::System;
use std::path::PathBuf;
use std::process::Command;

use prof_alloc::{Config, ProfAlloc};
use prof_core::{Collector, Location, LocationSlot, Profiler};
use serde_json::Value;

#[global_allocator]
static ALLOC: ProfAlloc<System> = ProfAlloc::new(
    System,
    Config {
        callstack_depth: 16,
        sample_bytes: 0,
    },
);

#[inline(never)]
fn leak_for_cli(n: usize) {
    // Число итераций скрыто: развёрнутый цикл — разные места вызова, и
    // утечка распадается на группы по одному блоку.
    for _ in 0..std::hint::black_box(n) {
        std::hint::black_box(Box::leak(Box::new([3u8; 8192])));
    }
}

/// Запись с утечкой — в файл (один раз на процесс теста).
fn capture_file() -> PathBuf {
    let p = Profiler::builder().enabled(true).build();
    let p = prof_core::install(p).expect("установка");
    let mut col = Collector::new(p.clone());
    col.set_retention(prof_core::Retention {
        max_age_ns: None,
        max_zones: None,
    });
    col.update();
    static ZONE: LocationSlot = LocationSlot::new();
    {
        let _z = p.zone(&ZONE, Location::new("cli.leak", file!(), line!(), "leak"));
        leak_for_cli(12);
    }
    col.update();
    col.update();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("prof-cli-symbols");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("leak.prof");
    let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    prof_core::export::save_capture(col.capture(), &mut f).unwrap();
    drop(f);
    path
}

fn prof(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_prof"))
        .args(args)
        .output()
        .expect("запуск prof");
    assert!(
        out.status.success(),
        "prof {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

#[test]
fn leak_stack_is_symbolized_in_info_and_stats() {
    if common::ran_with_pdb(
        "prof-cli",
        "symbols",
        "leak_stack_is_symbolized_in_info_and_stats",
    ) {
        return;
    }
    let file = capture_file();
    let file = file.to_str().unwrap();

    let plain = prof(&["info", file]);
    assert!(
        !plain.contains("leak_for_cli"),
        "без --symbols — модуль+смещение"
    );
    assert!(!plain.contains("\nsymbols "));

    let info = prof(&["info", file, "--symbols"]);
    if !prof_alloc::callstacks_supported() {
        // Цель без стеков (x86): утечка видна целиком, символов нет.
        let row = info
            .lines()
            .find(|l| l.contains("cli.leak") && l.contains("96.0 KiB"))
            .unwrap_or_else(|| panic!("строки утечки нет:\n{info}"));
        assert!(row.contains("12") && !row.contains(" ← "), "{row}");
        assert!(!info.contains("leak_for_cli"), "{info}");
        let v: Value = serde_json::from_str(&prof(&["info", file, "--json", "--symbols"])).unwrap();
        let leaks = v["memory"]["leaks"].as_array().unwrap();
        let leak = leaks.iter().find(|g| g["blocks"] == 12);
        let leak = leak.expect("группа утечки");
        let frames = leak["symbolized"].as_array().map_or(0, Vec::len);
        assert_eq!(frames, 0, "{leak}");
        return;
    }
    let row = info
        .lines()
        .find(|l| l.contains("cli.leak") && l.contains(" ← "))
        .unwrap_or_else(|| panic!("строки утечки нет:\n{info}"));
    assert!(row.contains("96.0 KiB") && row.contains("12"), "{row}");
    assert!(
        row.contains("symbols::leak_for_cli (symbols.rs:"),
        "стек утечки символизирован: {row}"
    );
    let sym_line = info
        .lines()
        .find(|l| l.starts_with("symbols "))
        .expect("строка symbols");
    assert!(sym_line.contains(" (pdb)"), "{sym_line}");

    // Служебные кадры профайлера в стеках не показываются (`prof-alloc`
    // и так пропускает кадры аллокатора при захвате — срез ничего не
    // портит); `--all-frames` — всё как записано.
    for (flag, hidden) in [(None, true), (Some("--all-frames"), false)] {
        let mut args = vec!["info", file, "--json", "--symbols"];
        args.extend(flag);
        let v: Value = serde_json::from_str(&prof(&args)).unwrap();
        for g in v["memory"]["leaks"].as_array().unwrap() {
            let Some(frames) = g["symbolized"].as_array() else {
                continue;
            };
            let first = frames.first().and_then(|f| f["function"].as_str());
            if hidden {
                assert!(
                    first.is_none_or(|f| !f.starts_with("prof_") && !f.starts_with("<prof_")),
                    "служебный кадр первым: {first:?}"
                );
            }
        }
        let text = prof(&[&args[..2], &args[3..]].concat());
        assert!(
            text.contains("symbols::leak_for_cli (symbols.rs:"),
            "{flag:?}: {text}"
        );
    }

    let stats = prof(&["stats", file, "--symbols", "--top", "50"]);
    assert!(
        stats.contains("symbols::leak_for_cli (symbols.rs:"),
        "{stats}"
    );

    let v: Value = serde_json::from_str(&prof(&["info", file, "--json", "--symbols"])).unwrap();
    let leak = v["memory"]["leaks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["blocks"] == 12)
        .expect("группа утечки");
    let frames = leak["symbolized"].as_array().expect("symbolized");
    let hit = frames
        .iter()
        .take(4)
        .find(|f| {
            f["function"]
                .as_str()
                .is_some_and(|s| s.ends_with("::leak_for_cli"))
        })
        .unwrap_or_else(|| panic!("кадр leak_for_cli: {frames:#?}"));
    assert!(hit["file"].as_str().unwrap().ends_with("symbols.rs"));
    assert!(hit["line"].as_u64().is_some());
    assert_eq!(hit["precision"], "lines");
    assert!(hit["offset"].as_str().unwrap().starts_with("0x"));
    let mods = v["symbols"]["modules"].as_array().unwrap();
    assert!(
        mods.iter()
            .any(|m| m["state"] == "loaded" && m["source"] == "pdb")
    );
}
