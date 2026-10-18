//! Стеки вызовов зон, сообщений и ожиданий блокировок (SPEC §3.4, §4.1,
//! фаза 5b; фича `callstack`).
//!
//! # Что пишется со стеком
//!
//! Стеки — только по запросу, гранулярно:
//!
//! * **зоны** — колсайты со стеком: `profile_scope!("имя", callstack)` /
//!   `profile_scope!("имя", callstack = 16)`, атрибут
//!   `#[profile(callstack)]` / `#[profile(callstack = 16)]` или настройка
//!   во время работы: [`crate::set_callsite_stack`],
//!   [`crate::set_callsite_stack_by_name`] в процессе, из внешнего вьюера
//!   — команда `prof-shm` `CONTROL` kind 4 (`Control::CallsiteStack`: id
//!   колсайта и глубина, PROTOCOL §3.4);
//! * **сообщения** уровня не ниже [`CallstackConfig::messages`];
//! * **ожидания блокировок** `prof_core::sync` (стек места ожидания) —
//!   [`CallstackConfig::lock_waits`].
//!
//! Общий выключатель и глубина по умолчанию — [`CallstackConfig`]
//! (`ProfilerConfig::callstacks`, [`crate::Profiler::set_callstacks`]).
//! Без фичи `callstack` (по умолчанию выключена) и на целях без захвата
//! стеков ([`supported`]) стеки не пишутся нигде, а запрос стека колсайта
//! не запоминается — колсайт стоит как обычный.
//!
//! # Горячий путь
//!
//! Колсайт без стека не платит ничего: запрос стека живёт в том же слове
//! таблицы колсайтов, что и его состояние (вкл / выкл / выборка, §4.6), —
//! горячий путь по-прежнему делает одну загрузку и сравнение с нулём.
//! Ненулевое слово уводит зону в холодную ветку: там стек захватывается
//! (`prof-stack`: своя раскрутка x86-64 с кэшем рецептов на поток, ≈ 6 нс
//! на кадр) и дедуплицируется в таблице стеков процесса — общей с
//! учётом памяти (`prof-alloc`): один стек — один id. Зона пишется сырой
//! записью `BEGIN_STACK` (id стека — одно слово), коллектор перекодирует
//! её в `ZoneBeginEx` с флагом `callstack` (§3.4); определения
//! `DefCallstack` / `DefModule` — в системном блоке слива, как у памяти.
//!
//! # Первый кадр
//!
//! Первый адрес стека — адрес возврата **в функцию, где стоит макрос**
//! (атрибут, вызов [`capture`], `Mutex::lock`, `profile_message!`),
//! дальше — наружу. Кадры самого профайлера отрезаются: путь от места
//! вызова до захвата устроен из встраиваемых всегда обёрток и одной
//! холодной функции (у зон безопасного пути — двух: невстраиваемого
//! начала зоны, как до фазы 5b, и холодной ветки). Если место вызова само встроено в свою вызывающую
//! функцию, первый кадр — в неё (так же, как у любого профайлера).
//! Выборка (`CallsiteState::Sampled`) решает до захвата: у колсайта со
//! стеком и выборкой стек захватывается только у попавших в выборку зон
//! ([`StackStats::captures`]).

use crate::format::Level;
pub use crate::mem::CallstackId;

/// Крейт собран с фичей `callstack`.
pub const FEATURE: bool = cfg!(feature = "callstack");

/// Наибольшая глубина стека, кадров (предел захвата ОС на старых системах
/// — `RtlCaptureStackBackTrace`: пропуск + захват < 63).
pub const MAX_DEPTH: u8 = 62;

/// Глубина стека по умолчанию ([`CallstackConfig::depth`]).
pub const DEFAULT_DEPTH: u8 = 12;

/// Настройки стеков профайлера (`ProfilerConfig::callstacks`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct CallstackConfig {
    /// Общий выключатель: `false` — стеки не захватываются нигде (колсайты
    /// со стеком пишутся обычными зонами). По умолчанию `true` — пишутся
    /// только запрошенные стеки (см. модуль).
    pub enabled: bool,
    /// Глубина по умолчанию, кадров (1..=[`MAX_DEPTH`]): колсайты со
    /// стеком без явной глубины, сообщения, ожидания блокировок.
    pub depth: u8,
    /// Сообщения этого уровня и выше пишутся со стеком (`None` — без
    /// стеков, по умолчанию).
    pub messages: Option<Level>,
    /// Ожидания блокировок `prof_core::sync` пишутся со стеком места
    /// ожидания (по умолчанию нет).
    pub lock_waits: bool,
}

impl CallstackConfig {
    /// Колсайты со стеком — да (глубина 12), сообщения и ожидания — нет.
    pub const DEFAULT: Self = Self {
        enabled: true,
        depth: DEFAULT_DEPTH,
        messages: None,
        lock_waits: false,
    };

