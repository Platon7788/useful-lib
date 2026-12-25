//! Символизация настоящего образа: сам тестовый исполняемый файл и его
//! PDB (цель `*-pc-windows-msvc`). Адреса — `fn as usize` и адреса
//! возврата из `backtrace::trace`; база модуля — `module_base_address`
//! кадра (без `unsafe`). Проверяются имя, файл:строка, инлайн-цепочка,
//! несовпадение GUID, поиск в раскладке symbol store, отсутствие PDB,
//! экспорт системной DLL, кэш и параллельные запросы, фоновый сервис.
//!
//! Строки проверяются относительно `line!()` — тест не зависит от путей
//! машины. Работает и в `--profile release-pdb` (инлайн, LTO).

#![cfg(all(windows, target_env = "msvc"))]

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use object::Object;
use object::read::pe::{ExportTarget, ImageNtHeaders, ImageOptionalHeader as _, PeFile};
use prof_symbols::{
    AddressKind, ErrorKind, InlineLabel, LabelStyle, Lookup, ModuleInfo, ModuleState, Precision,
    Priority, SymbolConfig, SymbolError, SymbolService, SymbolSource, Symbolizer,
};

// ── подопытные функции ─────────────────────────────────────────────────

const MARKER_LINE: u32 = line!() + 2;
#[inline(never)]
fn marker_function(x: u64) -> u64 {
    std::hint::black_box(x).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// Адреса возврата кадров стека вызывающего.
type Trace = Vec<u64>;

/// Обход стека. Своего кадра в нём может не быть: на x86 стек обходит
/// dbghelp, в оптимизированной сборке — начиная с вызывающего.
#[inline(never)]
fn leaf_capture() -> Trace {
    let mut v = Vec::new();
    backtrace::trace(|f| {
        v.push(f.ip() as u64);
        true
    });
    std::hint::black_box(v)
}

/// Вызывающий без встроенных функций.
#[inline(never)]
fn plain_caller() -> Trace {
    let v = leaf_capture();
    std::hint::black_box(v)
}

/// Кадр функции `start` в стеке: адрес возврата сразу за её началом
/// (подопытные функции короче 1 КиБ; `symbol_address` у `backtrace` на
/// Windows — сам адрес, не начало функции).
fn frame_in(trace: &[u64], start: u64) -> u64 {
    *trace
        .iter()
        .find(|&&ip| ip > start && ip - start < 0x400)
        .unwrap_or_else(|| panic!("кадра {start:#x} нет в {trace:x?}"))
}

const INLINE_CALL_LINE: u32 = line!() + 3;
#[inline(always)]
fn inlined_middle() -> Trace {
    let v = leaf_capture();
    std::hint::black_box(v)
}

const OUTER_CALL_LINE: u32 = line!() + 3;
#[inline(never)]
fn outer_caller() -> Trace {
    let v = inlined_middle();
    std::hint::black_box(v)
}

// ── окружение ──────────────────────────────────────────────────────────

fn exe() -> PathBuf {
    std::env::current_exe().expect("путь теста")
}

/// Модуль теста: база — у кадра, чей образ содержит эту функцию.
fn this_module() -> ModuleInfo {
    let me = this_module as *const () as u64;
    let size = size_of_image(&exe());
    let mut found = None;
    backtrace::trace(|f| {
        found = f
            .module_base_address()
            .map(|b| b as u64)
            .filter(|b| (*b..b + size).contains(&me));
        found.is_none()
    });
    let base = found.expect("база модуля теста");
    ModuleInfo::new(exe().display().to_string(), base, size)
}

fn size_of_image(path: &Path) -> u64 {
    let data = std::fs::read(path).unwrap();
    let size = match object::File::parse(&*data).expect("PE") {
        object::File::Pe32(pe) => pe.nt_headers().optional_header().size_of_image(),
        object::File::Pe64(pe) => pe.nt_headers().optional_header().size_of_image(),
        other => panic!("не PE: {:?}", other.format()),
    };
    u64::from(size)
}

/// Экспорт с именами: `(RVA, имя)` по RVA.
fn named_exports<Pe: ImageNtHeaders>(pe: &PeFile<'_, Pe>) -> Vec<(u32, String)> {
    let table = pe.export_table().unwrap().expect("экспорт");
    let mut named: Vec<_> = table
        .exports()
        .unwrap()
        .into_iter()
        .filter_map(|e| match (e.name, e.target) {
            (Some(n), ExportTarget::Address(rva)) => {
                Some((rva, String::from_utf8_lossy(n).into_owned()))
            }
            _ => None,
        })
        .collect();
    named.sort();
    named
}

/// PDB теста (путь из CodeView; rustc пишет только имя файла —
/// `/PDBALTPATH:%_PDB%`, тогда PDB рядом с exe), GUID+age в раскладке
/// symbol store.
fn codeview(path: &Path) -> (PathBuf, String) {
    let data = std::fs::read(path).unwrap();
    let f = object::File::parse(&*data).unwrap();
    let cv = f.pdb_info().unwrap().expect("CodeView");
    let g = cv.guid();
    let mut key = format!(
        "{:08X}{:04X}{:04X}",
        u32::from_le_bytes([g[0], g[1], g[2], g[3]]),
        u16::from_le_bytes([g[4], g[5]]),
        u16::from_le_bytes([g[6], g[7]])
    );
    for b in &g[8..] {
        key.push_str(&format!("{b:02X}"));
    }
    key.push_str(&format!("{:X}", cv.age()));
    assert!(f.section_by_name(".text").is_some());
    let pdb = PathBuf::from(String::from_utf8_lossy(cv.path()).into_owned());
    let pdb = if pdb.is_absolute() {
        pdb
    } else {
        path.parent().unwrap().join(pdb)
    };
    assert!(pdb.is_file(), "{}", pdb.display());
    (pdb, key)
}

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("prof-symbols")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Копия исполняемого файла теста (без PDB рядом).
fn copy_exe(dir: &Path) -> PathBuf {
    let dst = dir.join(exe().file_name().unwrap());
    std::fs::copy(exe(), &dst).unwrap();
    dst
}

fn ends_with_fn(name: &str, f: &str) -> bool {
    name == f || name.ends_with(&format!("::{f}"))
}

// ── тесты ──────────────────────────────────────────────────────────────

#[test]
fn function_address_resolves_to_name_file_and_line() {
    if common::ran_with_pdb(
        "prof-symbols",
        "resolve",
        "function_address_resolves_to_name_file_and_line",
    ) {
        return;
    }
    let m = this_module();
    let sym = Symbolizer::default();
    let addr = marker_function as *const () as u64;
    assert!(m.contains(addr));
    let f = sym.resolve(&m, addr).expect("символ");
    assert!(ends_with_fn(&f.function, "marker_function"), "{f:?}");
    assert_eq!(f.precision, Precision::Lines);
    assert!(
        f.file.as_deref().is_some_and(|p| p.ends_with("resolve.rs")),
        "{f:?}"
    );
    let line = f.line.expect("строка");
    assert!(
        (MARKER_LINE..=MARKER_LINE + 1).contains(&line),
        "строка {line}, ожидалась {MARKER_LINE}"
    );
    assert_eq!(f.symbol_offset, Some(0));
    assert_eq!(f.offset, addr - m.base);
    assert_eq!(&*f.module, m.file_name());
    // Символы — из PDB по пути CodeView.
    let st = sym.modules();
    assert!(
        matches!(&st[0].state, ModuleState::Loaded { source: SymbolSource::Pdb(p), note: None } if p.to_lowercase().ends_with(".pdb")),
        "{st:?}"
    );
    std::hint::black_box(marker_function(1));
}

#[test]
fn return_address_in_outer_resolves_with_inline_chain() {
    if common::ran_with_pdb(
        "prof-symbols",
        "resolve",
        "return_address_in_outer_resolves_with_inline_chain",
    ) {
        return;
    }
    let m = this_module();
    let sym = Symbolizer::default();
    let trace = outer_caller();
    let ret = frame_in(&trace, outer_caller as *const () as u64);
    let f = sym.resolve_return(&m, ret).expect("символ");
    assert!(ends_with_fn(&f.function, "outer_caller"), "{f:?}");
    assert_eq!(f.line, Some(OUTER_CALL_LINE), "{f:?}");
    let inl = f.inlined.first().expect("встроенная inlined_middle");
    assert!(ends_with_fn(&inl.function, "inlined_middle"), "{f:?}");
    assert_eq!(inl.line, Some(INLINE_CALL_LINE), "{f:?}");
    assert!(
        inl.file
            .as_deref()
            .is_some_and(|p| p.ends_with("resolve.rs"))
    );
    // Подписи.
    let label = f.label();
    assert!(
        label.contains("inlined_middle (resolve.rs:") && label.contains(" ← "),
        "{label}"
    );
    let mut s = String::new();
    f.write_label(
        &mut s,
        LabelStyle {
            inline: InlineLabel::Physical,
            ..LabelStyle::default()
        },
    );
    assert!(
        s.ends_with(&format!("outer_caller (resolve.rs:{OUTER_CALL_LINE})")),
        "{s}"
    );
    // Кадр без встроенных вызовов.
    let ret = frame_in(&plain_caller(), plain_caller as *const () as u64);
    let f = sym.resolve_return(&m, ret).expect("символ plain_caller");
    assert!(ends_with_fn(&f.function, "plain_caller"), "{f:?}");
    assert!(f.inlined.is_empty(), "{f:?}");
}

#[test]
fn mismatched_guid_is_reported_and_not_used() {
    if common::ran_with_pdb(
        "prof-symbols",
        "resolve",
        "mismatched_guid_is_reported_and_not_used",
    ) {
        return;
    }
    let dir = scratch("mismatch");
    let copy = copy_exe(&dir);
    let mut bytes = std::fs::read(&copy).unwrap();
    // Запись CodeView: `RSDS` + GUID (сама строка `RSDS` встречается и в
    // коде разборщика — ищется вместе с GUID).
    let guid = object::File::parse(&*bytes)
        .unwrap()
        .pdb_info()
        .unwrap()
        .unwrap()
        .guid();
    let mut sig = b"RSDS".to_vec();
    sig.extend_from_slice(&guid);
    let at = bytes
        .windows(sig.len())
        .position(|w| w == sig)
        .expect("CodeView RSDS");
    bytes[at + 4] ^= 0xFF; // первый байт GUID
    std::fs::write(&copy, &bytes).unwrap();
    // Настоящий PDB — рядом с копией (его GUID теперь не совпадает).
    let (pdb, _) = codeview(&exe());
    std::fs::copy(&pdb, dir.join(pdb.file_name().unwrap())).unwrap();
    let m = ModuleInfo::new(copy.display().to_string(), 0x1_4000_0000, 0);
    let sym = Symbolizer::default();
    let off = marker_function as *const () as u64 - this_module().base;
    let e = sym.resolve(&m, m.base + off).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::PdbMismatch, "{e}");
    assert!(e.to_string().contains("does not match"), "{e}");
    assert!(matches!(
        &sym.modules()[0].state,
        ModuleState::Failed(SymbolError::PdbMismatch { .. })
    ));
}

