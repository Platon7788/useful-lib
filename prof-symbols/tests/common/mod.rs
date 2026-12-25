//! Тесты, которым нужны имена и строки собственного образа.
//!
//! Профиль `release` вырезает символы, а включить их только тестам Cargo
//! не умеет: `debug` пакета меняет и код `prof` (+0,4 % `.text`). Поэтому
//! под `release` тест выполняется в профиле `release-pdb` — та же
//! оптимизация, но с PDB. Цена — сборка этого профиля при первом прогоне.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Признак дочернего прогона: он проверяет сам, где бы ни был собран.
const CHILD: &str = "PROF_TESTS_WITH_PDB";

/// Под `release` — выполнить тест `name` файла `tests/<file>.rs` пакета
/// `package` в `release-pdb` и вернуть `true` (упал он — падает и этот);
/// в сборке с отладочными данными — `false`: тест идёт дальше сам.
///
/// Каталог сборки — тот же, что у этого теста, откуда бы он ни был задан.
/// Внешний `cargo test` к запуску тестов замок сборки уже отпустил, а
/// чужая сборка того же каталога только заставит подождать. Сеть не
/// нужна: зависимости те же и уже скачаны (`--locked`).
pub fn ran_with_pdb(package: &str, file: &str, name: &str) -> bool {
    let exe = std::env::current_exe().expect("путь теста");
    if cfg!(debug_assertions) || std::env::var_os(CHILD).is_some() {
        return false;
    }
    let Some((target_dir, triple)) = release_layout(&exe) else {
        return false;
    };
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
    let mut command = Command::new(cargo);
    command
        .args(["test", "--locked", "--profile", "release-pdb"])
        .args(["-p", package, "--test", file, "--target-dir"])
        .arg(target_dir);
    if let Some(triple) = triple {
        command.args(["--target", &triple]);
    }
    let out = command
        .args(["--", "--exact", name])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env(CHILD, "1")
        // Ход сборки и ожидание чужого замка видны сразу.
        .stderr(Stdio::inherit())
        .output()
        .expect("запуск cargo");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{name} в release-pdb:\n{stdout}");
    // Переименованный тест не должен «проходить» пустым прогоном.
    assert!(stdout.contains("1 passed"), "{name} не выполнен:\n{stdout}");
    true
}

/// Каталог сборки и цель (если задана `--target`) теста из профиля
/// `release`; `None` — профиль другой. Папка `release` выше каталога
/// сборки профилем не считается.
pub fn release_layout(exe: &Path) -> Option<(PathBuf, Option<String>)> {
    let mut below = None;
    for dir in exe.ancestors() {
        let name = dir.file_name()?;
        if name == "release" && below.is_some_and(|b| b == "deps" || b == "build") {
            let parent = dir.parent()?;
            let triple = parent.file_name().and_then(|n| n.to_str());
            return Some(match triple.filter(|t| t.ends_with("-windows-msvc")) {
                Some(t) => (parent.parent()?.to_owned(), Some(t.to_owned())),
                None => (parent.to_owned(), None),
            });
        }
        below = Some(name);
    }
    None
}
