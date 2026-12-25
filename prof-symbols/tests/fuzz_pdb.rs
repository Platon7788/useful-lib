//! Испорченные PDB (аудит фазы 5b, дефекты 3, 4, 7): разборщик `pdb2`
//! паникует на части испорченных файлов (срезы по полям файла), а
//! штатный источник выделяет память под объявленный размер потока. Здесь:
//!
//! * фаззинг — ≥ 2000 мутаций настоящего PDB (детерминированный сид):
//!   ни паники наружу, ни зависания (сторож), выделено за итерацию не
//!   больше предела; каждая четвёртая итерация — через `SymbolService`
//!   (`wait_idle` возвращается, адреса не остаются `Pending`);
//! * детерминированная паника (размер строк модуля за пределами потока)
//!   → модуль `Failed(Format)`, сервис жив, другие модули работают;
//! * MSF, объявляющий каталог в гигабайты, — ошибка без выделения;
//! * пересобранный PDB перечитывается; LRU контекстов по памяти;
//! * `Drop` сервиса не ждёт пачку, поток всё равно завершается.
//!
//! Подопытный — `tests/data/fuzzee.rs`, собирается `rustc` этого же
//! тулчейна в каталог теста (маленький exe и PDB, ~1 МБ).

#![cfg(all(windows, target_env = "msvc"))]

use std::alloc::System;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use object::read::pe::{ImageNtHeaders, ImageOptionalHeader};
use object::{Object, ObjectSection};
use prof_symbols::{
    AddressKind, ErrorKind, Lookup, ModuleInfo, ModuleState, Priority, SymbolConfig, SymbolService,
    SymbolSource, Symbolizer,
};
use stats_alloc::{INSTRUMENTED_SYSTEM, StatsAlloc};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

/// Байт выделено с начала участка. Счётчик `stats_alloc` — `usize` и на
/// 32-битной цели переполняется за прогон (его же `Region` на этом
/// паникует); разность по модулю верна, пока участок меньше 4 ГиБ.
struct Allocated(usize);

impl Allocated {
    fn start() -> Self {
        Self(GLOBAL.stats().bytes_allocated)
    }

    fn bytes(&self) -> usize {
        GLOBAL.stats().bytes_allocated.wrapping_sub(self.0)
    }
}

/// Размер образа и `.text` в памяти: `(size_of_image, RVA, размер)`.
fn image_layout(exe: &[u8]) -> (u64, u64, u64) {
    let file = object::File::parse(exe).unwrap();
    let size = match &file {
        object::File::Pe32(pe) => pe.nt_headers().optional_header().size_of_image(),
        object::File::Pe64(pe) => pe.nt_headers().optional_header().size_of_image(),
        other => panic!("не PE: {:?}", other.format()),
    };
    let text = file.section_by_name(".text").unwrap();
    let rva = text.address() - file.relative_address_base();
    (u64::from(size), rva, text.size())
}

/// Итераций фаззинга.
const ITERATIONS: u64 = 2000;
/// Сид (детерминированный прогон).
const SEED: u64 = 0x5EED_0F5B_A0D1;
/// Потолок выделений за итерацию (оценка сверху пика), байт.
const MAX_ITER_ALLOC: usize = 256 << 20;
/// Сторож: итерация дольше — зависание.
const HANG: Duration = Duration::from_secs(30);

/// Тесты — по одному: счётчик выделений общий на процесс.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ── подопытный ─────────────────────────────────────────────────────────

struct Fixture {
    dir: PathBuf,
    exe: Vec<u8>,
    pdb: Vec<u8>,
    image_size: u64,
    /// Смещения от базы (RVA) по всему `.text`.
    probes: Vec<u64>,
}

fn rustc() -> PathBuf {
    let cargo = Path::new(env!("CARGO"));
    let near = cargo.with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    if near.is_file() { near } else { "rustc".into() }
}

fn fuzzee_source() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/fuzzee.rs")
}