#[test]
fn module_size_mismatch_is_reported() {
    let sym = Symbolizer::default();
    let m = ModuleInfo::new(exe().display().to_string(), 0x1_4000_0000, 0x1000);
    let e = sym.resolve(&m, m.base + 0x10).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::ModuleMismatch, "{e}");
}

#[test]
fn symbol_store_layout_is_searched_and_pdb_path_can_be_disabled() {
    if common::ran_with_pdb(
        "prof-symbols",
        "resolve",
        "symbol_store_layout_is_searched_and_pdb_path_can_be_disabled",
    ) {
        return;
    }
    let (pdb, key) = codeview(&exe());
    let bin = scratch("store-bin");
    let copy = copy_exe(&bin);
    let off = marker_function as *const () as u64 - this_module().base;
    let m = ModuleInfo::new(copy.display().to_string(), 0x1_4000_0000, 0);

    // Без пути из CodeView и без PDB рядом — «PDB не найден»; экспорта у
    // exe нет → модуль без символов, кадр — модуль+смещение у вызывающего.
    let mut cfg = SymbolConfig::new();
    cfg.use_pdb_path = false;
    let sym = Symbolizer::new(cfg.clone());
    let e = sym.resolve(&m, m.base + off).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::PdbNotFound, "{e}");

    // Раскладка symbol store: name.pdb/GUIDAGE/name.pdb.
    let store = scratch("store");
    let name = pdb.file_name().unwrap();
    let dst = store.join(name).join(&key).join(name);
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    std::fs::copy(&pdb, &dst).unwrap();
    let sym = Symbolizer::new(cfg.with_search_path(&store));
    let f = sym.resolve(&m, m.base + off).expect("символ из store");
    assert!(ends_with_fn(&f.function, "marker_function"));
    match &sym.modules()[0].state {
        ModuleState::Loaded {
            source: SymbolSource::Pdb(p),
            ..
        } => assert!(p.contains(&key), "{p}"),
        s => panic!("{s:?}"),
    }
}

