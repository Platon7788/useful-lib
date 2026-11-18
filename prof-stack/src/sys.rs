//! Вызовы ОС: захват стека, границы функций, модули образа, уведомления
//! загрузчика о модулях.
//!
//! Windows x86-64 / AArch64 — прямой линковкой с `ntdll` (как
//! `prof_fast::barrier` и xshm; не kernel32 и не прямые системные
//! вызовы). На прочих целях стеков нет: [`SUPPORTED`] — `false`, функции
//! возвращают «ничего».
//!
//! # Блокировки в пути аллокатора
//!
//! Захват зовут и из хука `GlobalAlloc` (`prof-alloc`), и из холодного
//! пути записи зон prof-core: отсюда требования «без выделений и без
//! монопольных блокировок» ко всему пути захвата.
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
pub const SUPPORTED: bool = cfg!(all(
    windows,
    any(target_arch = "x86_64", target_arch = "aarch64")
));

/// Модуль образа: адрес загрузки, размер, путь, идентичность сборки.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleInfo {
    /// Адрес загрузки.
    pub base: u64,
    /// Размер образа, байт.
    pub size: u64,
    /// Полный путь к файлу образа.
    pub path: String,
    /// Идентичность сборки (CodeView `RSDS` образа PE).
    pub identity: ModuleIdentity,
}

/// Идентичность сборки модуля: по ней символизатор берёт символы именно
/// этой сборки. Та же, что `prof_core::ModuleIdentity` (хвост `DefModule`,
/// PROTOCOL §3.5) — крейт-лист от prof-core не зависит.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum ModuleIdentity {
    /// Не известна (образ без записи CodeView, цель без стеков).
    #[default]
    Unknown,
    /// PDB образа PE (CodeView `RSDS`).
    Pdb {
        /// GUID — 16 байт в порядке записи `RSDS` (`Data1` u32 LE, `Data2`
        /// u16 LE, `Data3` u16 LE, `Data4` 8 байт).
        guid: [u8; 16],
        /// Возраст PDB.
        age: u32,
    },
    /// Build-id ELF (`NT_GNU_BUILD_ID`). Стеков на ELF-целях пока нет —
    /// вариант для полноты контракта.
    BuildId(std::sync::Arc<[u8]>),
}