fn compile(symbols: &[&str], exe: &Path) {
    let out = std::process::Command::new(rustc())
        .args(["--edition", "2021", "--crate-name", "fuzzee"])
        .args(symbols)
        .args(["-C", "opt-level=1", "-C", "codegen-units=4", "-o"])
        .arg(exe)
        .arg(fuzzee_source())
        .output()
        .expect("rustc");
    assert!(
        out.status.success(),
        "сборка подопытного: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        // Подопытный собирается один раз и переиспользуется (каждая сборка
        // даёт новый GUID и раскладку PDB — сид воспроизводит прогон только
        // на том же PDB); сборка — под файловым замком (прогоны разных
        // профилей идут параллельно). Копии для тестов — в каталоге
        // процесса; старые (прерванные) каталоги — прочь.
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fuzz_pdb");
        let build = root.join("build");
        std::fs::create_dir_all(&build).unwrap();
        if let Ok(list) = std::fs::read_dir(&root) {
            for e in list.flatten() {
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t.elapsed().is_ok_and(|a| a > Duration::from_secs(86_400)));
                if old && e.path() != build {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let dir = root.join(std::process::id().to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let src = fuzzee_source();
        let lock = std::fs::File::create(root.join("build.lock")).unwrap();
        lock.lock().unwrap();
        let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        let fresh = match (modified(&build.join("fuzzee.pdb")), modified(&src)) {
            (Some(built), Some(source)) => built >= source,
            _ => false,
        };
        if !fresh {
            compile(&["-C", "debuginfo=2"], &build.join("fuzzee.exe"));
        }
        let exe = std::fs::read(build.join("fuzzee.exe")).unwrap();
        let pdb = std::fs::read(build.join("fuzzee.pdb")).unwrap();
        drop(lock);
        let (image_size, start, size) = image_layout(&exe);
        let probes = (0..512).map(|i| start + size * i / 512).collect();
        Fixture {
            dir,
            exe,
            pdb,
            image_size,
            probes,
        }
    })
}

const BASE: u64 = 0x1_4000_0000;

/// Копия подопытного в свой каталог (тесты идут параллельно): exe и PDB
/// (`pdb` — содержимое PDB).
fn place(name: &str, pdb: &[u8]) -> ModuleInfo {
    let f = fixture();
    let dir = f.dir.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("fuzzee.exe");
    if std::fs::read(&exe).ok().as_deref() != Some(&f.exe[..]) {
        std::fs::write(&exe, &f.exe).unwrap();
    }
    std::fs::write(dir.join("fuzzee.pdb"), pdb).unwrap();
    ModuleInfo::new(exe.to_str().unwrap(), BASE, f.image_size)
}

fn config() -> SymbolConfig {
    SymbolConfig::new().without_exports()
}

// ── ловушка паник разборщиков (не засорять вывод, считать) ──────────────

static PARSER_PANICS: AtomicU64 = AtomicU64::new(0);

fn quiet_parser_panics() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let file = info.location().map_or("", |l| l.file());
            if ["pdb2", "pdb-addr2line", "gimli", "addr2line", "object"]
                .iter()
                .any(|c| file.contains(c))
            {
                PARSER_PANICS.fetch_add(1, Ordering::Relaxed);
            } else {
                prev(info);
            }
        }));
    });
}

/// Выполнить `f` не дольше `limit` (иначе — зависание, тест падает).
fn within<T: Send + 'static>(
    limit: Duration,
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit)
        .unwrap_or_else(|_| panic!("зависание: {what} дольше {limit:?}"))
}

// ── мутации ─────────────────────────────────────────────────────────────

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const INTERESTING: [u32; 8] = [
    0,
    1,
    0x7F,
    0xFFFF,
    0x7FFF_FFFF,
    0x8000_0000,
    0xFFFF_FFFF,
    0x0100_0000,
];