#[test]
fn system_dll_without_pdb_falls_back_to_exports() {
    let dll = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()))
        .join("System32")
        .join("kernel32.dll");
    let data = std::fs::read(&dll).unwrap();
    let named = match object::File::parse(&*data).unwrap() {
        object::File::Pe32(pe) => named_exports(&pe),
        object::File::Pe64(pe) => named_exports(&pe),
        other => panic!("не PE: {:?}", other.format()),
    };
    // Экспорт, за которым следующий — не ближе 2 байт.
    let (rva, name) = named
        .windows(2)
        .find(|w| w[1].0 > w[0].0 + 2 && !w[0].1.starts_with('?'))
        .map(|w| w[0].clone())
        .expect("экспорт");
    let m = ModuleInfo::new(
        dll.display().to_string(),
        0x7FF8_0000_0000,
        size_of_image(&dll),
    );
    let sym = Symbolizer::default();
    let f = sym
        .resolve(&m, m.base + u64::from(rva) + 1)
        .expect("экспорт");
    assert_eq!(f.precision, Precision::Export);
    assert_eq!(&*f.function, name);
    assert_eq!(f.symbol_offset, Some(1));
    assert_eq!(&*f.label(), format!("{name}+0x1 [export]"));
    match &sym.modules()[0].state {
        ModuleState::Loaded {
            source: SymbolSource::Exports,
            note: Some(e),
        } => assert_eq!(e.kind(), ErrorKind::PdbNotFound),
        s => panic!("{s:?}"),
    }
    // Ниже первого экспорта — символа нет.
    let first = named[0].0;
    if first > 0x1000 {
        assert_eq!(
            sym.resolve(&m, m.base + 0x10).unwrap_err(),
            SymbolError::NoSymbol
        );
    }
    // Без экспорта — модуль без символов.
    let sym = Symbolizer::new(SymbolConfig::new().without_exports());
    assert_eq!(
        sym.resolve(&m, m.base + u64::from(rva)).unwrap_err().kind(),
        ErrorKind::PdbNotFound
    );
}

