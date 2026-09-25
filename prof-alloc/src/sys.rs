//! Вызовы ОС: захват стека, границы функций, модули образа.
//!
//! Windows x86-64 / AArch64 — прямой линковкой с `ntdll` (как
//! `prof_fast::barrier` и xshm; не kernel32 и не прямые системные
//! вызовы). На прочих целях стеков нет: [`SUPPORTED`] — `false`, функции
//! возвращают «ничего».

/// Захват стеков поддержан на этой цели.
pub(crate) const SUPPORTED: bool = cfg!(all(
    windows,
    any(target_arch = "x86_64", target_arch = "aarch64")
));

/// Модуль образа: адрес загрузки, размер, путь.
pub(crate) struct ModuleInfo {
    pub base: u64,
    pub size: u64,
    pub path: String,
}

#[cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]
mod imp {
    use core::ffi::c_void;
    use core::ptr::null_mut;

    use super::ModuleInfo;

    /// `UNICODE_STRING`.
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    /// Начало `RUNTIME_FUNCTION` (x64: `BeginAddress, EndAddress,
    /// UnwindData`; AArch64: `BeginAddress, UnwindData`) — читается
    /// только `BeginAddress`.
    #[repr(C)]
    struct RuntimeFunctionHead {
        begin: u32,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlCaptureStackBackTrace(
            frames_to_skip: u32,
            frames_to_capture: u32,
            back_trace: *mut *mut c_void,
            back_trace_hash: *mut u32,
        ) -> u16;
        fn RtlLookupFunctionEntry(
            control_pc: u64,
            image_base: *mut u64,
            history_table: *mut c_void,
        ) -> *const RuntimeFunctionHead;
        fn RtlPcToFileHeader(pc_value: *mut c_void, base_of_image: *mut *mut c_void)
        -> *mut c_void;
        fn RtlImageNtHeader(base: *mut c_void) -> *mut c_void;
        fn LdrAddRefDll(flags: u32, dll_handle: *mut c_void) -> i32;
        fn LdrUnloadDll(dll_handle: *mut c_void) -> i32;
        fn LdrGetDllFullName(dll_handle: *mut c_void, full_dll_name: *mut UnicodeString) -> i32;
    }

    /// Предел `RtlCaptureStackBackTrace` на старых системах: пропуск +
    /// захват < 63.
    pub(crate) const MAX_FRAMES: usize = 62;

    /// Адреса возврата текущего потока, пропустив `skip` кадров (кадр 0 —
    /// функция, вызвавшая эту; сама эта функция не встраивается, чтобы
    /// счёт кадров был одинаков везде). Возвращает число записанных.
    ///
    /// x86-64 — быстрая раскрутка с кэшем рецептов ([`crate::unwind`]);
    /// не раскрутился первый кадр — `RtlCaptureStackBackTrace`.
    #[inline(never)]
    pub(crate) fn capture(skip: u32, out: &mut [u64]) -> usize {
        let n = out.len().min(MAX_FRAMES);
        if n == 0 {
            return 0;
        }
        #[cfg(target_arch = "x86_64")]
        if let Some(got) = crate::unwind::capture(skip + 1, &mut out[..n]) {
            return got;
        }
        capture_os(skip + 1, &mut out[..n])
    }

    /// `RtlCaptureStackBackTrace`: адреса возврата, пропустив `skip`
    /// кадров от вызвавшего эту функцию. Эталон для быстрой раскрутки
    /// (тесты) и откат.
    #[inline(never)]
    pub(crate) fn capture_os(skip: u32, out: &mut [u64]) -> usize {
        let n = out.len().min(MAX_FRAMES);
        if n == 0 {
            return 0;
        }
        // `u64` и указатель одного размера на этих целях.
        let buf = out.as_mut_ptr().cast::<*mut c_void>();
        // SAFETY: `buf` указывает на `n ≤ out.len()` записываемых слов
        // размера указателя (цели 64-битные); хэш не нужен — null.
        // Функция не выделяет память и не берёт блокировок (читает
        // таблицы раскрутки образов), её можно звать изнутри аллокатора.
        // Пропуск `skip + 1` — этот кадр тоже.
        let got = unsafe { RtlCaptureStackBackTrace(skip + 1, n as u32, buf, null_mut()) };
        usize::from(got).min(n)
    }

    /// Запись таблицы функций образа (`RUNTIME_FUNCTION`), содержащая
    /// `pc`, и база образа: `(база, адрес записи)`. `None` — адрес вне
    /// образа с таблицей.
    pub(crate) fn lookup_function(pc: u64) -> Option<(u64, u64)> {
        let mut base = 0u64;
        // SAFETY: `base` — записываемое слово; таблица истории не нужна
        // (null). Функция только читает таблицы образов.
        let entry = unsafe { RtlLookupFunctionEntry(pc, &raw mut base, null_mut()) };
        (!entry.is_null()).then_some((base, entry as u64))
    }