fn mutate(rng: &mut Rng, pdb: &[u8]) -> Vec<u8> {
    let mut v = pdb.to_vec();
    match rng.below(6) {
        // Байты где угодно.
        0 | 1 => {
            for _ in 0..1 + rng.below(32) {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
        }
        // «Интересные» числа по выровненным позициям.
        2 | 3 => {
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(v.len() / 4) * 4;
                let x = INTERESTING[rng.below(INTERESTING.len())];
                v[i..i + 4].copy_from_slice(&x.to_le_bytes());
            }
        }
        // Заголовок MSF и первые страницы (размеры, карта блоков).
        4 => {
            for _ in 0..1 + rng.below(4) {
                let i = rng.below(v.len().min(16 << 10) / 4) * 4;
                let x = if rng.below(2) == 0 {
                    INTERESTING[rng.below(INTERESTING.len())]
                } else {
                    rng.next() as u32
                };
                v[i..i + 4].copy_from_slice(&x.to_le_bytes());
            }
        }
        // Усечение.
        _ => {
            let n = rng.below(v.len());
            v.truncate(n);
        }
    }
    v
}

#[derive(Debug, Default)]
struct Outcomes {
    resolved_iters: u64,
    failed_modules: u64,
    parser_errors: u64,
    panics_caught: u64,
    max_alloc: usize,
}

#[test]
fn mutated_pdbs_never_panic_hang_or_exhaust_memory() {
    let _s = serial();
    quiet_parser_panics();
    let f = fixture();
    let module = place("fuzz", &f.pdb);
    let probes: Arc<Vec<u64>> = Arc::new(f.probes.iter().map(|o| BASE + o).collect());

    // Исходный PDB — работает.
    let sym = Symbolizer::new(config());
    let ok = probes
        .iter()
        .filter(|&&a| sym.resolve(&module, a).is_ok())
        .count();
    assert!(
        ok > probes.len() / 2,
        "исходный PDB: {ok} из {}",
        probes.len()
    );

    // Исследовательский прогон: `FUZZ_SEED`, `FUZZ_ITERS` (шестнадцатеричные;
    // по умолчанию — SEED и ITERATIONS).
    let env = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok())
    };
    let seed = env("FUZZ_SEED").unwrap_or(SEED);
    let iterations = env("FUZZ_ITERS").unwrap_or(ITERATIONS);
    let max_alloc = env("FUZZ_MAX_ALLOC").map_or(MAX_ITER_ALLOC, |v| v as usize);
    let mut rng = Rng(seed);
    let mut out = Outcomes::default();
    let started = Instant::now();
    for iter in 0..iterations {
        let bytes = mutate(&mut rng, &f.pdb);
        if std::env::var_os("FUZZ_TRACE").is_some() {
            eprintln!("iter {iter}");
        }
        std::fs::write(
            Path::new(&*module.path).with_file_name("fuzzee.pdb"),
            &bytes,
        )
        .unwrap();
        let region = Allocated::start();
        let m = module.clone();
        let p = probes.clone();
        let via_service = iter % 4 == 3;
        let (resolved, state, panics) =
            within(HANG, &format!("итерация {iter}"), move || {
                let sym = Arc::new(Symbolizer::new(config()));
                let resolved = if via_service {
                    let svc = SymbolService::with_workers(sym.clone(), 2, |_| {}).unwrap();
                    let _ = svc.request(
                        p.iter().map(|a| (&m, *a)),
                        AddressKind::Instruction,
                        Priority::Background,
                    );
                    svc.wait_idle();
                    p.iter()
                        .map(|&a| svc.lookup(&m, a, AddressKind::Instruction, Priority::Visible))
                        .inspect(|l| {
                            assert!(!matches!(l, Lookup::Pending), "адрес завис в Pending")
                        })
                        .filter(|l| matches!(l, Lookup::Ready(_)))
                        .count()
                } else {
                    p.iter().filter(|&&a| sym.resolve(&m, a).is_ok()).count()
                };
                let state = sym.modules().pop().map(|s| s.state);
                (resolved, state, sym.stats().panics)
            });
        let alloc = region.bytes();
        out.max_alloc = out.max_alloc.max(alloc);
        if alloc > max_alloc {
            // Мутант — для разбора (тот же PDB подопытного воспроизводит).
            let _ = std::fs::write(f.dir.join(format!("overalloc-{iter}.pdb")), &bytes);
        }
        drop(bytes);
        assert!(
            alloc <= max_alloc,
            "итерация {iter} (сид {seed:#x}): выделено {alloc} байт"
        );
        out.panics_caught += panics;
        if resolved > 0 {
            out.resolved_iters += 1;
        }
        if let Some(ModuleState::Failed(e)) = state {
            out.failed_modules += 1;
            if e.kind() == ErrorKind::Format {
                out.parser_errors += 1;
            }
        }
    }
    eprintln!(
        "fuzz_pdb: {iterations} итераций за {:.1} с, сид {seed:#x}; {out:?}; \
         паник разборщика (ловушка) {}",
        started.elapsed().as_secs_f64(),
        PARSER_PANICS.load(Ordering::Relaxed)
    );
    assert!(out.resolved_iters > 0 && out.failed_modules > 0, "{out:?}");
}

