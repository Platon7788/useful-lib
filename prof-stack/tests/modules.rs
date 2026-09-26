//! Журнал модулей: идентичность сборки (CodeView `RSDS`) читается из
//! заголовков загруженного образа и совпадает с записью в файле образа.

#![cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]

use prof_stack::{ModuleIdentity, module_of};

#[inline(never)]
fn here() -> u64 {
    here as *const () as u64
}

#[test]
fn module_identity_matches_the_rsds_record_of_the_image_file() {
    let m = module_of(here()).expect("модуль теста");
    let ModuleIdentity::Pdb { guid, age } = m.identity else {
        panic!("у тестового exe есть PDB: {m:?}");
    };
    assert!(age >= 1, "{m:?}");
    // Та же запись — в файле образа: `RSDS`, GUID, age.
    let file = std::fs::read(&m.path).expect("файл образа");
    let mut want = b"RSDS".to_vec();
    want.extend_from_slice(&guid);
    want.extend_from_slice(&age.to_le_bytes());
    assert!(
        file.windows(want.len()).any(|w| w == want.as_slice()),
        "RSDS образа в памяти не найдена в {}",
        m.path
    );
}

#[test]
fn system_modules_have_identity_too() {
    // `ntdll` — в любом процессе; адрес — функция из неё (через стек
    // потока: первый кадр вне нашего образа — в системных модулях).
    let mut frames = [0u64; 62];
    let n = prof_stack::capture(0, &mut frames);
    let own = module_of(here()).unwrap().base;
    let system: Vec<_> = frames[..n]
        .iter()
        .filter_map(|&pc| module_of(pc))
        .filter(|m| m.base != own)
        .collect();
    assert!(
        !system.is_empty(),
        "стек теста проходит через системные DLL"
    );
    for m in system {
        assert!(
            matches!(m.identity, ModuleIdentity::Pdb { .. }),
            "у системной DLL есть CodeView: {m:?}"
        );
    }
}
