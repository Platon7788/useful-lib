//! Golden-файлы формата (SPEC §3.5, §11): `tests/golden/*.prof` —
//! маленькие образцы потока major 1, `*.txt` — их стабильный текстовый
//! дамп (`format::dump`). Разбор образцов ломать нельзя без смены major.
//!
//! Образцы не перезаписываются: отсутствующий файл создаётся при
//! `PROF_GOLDEN_BLESS=1 cargo test -p prof-core --test golden`. Новая
//! minor-версия формата добавляет **новые** образцы, старые остаются.

use std::path::{Path, PathBuf};

use prof_core::export::{Compression, RecorderOptions, StreamRecorder, load_capture};
use prof_core::format::{
    self, BlockWriter, ClockKind, IndexAnnotation, Level, PlotDef, PlotFormat, PlotStyle, Role,
    StreamInfo, ZoneValue,
};
use prof_core::{Location, LocationId, TimeRange};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
}

fn info() -> StreamInfo {
    StreamInfo {
        clock: ClockKind::Tsc,
        epoch_ticks: 1000,
        ns_per_tick: 0.5,
        invariant_tsc: true,
        zone_pair_ns: 12.5,
        wall_unix_ns: 1_700_000_000_000_000_000,
        pid: 4242,
        exe_path: "golden.exe".into(),
        cmdline: "golden.exe --record".into(),
        app_name: "golden".into(),
        app_version: "1.0.0".into(),
        app_info: "phase=1".into(),
        host: "host".into(),
        os: "windows-x86_64".into(),
        cpu_brand: "Test CPU".into(),
        logical_cores: 8,
        ..StreamInfo::default()
    }
}

fn id(raw: u32) -> LocationId {
    LocationId::from_raw(raw)
}

/// Блоки образца: `(stream_id, байты)`. Все виды записей ядра, служебные,
/// определения, потеря, выход потока, неизвестный вид расширения.
fn blocks() -> Vec<(u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut w = BlockWriter::new();

    w.begin(Vec::new(), 0, 0, 0);
    let mut main = Location::new("main", "src/main.rs", 10, "app::main").with_color(0x336699);
    main.category = "loop".into();
    w.def_callsite(id(1), &main);
    w.def_callsite(
        id(2),
        &Location::new("work", "src/work.rs", 20, "app::work"),
    );
    w.def_callsite(
        id(3),
        &Location::new("frame", "src/main.rs", 11, "app::main").with_role(Role::Frame),
    );
    w.def_callsite(
        id(4),
        &Location::new("load", "src/load.rs", 30, "app::load").with_role(Role::Frame),
    );
    w.def_callsite(
        id(5),
        &Location::new("rss", "src/mem.rs", 40, "app::mem").with_role(Role::Plot),
    );
    w.def_callsite(
        id(6),
        &Location::new("message", "src/log.rs", 50, "app::log").with_role(Role::Message),
    );
    w.def_callsite(
        id(7),
        &Location::new("bytes", "src/io.rs", 60, "app::io").with_role(Role::Plot),
    );
    w.def_plot(
        id(5),
        &PlotDef::new(PlotFormat::Memory)
            .style(PlotStyle::Step)
            .color(0x00AA00)
            .integer(),
    );
    w.def_thread(1, 777, "main");
    w.def_thread(2, 778, "worker");
    w.thread_rename(2, "worker-renamed");
    w.app_info("build=golden");
    w.clock_calib(5000, 2500);
    out.push((0, w.finish()));

    w.begin(Vec::new(), 1, 0, 0);
    w.frame_mark(2000, id(3));
    w.zone_begin(2010, id(1));
    w.zone_begin_ex(
        2020,
        id(2),
        Some("step 1"),
        Some(ZoneValue::I64(-5)),
        Some(0xFF8800),
    );
    w.zone_text("more");
    w.zone_value(ZoneValue::F64(2.5));
    w.zone_color(0x123456);
    w.zone_end(2100, false);
    w.plot(2110, id(5), 4096.0, false);
    w.plot(2120, id(7), 10.0, true);
    w.plot(2130, id(7), 5.0, true);
    w.message(2140, Level::Warn, Some(0xFF0000), id(6), "низко: 12");
    w.frame_start(2150, id(4));
    w.frame_end(2250, id(4));
    w.annotation(2260, 2300, Some(0x0000FF), "note");
    w.zone_end(2400, false);
    w.frame_mark(2500, id(3));
    w.raw(0xE1, &[1, 2, 3, 4]);
    w.raw_timed(0x85, 2510, &[9, 9]);
    out.push((1, w.finish()));

    w.begin(Vec::new(), 1, 1, 3);
    w.gap(1, 2600, 2700, 3, 0);
    w.zone_begin(2710, id(2));
    w.zone_end(2720, true);
    w.thread_exit(1);
    out.push((1, w.finish()));

    w.begin(Vec::new(), 2, 0, 0);
    w.drop_report(2, 5);
    w.zone_begin(3000, id(1));
    out.push((2, w.finish()));
    out
}

fn annotation() -> IndexAnnotation {
    IndexAnnotation {
        start_tick: 2000,
        end_tick: 2400,
        color: Some(0xABCDEF),
        text: "закладка".into(),
    }
}

fn build(compression: Compression) -> Vec<u8> {
    let mut rec = StreamRecorder::with_writer(
        Vec::new(),
        &info(),
        RecorderOptions {
            compression,
            flush_interval: std::time::Duration::MAX,
        },
    )
    .unwrap();
    for (stream, bytes) in blocks() {
        rec.write_block(stream, &bytes, format::BlockMeta::scan(&bytes));
    }
    rec.annotate(annotation());
    rec.finish().unwrap()
}

