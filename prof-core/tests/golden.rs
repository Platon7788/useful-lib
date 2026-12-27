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
        // Образцы v1.0 — заголовок minor 0 (байт в байт); новые виды —
        // отдельными образцами своей minor-версии.
        minor: 0,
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

/// Дамп без смещения индекса: оно равно сумме длин сжатых кадров и потому
/// зависит от версии `lz4_flex`.
fn without_index_offset(dump: &str) -> String {
    dump.lines()
        .map(|line| match line.strip_prefix("footer index@") {
            Some(rest) => format!(
                "footer index{}\n",
                rest.trim_start_matches(|c: char| c.is_ascii_digit())
            ),
            None => format!("{line}\n"),
        })
        .collect()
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
    // 2. Текущий писатель пишет то же (для lz4 — тот же разбор без
    //    смещения индекса: байты зависят от версии lz4_flex).
    if byte_exact {
        assert_eq!(fresh, golden.as_slice(), "писатель {name} изменил байты");
    } else {
        assert_eq!(
            without_index_offset(&format::dump(fresh)),
            without_index_offset(&expected),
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

/// Образец minor 1: записи блокировок `0x18–0x1B` и будущий вид ядра со
/// временем (правило SPEC §3.1: неизвестный вид ядра начинается с `dt`).
fn build_v1_1() -> Vec<u8> {
    use prof_core::format::LockOp;
    let info = StreamInfo { minor: 1, ..info() };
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
    let mut blocks = Vec::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.def_callsite(
        id(1),
        &Location::new("assets", "src/assets.rs", 5, "assets").with_role(Role::Lock),
    );
    w.def_callsite(
        id(2),
        &Location::new("lock", "src/load.rs", 9, "lock").with_role(Role::Lock),
    );
    w.def_callsite(
        id(3),
        &Location::new("work", "src/work.rs", 20, "app::work"),
    );
    w.def_thread(1, 777, "holder");
    w.def_thread(2, 778, "waiter");
    blocks.push((0, w.finish()));

    w.begin(Vec::new(), 1, 0, 0);
    w.lock(LockOp::Obtain { shared: false }, 2000, id(1), 1);
    w.lock(LockOp::Release, 2400, id(1), 1);
    w.lock(LockOp::Obtain { shared: true }, 2500, id(1), 2);
    w.raw_timed(0x3E, 2550, &[7, 7, 7]); // будущий вид ядра
    w.zone_begin(2560, id(3));
    w.zone_end(2600, false);
    w.lock(LockOp::Release, 2610, id(1), 2);
    blocks.push((1, w.finish()));

    w.begin(Vec::new(), 2, 0, 0);
    w.lock(LockOp::Wait, 2100, id(1), 1);
    w.lock(LockOp::Mark { site: id(2) }, 2100, id(1), 1);
    w.lock(LockOp::Obtain { shared: false }, 2400, id(1), 1);
    w.lock(LockOp::Release, 2450, id(1), 1);
    blocks.push((2, w.finish()));

    for (stream, bytes) in blocks {
        rec.write_block(stream, &bytes, format::BlockMeta::scan(&bytes));
    }
    rec.finish().unwrap()
}

#[test]
fn golden_v1_1_locks() {
    let fresh = build_v1_1();
    check("v1_1_locks", &fresh, true);
    let c = load_capture(&fresh).unwrap();
    assert_eq!(c.info().unwrap().minor, 1);
    let t = &c.locks()[0];
    assert_eq!(t.holds().len(), 2);
    let w = t.waits()[0];
    // 0,5 нс на тик: ожидание 2100..2400 тиков = 150 нс, держал поток 1.
    assert_eq!(
        (w.duration(), w.holder, w.site),
        (150, Some(1), Some(id(2)))
    );
    let shared = &c.locks()[1];
    assert!(shared.holds()[0].shared);
    // Зона после неизвестного вида ядра — на своём месте.
    let z = c.lane(1).unwrap().zones(0)[0];
    assert_eq!((z.start_ns, z.end_ns), (780, 800));
}

/// Образец 1.1 с флагом `LockRelease` «конец потерян» (бит 0): удержание,
/// закрытое потерей событий или выходом потока, переживает сохранение.
fn build_v1_1_lock_lost() -> Vec<u8> {
    use prof_core::format::LockOp;
    let info = StreamInfo { minor: 1, ..info() };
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
    let mut blocks = Vec::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.def_callsite(
        id(1),
        &Location::new("assets", "src/assets.rs", 5, "assets").with_role(Role::Lock),
    );
    w.def_thread(1, 777, "worker");
    blocks.push((0, w.finish()));

    w.begin(Vec::new(), 1, 0, 0);
    w.lock(LockOp::Obtain { shared: false }, 2000, id(1), 1);
    w.lock(LockOp::Obtain { shared: true }, 2200, id(1), 2);
    w.lock(LockOp::Release, 2300, id(1), 2);
    w.lock_release_lost(2500, id(1), 1);
    w.thread_exit(1);
    blocks.push((1, w.finish()));

    for (stream, bytes) in blocks {
        rec.write_block(stream, &bytes, format::BlockMeta::scan(&bytes));
    }
    rec.finish().unwrap()
}

#[test]
fn golden_v1_1_lock_lost_end() {
    let fresh = build_v1_1_lock_lost();
    check("v1_1_lock_lost", &fresh, true);
    let c = load_capture(&fresh).unwrap();
    let holds = |c: &prof_core::Capture| -> Vec<(u32, u64, u64, bool)> {
        c.locks()
            .iter()
            .flat_map(|t| {
                let instance = t.key().instance;
                t.holds()
                    .iter()
                    .map(move |h| (instance, h.start_ns, h.end_ns, h.lost_end))
            })
            .collect()
    };
    // 0,5 нс на тик от эпохи 1000: 2000 → 500 нс, 2500 → 750 нс.
    let expected = vec![(1, 500, 750, true), (2, 600, 650, false)];
    assert_eq!(holds(&c), expected);
    assert!(c.lane(1).unwrap().is_exited());

    // Сохранение и повторная загрузка сохраняют пометку.
    let mut saved = Vec::new();
    prof_core::export::save_capture(&c, &mut saved).unwrap();
    assert!(format::dump(&saved).contains("lock_release lock=1 #1 lost_end"));
    assert_eq!(holds(&load_capture(&saved).unwrap()), expected);

    // Пометка, поставленная самим анализом (поток вышел, не отпустив), —
    // тоже переживает сохранение.
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 1, 0, 0);
    w.lock(
        prof_core::format::LockOp::Obtain { shared: false },
        2000,
        id(1),
        1,
    );
    w.zone_begin(2100, id(1));
    w.zone_end(2400, false);
    w.thread_exit(1);
    let mut lost = prof_core::Capture::new();
    lost.ingest_block(&w.finish());
    let before = holds(&lost);
    assert_eq!(before.len(), 1);
    assert!(before[0].3, "выход потока закрывает удержание lost_end");
    let mut saved = Vec::new();
    prof_core::export::save_capture(&lost, &mut saved).unwrap();
    assert_eq!(holds(&load_capture(&saved).unwrap()), before);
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
    for name in [
        "v1_basic",
        "v1_lz4",
        "v1_no_footer",
        "v1_1_locks",
        "v1_1_lock_lost",
        "v1_2_memory",
        "v1_2_callstacks",
        "v1_2_saved_history",
    ] {
        let bytes = std::fs::read(dir().join(format!("{name}.prof")))
            .unwrap_or_else(|e| panic!("образец {name}: {e}"));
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

/// Образец minor 2: учёт памяти — выделения (с весом семплинга, ручной
/// пул со своим адресным пространством), перевыделение, освобождения,
/// отметка перезапуска, модуль и стек, колсайт-пул; чужое расширение со
/// временем между ними (цепочку `dt` не двигает, SPEC §3.1).
fn build_v1_2() -> Vec<u8> {
    use prof_core::format::{AllocRecord, ReallocRecord};
    let info = StreamInfo { minor: 2, ..info() };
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
    let mut blocks = Vec::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.def_callsite(id(1), &Location::new("load", "src/load.rs", 7, "app::load"));
    w.def_callsite(
        id(2),
        &Location::new("arena", "src/arena.rs", 3, "app::arena").with_role(Role::Pool),
    );
    w.def_thread(1, 777, "main");
    w.def_module(1, 0x7FF6_1000_0000, 0x4_0000, r"C:\golden\golden.exe");
    w.def_callstack(1, &[0x7FF6_1000_1234, 0x7FF6_1000_2345, 0x7FF6_1000_3456]);
    blocks.push((0, w.finish()));

    w.begin(Vec::new(), 1, 0, 0);
    w.zone_begin(2000, id(1));
    w.mem_alloc(
        2010,
        &AllocRecord {
            ptr: 0x1_0000,
            size: 256,
            align: 16,
            callstack: 1,
            ..AllocRecord::default()
        },
    );
    w.raw_timed(0xE7, 2015, &[5]);
    w.mem_alloc(
        2020,
        &AllocRecord {
            ptr: 0x2_0000,
            size: 24,
            align: 8,
            weight: 4096,
            ..AllocRecord::default()
        },
    );
    w.mem_alloc(
        2030,
        &AllocRecord {
            ptr: 0x1_0000,
            size: 64,
            align: 8,
            pool: 2,
            space: 2,
            ..AllocRecord::default()
        },
    );
    w.mem_realloc(
        2050,
        &ReallocRecord {
            old_ptr: 0x1_0000,
            new_ptr: 0x3_0000,
            new_size: 512,
            align: 16,
            callstack: 1,
            free_tick: 2040,
            ..ReallocRecord::default()
        },
    );
    w.zone_end(2100, false);
    w.mem_free(2110, 0x1_0000, 2, 0);
    w.mem_free(2120, 0x2_0000, 0, 0);
    blocks.push((1, w.finish()));

    w.begin(Vec::new(), 0, 1, 0);
    w.mem_sample_mark(2200, 1 << 19);
    blocks.push((0, w.finish()));

    for (stream, bytes) in blocks {
        rec.write_block(stream, &bytes, format::BlockMeta::scan(&bytes));
    }
    rec.finish().unwrap()
}

#[test]
fn golden_v1_2_memory() {
    let fresh = build_v1_2();
    check("v1_2_memory", &fresh, true);
    let c = load_capture(&fresh).unwrap();
    assert_eq!(c.info().unwrap().minor, 2);
    let m = c.mem();
    // Живой — новый блок перевыделения (512); образец 24 байт весил 4096
    // и освобождён; блок арены освобождён.
    let live: Vec<_> = m.live().map(|a| (a.ptr, a.size, a.bytes)).collect();
    assert_eq!(live, [(0x3_0000, 512, 512)]);
    assert_eq!(
        m.uncertain(),
        (1, 512),
        "перезапуск в конце — живые под вопросом"
    );
    assert_eq!(m.live_bytes(), 0);
    assert!(m.is_sampled());
    // 0,5 нс на тик от эпохи 1000: 2050 тиков → 525 нс.
    assert_eq!(
        m.total().peak(),
        Some((4672, 525)),
        "4096 + 64 + 512 после перевыделения"
    );
    assert_eq!(m.pool(2).and_then(|p| p.series().peak()), Some((64, 515)));
    assert_eq!(m.callstack(1).map(<[u64]>::len), Some(3));
    let (module, offset) = m.module_of(0x7FF6_1000_2345).unwrap();
    assert_eq!((module.file_name(), offset), ("golden.exe", 0x2345));
    // Приписка к зоне и чужое расширение не сдвинули времена.
    let z = c.lane(1).unwrap().zones(0)[0];
    assert_eq!((z.start_ns, z.end_ns), (500, 550));
    let by_zone = m.callsite(id(1)).unwrap();
    assert_eq!((by_zone.allocs, by_zone.frees), (4, 1));
    assert_eq!(m.epochs(), [(600, 1 << 19)]);
}

/// Поток minor 1 с пользовательскими расширениями `0x80–0x83`
/// (`Profiler::ext_record` писал их и до учёта памяти): это не записи
/// памяти — читатель пропускает их как неизвестные, времена записей ядра
/// целы, учёт памяти пуст.
#[test]
fn minor_1_user_extensions_0x80_are_not_memory_records() {
    let build = |minor: u16| {
        let info = StreamInfo { minor, ..info() };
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
        w.begin(Vec::new(), 0, 0, 0);
        w.def_callsite(id(1), &Location::new("work", "src/w.rs", 1, "w"));
        w.def_thread(1, 777, "main");
        let sys = w.finish();
        rec.write_block(0, &sys, format::BlockMeta::scan(&sys));
        w.begin(Vec::new(), 1, 0, 0);
        w.zone_begin(2000, id(1));
        // Пользовательские записи: по форме — `MemAlloc` / `MemFree`.
        w.raw(0x80, &[0, 0x10, 64, 8, 0, 0]);
        w.raw(0x81, &[0, 0x10]);
        w.raw(0x83, &[0, 0]);
        w.zone_end(2100, false);
        let b = w.finish();
        rec.write_block(1, &b, format::BlockMeta::scan(&b));
        rec.finish().unwrap()
    };
    let old = load_capture(&build(1)).unwrap();
    assert_eq!(old.info().unwrap().minor, 1);
    assert!(old.mem().is_empty(), "minor 1: 0x80–0x83 — не память");
    assert!(old.mem().epochs().is_empty());
    let z = old.lane(1).unwrap().zones(0)[0];
    assert_eq!((z.start_ns, z.end_ns), (500, 550));
    assert!(format::dump(&build(1)).contains("unknown"));
    // Те же байты в потоке minor 2 — записи памяти.
    let new = load_capture(&build(2)).unwrap();
    assert!(!new.mem().is_empty());
}

/// Образец minor 2 со стеками вызовов (фаза 5b, без смены minor — только
/// необязательные поля §3.1): `ZoneBeginEx` с флагом `callstack` — без
/// прочего и вместе с текстом, числом и цветом (стек — последним полем);
/// сообщение со стеком; `LockWait` со стеком места ожидания и без;
/// модуль и два стека; будущий вид ядра со временем между записями.
fn callstack_blocks() -> Vec<(u32, Vec<u8>)> {
    use prof_core::format::LockOp;
    let mut w = BlockWriter::new();
    let mut blocks = Vec::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.def_callsite(id(1), &Location::new("load", "src/load.rs", 7, "app::load"));
    w.def_callsite(
        id(2),
        &Location::new("parse", "src/parse.rs", 9, "app::parse"),
    );
    w.def_callsite(
        id(3),
        &Location::new("message", "src/load.rs", 12, "app::load").with_role(Role::Message),
    );
    w.def_callsite(
        id(4),
        &Location::new("assets", "src/assets.rs", 5, "assets").with_role(Role::Lock),
    );
    w.def_thread(1, 777, "main");
    w.def_module(1, 0x7FF6_1000_0000, 0x4_0000, r"C:\golden\golden.exe");
    w.def_callstack(1, &[0x7FF6_1000_1234, 0x7FF6_1000_2345]);
    w.def_callstack(2, &[0x7FF6_1000_3456, 0x7FF6_1000_1234, 0x7FF6_1000_2345]);
    blocks.push((0, w.finish()));

    w.begin(Vec::new(), 1, 0, 0);
    w.zone_begin_stacked(2000, id(1), None, None, None, 1);
    w.zone_begin_stacked(
        2010,
        id(2),
        Some("chunk 3"),
        Some(ZoneValue::U64(42)),
        Some(0x80_40C0),
        2,
    );
    w.raw_timed(0x3E, 2015, &[1, 2]); // будущий вид ядра
    w.message_stacked(2020, Level::Warn, None, id(3), "slow chunk", 2);
    w.lock_wait(2030, id(4), 1, 1);
    w.lock(LockOp::Mark { site: id(2) }, 2030, id(4), 1);
    w.lock(LockOp::Obtain { shared: false }, 2060, id(4), 1);
    w.lock(LockOp::Release, 2070, id(4), 1);
    w.lock_wait(2075, id(4), 1, 0);
    w.lock(LockOp::Obtain { shared: false }, 2080, id(4), 1);
    w.lock(LockOp::Release, 2085, id(4), 1);
    w.zone_end(2090, false);
    w.zone_end(2100, false);
    blocks.push((1, w.finish()));
    blocks
}

fn build_v1_2_callstacks() -> Vec<u8> {
    let info = StreamInfo { minor: 2, ..info() };
    let mut rec = StreamRecorder::with_writer(
        Vec::new(),
        &info,
        RecorderOptions {
            compression: Compression::None,
            flush_interval: std::time::Duration::MAX,
        },
    )
    .unwrap();
    for (stream, bytes) in callstack_blocks() {
        rec.write_block(stream, &bytes, format::BlockMeta::scan(&bytes));
    }
    rec.finish().unwrap()
}

#[test]
fn golden_v1_2_callstacks() {
    use prof_core::CallstackId;
    let fresh = build_v1_2_callstacks();
    check("v1_2_callstacks", &fresh, true);
    let c = load_capture(&fresh).unwrap();
    assert_eq!(c.info().unwrap().minor, 2);
    assert_eq!(c.integrity().malformed_records, 0);
    let lane = c.lane(1).unwrap();
    let outer = lane.zones(0)[0];
    let inner = lane.zones(1)[0];
    // 0,5 нс на тик от эпохи 1000; будущий вид ядра не сдвинул времена.
    assert_eq!((outer.start_ns, outer.end_ns), (500, 550));
    assert_eq!((inner.start_ns, inner.end_ns), (505, 545));
    assert_eq!(lane.zone_callstack(&outer), Some(CallstackId(1)));
    assert_eq!(lane.zone_callstack(&inner), Some(CallstackId(2)));
    assert_eq!(lane.arg(&inner), Some("chunk 3"));
    assert_eq!(lane.zone_value(&inner), Some(ZoneValue::U64(42)));
    assert_eq!(lane.zone_color(&inner), Some(0x80_40C0));
    assert_eq!(c.callstack(CallstackId(2)).map(<[u64]>::len), Some(3));
    let m = lane.messages()[0];
    assert_eq!((m.time_ns, m.callstack), (510, CallstackId(2)));
    let track = &c.locks()[0];
    let waits: Vec<_> = track
        .waits()
        .iter()
        .map(|w| (w.start_ns, w.callstack))
        .collect();
    assert_eq!(waits, [(515, CallstackId(1)), (537, CallstackId::NONE)]);
    let (module, offset) = c.module_of(0x7FF6_1000_3456).unwrap();
    assert_eq!((module.file_name(), offset), ("golden.exe", 0x3456));
    // Перечитанная история пишет то же.
    let mut saved = Vec::new();
    prof_core::export::save_capture(&c, &mut saved).unwrap();
    let back = load_capture(&saved).unwrap();
    let lane = back.lane(1).unwrap();
    assert_eq!(lane.zone_callstack(&lane.zones(1)[0]), Some(CallstackId(2)));
    assert_eq!(lane.messages()[0].callstack, CallstackId(2));
    let waits: Vec<_> = back.locks()[0]
        .waits()
        .iter()
        .map(|w| w.callstack)
        .collect();
    assert_eq!(waits, [CallstackId(1), CallstackId::NONE]);
}

/// Читатель minor 2 до стеков (фаза 6) — эмуляция его разбора полей:
/// `ZoneBeginEx` — по битам 0–2 флагов, `LockWait` — три поля; всё, что
/// дальше, — лишние байты (§3.1). На образце со стеками он получает те же
/// зоны (без стеков), тексты и времена: поле `callstack_id` —
/// последнее, запись пропускается по `len`.
#[test]
fn pre_callstack_reader_skips_stack_fields() {
    use prof_core::format::{BlockReader, Record};
    let mut legacy = Vec::new();
    let mut current = Vec::new();
    for (_, block) in callstack_blocks() {
        let block = block.as_slice();
        for r in BlockReader::new(block).unwrap() {
            let r = r.unwrap();
            current.push(match r {
                Record::ZoneBegin { tick, text, .. } => format!("zb {tick} {text:?}"),
                Record::LockWait { tick, instance, .. } => format!("lw {tick} {instance}"),
                Record::Message { tick, text, .. } => format!("m {tick} {text}"),
                Record::ZoneEnd { tick, .. } => format!("ze {tick}"),
                _ => continue,
            });
        }
        legacy.extend(legacy_records(block));
    }
    assert_eq!(legacy, current);
    assert_eq!(legacy.len(), 7);
}

/// Разбор записей блока так, как его делал читатель minor 2 до фазы 5b:
/// только известные ему поля каждой записи, остальное — по `len`.
fn legacy_records(block: &[u8]) -> Vec<String> {
    fn varint(b: &[u8], at: &mut usize) -> u64 {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let byte = b[*at];
            *at += 1;
            v |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    }
    let zigzag = |v: u64| ((v >> 1) as i64) ^ -((v & 1) as i64);
    let mut at = 0;
    let _stream = varint(block, &mut at);
    let _seq = varint(block, &mut at);
    let mut tick = u64::from_le_bytes(block[at..at + 8].try_into().unwrap());
    at += 8;
    let _dropped = varint(block, &mut at);
    let mut out = Vec::new();
    while at < block.len() {
        let kind = block[at];
        at += 1;
        let len = varint(block, &mut at) as usize;
        let p = &block[at..at + len];
        at += len;
        // Виды ядра 0x01–0x3F, кроме приписок 0x04–0x06, начинаются с `dt`.
        let timed = (0x01..=0x3F).contains(&kind) && !(0x04..=0x06).contains(&kind);
        let mut c = 0;
        if timed {
            tick = tick.wrapping_add_signed(zigzag(varint(p, &mut c)));
        }
        match kind {
            0x03 => {
                let _callsite = varint(p, &mut c);
                let flags = varint(p, &mut c);
                let text = (flags & 1 != 0).then(|| {
                    let n = varint(p, &mut c) as usize;
                    String::from_utf8(p[c..c + n].to_vec()).unwrap()
                });
                out.push(format!("zb {tick} {:?}", text.as_deref()));
            }
            0x01 => out.push(format!("zb {tick} None")),
            0x02 => out.push(format!("ze {tick}")),
            0x18 => {
                let _lock = varint(p, &mut c);
                out.push(format!("lw {tick} {}", varint(p, &mut c)));
            }
            0x11 => {
                c += 1 + 4; // уровень, цвет
                let n = varint(p, &mut c) as usize;
                out.push(format!(
                    "m {tick} {}",
                    String::from_utf8_lossy(&p[c..c + n])
                ));
            }
            _ => {}
        }
    }
    out
}

/// Образец minor 2 с идентичностью сборки модулей (аудит фазы 5b, без
/// смены minor — необязательный хвост `DefModule`, PROTOCOL §3.5): PDB,
/// build-id, модуль без идентичности, хвост с неизвестным тегом перед
/// PDB; стек в модуле с PDB.
fn module_identity_blocks() -> Vec<(u32, Vec<u8>)> {
    use prof_core::ModuleIdentity;
    use prof_core::format::{kind, module_tag, put_str, put_varint};
    let guid = [
        0x78, 0x56, 0x34, 0x12, 0xBC, 0x9A, 0xF0, 0xDE, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD,
        0xEF,
    ];
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), 0, 0, 0);
    w.def_module_with(
        1,
        0x7FF6_1000_0000,
        0x4_0000,
        r"C:\golden\golden.exe",
        &ModuleIdentity::Pdb { guid, age: 3 },
    );
    w.def_module_with(
        2,
        0x7FFA_0000_0000,
        0x1_0000,
        "/usr/lib/libgolden.so",
        &ModuleIdentity::BuildId(std::sync::Arc::from(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01][..])),
    );
    w.def_module(3, 0x7FFB_0000_0000, 0x2_0000, r"C:\golden\old.dll");
    // Будущий тег хвоста (0x7F) перед PDB: пропуск по `len`.
    let mut p = Vec::new();
    put_varint(&mut p, 4);
    p.extend_from_slice(&0x7FFC_0000_0000u64.to_le_bytes());
    put_varint(&mut p, 0x3000);
    put_str(&mut p, r"C:\golden\future.dll");
    p.extend_from_slice(&[0x7F, 2, 0xAA, 0xBB, module_tag::PDB, 20]);
    p.extend_from_slice(&guid);
    p.extend_from_slice(&9u32.to_le_bytes());
    w.raw(kind::DEF_MODULE, &p);
    w.def_callstack(1, &[0x7FF6_1000_1234, 0x7FFA_0000_0100]);
    vec![(0, w.finish())]
}

fn build_v1_2_module_identity() -> Vec<u8> {
    let info = StreamInfo { minor: 2, ..info() };
    let mut rec = StreamRecorder::with_writer(
        Vec::new(),
        &info,
        RecorderOptions {
            compression: Compression::None,
            flush_interval: std::time::Duration::MAX,
        },
    )
    .unwrap();
    for (stream, bytes) in module_identity_blocks() {
        rec.write_block(stream, &bytes, format::BlockMeta::scan(&bytes));
    }
    rec.finish().unwrap()
}

#[test]
fn golden_v1_2_module_identity() {
    use prof_core::ModuleIdentity;
    let fresh = build_v1_2_module_identity();
    check("v1_2_module_identity", &fresh, true);
    let c = load_capture(&fresh).unwrap();
    assert_eq!(c.integrity().malformed_records, 0);
    let identity = |addr: u64| c.module_of(addr).map(|(m, _)| m.identity.clone());
    let pdb = identity(0x7FF6_1000_1234).unwrap();
    assert_eq!(
        pdb.symbol_key().as_deref(),
        Some("123456789ABCDEF00123456789ABCDEF3")
    );
    assert_eq!(
        identity(0x7FFA_0000_0100).and_then(|i| i.symbol_key()),
        Some("deadbeef01".to_owned())
    );
    assert_eq!(identity(0x7FFB_0000_0000), Some(ModuleIdentity::Unknown));
    let ModuleIdentity::Pdb { age, .. } = identity(0x7FFC_0000_0000).unwrap() else {
        panic!("хвост с будущим тегом");
    };
    assert_eq!(age, 9);
    // Перечитанная история пишет то же.
    let mut saved = Vec::new();
    prof_core::export::save_capture(&c, &mut saved).unwrap();
    let back = load_capture(&saved).unwrap();
    let mods: Vec<_> = back
        .mem()
        .modules()
        .iter()
        .map(|m| (m.id, m.identity.clone()))
        .collect();
    let orig: Vec<_> = c
        .mem()
        .modules()
        .iter()
        .map(|m| (m.id, m.identity.clone()))
        .collect();
    assert_eq!(mods, orig);
}

/// Читатель `DefModule` до поля идентичности: `id`, `base`, `size`,
/// `path`, остаток — лишние байты (§3.1). На образце с хвостами он
/// получает те же модули.
#[test]
fn pre_identity_reader_skips_the_module_tail() {
    use prof_core::format::{BlockReader, Record, kind};
    for (_, block) in module_identity_blocks() {
        let current: Vec<(u32, u64, u64, String)> = BlockReader::new(&block)
            .unwrap()
            .filter_map(|r| match r.unwrap() {
                Record::DefModule {
                    id,
                    base,
                    size,
                    path,
                    ..
                } => Some((id, base, size, path.to_owned())),
                _ => None,
            })
            .collect();
        // Разбор по байтам блока, как у читателя без хвоста.
        let mut old = Vec::new();
        let mut at = 0;
        let varint = |b: &[u8], at: &mut usize| {
            let (mut v, mut shift) = (0u64, 0);
            loop {
                let byte = b[*at];
                *at += 1;
                v |= u64::from(byte & 0x7F) << shift;
                if byte & 0x80 == 0 {
                    return v;
                }
                shift += 7;
            }
        };
        let _ = varint(&block, &mut at);
        let _ = varint(&block, &mut at);
        at += 8;
        let _ = varint(&block, &mut at);
        while at < block.len() {
            let k = block[at];
            at += 1;
            let len = varint(&block, &mut at) as usize;
            let p = &block[at..at + len];
            at += len;
            if k != kind::DEF_MODULE {
                continue;
            }
            let mut c = 0;
            let id = varint(p, &mut c) as u32;
            let base = u64::from_le_bytes(p[c..c + 8].try_into().unwrap());
            c += 8;
            let size = varint(p, &mut c);
            let n = varint(p, &mut c) as usize;
            let path = String::from_utf8(p[c..c + n].to_vec()).unwrap();
            old.push((id, base, size, path));
        }
        assert_eq!(old, current);
        assert_eq!(old.len(), 4);
    }
}

/// Образец сохранённой истории: отметка `SavedHistory` (срез и загрузка из
/// повреждённого файла) и места потерь — до событий.
fn build_v1_2_saved_history() -> Vec<u8> {
    let info = StreamInfo { minor: 2, ..info() };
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
    w.begin(Vec::new(), 0, 0, 0);
    w.saved_history(true, 1_500);
    w.lock_losses(0, [(1_000, 1_100)]);
    w.lock_losses(3, [(1_000, 1_100)]);
    let bytes = w.finish();
    rec.write_block(0, &bytes, format::BlockMeta::scan(&bytes));
    rec.finish().unwrap()
}

#[test]
fn golden_v1_2_saved_history() {
    let fresh = build_v1_2_saved_history();
    check("v1_2_saved_history", &fresh, true);
    let dump = format::dump(&fresh);
    assert!(dump.contains("saved_history cut=true since=1500"), "{dump}");
    let c = load_capture(&fresh).unwrap();
    // Файл цел, но история в нём — нет.
    assert_eq!(c.integrity().malformed_records, 1);
}