    /// Глубина в пределах `1..=MAX_DEPTH`.
    #[must_use]
    pub const fn clamped_depth(&self) -> u8 {
        if self.depth == 0 {
            1
        } else if self.depth > MAX_DEPTH {
            MAX_DEPTH
        } else {
            self.depth
        }
    }
}

impl Default for CallstackConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Стеки захватываются на этой сборке и цели: фича `callstack` и Windows
/// x86-64 / AArch64 (`prof-stack`).
#[inline]
#[must_use]
pub const fn supported() -> bool {
    #[cfg(feature = "callstack")]
    {
        prof_stack::SUPPORTED
    }
    #[cfg(not(feature = "callstack"))]
    {
        false
    }
}

/// Завести таблицу стеков процесса и зарегистрировать её журнал
/// (`DefCallstack` / `DefModule`) у коллектора — идемпотентно, первый
/// вызов выделяет память на «тихом» участке учёта памяти. Захват стека
/// ([`capture`], колсайты со стеком) делает это сам; `prof-alloc` зовёт
/// при включении стеков выделений. `false` — стеков нет
/// ([`supported`]).
#[allow(clippy::must_use_candidate)]
pub fn register_definitions() -> bool {
    #[cfg(feature = "callstack")]
    {
        imp::ensure().is_some()
    }
    #[cfg(not(feature = "callstack"))]
    {
        false
    }
}

/// Стек вызывающего: до `depth` кадров (не больше [`MAX_DEPTH`]), первый
/// — адрес возврата в функцию, позвавшую `capture`; дедупликация в
/// таблице стеков процесса. Без выделений и блокировок в установившемся
/// режиме (годится для ручного учёта пулов и своих записей).
/// [`CallstackId::NONE`] — стеков нет ([`supported`]), `depth == 0` или
/// таблица полна.
#[inline(never)]
#[must_use]
pub fn capture(depth: usize) -> CallstackId {
    // Кадр 0 захвата — возврат в эту функцию, кадр 1 — в вызывающую.
    capture_skip(1, depth)
}

/// Стек места вызова профайлера: для функций профайлера, до которых от
/// места вызова `HOPS` кадров — 1, если место вызова зовёт функцию,
/// откуда вызвана эта, напрямую (весь путь до неё — встраиваемые всегда
/// обёртки); 2 — если между ними ещё одна невстраиваемая функция
/// ([`crate::Profiler::begin`]), зовущая её не хвостовым вызовом. Звать
/// прямо из такой функции.
///
/// Пропуск — константа: с пропуском в аргументе цикл раскрутки терял
/// ≈ 1 нс на кадр (этап D).
#[inline(never)]
pub(crate) fn capture_caller<const HOPS: u32>(depth: usize) -> CallstackId {
    // Кадр 0 — возврат в эту функцию, 1..=HOPS — в функции профайлера,
    // HOPS + 1 — в место вызова.
    capture_skip(1 + HOPS, depth)
}

/// Захват с пропуском `skip` кадров над функцией, куда встроена эта.
#[inline(always)]
fn capture_skip(skip: u32, depth: usize) -> CallstackId {
    #[cfg(feature = "callstack")]
    {
        if depth == 0 {
            return CallstackId::NONE;
        }
        let Some(table) = imp::ensure() else {
            return CallstackId::NONE;
        };
        count_capture();
        let mut buf = [0u64; 64];
        // prof_stack::capture сам ограничивает платформенный MAX_FRAMES.
        let n = depth.min(buf.len());
        let got = prof_stack::capture(skip, &mut buf[..n]);
        CallstackId(table.intern(&buf[..got]))
    }
    #[cfg(not(feature = "callstack"))]
    {
        let _ = (skip, depth);
        CallstackId::NONE
    }
}

/// Начало функции, содержащей адрес кода `addr` (по таблицам раскрутки
/// образа): для проверки стеков и символизации «функция + смещение».
/// `None` — адрес вне образа с таблицами или стеков нет.
#[must_use]
pub fn function_start(addr: u64) -> Option<u64> {
    #[cfg(feature = "callstack")]
    {
        prof_stack::function_start(addr)
    }
    #[cfg(not(feature = "callstack"))]
    {
        let _ = addr;
        None
    }
}

/// Счётчики таблицы стеков процесса.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct StackStats {
    /// Стеков заведено (у зон, сообщений, ожиданий и выделений — общие).
    pub stacks: u32,
    /// Адресов в арене стеков.
    pub frames: u64,
    /// Стеков не записано (таблица или арена полна): событие — без стека.
    pub dropped: u64,
    /// Записей журнала пропущено (поток убит посреди публикации стека).
    pub abandoned: u64,
    /// Захватов стека этим крейтом (зоны, сообщения, ожидания,
    /// [`capture`]) — с повторами, в отличие от [`StackStats::stacks`];
    /// стеки выделений `prof-alloc` не считаются. Точен до 64 потоков,
    /// захватывавших стеки, дальше — нижняя оценка.
    pub captures: u64,
}