/// Файл без футера: оборван посреди последнего кадра (крах записи).
fn build_no_footer() -> Vec<u8> {
    let full = build(Compression::None);
    let footer = format::read_footer(&full).unwrap();
    full[..footer.index_offset - 3].to_vec()
}

/// Сравнить с образцом; нет образца — создать при `PROF_GOLDEN_BLESS=1`.
fn check(name: &str, fresh: &[u8], byte_exact: bool) {
    let dir = dir();
    let prof = dir.join(format!("{name}.prof"));
    let txt = dir.join(format!("{name}.txt"));
    if !prof.exists() {
        assert!(
            std::env::var_os("PROF_GOLDEN_BLESS").is_some(),
            "нет образца {} — создайте: PROF_GOLDEN_BLESS=1 cargo test -p prof-core --test golden",
            prof.display()
        );
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&prof, fresh).unwrap();
        std::fs::write(&txt, format::dump(fresh)).unwrap();
    }
    let golden = std::fs::read(&prof).unwrap();
    let expected = std::fs::read_to_string(&txt).unwrap().replace("\r\n", "\n");
    // 1. Разбор образца стабилен.
    assert_eq!(format::dump(&golden), expected, "дамп {name} изменился");
    // 2. Текущий писатель пишет то же (для lz4 — тот же разбор: байты
    //    зависят от версии lz4_flex).
    if byte_exact {
        assert_eq!(fresh, golden.as_slice(), "писатель {name} изменил байты");
    } else {
        assert_eq!(
            format::dump(fresh),
            expected,
            "писатель {name} изменил поток"
        );
    }
}

fn assert_capture(bytes: &[u8], complete: bool) {
    let c = load_capture(bytes).unwrap();
    let info = c.info().unwrap();
    assert_eq!((info.pid, info.clock), (4242, ClockKind::Tsc));
    assert_eq!(info.app_info, "phase=1");
    assert_eq!(c.app_info(), ["build=golden"]);
    assert_eq!(c.clock_calibration(), [(5000, 2500)]);
    let main = c.lane(1).unwrap();
    assert_eq!(main.os_tid(), 777);
    let work = main.zones(1)[0];
    assert_eq!(main.arg(&work), Some("step 1\nmore"));
    assert_eq!(main.zone_value(&work), Some(ZoneValue::F64(2.5)));
    assert_eq!(main.zone_color(&work), Some(0x123456));
    assert_eq!(main.messages()[0].color, Some(0xFF0000));
    assert_eq!(main.message_text(&main.messages()[0]), "низко: 12");
    assert_eq!(c.location(id(1)).unwrap().category, "loop");
    assert_eq!(c.location(id(3)).unwrap().role, Role::Frame);
    assert_eq!(
        c.plot_def(id(5)).map(|d| (d.format, d.style)),
        Some((PlotFormat::Memory, PlotStyle::Step))
    );
    assert_eq!(c.main_frames().unwrap().len(), 1);
    let load = c.frames(id(4)).unwrap();
    assert!(load.is_discontinuous());
    assert_eq!(load.duration(0), Some(50), "100 тиков × 0,5 нс");
    let counter = c.series().iter().find(|s| s.location() == id(7)).unwrap();
    assert_eq!(counter.points().last().unwrap().1, 15.0);
    let program = c.annotations().iter().filter(|a| !a.user).count();
    assert_eq!(program, 1);
    if complete {
        assert_eq!(c.integrity().dropped_events, 3);
        assert_eq!(c.integrity().orphan_zones, 1);
        assert!(main.is_exited());
        assert_eq!(c.lane(2).unwrap().name(), "worker-renamed");
        assert_eq!(c.open_zones().count(), 1);
        assert!(
            c.annotations()
                .iter()
                .any(|a| a.user && a.text == "закладка")
        );
        assert!(!c.stats(TimeRange::all()).is_empty());
    }
}

#[test]
fn golden_uncompressed_file() {
    let fresh = build(Compression::None);
    check("v1_basic", &fresh, true);
    assert_capture(&fresh, true);
}

#[cfg(feature = "compress")]
#[test]
fn golden_lz4_file() {
    let fresh = build(Compression::Lz4);
    check("v1_lz4", &fresh, false);
    assert_capture(&fresh, true);
    let footer = format::read_footer(&fresh).unwrap();
    assert_eq!(footer.flags, format::FOOTER_COMPRESSED);
}

#[test]
fn golden_file_without_footer() {
    let fresh = build_no_footer();
    check("v1_no_footer", &fresh, true);
    assert!(format::read_footer(&fresh).is_none());
    assert_capture(&fresh, false);
    let index = prof_core::export::file_index(&fresh).unwrap();
    assert_eq!(index.blocks.len(), 3, "последний блок оборван");
    assert_eq!(index.frames.len(), 4);
}

#[test]
fn golden_samples_survive_bit_flips_without_panic() {
    for name in ["v1_basic", "v1_lz4", "v1_no_footer"] {
        let Ok(bytes) = std::fs::read(dir().join(format!("{name}.prof"))) else {
            continue;
        };
        for i in 0..bytes.len() {
            let mut b = bytes.clone();
            b[i] ^= 0x5A;
            let _ = load_capture(&b);
            let _ = format::dump(&b);
            let _ = prof_core::export::file_index(&b);
        }
        for cut in 0..bytes.len() {
            let _ = load_capture(&bytes[..cut]);
        }
    }
}