    /// Начало функции, содержащей адрес `pc` (по таблице раскрутки
    /// образа). `None` — адрес вне образа с таблицей (JIT, заглушка).
    pub(crate) fn function_start(pc: u64) -> Option<u64> {
        let mut base = 0u64;
        // SAFETY: `base` — записываемое слово; таблица истории не нужна
        // (null). Функция только читает таблицы образов.
        let entry = unsafe { RtlLookupFunctionEntry(pc, &raw mut base, null_mut()) };
        if entry.is_null() {
            return None;
        }
        // SAFETY: ненулевой результат указывает на запись таблицы функций
        // загруженного образа — она живёт, пока образ загружен, а образ,
        // содержащий выполняющийся (или только что выполнявшийся — наш
        // собственный) код, не выгружается.
        let begin = unsafe { (*entry).begin };
        Some(base + u64::from(begin))
    }

    /// Модуль, содержащий `pc`: адрес загрузки, размер образа, полный
    /// путь. На время чтения заголовков модуль закреплён (`LdrAddRefDll`):
    /// выгрузка другим потоком не превращает чтение в обращение к
    /// освобождённой памяти.
    pub(crate) fn module_of(pc: u64) -> Option<ModuleInfo> {
        let mut base: *mut c_void = null_mut();
        // SAFETY: `base` — записываемый указатель; `pc` — просто число
        // (функция ищет его в списке загруженных образов, память по нему
        // не читает).
        let found = unsafe { RtlPcToFileHeader(pc as *mut c_void, &raw mut base) };
        if found.is_null() || base.is_null() {
            return None;
        }
        // Закрепить модуль. Если его уже выгрузили, загрузчик не найдёт
        // `base` и вернёт ошибку — дальше не читаем.
        // SAFETY: `base` — число-дескриптор; неизвестный дескриптор —
        // ошибка статуса, а не обращение к памяти.
        if unsafe { LdrAddRefDll(0, base) } < 0 {
            return None;
        }
        let info = pinned_info(base);
        // SAFETY: снимаем ровно ту ссылку, что взяли выше.
        let _ = unsafe { LdrUnloadDll(base) };
        info
    }

    /// Размер образа и путь закреплённого модуля `base`.
    fn pinned_info(base: *mut c_void) -> Option<ModuleInfo> {
        // SAFETY: `base` — адрес загрузки закреплённого образа: функция
        // проверяет сигнатуры DOS/PE и возвращает указатель на
        // `IMAGE_NT_HEADERS` внутри образа (или null).
        let nt = unsafe { RtlImageNtHeader(base) };
        if nt.is_null() {
            return None;
        }
        // `SizeOfImage` — u32 по смещению 56 в `IMAGE_OPTIONAL_HEADER` и у
        // PE32, и у PE32+; перед ним `Signature` (4) и `IMAGE_FILE_HEADER`
        // (20): смещение 80 от начала `IMAGE_NT_HEADERS`.
        // SAFETY: заголовки образа отображены целиком (первая страница
        // образа), 80 + 4 байт внутри `IMAGE_NT_HEADERS`.
        let field = unsafe { nt.cast::<u8>().add(80) };
        // SAFETY: см. выше; выравнивание не гарантируем — невыровненное
        // чтение.
        let size = unsafe { field.cast::<u32>().read_unaligned() };
        Some(ModuleInfo {
            base: base as u64,
            size: u64::from(size),
            path: full_name(base).unwrap_or_default(),
        })
    }

    /// Полный путь модуля `base` (`LdrGetDllFullName`).
    fn full_name(base: *mut c_void) -> Option<String> {
        // `UNICODE_STRING` — не длиннее 32 767 символов.
        let mut buf = vec![0u16; 32_767];
        let mut name = UnicodeString {
            length: 0,
            maximum_length: u16::try_from(buf.len() * 2).unwrap_or(u16::MAX) & !1,
            buffer: buf.as_mut_ptr(),
        };
        // SAFETY: `name` описывает записываемый буфер `buf` своей длины;
        // функция пишет туда не больше `maximum_length` байт и длину —
        // в `length`.
        let status = unsafe { LdrGetDllFullName(base, &raw mut name) };
        if status < 0 {
            return None;
        }
        let chars = (usize::from(name.length) / 2).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..chars]))
    }
}

#[cfg(not(all(windows, any(target_arch = "x86_64", target_arch = "aarch64"))))]
mod imp {
    use super::ModuleInfo;

    pub(crate) const MAX_FRAMES: usize = 0;

    pub(crate) fn capture(_skip: u32, _out: &mut [u64]) -> usize {
        0
    }

    pub(crate) fn capture_os(_skip: u32, _out: &mut [u64]) -> usize {
        0
    }

    pub(crate) fn function_start(_pc: u64) -> Option<u64> {
        None
    }

    pub(crate) fn module_of(_pc: u64) -> Option<ModuleInfo> {
        None
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) use imp::lookup_function;
pub(crate) use imp::{MAX_FRAMES, capture, capture_os, function_start, module_of};