// ── детерминированная паника ────────────────────────────────────────────

/// PDB, на котором `pdb2` паникует: у модулей подопытного размер строк C13
/// — за пределами потока (`lines_data` режет срез). Запись модуля DBI
/// находится по её полям (поток, размеры) — из разбора исходного PDB.
fn panicking_pdb() -> Vec<u8> {
    use pdb_addr2line::pdb::{FallibleIterator, PDB};
    let f = fixture();
    let mut pdb = PDB::open(std::io::Cursor::new(f.pdb.clone())).unwrap();
    let dbi = pdb.debug_information().unwrap();
    let mut patterns = Vec::new();
    let mut modules = dbi.modules().unwrap();
    while let Some(m) = modules.next().unwrap() {
        let i = m.info();
        if i.c13_lines_size == 0 {
            continue;
        }
        let mut p = Vec::new();
        p.extend_from_slice(&i.stream.0.to_le_bytes());
        p.extend_from_slice(&i.symbols_size.to_le_bytes());
        p.extend_from_slice(&i.lines_size.to_le_bytes());
        p.extend_from_slice(&i.c13_lines_size.to_le_bytes());
        patterns.push(p);
    }
    let mut bytes = f.pdb.clone();
    let mut patched = 0;
    for p in &patterns {
        if let Some(at) = bytes.windows(p.len()).position(|w| w == &p[..]) {
            bytes[at + 10..at + 14].copy_from_slice(&0x7FFF_FFF0u32.to_le_bytes());
            patched += 1;
        }
    }
    assert!(patched > 0, "записи модулей DBI не найдены");
    bytes
}

#[test]
fn parser_panic_fails_the_module_not_the_service() {
    let _s = serial();
    quiet_parser_panics();
    let f = fixture();
    let bad = place("panic_bad", &panicking_pdb());
    let good = place("panic_good", &f.pdb);
    let bad_addrs: Vec<u64> = f.probes.iter().map(|o| BASE + o).collect();

    // Синхронно: паника поймана, модуль — Failed(Format).
    let sym = Symbolizer::new(config());
    let errors: Vec<_> = bad_addrs
        .iter()
        .filter_map(|&a| sym.resolve(&bad, a).err())
        .collect();
    let st = sym.stats();
    assert!(st.panics >= 1, "паники не было: {st:?}");
    assert!(
        errors
            .iter()
            .any(|e| e.kind() == ErrorKind::Format && e.to_string().contains("panicked"))
    );
    match &sym.modules()[0].state {
        ModuleState::Failed(e) => assert_eq!(e.kind(), ErrorKind::Format),
        other => panic!("модуль после паники: {other:?}"),
    }
    assert!(
        f.probes
            .iter()
            .any(|o| sym.resolve(&good, BASE + o).is_ok()),
        "другой модуль работает"
    );

    // Через сервис: поток не умирает, `wait_idle` возвращается, адресов в
    // Pending не остаётся, следующий запрос обслуживается.
    let events = Arc::new(AtomicUsize::new(0));
    let ev = events.clone();
    let sym = Arc::new(Symbolizer::new(config()));
    let svc = SymbolService::with_workers(sym, 1, move |_| {
        ev.fetch_add(1, Ordering::Relaxed);
    })
    .unwrap();
    let svc = Arc::new(svc);
    let s = svc.clone();
    let (b, a) = (bad.clone(), bad_addrs.clone());
    within(HANG, "wait_idle после паники", move || {
        let _ = s.request(
            a.iter().map(|x| (&b, *x)),
            AddressKind::Instruction,
            Priority::Visible,
        );
        s.wait_idle();
    });
    for &a in &bad_addrs {
        let l = svc.lookup(&bad, a, AddressKind::Instruction, Priority::Visible);
        assert!(!matches!(l, Lookup::Pending), "адрес завис: {a:#x}");
    }
    let s = svc.clone();
    let g = good.clone();
    let addrs: Vec<u64> = f.probes.iter().map(|o| BASE + o).collect();
    let ready = within(HANG, "сервис после паники", move || {
        let _ = s.request(
            addrs.iter().map(|x| (&g, *x)),
            AddressKind::Instruction,
            Priority::Visible,
        );
        s.wait_idle();
        addrs
            .iter()
            .filter(|&&x| {
                matches!(
                    s.lookup(&g, x, AddressKind::Instruction, Priority::Visible),
                    Lookup::Ready(_)
                )
            })
            .count()
    });
    assert!(ready > 0, "поток сервиса жив после паники");
    assert!(events.load(Ordering::Relaxed) >= 2);
}