#[cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]
mod imp {
    use core::ffi::c_void;
    use core::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};

    use super::{ModuleIdentity, ModuleInfo};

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

    /// Поколение модулей: загрузок и выгрузок, замеченных
    /// `LdrRegisterDllNotification` ([`watch_modules`]) — номер следующего
    /// события кольца [`EVENT_RING`].
    static MODULE_GEN: AtomicU64 = AtomicU64::new(0);
    /// Уведомления зарегистрированы (один раз на процесс).
    static WATCHING: AtomicBool = AtomicBool::new(false);

    /// Снимков событий загрузчика в кольце: столько загрузок и выгрузок
    /// между захватом стека и сливом журнал разрешает точно.
    pub(crate) const EVENTS: usize = 64;
    /// Символов пути в снимке (длиннее — обрезается).
    const NAME_CHARS: usize = 512;
    /// Слов `u64` под путь (4 символа UTF-16 в слове).
    const NAME_WORDS: usize = NAME_CHARS / 4;
    /// Метка слота «пишется».
    const WRITING: u64 = u64::MAX;
    /// `LDR_DLL_NOTIFICATION_REASON_UNLOADED`.
    const REASON_UNLOADED: u64 = 2;

    /// Снимок уведомления загрузчика (seqlock: `stamp` = номер события + 1
    /// — записано, [`WRITING`] — пишется). Поля — атомики: читатель
    /// (коллектор) читает их, пока загрузчик может писать следующий круг.
    struct EventSlot {
        stamp: AtomicU64,
        base: AtomicU64,
        /// `SizeOfImage << 8 | причина`.
        size_reason: AtomicU64,
        name_len: AtomicU64,
        name: [AtomicU64; NAME_WORDS],
    }

    impl EventSlot {
        const fn new() -> Self {
            Self {
                stamp: AtomicU64::new(0),
                base: AtomicU64::new(0),
                size_reason: AtomicU64::new(0),
                name_len: AtomicU64::new(0),
                name: [const { AtomicU64::new(0) }; NAME_WORDS],
            }
        }
    }

    /// Кольцо снимков событий загрузчика: событие `g` — в слоте
    /// `g % EVENTS`.
    static EVENT_RING: [EventSlot; EVENTS] = [const { EventSlot::new() }; EVENTS];
    /// Писатель кольца (уведомления идут под блокировкой загрузчика, но
    /// кольцо на это не полагается). Читатели его не берут — обратный
    /// вызов никогда не ждёт коллектор.
    static WRITER: AtomicBool = AtomicBool::new(false);

    /// Событие загрузчика ([`module_events`]).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct ModuleEvent {
        /// Выгрузка (иначе загрузка).
        pub(crate) unloaded: bool,
        /// Адрес загрузки.
        pub(crate) base: u64,
        /// Размер образа.
        pub(crate) size: u64,
        /// Полный путь (не длиннее 512 символов).
        pub(crate) path: String,
    }

    /// Обратный вызов загрузчика: снимок события в кольцо, затем
    /// поколение. Идёт под блокировкой загрузчика — без выделений и без
    /// блокировок, общих с кем-то, кто ждёт загрузчик (только спин между
    /// самими уведомлениями).
    unsafe extern "system" fn on_dll(reason: u32, data: *const DllNotification, _ctx: *mut c_void) {
        while WRITER
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        let g = MODULE_GEN.load(Ordering::Relaxed);
        let slot = &EVENT_RING[(g % EVENTS as u64) as usize];
        slot.stamp.store(WRITING, Ordering::Relaxed);
        fence(Ordering::Release);
        // SAFETY: загрузчик передаёт `LDR_DLL_NOTIFICATION_DATA`,
        // действительные на время вызова (null не бывает — проверено).
        let info = unsafe { data.as_ref() };
        let (base, size, name) = info.map_or((0, 0, core::ptr::null()), |d| {
            (d.base as u64, u64::from(d.size), d.full_name)
        });
        slot.base.store(base, Ordering::Relaxed);
        slot.size_reason
            .store(size << 8 | u64::from(reason & 0xFF), Ordering::Relaxed);
        // SAFETY: `FullDllName` — `UNICODE_STRING` загрузчика, живая на
        // время вызова (или null).
        let name = unsafe { name.as_ref() };
        let (buf, chars) = name
            .filter(|n| !n.buffer.is_null())
            .map_or((core::ptr::null(), 0), |n| {
                (n.buffer.cast_const(), usize::from(n.length) / 2)
            });
        let chars = chars.min(NAME_CHARS);
        for (w, name_word) in slot.name[..chars.div_ceil(4)].iter().enumerate() {
            let mut word = 0u64;
            for k in 0..4 {
                let i = w * 4 + k;
                if i < chars {
                    let at = buf.wrapping_add(i);
                    // SAFETY: `i < Length / 2` — символ внутри буфера
                    // строки загрузчика; невыровненное чтение на всякий
                    // случай.
                    let c = unsafe { at.read_unaligned() };
                    word |= u64::from(c) << (16 * k);
                }
            }
            name_word.store(word, Ordering::Relaxed);
        }
        slot.name_len.store(chars as u64, Ordering::Relaxed);
        slot.stamp.store(g + 1, Ordering::Release);
        MODULE_GEN.store(g + 1, Ordering::Release);
        WRITER.store(false, Ordering::Release);
    }

    /// События загрузчика с номерами `from..to` (поколения, см.
    /// [`module_generation`]) по порядку. `None` — часть уже перезаписана
    /// (больше [`EVENTS`] событий) или пишется прямо сейчас.
    pub(crate) fn module_events(from: u64, to: u64) -> Option<Vec<ModuleEvent>> {
        if to.saturating_sub(from) > EVENTS as u64 {
            return None;
        }
        let mut out = Vec::new();
        for g in from..to {
            let slot = &EVENT_RING[(g % EVENTS as u64) as usize];
            let stamp = slot.stamp.load(Ordering::Acquire);
            if stamp != g + 1 {
                return None;
            }
            let base = slot.base.load(Ordering::Relaxed);
            let size_reason = slot.size_reason.load(Ordering::Relaxed);
            let chars = (slot.name_len.load(Ordering::Relaxed) as usize).min(NAME_CHARS);
            let mut name = Vec::with_capacity(chars);
            for (w, name_word) in slot.name[..chars.div_ceil(4)].iter().enumerate() {
                let word = name_word.load(Ordering::Relaxed);
                for k in 0..4 {
                    if w * 4 + k < chars {
                        name.push((word >> (16 * k)) as u16);
                    }
                }
            }
            fence(Ordering::Acquire);
            if slot.stamp.load(Ordering::Relaxed) != stamp {
                return None;
            }
            out.push(ModuleEvent {
                unloaded: size_reason & 0xFF == REASON_UNLOADED,
                base,
                size: size_reason >> 8,
                path: String::from_utf16_lossy(&name),
            });
        }
        Some(out)
    }

    /// `LDR_ADDREF_DLL_PIN`: модуль не выгружается до конца процесса.
    const LDR_ADDREF_DLL_PIN: u32 = 1;

    /// Подписаться на загрузку и выгрузку модулей (один раз на процесс):
    /// кэши рецептов раскрутки потоков и кэш модулей журнала сбрасываются
    /// по поколению ([`module_generation`]), снимки событий — в кольцо
    /// (`module_events`).
    ///
    /// Отписки нет, поэтому модуль с обработчиком (этот крейт — exe или
    /// DLL, куда он собран) **закрепляется** до конца процесса
    /// (`LdrAddRefDll` с `LDR_ADDREF_DLL_PIN`): выгрузка DLL со стеками
    /// иначе оставила бы загрузчику обработчик в освобождённом коде.
    /// Закрепить не удалось — подписки нет (поколение не растёт: кэш
    /// рецептов не сбрасывается, модули журнала — по текущему состоянию).
    pub fn watch_modules() {
        if WATCHING.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut own: *mut c_void = null_mut();
        let handler = on_dll as *const () as *mut c_void;
        // SAFETY: `own` — записываемый указатель; адрес обработчика —
        // число (функция ищет его в списке образов, память не читает).
        let found = unsafe { RtlPcToFileHeader(handler, &raw mut own) };
        if found.is_null() || own.is_null() {
            return;
        }
        // SAFETY: `own` — база загруженного образа с этим кодом (найдена
        // выше; образ выполняется — не выгружен); закрепление только
        // запрещает его выгрузку, память не трогает.
        if unsafe { LdrAddRefDll(LDR_ADDREF_DLL_PIN, own) } < 0 {
            return;
        }
        let mut cookie: *mut c_void = null_mut();
        // SAFETY: обратный вызов — `extern "system"` с сигнатурой
        // `PLDR_DLL_NOTIFICATION_FUNCTION` в образе, закреплённом выше до
        // конца процесса (отписка не нужна); контекст не нужен; `cookie`
        // — записываемое слово.
        let _ = unsafe { LdrRegisterDllNotification(0, on_dll, null_mut(), &raw mut cookie) };
    }

    /// Поколение модулей (загрузок и выгрузок с подписки).
    #[inline]
    pub fn module_generation() -> u64 {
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

    /// Рабочий набор процесса, байт (`NtQueryInformationProcess`,
    /// `ProcessVmCounters`): для проверки, что заведение таблицы не трогает
    /// её страницы (тесты).
    pub(crate) fn working_set() -> Option<u64> {
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtQueryInformationProcess(
                process: *mut c_void,
                class: u32,
                info: *mut c_void,
                len: u32,
                ret: *mut u32,
            ) -> i32;
        }
        /// `ProcessVmCounters`.
        const VM_COUNTERS: u32 = 3;
        // `NtCurrentProcess()`.
        let current = usize::MAX as *mut c_void;
        // `VM_COUNTERS` x64/AArch64: 11 слов; `WorkingSetSize` — пятое.
        let mut counters = [0u64; 11];
        let mut ret = 0u32;
        // SAFETY: буфер — 88 записываемых байт (`VM_COUNTERS` 64-битных
        // целей), длина передана точно; `ret` — записываемое слово;
        // псевдодескриптор текущего процесса.
        let status = unsafe {
            NtQueryInformationProcess(
                current,
                VM_COUNTERS,
                counters.as_mut_ptr().cast(),
                88,
                &raw mut ret,
            )
        };
        (status >= 0).then_some(counters[4])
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
    pub const MAX_FRAMES: usize = 62;

    /// Адреса возврата текущего потока, пропустив `skip` кадров (кадр 0 —
    /// функция, вызвавшая эту; сама эта функция не встраивается, чтобы
    /// счёт кадров был одинаков везде). Возвращает число записанных.
    ///
    /// x86-64 — быстрая раскрутка с кэшем рецептов (`crate::unwind`);
    /// не раскрутился первый кадр — `RtlCaptureStackBackTrace`.
    #[inline(never)]
    pub fn capture(skip: u32, out: &mut [u64]) -> usize {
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
    pub fn capture_os(skip: u32, out: &mut [u64]) -> usize {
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
    #[must_use]
    pub fn function_start(pc: u64) -> Option<u64> {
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
    /// путь, идентичность сборки (CodeView `RSDS` каталога отладки — из
    /// заголовков загруженного образа, не из файла на диске). На время
    /// чтения заголовков модуль закреплён (`LdrAddRefDll`):
    /// выгрузка другим потоком не превращает чтение в обращение к
    /// освобождённой памяти.
    #[must_use]
    pub fn module_of(pc: u64) -> Option<ModuleInfo> {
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
        let nt_offset = (nt as usize).wrapping_sub(base as usize);
        Some(ModuleInfo {
            base: base as u64,
            size: u64::from(size),
            path: full_name(base).unwrap_or_default(),
            identity: Image::new(base.cast::<u8>().cast_const(), nt_offset, size)
                .map_or(ModuleIdentity::Unknown, |image| image.codeview()),
        })
    }

    /// Заголовки и секции **закреплённого** образа в памяти процесса: чтения
    /// только внутри диапазонов, которые загрузчик отобразил читаемыми, —
    /// заголовки (`[0, SizeOfHeaders)`) и секции с `IMAGE_SCN_MEM_READ` (в
    /// пределах `VirtualSize`), всё — в `[0, SizeOfImage)`.
    struct Image {
        base: *const u8,
        /// `SizeOfImage`.
        size: usize,
        /// Читаемые заголовки: `min(SizeOfHeaders, SizeOfImage)`.
        headers: usize,
        /// Смещение таблицы секций и их число.
        sections: (usize, usize),
        /// Смещение каталогов данных и их число.
        dirs: (usize, usize),
    }

    /// `IMAGE_DIRECTORY_ENTRY_DEBUG`.
    const DIR_DEBUG: usize = 6;
    /// `IMAGE_DEBUG_TYPE_CODEVIEW`.
    const DEBUG_CODEVIEW: u32 = 2;
    /// Подпись `RSDS` (CodeView 7.0, PDB 7).
    const RSDS: u32 = u32::from_le_bytes(*b"RSDS");
    /// `IMAGE_SCN_MEM_READ`.
    const SCN_MEM_READ: u32 = 0x4000_0000;
    /// Записей каталога отладки смотрим не больше (обычно 1–4).
    const MAX_DEBUG_ENTRIES: usize = 32;

    impl Image {
        /// Разметка образа по заголовкам (`nt` — смещение
        /// `IMAGE_NT_HEADERS`, найденное `RtlImageNtHeader`, `size` —
        /// `SizeOfImage`). `None` — заголовки не сходятся.
        fn new(base: *const u8, nt: usize, size: u32) -> Option<Self> {
            let size = size as usize;
            // Сначала — первая страница: `RtlImageNtHeader` проверил
            // подписи, заголовок PE — в ней.
            let mut image = Self {
                base,
                size,
                headers: size.min(0x1000),
                sections: (0, 0),
                dirs: (0, 0),
            };
            let opt = nt.checked_add(24)?;
            let magic = image.u16_at(opt)?;
            // PE32: каталоги с 96, их число — в 92; PE32+: 112 и 108.
            let (count_at, dirs_at) = match magic {
                0x10B => (92, 96),
                0x20B => (108, 112),
                _ => return None,
            };
            let headers = image.u32_at(opt + 60)? as usize;
            let opt_size = usize::from(image.u16_at(nt + 20)?);
            let sections = usize::from(image.u16_at(nt + 6)?);
            let dirs = (image.u32_at(opt + count_at)? as usize).min(16);
            image.headers = headers.min(size);
            image.sections = (opt + opt_size, sections);
            image.dirs = (opt + dirs_at, dirs);
            // Таблицы — внутри заголовков.
            let sections_end = image.sections.0.checked_add(sections.checked_mul(40)?)?;
            let dirs_end = image.dirs.0.checked_add(dirs * 8)?;
            (sections_end <= image.headers && dirs_end <= opt + opt_size).then_some(image)
        }

        /// Диапазон `[at, at + len)` отображён читаемым (см. тип).
        fn readable(&self, at: usize, len: usize) -> bool {
            let Some(end) = at.checked_add(len) else {
                return false;
            };
            if end > self.size {
                return false;
            }
            if end <= self.headers {
                return true;
            }
            (0..self.sections.1).any(|i| {
                let s = self.sections.0 + i * 40;
                let (Some(vsize), Some(va), Some(flags)) =
                    (self.u32_at(s + 8), self.u32_at(s + 12), self.u32_at(s + 36))
                else {
                    return false;
                };
                let (va, vsize) = (va as usize, vsize as usize);
                flags & SCN_MEM_READ != 0 && at >= va && end <= va.saturating_add(vsize)
            })
        }

        /// `N` байт образа по смещению `at` — только внутри заголовков
        /// (разметка секций читается отсюда).
        fn header_bytes<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
            (at.checked_add(N)? <= self.headers).then(|| self.copy(at))
        }

        /// `N` байт образа по смещению `at`, если диапазон читаем.
        fn bytes<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
            self.readable(at, N).then(|| self.copy(at))
        }

        /// Скопировать `N` байт с `at` (диапазон проверен вызывающим).
        fn copy<const N: usize>(&self, at: usize) -> [u8; N] {
            let mut out = [0u8; N];
            let src = self.base.wrapping_add(at);
            // SAFETY: вызывающий проверил, что `[at, at + N)` — внутри
            // `[0, SizeOfImage)` закреплённого (`LdrAddRefDll`) образа и
            // отображено читаемым: заголовки (загрузчик отображает их
            // только для чтения, `SizeOfHeaders` — в пределах образа) или
            // секция с `IMAGE_SCN_MEM_READ` в пределах `VirtualSize`
            // (загрузчик выставляет защиту секций по их флагам). Образ
            // закреплён — не выгрузится посреди чтения. Копия
            // побайтная — выравнивание не нужно. (Программа могла бы
            // сама снять доступ к странице своего образа `VirtualProtect`
            // — такого за образами, чьи адреса есть в стеках, не бывает.)
            unsafe {
                core::ptr::copy_nonoverlapping(src, out.as_mut_ptr(), N);
            }
            out
        }

        fn u16_at(&self, at: usize) -> Option<u16> {
            self.header_bytes::<2>(at).map(u16::from_le_bytes)
        }

        fn u32_at(&self, at: usize) -> Option<u32> {
            self.header_bytes::<4>(at).map(u32::from_le_bytes)
        }

        /// Идентичность PDB: первая запись CodeView `RSDS` каталога
        /// отладки (данные — по `AddressOfRawData`, образ отображён).
        fn codeview(&self) -> ModuleIdentity {
            if self.dirs.1 <= DIR_DEBUG {
                return ModuleIdentity::Unknown;
            }
            let dir = self.dirs.0 + DIR_DEBUG * 8;
            let (Some(rva), Some(len)) = (self.u32_at(dir), self.u32_at(dir + 4)) else {
                return ModuleIdentity::Unknown;
            };
            let entries = (len as usize / 28).min(MAX_DEBUG_ENTRIES);
            for i in 0..entries {
                // `IMAGE_DEBUG_DIRECTORY`: `Type` +12, `SizeOfData` +16,
                // `AddressOfRawData` +20.
                let Some(entry) = self.bytes::<28>(rva as usize + i * 28) else {
                    return ModuleIdentity::Unknown;
                };
                let word = |at: usize| {
                    u32::from_le_bytes([entry[at], entry[at + 1], entry[at + 2], entry[at + 3]])
                };
                let (kind, size, data) = (word(12), word(16), word(20));
                if kind != DEBUG_CODEVIEW || data == 0 || size < 24 {
                    continue;
                }
                // `RSDS`: подпись u32, GUID 16, age u32, путь PDB.
                let Some(cv) = self.bytes::<24>(data as usize) else {
                    continue;
                };
                if u32::from_le_bytes([cv[0], cv[1], cv[2], cv[3]]) != RSDS {
                    continue;
                }
                let mut guid = [0u8; 16];
                guid.copy_from_slice(&cv[4..20]);
                let age = u32::from_le_bytes([cv[20], cv[21], cv[22], cv[23]]);
                return ModuleIdentity::Pdb { guid, age };
            }
            ModuleIdentity::Unknown
        }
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

    /// Кадров захвата не больше (стеков на цели нет).
    pub const MAX_FRAMES: usize = 0;

    /// Стеков на цели нет: 0 кадров.
    pub fn capture(_skip: u32, _out: &mut [u64]) -> usize {
        0
    }

    /// Стеков на цели нет: 0 кадров.
    pub fn capture_os(_skip: u32, _out: &mut [u64]) -> usize {
        0
    }

    /// Таблиц раскрутки нет.
    #[must_use]
    pub fn function_start(_pc: u64) -> Option<u64> {
        None
    }

    /// Модулей нет.
    #[must_use]
    pub fn module_of(_pc: u64) -> Option<ModuleInfo> {
        None
    }

    /// Уведомлений загрузчика нет.
    pub fn watch_modules() {}

    /// Событие загрузчика (на цели их нет).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct ModuleEvent {
        pub(crate) unloaded: bool,
        pub(crate) base: u64,
        pub(crate) size: u64,
        pub(crate) path: String,
    }

    /// Событий нет: поколение всегда 0.
    pub(crate) fn module_events(from: u64, to: u64) -> Option<Vec<ModuleEvent>> {
        (from >= to).then(Vec::new)
    }

    /// Поколение модулей — всегда 0.
    #[must_use]
    pub fn module_generation() -> u64 {
        0
    }
}

#[cfg(all(windows, any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) use imp::working_set;
pub use imp::{
    MAX_FRAMES, capture, capture_os, function_start, module_generation, module_of, watch_modules,
};
pub(crate) use imp::{ModuleEvent, module_events};
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) use imp::{exception_table, in_image, lookup_function, virtual_unwind};
