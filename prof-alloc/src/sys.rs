//! Вызовы ОС: захват стека, границы функций, модули образа, имя потока,
//! уведомления загрузчика о модулях.
//!
//! Windows x86-64 / AArch64 — прямой линковкой с `ntdll` (как
//! `prof_fast::barrier` и xshm; не kernel32 и не прямые системные
//! вызовы). На прочих целях стеков нет: [`SUPPORTED`] — `false`, функции
//! возвращают «ничего».
//!
//! # Блокировки в пути аллокатора
//!
//! `RtlLookupFunctionEntry` (и `RtlCaptureStackBackTrace`, который зовёт
//! его на каждый кадр) память не выделяет, но берёт блокировки загрузчика
//! **в разделяемом режиме**: таблицу образов (инвертированная таблица
//! функций) и, для адресов вне образов, SRW динамических таблиц функций
//! (JIT: `RtlAddFunctionTable`, `RtlInstallFunctionTableCallback`).
//! Монопольно их держат только сами функции загрузчика и регистрации
//! таблиц: под монопольной блокировкой идёт лишь код `ntdll`, память — из
//! кучи NT (`RtlAllocateHeap`), не через `GlobalAlloc` программы, так что
//! хук аллокатора под ней не оказывается и цикла «хук ждёт блокировку,
//! держатель ждёт хук» нет. Оставшийся случай — обратный вызов таблицы
//! функций (`RtlInstallFunctionTableCallback`), который сам выделяет
//! память через этот аллокатор, пока ОС держит разделяемую блокировку:
//! хук захватит её повторно (ожидающий монопольный захват между ними —
//! взаимная блокировка). Поэтому быстрая раскрутка не спрашивает таблицы
//! для адресов вне загруженных образов (`in_image`: `RtlPcToFileHeader`
//! по списку образов, а не по динамическим таблицам): кадры JIT обрывают
//! стек, их обратные вызовы быстрая раскрутка не вызывает никогда. Откат на
//! `RtlCaptureStackBackTrace` — только если не раскрутился первый кадр
//! (наш собственный код в образе — на практике никогда) и на AArch64.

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
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
        fn NtQueryInformationThread(
            thread: isize,
            class: u32,
            info: *mut c_void,
            info_len: u32,
            ret_len: *mut u32,
        ) -> i32;
    }

    // Импортной библиотеки SDK `ntdll.lib` этой функции нет — импорт
    // строится компилятором (`raw-dylib`), вызов тот же — прямо в ntdll.
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn LdrRegisterDllNotification(
            flags: u32,
            callback: unsafe extern "system" fn(u32, *const DllNotification, *mut c_void),
            context: *mut c_void,
            cookie: *mut *mut c_void,
        ) -> i32;
    }

    /// `LDR_DLL_NOTIFICATION_DATA` (загрузка и выгрузка — одна раскладка):
    /// флаги, полное имя, короткое имя, база, размер образа.
    #[repr(C)]
    pub(crate) struct DllNotification {
        flags: u32,
        full_name: *const UnicodeString,
        base_name: *const UnicodeString,
        base: *mut c_void,
        size: u32,
    }

    /// `NtCurrentThread()` — псевдодескриптор текущего потока.
    const CURRENT_THREAD: isize = -2;
    /// `ThreadNameInformation` (Windows 10 1607+).
    const THREAD_NAME_INFORMATION: u32 = 38;

    /// Имя текущего потока ОС (`SetThreadDescription`; `std` ставит его
    /// потокам с `Builder::name`) в UTF-8 в `out`; длина (0 — нет имени,
    /// старая ОС). Без выделений и без `std::thread::current` — для пути
    /// хука аллокатора (`prof_core::mem::set_thread_name_source`).
    pub(crate) fn thread_name(out: &mut [u8]) -> usize {
        // `UNICODE_STRING` (16 байт) и символы за ним — до 255 символов.
        let mut buf = [0u64; 66];
        let mut ret = 0u32;
        // SAFETY: `buf` — записываемый буфер своей длины (выровнен на 8,
        // как `UNICODE_STRING`); ОС пишет в него не больше `info_len` байт
        // и длину — в `ret`. Псевдодескриптор текущего потока закрывать не
        // нужно.
        let status = unsafe {
            NtQueryInformationThread(
                CURRENT_THREAD,
                THREAD_NAME_INFORMATION,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &raw mut ret,
            )
        };
        if status < 0 {
            return 0;
        }
        // Первые 16 байт — `Length u16, MaximumLength u16, pad, Buffer`;
        // символы ОС кладёт в этот же буфер (`Buffer` указывает внутрь
        // него — проверяется; иначе имени нет).
        let len_bytes = usize::from(buf[0] as u16);
        let start = buf.as_ptr() as u64;
        let Some(off) = buf[1].checked_sub(start) else {
            return 0;
        };
        let (off, total) = (off as usize, buf.len() * 8);
        if off < 16 || off % 2 != 0 || off.saturating_add(len_bytes) > total {
            return 0;
        }
        let unit = |i: usize| {
            let at = off + 2 * i;
            (buf[at / 8] >> ((at % 8) * 8)) as u16
        };
        let units = (0..len_bytes / 2).map(unit);
        let mut n = 0usize;
        for c in char::decode_utf16(units) {
            let c = c.unwrap_or(char::REPLACEMENT_CHARACTER);
            if n + c.len_utf8() > out.len() {
                break;
            }
            n += c.encode_utf8(&mut out[n..]).len();
        }
        n
    }

    /// Поколение модулей: загрузок и выгрузок, замеченных
    /// `LdrRegisterDllNotification` ([`watch_modules`]).
    static MODULE_GEN: AtomicU64 = AtomicU64::new(0);
    /// Уведомления зарегистрированы (один раз на процесс).
    static WATCHING: AtomicBool = AtomicBool::new(false);

    /// Обратный вызов загрузчика: поднять поколение. Идёт под блокировкой
    /// загрузчика — ни выделений, ни блокировок, одна атомарная операция.
    unsafe extern "system" fn on_dll(
        _reason: u32,
        _data: *const DllNotification,
        _ctx: *mut c_void,
    ) {
        MODULE_GEN.fetch_add(1, Ordering::AcqRel);
    }

    /// Подписаться на загрузку и выгрузку модулей (один раз на процесс):
    /// кэши рецептов раскрутки потоков и кэш модулей журнала сбрасываются
    /// по поколению ([`module_generation`]).
    pub(crate) fn watch_modules() {
        if WATCHING.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut cookie: *mut c_void = null_mut();
        // SAFETY: обратный вызов — `extern "system"` с сигнатурой
        // `PLDR_DLL_NOTIFICATION_FUNCTION`, статический (живёт всю жизнь
        // процесса; отписки нет); контекст не нужен; `cookie` —
        // записываемое слово.
        let _ = unsafe { LdrRegisterDllNotification(0, on_dll, null_mut(), &raw mut cookie) };
    }

    /// Поколение модулей (загрузок и выгрузок с подписки).
    #[inline]
    pub(crate) fn module_generation() -> u64 {
        MODULE_GEN.load(Ordering::Acquire)
    }

    /// Таблица функций образа `base` (каталог исключений из заголовка
    /// PE32+): адрес первой `RUNTIME_FUNCTION` и их число. Для сверки
    /// раскрутки (тесты).
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn exception_table(base: u64) -> Option<(u64, u32)> {
        // SAFETY: `base` — адрес загрузки образа, найденного загрузчиком
        // (тест берёт его у `RtlPcToFileHeader` для функции модуля):
        // функция проверяет сигнатуры и возвращает указатель на
        // `IMAGE_NT_HEADERS` внутри образа или null.
        let nt = unsafe { RtlImageNtHeader(base as *mut c_void) };
        if nt.is_null() {
            return None;
        }
        // `IMAGE_NT_HEADERS64`: подпись 4 + файловый заголовок 20 +
        // опциональный; в нём `Magic` (0x20B — PE32+) и каталоги с
        // смещения 112, каталог исключений — третий (8 байт на каталог).
        let nt = nt.cast::<u8>();
        // SAFETY: заголовки образа отображены (первая страница); поля
        // читаются невыровненно.
        let magic = unsafe { nt.wrapping_add(24).cast::<u16>().read_unaligned() };
        if magic != 0x20B {
            return None;
        }
        // SAFETY: как выше: каталог — внутри опционального заголовка.
        let rva = unsafe {
            nt.wrapping_add(24 + 112 + 3 * 8)
                .cast::<u32>()
                .read_unaligned()
        };
        // SAFETY: как выше.
        let size = unsafe {
            nt.wrapping_add(24 + 112 + 3 * 8 + 4)
                .cast::<u32>()
                .read_unaligned()
        };
        (rva != 0).then(|| (base + u64::from(rva), size / 12))
    }

    /// `RtlVirtualUnwind` из точки `pc` функции `entry` образа `base` при
    /// `RSP = rsp`, `RBP = rbp` (подставной стек `[lo, hi)`): адрес
    /// возврата, `RSP` и `RBP` вызывающего. Для сверки раскрутки (тесты).
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn virtual_unwind(
        base: u64,
        pc: u64,
        entry: u64,
        rsp: u64,
        rbp: u64,
        (lo, hi): (u64, u64),
    ) -> Option<(u64, u64, u64)> {
        /// `CONTEXT` x64: 1232 байта, выравнивание 16.
        #[repr(C, align(16))]
        struct Context([u8; 1232]);
        const RSP: usize = 0x98;
        const RBP: usize = 0xA0;
        const RIP: usize = 0xF8;
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn RtlVirtualUnwind(
                handler_type: u32,
                image_base: u64,
                control_pc: u64,
                function_entry: *const c_void,
                context: *mut Context,
                handler_data: *mut *mut c_void,
                establisher_frame: *mut u64,
                context_pointers: *mut c_void,
            ) -> *mut c_void;
        }
        let mut ctx = Context([0; 1232]);
        ctx.0[RSP..RSP + 8].copy_from_slice(&rsp.to_le_bytes());
        ctx.0[RBP..RBP + 8].copy_from_slice(&rbp.to_le_bytes());
        ctx.0[RIP..RIP + 8].copy_from_slice(&pc.to_le_bytes());
        let mut data: *mut c_void = null_mut();
        let mut frame = 0u64;
        // SAFETY: `entry` — запись таблицы функций образа `base`, `pc` —
        // внутри этой функции, после пролога; контекст — записываемая
        // структура `CONTEXT` своего размера и выравнивания. Функция
        // читает код образа (распознавание эпилога) и слоты стека по
        // `RSP`/`RBP` + смещениям кодов раскрутки: сверка зовёт её только
        // для функций, чей рецепт по тем же кодам укладывается в
        // подставной стек `[lo, hi)` (4 МиБ, `RSP` — в середине; кадры
        // системных функций — десятки КиБ).
        let _ = unsafe {
            RtlVirtualUnwind(
                0,
                base,
                pc,
                entry as *const c_void,
                &raw mut ctx,
                &raw mut data,
                &raw mut frame,
                null_mut(),
            )
        };
        let word = |at: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&ctx.0[at..at + 8]);
            u64::from_le_bytes(b)
        };
        let (rip, new_rsp, new_rbp) = (word(RIP), word(RSP), word(RBP));
        (new_rsp > lo && new_rsp <= hi).then_some((rip, new_rsp, new_rbp))
    }

    /// Адрес `pc` — внутри загруженного образа (`RtlPcToFileHeader`:
    /// таблица образов загрузчика, разделяемо; адреса вне образов — JIT —
    /// дальше не разбираются, см. модуль). Зовётся только на промахе кэша
    /// рецептов.
    pub(crate) fn in_image(pc: u64) -> bool {
        let mut base: *mut c_void = null_mut();
        // SAFETY: `base` — записываемый указатель; `pc` — число (функция
        // ищет его в списке образов, память по нему не читает).
        let found = unsafe { RtlPcToFileHeader(pc as *mut c_void, &raw mut base) };
        !found.is_null() && !base.is_null()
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
        // Функция не выделяет память; блокировки загрузчика (таблица
        // образов, SRW динамических таблиц функций) берёт только в
        // разделяемом режиме — почему это не блокирует путь аллокатора,
        // см. модуль. Пропуск `skip + 1` — этот кадр тоже.
        let got = unsafe { RtlCaptureStackBackTrace(skip + 1, n as u32, buf, null_mut()) };
        usize::from(got).min(n)
    }

    /// Запись таблицы функций образа (`RUNTIME_FUNCTION`), содержащая
    /// `pc`, и база образа: `(база, адрес записи)`. `None` — адрес вне
    /// образа с таблицей.
    pub(crate) fn lookup_function(pc: u64) -> Option<(u64, u64)> {
        let mut base = 0u64;
        // SAFETY: `base` — записываемое слово; таблица истории не нужна
        // (null). Функция только читает таблицы (блокировки — разделяемые,
        // см. модуль).
        let entry = unsafe { RtlLookupFunctionEntry(pc, &raw mut base, null_mut()) };
        (!entry.is_null()).then_some((base, entry as u64))
    }

    /// Начало функции, содержащей адрес `pc` (по таблице раскрутки
    /// образа). `None` — адрес вне образа с таблицей (JIT, заглушка).
    pub(crate) fn function_start(pc: u64) -> Option<u64> {
        let mut base = 0u64;
        // SAFETY: `base` — записываемое слово; таблица истории не нужна
        // (null). Функция только читает таблицы (блокировки — разделяемые,
        // см. модуль).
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

    pub(crate) fn thread_name(_out: &mut [u8]) -> usize {
        0
    }

    pub(crate) fn watch_modules() {}

    pub(crate) fn module_generation() -> u64 {
        0
    }
}

pub(crate) use imp::{
    MAX_FRAMES, capture, capture_os, function_start, module_generation, module_of, thread_name,
    watch_modules,
};
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) use imp::{exception_table, in_image, lookup_function, virtual_unwind};