// ── объявленные размеры MSF ─────────────────────────────────────────────

#[test]
fn huge_declared_msf_sizes_are_rejected_without_allocating() {
    let _s = serial();
    let f = fixture();
    let block = u32::from_le_bytes(f.pdb[0x20..0x24].try_into().unwrap()) as usize;
    let mut cases = Vec::new();
    // Каталог потоков в 2 ГиБ.
    let mut v = f.pdb.clone();
    v[0x2C..0x30].copy_from_slice(&0x7FFF_F000u32.to_le_bytes());
    cases.push(("каталог 2 ГиБ", v));
    // Размеры всех потоков в каталоге — по 2 ГиБ: каталог по его карте
    // блоков, первое слово — число потоков, затем размеры.
    let map_block = u32::from_le_bytes(f.pdb[0x34..0x38].try_into().unwrap()) as usize;
    let dir_block = u32::from_le_bytes(
        f.pdb[map_block * block..map_block * block + 4]
            .try_into()
            .unwrap(),
    ) as usize;
    let at = dir_block * block;
    let streams = u32::from_le_bytes(f.pdb[at..at + 4].try_into().unwrap()) as usize;
    let mut v = f.pdb.clone();
    for i in 1..=streams.min(block / 4 - 1) {
        let p = at + 4 * i;
        if u32::from_le_bytes(v[p..p + 4].try_into().unwrap()) != u32::MAX {
            v[p..p + 4].copy_from_slice(&0x7FFF_0000u32.to_le_bytes());
        }
    }
    cases.push(("потоки по 2 ГиБ", v));
    // Заголовки TPI/IPI (версия 20040203, размер заголовка 56, первый
    // индекс 0x1000): последний индекс — 2^31 (pdb2 выделял таблицу
    // позиций под объявленное число записей).
    let sig: Vec<u8> = [20_040_203u32, 56, 0x1000]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    let mut v = f.pdb.clone();
    let mut headers = 0;
    let mut from = 0;
    while let Some(at) = v[from..].windows(sig.len()).position(|w| w == &sig[..]) {
        let at = from + at;
        v[at + 12..at + 16].copy_from_slice(&0x7FFF_FFFFu32.to_le_bytes());
        headers += 1;
        from = at + sig.len();
    }
    assert!(headers >= 1, "заголовки TPI/IPI не найдены");
    cases.push(("TPI/IPI: 2^31 записей", v));
    for (what, bytes) in cases {
        let m = place("msf", &bytes);
        let region = Allocated::start();
        let sym = Symbolizer::new(config());
        let r = sym.resolve(&m, BASE + f.probes[0]);
        let alloc = region.bytes();
        assert!(r.is_err(), "{what}: {r:?}");
        if what.starts_with("TPI") {
            assert!(format!("{r:?}").contains("declares"), "{what}: {r:?}");
        }
        assert!(alloc < 64 << 20, "{what}: выделено {alloc} байт");
    }
}