#[test]
fn cache_and_parallel_requests_agree() {
    if common::ran_with_pdb(
        "prof-symbols",
        "resolve",
        "cache_and_parallel_requests_agree",
    ) {
        return;
    }
    let m = this_module();
    let sym = Arc::new(Symbolizer::default());
    let trace = outer_caller();
    let mut addrs: Vec<u64> = trace.iter().copied().filter(|a| m.contains(*a)).collect();
    // На x86 у встроенных кадров тот же адрес, а промах кэша — один.
    addrs.sort_unstable();
    addrs.dedup();
    assert!(addrs.len() >= 3);
    let reference: Vec<_> = addrs.iter().map(|&a| sym.resolve_return(&m, a)).collect();
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                let fresh = Symbolizer::default();
                for _ in 0..50 {
                    for (a, want) in addrs.iter().zip(&reference) {
                        assert_eq!(&sym.resolve_return(&m, *a), want);
                        assert_eq!(&fresh.resolve_return(&m, *a), want);
                    }
                }
            });
        }
    });
    let st = sym.stats();
    assert_eq!((st.modules, st.modules_loaded), (1, 1));
    assert_eq!(st.cache_misses, addrs.len() as u64, "{st:?}");
    assert_eq!(st.cache_hits, st.lookups - addrs.len() as u64);
    assert!(st.cache_bytes > 0 && st.interned.0 > 0);
    // Из кэша — тот же Arc.
    let a = sym.resolve_return(&m, addrs[0]).unwrap();
    let b = sym.cached_return(&m, addrs[0]).unwrap().unwrap();
    assert!(Arc::ptr_eq(&a, &b));
    sym.clear_cache();
    assert!(sym.cached_return(&m, addrs[0]).is_none());
}

