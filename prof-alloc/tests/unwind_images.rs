//! Рецепты быстрой раскрутки (`src/unwind.rs`) против `RtlVirtualUnwind`
//! по **всем** функциям системных DLL (`ntdll`, `kernelbase`, `kernel32`):
//! точка сразу после пролога, подставной стек — совпасть должны адрес
//! возврата, `RSP` и `RBP` вызывающего. Отдельно — функции с
//! `UNWIND_INFO` версии 2 (описатели эпилогов `UWOP_EPILOG` в начале
//! массива кодов): число их слотов сверено здесь, а не взято на веру.
//!
//! Плюс сброс кэша рецептов по поколению модулей
//! (`LdrRegisterDllNotification`): загрузка и выгрузка DLL поднимают
//! поколение, следующий захват потока работает с чистым кэшем; имя потока
//! ОС для пути хука.

#![cfg(all(windows, target_arch = "x86_64"))]

use core::ffi::c_void;

use prof_alloc::__unwind::{check_image_of, module_generations, os_thread_name};

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn LdrGetDllHandle(
        path: *const u16,
        characteristics: *const u32,
        name: *const UnicodeString,
        handle: *mut *mut c_void,
    ) -> i32;
    fn LdrLoadDll(
        path: *const u16,
        characteristics: *const u32,
        name: *const UnicodeString,
        handle: *mut *mut c_void,
    ) -> i32;
    fn LdrUnloadDll(handle: *mut c_void) -> i32;
}

/// `f` с `UNICODE_STRING` имени `name`.
fn with_name<R>(name: &str, f: impl FnOnce(&UnicodeString) -> R) -> R {
    let wide: Vec<u16> = name.encode_utf16().collect();
    let s = UnicodeString {
        length: (wide.len() * 2) as u16,
        maximum_length: (wide.len() * 2) as u16,
        buffer: wide.as_ptr(),
    };
    f(&s)
}

/// База загруженного модуля `name`.
fn module(name: &str) -> u64 {
    let mut handle: *mut c_void = core::ptr::null_mut();
    // SAFETY: имя — действительная `UNICODE_STRING` на время вызова,
    // `handle` — записываемый указатель; путь и признаки не нужны.
    let status = with_name(name, |s| unsafe {
        LdrGetDllHandle(core::ptr::null(), core::ptr::null(), s, &raw mut handle)
    });
    assert!(status >= 0 && !handle.is_null(), "{name}: {status:#x}");
    handle as u64
}

#[test]
fn recipes_match_rtl_virtual_unwind_for_every_system_function() {
    let mut v2_total = 0;
    let mut odd = 0;
    for name in ["ntdll.dll", "kernelbase.dll", "kernel32.dll"] {
        let r = check_image_of(module(name)).expect("образ");
        eprintln!("{name}: {r:?}");
        odd += r.version2_odd_epilogs;
        assert!(r.functions > 500, "{name}: таблица функций {r:?}");
        assert!(
            r.compared > r.functions / 2,
            "{name}: сверена большая часть функций {r:?}"
        );
        assert_eq!(r.mismatched, 0, "{name}: расхождения с ОС {r:?}");
        // Всё, что быстрый путь разбирает, сверено; неразобранное
        // (машинный кадр, регистр кадра не RBP) — редкость.
        assert!(r.unsupported < r.functions / 20, "{name}: {r:?}");
        v2_total += r.compared_v2;
    }
    eprintln!("сверено функций версии 2: {v2_total}; с нечётным числом описателей эпилогов: {odd}");
}

#[test]
fn module_load_and_unload_reset_the_recipe_cache() {
    let (g0, c0) = module_generations();
    assert_eq!(c0, g0, "кэш потока — текущего поколения");
    // DLL, которой в процессе теста нет: загрузка и выгрузка — два
    // уведомления загрузчика.
    let mut handle: *mut c_void = core::ptr::null_mut();
    // SAFETY: имя — действительная `UNICODE_STRING`, `handle` —
    // записываемый указатель.
    let status = with_name("msimg32.dll", |s| unsafe {
        LdrLoadDll(core::ptr::null(), core::ptr::null(), s, &raw mut handle)
    });
    assert!(status >= 0, "загрузка: {status:#x}");
    let (g1, c1) = module_generations();
    assert!(g1 > g0, "загрузка подняла поколение: {g0} → {g1}");
    assert_eq!(c1, g1, "захват сбросил кэш под новое поколение");
    // SAFETY: снимаем ровно ту ссылку, что взяли выше.
    let status = unsafe { LdrUnloadDll(handle) };
    assert!(status >= 0, "выгрузка: {status:#x}");
    let (g2, c2) = module_generations();
    assert!(g2 > g1, "выгрузка подняла поколение: {g1} → {g2}");
    assert_eq!(c2, g2);
}

#[test]
fn os_thread_name_is_available_without_std() {
    let name = std::thread::Builder::new()
        .name("имя-потока-ос".into())
        .spawn(os_thread_name)
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(name, "имя-потока-ос");
}