/// Счётчики таблицы стеков (нули — стеков не было).
#[must_use]
pub fn stats() -> StackStats {
    #[cfg(feature = "callstack")]
    {
        let s = prof_stack::stats();
        StackStats {
            stacks: s.stacks,
            frames: s.frames,
            dropped: s.dropped,
            abandoned: s.abandoned,
            captures: captures(),
        }
    }
    #[cfg(not(feature = "callstack"))]
    {
        StackStats::default()
    }
}

/// Счётчик захватов ([`StackStats::captures`]): полосы по потокам, каждая
/// в своей строке кэша — потоки, захватывающие стеки одновременно, не
/// делят строку. Полосу пишет только её поток — загрузка и запись без
/// `lock` (атомарное сложение стоило захвату несколько нс); потоки сверх
/// [`STRIPES`] делят полосы, и счёт может недосчитать.
#[cfg(feature = "callstack")]
mod counter {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    pub(super) const STRIPES: usize = 64;

    #[repr(align(64))]
    struct Stripe(AtomicU64);

    static STRIPES_OF: [Stripe; STRIPES] = [const { Stripe(AtomicU64::new(0)) }; STRIPES];
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        /// Полоса потока (`usize::MAX` — ещё не выбрана).
        static MINE: Cell<usize> = const { Cell::new(usize::MAX) };
    }

    #[inline]
    pub(super) fn count() {
        let i = MINE
            .try_with(|m| {
                let mut i = m.get();
                if i == usize::MAX {
                    i = NEXT.fetch_add(1, Ordering::Relaxed) % STRIPES;
                    m.set(i);
                }
                i
            })
            .unwrap_or(0);
        let c = &STRIPES_OF[i].0;
        c.store(c.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    pub(super) fn total() -> u64 {
        STRIPES_OF.iter().map(|s| s.0.load(Ordering::Relaxed)).sum()
    }
}

#[cfg(feature = "callstack")]
use counter::{count as count_capture, total as captures};

#[cfg(feature = "callstack")]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::format::ModuleIdentity;
    use crate::mem::{self, DefSource, Definition};

    // Id и длины стеков таблицы помещаются в пределы провода (PROTOCOL
    // §3.5): читатель не отвергнет ни один стек.
    const _: () = {
        assert!(prof_stack::MAX_STACKS <= mem::MAX_CALLSTACK_ID);
        assert!(prof_stack::MAX_STACK_FRAMES <= mem::MAX_CALLSTACK_FRAMES);
        assert!(prof_stack::MAX_FRAMES <= super::MAX_DEPTH as usize);
    };

    /// Журнал таблицы стеков процесса — источник определений коллектора.
    struct Journal;

    static JOURNAL: Journal = Journal;

    impl DefSource for Journal {
        fn definitions(&self, from: u64, emit: &mut dyn FnMut(Definition<'_>)) -> u64 {
            prof_stack::definitions(from, &mut |d| match d {
                prof_stack::Definition::Module {
                    id,
                    base,
                    size,
                    path,
                    identity,
                } => emit(Definition::Module {
                    id,
                    base,
                    size,
                    path,
                    identity: &identity_of(identity),
                }),
                prof_stack::Definition::Callstack { id, frames } => {
                    emit(Definition::Callstack { id, frames });
                }
            })
        }
    }

    /// Идентичность сборки `prof-stack` → `prof_core` (одна и та же
    /// раскладка; крейт-лист от prof-core не зависит).
    fn identity_of(i: &prof_stack::ModuleIdentity) -> ModuleIdentity {
        match i {
            prof_stack::ModuleIdentity::Unknown => ModuleIdentity::Unknown,
            prof_stack::ModuleIdentity::Pdb { guid, age } => ModuleIdentity::Pdb {
                guid: *guid,
                age: *age,
            },
            prof_stack::ModuleIdentity::BuildId(id) => ModuleIdentity::BuildId(id.clone()),
        }
    }

    /// Таблица заведена и журнал зарегистрирован.
    static READY: AtomicBool = AtomicBool::new(false);

    /// Таблица стеков процесса с зарегистрированным журналом.
    #[inline]
    pub(super) fn ensure() -> Option<&'static prof_stack::StackTable> {
        if !prof_stack::SUPPORTED {
            return None;
        }
        if READY.load(Ordering::Acquire)
            && let Some(t) = prof_stack::table_if_ready()
        {
            return Some(t);
        }
        init()
    }

    /// Первый захват: таблица (≈ 10 МиБ виртуальной памяти; арена растёт кусками), журнал у
    /// коллектора, уведомления загрузчика — на «тихом» участке: блок
    /// таблицы не попадает в учёт памяти программы.
    #[cold]
    #[inline(never)]
    fn init() -> Option<&'static prof_stack::StackTable> {
        let _quiet = mem::quiet();
        let table = prof_stack::table();
        mem::register_definitions(&JOURNAL);
        prof_stack::watch_modules();
        READY.store(true, Ordering::Release);
        Some(table)
    }
}