#[test]
fn service_resolves_in_background_and_signals_readiness() {
    if common::ran_with_pdb(
        "prof-symbols",
        "resolve",
        "service_resolves_in_background_and_signals_readiness",
    ) {
        return;
    }
    let m = this_module();
    let sym = Arc::new(Symbolizer::default());
    let (tx, rx) = mpsc::channel();
    let events = Arc::new(AtomicUsize::new(0));
    let ev2 = events.clone();
    let tx = std::sync::Mutex::new(tx);
    let svc = SymbolService::new(sym.clone(), move |e| {
        ev2.fetch_add(1, Ordering::SeqCst);
        let _ = tx.lock().unwrap().send(e.clone());
    })
    .unwrap();

    let ret = frame_in(&outer_caller(), outer_caller as *const () as u64);
    // Одиночный запрос: сначала «в очереди», по событию — готово.
    assert_eq!(
        svc.lookup(&m, ret, AddressKind::Return, Priority::Visible),
        Lookup::Pending
    );
    let ev = rx.recv().unwrap();
    assert_eq!(ev.resolved + ev.failed, 1);
    match svc.lookup(&m, ret, AddressKind::Return, Priority::Visible) {
        Lookup::Ready(f) => assert!(ends_with_fn(&f.function, "outer_caller")),
        other => panic!("{other:?}"),
    }

    // Пакет: событие с id в `finished`.
    let base = marker_function as *const () as u64;
    let batch: Vec<u64> = (0..200u64).map(|i| base + i).collect();
    let id = svc
        .request(
            batch.iter().map(|&a| (&m, a)),
            AddressKind::Instruction,
            Priority::Background,
        )
        .expect("не всё в кэше");
    let mut done = false;
    while !done {
        let ev = rx.recv().unwrap();
        done = ev.finished.contains(&id);
    }
    svc.wait_idle();
    assert_eq!(svc.pending(), 0);
    assert!(
        svc.request(
            batch.iter().map(|&a| (&m, a)),
            AddressKind::Instruction,
            Priority::Background
        )
        .is_none(),
        "всё в кэше — запроса нет"
    );
    // Отмена: большой пакет, отменённый сразу, досчитывается частично.
    let many: Vec<u64> = (0..20_000u64).map(|i| m.base + 0x1000 + i * 3).collect();
    let id = svc
        .request(
            many.iter().map(|&a| (&m, a)),
            AddressKind::Instruction,
            Priority::Background,
        )
        .unwrap();
    let cancelled = svc.cancel(id);
    svc.wait_idle();
    let st = svc.stats();
    assert_eq!(st.cancelled as usize, cancelled);
    assert!(cancelled > 0, "отмена успела раньше досчёта");
    assert_eq!(st.queued, 0);
    // Простой: событий больше нет (поток ждёт запрос, не опрашивает).
    let n = events.load(Ordering::SeqCst);
    drop(svc);
    assert_eq!(events.load(Ordering::SeqCst), n);
    while rx.try_recv().is_ok() {}
}

// ── идентичность сборки из записи (`DefModule`) ────────────────────────

/// Идентичность модуля теста — как её пишет `prof-stack` (CodeView `RSDS`).
fn identity(path: &Path) -> prof_core::ModuleIdentity {
    let data = std::fs::read(path).unwrap();
    let file = object::File::parse(&*data).unwrap();
    let cv = file.pdb_info().unwrap().unwrap();
    prof_core::ModuleIdentity::Pdb {
        guid: cv.guid(),
        age: cv.age(),
    }
}

