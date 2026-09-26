//! Замеры символизации на собственном исполняемом файле бенча и его PDB
//! (`cargo bench -p prof-symbols`). Адреса — 10 000 смещений, равномерно по
//! секции `.text`; большой PDB — пример `big_pdb`.
//!
//! * `open_module` — загрузка символов модуля (поиск PDB, проверка GUID,
//!   контекст: публичные символы, вклады секций);
//! * `resolve_10k_cold` — 10 000 адресов с пустым кэшем кадров (модуль
//!   открыт: разбор модульных потоков PDB — при первом адресе в них,
//!   дальше кэш `pdb-addr2line`);
//! * `resolve_10k_warm` — те же адреса из кэша кадров;
//! * `resolve_10k_parallel_warm` — тёплый кэш, 8 потоков по 10 000 (каждый
//!   со своего места списка).

use std::path::PathBuf;
use std::sync::OnceLock;

use divan::Bencher;
use object::{Object, ObjectSection};
use prof_symbols::{ModuleInfo, SymbolConfig, Symbolizer};

fn main() {
    divan::main();
}

const N: u64 = 10_000;

/// (модуль с условной базой, адреса).
fn setup() -> &'static (ModuleInfo, Vec<u64>) {
    static S: OnceLock<(ModuleInfo, Vec<u64>)> = OnceLock::new();
    S.get_or_init(|| {
        let exe: PathBuf = std::env::current_exe().unwrap();
        let data = std::fs::read(&exe).unwrap();
        let f = object::File::parse(&*data).unwrap();
        let text = f.section_by_name(".text").expect(".text");
        let base = 0x1_4000_0000u64;
        let rva = text.address() - f.relative_address_base();
        let step = (text.size() / N).max(1);
        let addrs = (0..N).map(|i| base + rva + i * step).collect();
        (ModuleInfo::new(exe.display().to_string(), base, 0), addrs)
    })
}

#[divan::bench(sample_count = 10)]
fn open_module(b: Bencher) {
    let (m, _) = setup();
    b.bench(|| {
        let s = Symbolizer::new(SymbolConfig::new());
        s.preload(m).expect("символы");
    });
}

#[divan::bench(sample_count = 10)]
fn resolve_10k_cold(b: Bencher) {
    let (m, addrs) = setup();
    let s = Symbolizer::new(SymbolConfig::new());
    s.preload(m).unwrap();
    b.bench(|| {
        s.clear_cache();
        for &a in addrs {
            let _ = divan::black_box(s.resolve(m, a));
        }
    });
}

#[divan::bench(sample_count = 20)]
fn resolve_10k_warm(b: Bencher) {
    let (m, addrs) = setup();
    let s = Symbolizer::new(SymbolConfig::new());
    for &a in addrs {
        let _ = s.resolve(m, a);
    }
    b.bench(|| {
        for &a in addrs {
            let _ = divan::black_box(s.resolve(m, a));
        }
    });
}

#[divan::bench(sample_count = 10)]
fn resolve_10k_parallel_warm(b: Bencher) {
    let (m, addrs) = setup();
    let s = Symbolizer::new(SymbolConfig::new());
    for &a in addrs {
        let _ = s.resolve(m, a);
    }
    b.bench(|| {
        std::thread::scope(|sc| {
            for t in 0..8 {
                let (s, m) = (&s, m);
                sc.spawn(move || {
                    // Каждый поток — со своего места списка (не в ногу).
                    let (head, tail) = addrs.split_at(addrs.len() * t / 8);
                    for &a in tail.iter().chain(head) {
                        let _ = divan::black_box(s.resolve(m, a));
                    }
                });
            }
        });
    });
}
