//! Замер на большом модуле: `cargo run -p prof-symbols --release --example
//! big_pdb -- путь\к\app.exe [адресов]`. Печатает время загрузки символов,
//! символизации N адресов (равномерно по `.text`) с холодным и тёплым
//! кэшем, долю найденных символов, память кэша и интернированных строк.
//! Рабочий набор процесса смотреть снаружи (диспетчер задач / `Get-Process`)
//! — пример ждёт Enter перед выходом, если задан `PROF_SYMBOLS_PAUSE`.

use std::time::Instant;

use object::{Object, ObjectSection};
use prof_symbols::{ModuleInfo, SymbolConfig, Symbolizer};

fn main() {
    let mut args = std::env::args().skip(1);
    let exe = args
        .next()
        .unwrap_or_else(|| std::env::current_exe().unwrap().display().to_string());
    let n: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(10_000);
    let data = std::fs::read(&exe).expect("модуль");
    let f = object::File::parse(&*data).expect("разбор");
    let text = f.section_by_name(".text").expect(".text");
    let base = 0x1_4000_0000u64;
    let rva = text.address() - f.relative_address_base();
    let step = (text.size() / n).max(1);
    let addrs: Vec<u64> = (0..n).map(|i| base + rva + i * step).collect();
    drop(data);
    let m = ModuleInfo::new(exe.clone(), base, 0);

    let sym = Symbolizer::new(SymbolConfig::new());
    let t = Instant::now();
    let source = sym.preload(&m);
    let open = t.elapsed();
    println!("модуль     {exe}");
    println!("символы    {source:?}");
    println!("загрузка   {open:.2?}");
    println!("память     после загрузки: {}", working_set());

    let t = Instant::now();
    let ok = addrs
        .iter()
        .filter(|&&a| sym.resolve(&m, a).is_ok())
        .count();
    let cold = t.elapsed();
    let t = Instant::now();
    for &a in &addrs {
        let _ = std::hint::black_box(sym.resolve(&m, a));
    }
    let warm = t.elapsed();
    let st = sym.stats();
    println!(
        "холодный   {n} адресов за {cold:.2?} ({:.2} мкс/адрес), с символом {ok}",
        cold.as_secs_f64() * 1e6 / n as f64
    );
    println!(
        "тёплый     {n} адресов за {warm:.2?} ({:.0} нс/адрес)",
        warm.as_secs_f64() * 1e9 / n as f64
    );
    println!(
        "кэш        {} записей, {:.1} МиБ; строк {} ({:.1} МиБ)",
        st.cache_entries,
        st.cache_bytes as f64 / 1048576.0,
        st.interned.0,
        st.interned.1 as f64 / 1048576.0
    );
    println!("память     после символизации: {}", working_set());
    if std::env::var_os("PROF_SYMBOLS_PAUSE").is_some() {
        println!("Enter — выход");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
}

/// Рабочий набор процесса и его пик, МиБ (Windows; снаружи, через
/// PowerShell — без `unsafe` и без зависимостей).
fn working_set() -> String {
    if !cfg!(windows) {
        return "-".into();
    }
    let pid = std::process::id();
    let cmd = format!(
        "$p = Get-Process -Id {pid}; '{{0:N1}} MiB (peak {{1:N1}})' -f ($p.WorkingSet64/1MB), ($p.PeakWorkingSet64/1MB)"
    );
    std::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", &cmd])
        .output()
        .map_or_else(
            |_| "-".into(),
            |o| String::from_utf8_lossy(&o.stdout).trim().to_owned(),
        )
}