// ── пересборка и LRU ────────────────────────────────────────────────────

#[test]
fn rebuilt_pdb_is_reloaded() {
    let _s = serial();
    quiet_parser_panics();
    let f = fixture();
    let m = place("rebuild", &f.pdb);
    let sym = Symbolizer::new(config());
    let a = BASE + f.probes[1];
    let first = sym.resolve(&m, a);
    assert!(first.is_ok(), "{first:?}");
    assert_eq!(sym.reload_changed(), 0, "файлы не менялись");

    // «Пересборка»: другой PDB на том же месте (здесь — чужой по GUID:
    // заголовок PDBI не совпадёт после порчи — модуль без символов).
    let mut other = f.pdb.clone();
    other.truncate(f.pdb.len() / 2);
    std::fs::write(Path::new(&*m.path).with_file_name("fuzzee.pdb"), &other).unwrap();
    assert_eq!(sym.reload_changed(), 1);
    assert!(sym.resolve(&m, a).is_err(), "старый кадр не из кэша");

    // И обратно, без явного вызова: сверка на промахе, не чаще раза в
    // секунду.
    std::fs::write(Path::new(&*m.path).with_file_name("fuzzee.pdb"), &f.pdb).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    assert!(sym.resolve(&m, BASE + f.probes[2]).is_ok());
    assert!(sym.stats().reloads >= 2);
}

/// PDB программы, собранной со `strip=symbols`: имён функций нет, строки
/// есть только у `std`. Адрес без имени и без строки — «символа нет», а не
/// кадр `<unknown>`; известная строка не теряется.
#[test]
fn pdb_without_names_gives_no_symbol_instead_of_a_placeholder() {
    let _s = serial();
    let dir = fixture().dir.join("nameless");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("fuzzee.exe");
    compile(&["-C", "debuginfo=0", "-C", "strip=symbols"], &exe);
    let (size, start, len) = image_layout(&std::fs::read(&exe).unwrap());
    let m = ModuleInfo::new(exe.to_str().unwrap(), BASE, size);
    let sym = Symbolizer::new(config());
    let mut nameless = 0;
    for i in 0..512 {
        match sym.resolve(&m, BASE + start + len * i / 512) {
            Ok(frame) => assert!(
                &*frame.function != "<unknown>" || frame.file.is_some(),
                "{frame:?}"
            ),
            Err(_) => nameless += 1,
        }
    }
    assert!(nameless > 0, "в этом PDB есть адреса без имён");
    // Иначе проверено не то: символов нет вместе с самим PDB.
    let modules = sym.modules();
    assert!(
        modules.iter().any(|s| matches!(
            s.state,
            ModuleState::Loaded {
                source: SymbolSource::Pdb(_),
                ..
            }
        )),
        "{modules:?}"
    );
}

#[test]
fn context_memory_limit_evicts_least_recently_used_modules() {
    let _s = serial();
    let f = fixture();
    let a = place("lru_a", &f.pdb);
    let b = place("lru_b", &f.pdb);
    let sym = Symbolizer::new(config().with_modules_bytes(1));
    let x = BASE + f.probes[3];
    assert!(sym.resolve(&a, x).is_ok());
    assert!(sym.resolve(&b, x).is_ok());
    let st = sym.stats();
    assert!(st.evictions >= 1, "{st:?}");
    // Выгруженный — «загружен» для UI и открывается заново по требованию.
    assert!(
        sym.modules()
            .iter()
            .all(|s| matches!(s.state, ModuleState::Loaded { .. }))
    );
    assert!(sym.resolve(&a, BASE + f.probes[4]).is_ok());
    assert!(sym.resolve(&a, x).is_ok(), "кадры кэша пережили выгрузку");
}

// ── остановка сервиса ───────────────────────────────────────────────────

/// Отправляет в канал при уничтожении (поток сервиса завершился — колбэк
/// с ним).
struct DropSignal(Mutex<mpsc::Sender<()>>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        let _ = self.0.lock().unwrap().send(());
    }
}