#[test]
fn known_identity_is_checked_against_the_found_image() {
    if common::ran_with_pdb(
        "prof-symbols",
        "resolve",
        "known_identity_is_checked_against_the_found_image",
    ) {
        return;
    }
    let off = marker_function as *const () as u64 - this_module().base;
    // Та же сборка — символы как обычно.
    let m = ModuleInfo::new(exe().display().to_string(), 0x1_4000_0000, 0)
        .with_identity(identity(&exe()));
    let sym = Symbolizer::default();
    let f = sym.resolve(&m, m.base + off).expect("своя сборка");
    assert!(ends_with_fn(&f.function, "marker_function"));

    // Запись другой сборки (GUID не тот): образ и его PDB по тому же пути
    // не используются — «символы не совпадают».
    let prof_core::ModuleIdentity::Pdb { mut guid, age } = identity(&exe()) else {
        unreachable!()
    };
    guid[0] ^= 0xFF;
    let other = ModuleInfo::new(exe().display().to_string(), 0x1_4000_0000, 0)
        .with_identity(prof_core::ModuleIdentity::Pdb { guid, age });
    let sym = Symbolizer::default();
    let e = sym.resolve(&other, other.base + off).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::BuildMismatch, "{e}");
    assert!(matches!(&sym.modules()[0].state, ModuleState::Failed(_)));
}

#[test]
fn pdb_is_found_by_identity_without_the_image() {
    if common::ran_with_pdb(
        "prof-symbols",
        "resolve",
        "pdb_is_found_by_identity_without_the_image",
    ) {
        return;
    }
    let (pdb, key) = codeview(&exe());
    let off = marker_function as *const () as u64 - this_module().base;
    // Запись с другой машины: образа по записанному пути нет, PDB — в
    // раскладке symbol store по GUID/age записи.
    let store = scratch("identity-store");
    let name = pdb.file_name().unwrap();
    let dst = store.join(name).join(&key).join(name);
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    std::fs::copy(&pdb, &dst).unwrap();
    let path = format!(
        r"Z:\elsewhere\{}",
        exe().file_name().unwrap().to_str().unwrap()
    );
    let m = ModuleInfo::new(path.clone(), 0x1_4000_0000, 0).with_identity(identity(&exe()));
    let sym = Symbolizer::new(SymbolConfig::new().with_search_path(&store));
    let f = sym.resolve(&m, m.base + off).expect("PDB по идентичности");
    assert!(ends_with_fn(&f.function, "marker_function"));
    match &sym.modules()[0].state {
        ModuleState::Loaded {
            source: SymbolSource::Pdb(p),
            note: Some(n),
        } => {
            assert!(p.contains(&key), "{p}");
            assert_eq!(n.kind(), ErrorKind::ModuleNotFound);
        }
        s => panic!("{s:?}"),
    }
    // Без идентичности — только «модуль не найден».
    let sym = Symbolizer::new(SymbolConfig::new().with_search_path(&store));
    let e = sym
        .resolve(&ModuleInfo::new(path, 0x1_4000_0000, 0), m.base + off)
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::ModuleNotFound);
}

#[test]
fn release_run_is_recognized_by_its_directory() {
    let of = |exe: &str| common::release_layout(std::path::Path::new(exe));
    let dir = |d: &str| std::path::PathBuf::from(d);
    let x86 = "i686-pc-windows-msvc";
    assert_eq!(
        of(r"D:\t\i686-pc-windows-msvc\release\deps\a.exe"),
        Some((dir(r"D:\t"), Some(x86.into())))
    );
    assert_eq!(
        of(r"D:\release\t\release\deps\a.exe"),
        Some((dir(r"D:\release\t"), None))
    );
    assert_eq!(
        of(r"D:\t\i686-pc-windows-msvc\release\build\p\0\out\a.exe"),
        Some((dir(r"D:\t"), Some(x86.into())))
    );
    assert_eq!(of(r"D:\release\t\release-pdb\deps\a.exe"), None);
}
