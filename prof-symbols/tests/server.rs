//! Symbol server (фича `symbol-server`, opt-in): PDB скачивается в
//! локальный кэш в раскладке symbol store и проверяется по GUID/age; без
//! сервера в конфигурации сеть не трогается. Сервер — локальный
//! `TcpListener` теста (без внешней сети).

#![cfg(all(feature = "symbol-server", windows, target_env = "msvc"))]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use object::{Object, ObjectSection};
use prof_symbols::{ErrorKind, ModuleInfo, ModuleState, SymbolConfig, SymbolSource, Symbolizer};

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("prof-symbols")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Минимальный HTTP-сервер: отдаёт `body` по `path`, остальное — 404.
fn serve(path: String, body: Vec<u8>, hits: Arc<AtomicUsize>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { break };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut first = String::new();
            let _ = r.read_line(&mut first);
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                    break;
                }
            }
            hits.fetch_add(1, Ordering::SeqCst);
            let want = first.split_whitespace().nth(1).unwrap_or("");
            if want == path {
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(&body);
            } else {
                let _ = s.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });
    url
}

#[test]
fn pdb_is_fetched_into_the_cache_only_when_a_server_is_configured() {
    let exe = std::env::current_exe().unwrap();
    let data = std::fs::read(&exe).unwrap();
    let f = object::File::parse(&*data).unwrap();
    let cv = f.pdb_info().unwrap().unwrap();
    let pdb_name = String::from_utf8_lossy(cv.path()).into_owned();
    let pdb_name = pdb_name.rsplit(['\\', '/']).next().unwrap().to_owned();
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
    let pdb = exe.parent().unwrap().join(&pdb_name);
    let body = std::fs::read(&pdb).unwrap();

    let bin = scratch("server-bin");
    let copy = bin.join(exe.file_name().unwrap());
    std::fs::copy(&exe, &copy).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let url = serve(format!("/{pdb_name}/{key}/{pdb_name}"), body, hits.clone());
    // Адрес внутри кода: начало `.text` + 0x10 (там всегда функция).
    let text = f.section_by_name(".text").unwrap();
    let rva = text.address() - f.relative_address_base() + 0x10;
    let m = ModuleInfo::new(copy.display().to_string(), 0x1_4000_0000, 0);

    // Без сервера: PDB не найден, запросов нет.
    let cache = scratch("server-cache");
    let mut cfg = SymbolConfig::new().with_cache_dir(&cache);
    cfg.use_pdb_path = false;
    let sym = Symbolizer::new(cfg.clone());
    assert_eq!(
        sym.resolve(&m, m.base + rva).unwrap_err().kind(),
        ErrorKind::PdbNotFound
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "сеть — только явно");

    // С сервером: скачан в кэш (раскладка store), символ есть.
    let sym = Symbolizer::new(cfg.with_server(&url));
    let fr = sym.resolve(&m, m.base + rva).expect("символ с сервера");
    assert!(!fr.function.is_empty());
    assert!(hits.load(Ordering::SeqCst) >= 1);
    let cached = cache.join(&pdb_name).join(&key).join(&pdb_name);
    assert!(cached.is_file(), "{}", cached.display());
    match &sym.modules()[0].state {
        ModuleState::Loaded {
            source: SymbolSource::Pdb(p),
            ..
        } => assert!(p.contains(&key)),
        s => panic!("{s:?}"),
    }
    // Повтор — из кэша, без сети.
    let before = hits.load(Ordering::SeqCst);
    let mut cfg = SymbolConfig::new().with_cache_dir(&cache);
    cfg.use_pdb_path = false;
    let sym = Symbolizer::new(cfg.with_server(&url));
    sym.resolve(&m, m.base + rva).expect("из кэша");
    assert_eq!(hits.load(Ordering::SeqCst), before);
}
