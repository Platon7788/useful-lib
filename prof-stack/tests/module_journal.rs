//! Модуль адреса — на момент захвата стека, а не слива (аудит 5b): DLL,
//! выгруженная между заведением стека и чтением журнала, всё равно
//! приходит `DefModule` (из снимка уведомления загрузчика), а адрес, куда
//! DLL загрузили уже после захвата, модулю не приписывается. Свой
//! процесс: журнал и таблица — одни на процесс.

#![cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]

use core::ffi::c_void;

use prof_stack::{Definition, definitions, module_of, table, watch_modules};

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn LdrLoadDll(
        path: *const u16,
        characteristics: *const u32,
        name: *const UnicodeString,
        handle: *mut *mut c_void,
    ) -> i32;
    fn LdrUnloadDll(handle: *mut c_void) -> i32;
}

/// Загрузить DLL `name`: база.
fn load(name: &str) -> u64 {
    let wide: Vec<u16> = name.encode_utf16().collect();
    let s = UnicodeString {
        length: (wide.len() * 2) as u16,
        maximum_length: (wide.len() * 2) as u16,
        buffer: wide.as_ptr(),
    };
    let mut handle: *mut c_void = core::ptr::null_mut();
    // SAFETY: имя — действительная `UNICODE_STRING` на время вызова,
    // `handle` — записываемый указатель.
    let status = unsafe {
        LdrLoadDll(
            core::ptr::null(),
            core::ptr::null(),
            &raw const s,
            &raw mut handle,
        )
    };
    assert!(status >= 0, "{name}: {status:#x}");
    handle as u64
}

/// Снять ссылку `load`.
fn unload(base: u64) {
    // SAFETY: снимаем ровно ту ссылку, что взял `load`.
    let status = unsafe { LdrUnloadDll(base as *mut c_void) };
    assert!(status >= 0, "{status:#x}");
}

/// Модули журнала с начала: `(база, размер, путь)`.
fn journal_modules() -> Vec<(u64, u64, String)> {
    let mut out = Vec::new();
    definitions(0, &mut |d| {
        if let Definition::Module {
            base, size, path, ..
        } = d
        {
            out.push((base, size, path.to_owned()));
        }
    });
    out
}

/// DLL из списка, которой в процессе нет (загрузка и выгрузка её
/// действительно отображают и снимают): имя и база.
fn fresh_dll(skip: &str) -> (&'static str, u64) {
    for name in [
        "msimg32.dll",
        "version.dll",
        "winmm.dll",
        "mscms.dll",
        "dwmapi.dll",
    ] {
        if name == skip {
            continue;
        }
        let base = load(name);
        unload(base);
        if module_of(base + 0x1000).is_none() {
            return (name, base);
        }
    }
    panic!("нет DLL, которую можно загрузить и выгрузить");
}

/// Оба случая — в одном тесте: журнал модулей — один на процесс.
#[test]
fn modules_are_resolved_as_of_the_capture() {
    watch_modules();
    let own = here as *const () as u64;

    // 1. Выгружена между заведением стека и сливом — модуль из снимка.
    let (name, _) = fresh_dll("");
    let base = load(name);
    let dll = module_of(base + 0x1000).expect("DLL загружена");
    let id = table().intern(&[base + 0x1000, own]);
    assert_ne!(id, 0);
    unload(base);
    assert!(module_of(base + 0x1000).is_none(), "DLL выгружена");
    let modules = journal_modules();
    assert!(
        modules
            .iter()
            .any(|(b, s, p)| *b == dll.base && *s == dll.size && p.eq_ignore_ascii_case(&dll.path)),
        "выгруженная DLL не определена: {modules:?}"
    );

    // 2. Загружена по адресу кадра уже после захвата — модуля не было.
    let (other, base) = fresh_dll(name);
    let id = table().intern(&[base + 0x1000, own, 0x30]);
    assert_ne!(id, 0);
    let again = load(other);
    assert!(module_of(base + 0x1000).is_some());
    let modules = journal_modules();
    assert!(
        !modules
            .iter()
            .any(|(_, _, p)| p.to_lowercase().ends_with(other)),
        "{other} приписан адресу, где при захвате модуля не было: {modules:?}"
    );
    unload(again);
    assert_eq!(
        prof_stack::stats().stale_modules,
        0,
        "кольцо событий помнит всё"
    );
}

#[inline(never)]
fn here() {}