#[test]
fn dropping_the_service_does_not_wait_for_the_batch() {
    let _s = serial();
    let f = fixture();
    let m = place("drop", &f.pdb);
    // Колбэк держит пачку (как загрузка большого PDB), пока не отпустят.
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let (gone_tx, gone_rx) = mpsc::channel();
    let signal = DropSignal(Mutex::new(gone_tx));
    let (entered_tx, entered_rx) = mpsc::channel();
    let entered_tx = Mutex::new(entered_tx);
    let sym = Arc::new(Symbolizer::new(config()));
    let svc = SymbolService::with_workers(sym, 1, move |_| {
        let _keep = &signal;
        let _ = entered_tx.lock().unwrap().send(());
        let _ = release_rx.lock().unwrap().recv();
    })
    .unwrap();
    let addrs: Vec<u64> = f.probes.iter().map(|o| BASE + o).collect();
    let _ = svc.request(
        addrs.iter().map(|a| (&m, *a)),
        AddressKind::Instruction,
        Priority::Visible,
    );
    entered_rx.recv_timeout(HANG).expect("пачка в работе");
    let t = Instant::now();
    drop(svc);
    let took = t.elapsed();
    assert!(
        took < Duration::from_millis(50),
        "Drop ждал пачку: {took:?}"
    );
    // Поток завершается сам: отпустили колбэк — он видит остановку, колбэк
    // (с сигналом) уничтожается вместе с общим состоянием.
    drop(release_tx);
    gone_rx
        .recv_timeout(HANG)
        .expect("поток сервиса завершился");
}

#[test]
fn dropping_the_service_during_a_cold_load_of_a_big_pdb_is_fast() {
    let _s = serial();
    // Большой PDB — собственный PDB теста (десятки МБ): модули холодные,
    // пачка из 64 адресов по всему `.text`.
    let exe = std::env::current_exe().unwrap();
    let data = std::fs::read(&exe).unwrap();
    let (size, text, text_size) = image_layout(&data);
    let m = ModuleInfo::new(exe.to_str().unwrap(), BASE, size);
    let addrs: Vec<u64> = (0..4096)
        .map(|i| BASE + text + text_size * i / 4096)
        .collect();
    for _ in 0..5 {
        let sym = Arc::new(Symbolizer::new(config()));
        let (gone_tx, gone_rx) = mpsc::channel();
        let signal = DropSignal(Mutex::new(gone_tx));
        let svc = SymbolService::with_workers(sym, 2, move |_| {
            let _keep = &signal;
        })
        .unwrap();
        let _ = svc.request(
            addrs.iter().map(|a| (&m, *a)),
            AddressKind::Instruction,
            Priority::Visible,
        );
        std::thread::sleep(Duration::from_millis(5));
        let t = Instant::now();
        drop(svc);
        let took = t.elapsed();
        assert!(took < Duration::from_millis(50), "Drop: {took:?}");
        // The Drop latency measurement ends above. Wait only for cleanup:
        // detached workers must not allocate into the next test's global budget.
        gone_rx
            .recv_timeout(HANG)
            .expect("background symbol workers completed cleanup");
    }
}

/// Разбор одного мутанта: `FUZZ_REPLAY=путь.pdb cargo test … replay --
/// --ignored` (подопытный — тот же собранный, см. `fixture`).
#[test]
#[ignore = "инструмент: FUZZ_REPLAY=путь к PDB"]
fn replay() {
    let _s = serial();
    let Some(path) = std::env::var_os("FUZZ_REPLAY") else {
        return;
    };
    let f = fixture();
    let m = place("replay", &std::fs::read(path).unwrap());
    let region = Allocated::start();
    let sym = Symbolizer::new(config());
    let ok = f
        .probes
        .iter()
        .filter(|o| sym.resolve(&m, BASE + *o).is_ok())
        .count();
    eprintln!(
        "replay: {ok} из {}, выделено {} байт, {:?}",
        f.probes.len(),
        region.bytes(),
        sym.modules().pop().map(|s| s.state)
    );
}
