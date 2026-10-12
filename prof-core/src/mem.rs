//! Учёт памяти (SPEC §3.4, §5.6, фаза 6): запись выделений и
//! освобождений в поток установленного профайлера — точка подключения
//! обёртки `#[global_allocator]` (крейт `prof-alloc`, в нём весь
//! `unsafe`) и ручного учёта своих аллокаторов и арен ([`Pool`]).
//!
//! # Горячий путь хука аллокатора
//!
//! ```text
//! is_recording()          одна Relaxed-загрузка слова макросов (ENABLED | MEMORY)
//! alloc_hook / free_hook  TLS: вложенный вход, «тихий» участок, внутренний поток
//! sample(size)            семплинг по байтам (выключен — без работы)
//! alloc / free / realloc  4–8 слов в кольцо потока, как запись зоны
//! ```
//!
//! Ни одной аллокации в установившемся режиме: запись — слова в кольцо
//! потока (как у зоны), кодирование в формат — у коллектора. Однократные
//! выделения (кольцо потока при первой записи, таблица блоков) идут мимо
//! учёта: вход в хук ставит флаг потока, вложенные выделения не пишутся —
//! рекурсии нет.
//!
//! # Внутренние блоки: «тихие» участки и потоки
//!
//! Выделения самого профайлера (слив колец, приём истории, транспорт, UI
//! вьюера) не пишутся: иначе коллектор, разбирая события памяти, порождал
//! бы новые — и не засыпал никогда. «Тихие» — участки под гардом
//! [`quiet`], внутренние потоки ([`quiet_thread`], [`spawn_internal`]) и
//! вложенные входы в хук. Их выделения не пишутся, а попадают в множество
//! **внутренних блоков** (таблица без блокировок, общая с таблицей
//! образцов семплинга). **Освобождения пишутся всегда** — на любом потоке
//! и на «тихом» участке (кроме вложенного входа в хук): блок из множества
//! внутренних снимается молча, любой другой — блок программы, его
//! освобождение пишется. Поэтому объект программы, освобождённый потоком
//! профайлера или на «тихом» участке, в истории не остаётся живым, а блок
//! профайлера, освобождённый потоком программы, не даёт «освобождения без
//! выделения». Перевыделение: внутренний блок остаётся внутренним; блок
//! программы, перевыделенный на «тихом» участке, — освобождение старого
//! и новый внутренний блок. Цена для программы — одна проба таблицы
//! (одна строка кэша) на освобождение, пока множество заведено.
//!
//! Признак «внутренний поток» — флаг TLS ([`quiet_thread`]); в пути хука
//! ни имени потока, ни `std::thread::current` (после
//! `rt::thread_cleanup` он паникует, а паника в `GlobalAlloc` —
//! неопределённое поведение). Внутренний поток создают под [`quiet`]
//! ([`spawn_internal`]): служебные блоки `std` на его запуск (замыкание,
//! пакет результата, имя) — внутренние, их освобождение в самом потоке
//! молчит. Буфер имени, который `std` выделяет и освобождает в новом
//! потоке до его первой строки (UTF-16 для `SetThreadDescription`,
//! выравнивание 2), не пишется: первое выделение потока с выравниванием 2
//! — внутреннее.
//!
//! # Перезапуск учёта
//!
//! Пока учёт выключен (запись профайлера, [`set_enabled`], семплинг
//! сменился), хук не работает: живые до паузы выделения могли быть
//! освобождены. При возобновлении коллектор пишет отметку
//! `MemSampleMark` — история считает живые до неё выделения «неизвестной
//! судьбы» (не утечки, не в живой памяти), а таблица блоков начинает
//! новое **поколение** (старшие биты слота): адреса прежнего поколения —
//! устаревшие, не находятся и вытесняются при вставке (освобождения,
//! пропущенные в паузе, не оставляют в ней мусора).
//!
//! # Семплинг по байтам
//!
//! [`set_sample_bytes`]`(n > 0)` — как jemalloc/tcmalloc prof: каждый
//! поток отсчитывает байты до следующего выделения-образца по
//! экспоненциальному распределению со средним `n` (отсчёт засевается при
//! первом выделении потока и после смены шага — первое выделение потока
//! образцом не назначается); образец весит `size / (1 − e^(−size/n))`
//! байт (несмещённая оценка), крупные выделения (≫ `n`) попадают почти
//! всегда с весом ≈ своего размера. Освобождения пишутся только для
//! выделений-образцов: их адреса — в таблице блоков. Образец, которому не
//! нашлось места в таблице, не пишется (счётчик
//! [`MemStats::sample_table_full`]; отсчёт потока не сбрасывается —
//! следующий образец не смещён).

use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use crate::format::Role;
use crate::location::{Location, LocationSlot};
use crate::profiler::{Profiler, installed};
use crate::raw;

use prof_fast::armed::{ENABLED as ARMED_ENABLED, MEMORY, WORD};

// ── Включение ───────────────────────────────────────────────────────────

/// Учёт памяти разрешён (по умолчанию — да; пишет только установленный
/// и включённый профайлер).
static ENABLED: AtomicBool = AtomicBool::new(true);
/// Средний шаг семплинга по байтам (0 — каждое выделение).
static SAMPLE_BYTES: AtomicU64 = AtomicU64::new(0);

/// Пишется ли учёт памяти прямо сейчас: установленный профайлер включён
/// и учёт разрешён ([`set_enabled`]). Одна `Relaxed`-загрузка слова
/// макросов — всё, что стоит хук аллокатора, когда учёт выключен.
#[inline(always)]
#[must_use]
pub fn is_recording() -> bool {
    WORD.load(Ordering::Relaxed) & (ARMED_ENABLED | MEMORY) == ARMED_ENABLED | MEMORY
}

/// Разрешить или запретить учёт памяти (в рантайме, для всех потоков).
/// Возобновление после паузы пишет отметку перезапуска (см. модуль).
pub fn set_enabled(on: bool) {
    let _quiet = quiet();
    ENABLED.store(on, Ordering::SeqCst);
    if let Some(p) = installed() {
        p.mem_state_changed();
    }
}

/// Учёт памяти разрешён ([`set_enabled`]).
#[must_use]
pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Средний шаг семплинга по байтам: 0 — писать каждое выделение, `n` —
/// выделения-образцы в среднем раз на `n` байт с весом (см. модуль).
/// Смена шага — перезапуск учёта (живые до неё выделения — «неизвестной
/// судьбы»).
pub fn set_sample_bytes(bytes: u64) {
    let _quiet = quiet();
    let _ = table();
    SAMPLE_BYTES.store(bytes, Ordering::SeqCst);
    if let Some(p) = installed() {
        p.mem_state_changed();
    }
}

/// Текущий шаг семплинга по байтам (0 — без семплинга).
#[must_use]
pub fn sample_bytes() -> u64 {
    SAMPLE_BYTES.load(Ordering::Relaxed)
}

/// Бит [`MEMORY`] зеркала слова макросов: разрешён ли учёт.
#[inline]
pub(crate) fn mirror_bits() -> u8 {
    if ENABLED.load(Ordering::SeqCst) {
        MEMORY
    } else {
        0
    }
}

// ── Поток ───────────────────────────────────────────────────────────────

/// Состояние потока. Только `Cell` без деструктора: доступно и в
/// деструкторах TLS, и при завершении потока (`try_with` не отказывает).
struct ThreadMem {
    /// Глубина «тихих» участков ([`quiet`]).
    quiet: Cell<u32>,
    /// Поток внутри хука учёта (вложенные выделения — внутренние).
    hook: Cell<bool>,
    /// Внутренний поток профайлера ([`quiet_thread`]).
    internal: Cell<bool>,
    /// Хук уже видел этот поток (буфер имени `std` — см. модуль).
    seen: Cell<bool>,
    /// Поток объявлен внутренним по имени ([`register_internal_thread`]):
    /// привязки кольца не получает никогда.
    by_name: Cell<bool>,
    /// Пул учёта ([`Pool::scope`]); 0 — общий.
    pool: Cell<u32>,
    /// Отсчёт семплинга: байт до образца.
    until_sample: Cell<i64>,
    /// Генератор семплинга (xorshift64*; 0 — не засеян).
    rng: Cell<u64>,
    /// Шаг, под который засеян отсчёт (смена шага — новый отсчёт).
    sample_mean: Cell<u64>,
}

thread_local! {
    static THREAD: ThreadMem = const {
        ThreadMem {
            quiet: Cell::new(0),
            hook: Cell::new(false),
            internal: Cell::new(false),
            seen: Cell::new(false),
            by_name: Cell::new(false),
            pool: Cell::new(0),
            until_sample: Cell::new(0),
            rng: Cell::new(0),
            sample_mean: Cell::new(0),
        }
    };
}

/// Гард «тихого» участка: выделения потока внутри него не пишутся
/// ([`quiet`]).
#[derive(Debug)]
#[must_use = "участок тих, пока жив гард"]
pub struct Quiet {
    _not_send: PhantomData<*const ()>,
}

/// Выделения текущего потока до конца гарда не пишутся — попадают во
/// внутренние блоки (вложенные гарды складываются); освобождения блоков
/// программы пишутся и здесь (см. модуль). Для кода самого профайлера на
/// потоках программы (слив, приём, UI вьюера): его память — не память
/// программы, а запись о ней породила бы новые события.
pub fn quiet() -> Quiet {
    let _ = THREAD.try_with(|t| t.quiet.set(t.quiet.get().saturating_add(1)));
    Quiet {
        _not_send: PhantomData,
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        let _ = THREAD.try_with(|t| t.quiet.set(t.quiet.get().saturating_sub(1)));
    }
}

/// Сделать текущий поток внутренним навсегда (флаг TLS): его выделения
/// — внутренние блоки, освобождения блоков программы пишутся (см.
/// модуль). Звать первой строкой потока профайлера (коллектор, приём
/// истории, транспорт, фоновые расчёты вьюера); `fn()` без аргументов —
/// годится хуком старта рабочих потоков xshm
/// (`xshm::set_thread_start_hook`). Сам поток создавать под [`quiet`]
/// (или [`spawn_internal`]).
pub fn quiet_thread() {
    let _ = THREAD.try_with(|t| t.internal.set(true));
}

/// Создать внутренний поток профайлера: `builder.spawn(f)` под [`quiet`]
/// (служебные блоки `std` на запуск — внутренние), в самом потоке первой
/// строкой — [`quiet_thread`]. Имя потока (`Builder::name`) сохраняется.
///
/// # Errors
///
/// Ошибка `std::thread::Builder::spawn`.
pub fn spawn_internal<F, T>(
    builder: std::thread::Builder,
    f: F,
) -> std::io::Result<std::thread::JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let _quiet = quiet();
    builder.spawn(move || {
        quiet_thread();
        f()
    })
}

/// Имена внутренних потоков, объявленных [`register_internal_thread`].
static EXTRA_INTERNAL: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
/// Список [`EXTRA_INTERNAL`] не пуст (проверка без блокировки).
static HAS_EXTRA: AtomicBool = AtomicBool::new(false);

/// Прежний способ объявить поток внутренним — по имени, до его создания.
/// Предпочтительно [`spawn_internal`] (или [`quiet`] вокруг `spawn` и
/// [`quiet_thread`] первой строкой потока): имя проверяется только при
/// первой записи потока (имя ОС из `SetThreadDescription` в пути хука,
/// имя `std` вне его); с этого момента поток внутренний и, как раньше,
/// без дорожки — даже его освобождения блоков программы не пишутся, так
/// что служебные блоки `std` на его запуск, выделенные потоком программы,
/// в истории остаются живыми. Повтор безвреден.
pub fn register_internal_thread(name: &'static str) {
    let _quiet = quiet();
    let mut list = EXTRA_INTERNAL
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !list.contains(&name) {
        list.push(name);
    }
    HAS_EXTRA.store(true, Ordering::Release);
}

/// Первая запись потока (привязка кольца): не давать привязки потоку,
/// объявленному по имени ([`register_internal_thread`]) — он становится
/// внутренним. Холодный путь; в пути хука имя — только от ОС.
pub(crate) fn refuse_binding() -> bool {
    if THREAD.try_with(|t| t.by_name.get()).unwrap_or(true) {
        return true;
    }
    // Внутренний поток (флаг) привязку получает: он пишет освобождения
    // блоков программы.
    if !HAS_EXTRA.load(Ordering::Acquire) || THREAD.try_with(|t| t.internal.get()).unwrap_or(true) {
        return false;
    }
    let internal = with_thread_name(|name| {
        name.is_some_and(|n| {
            EXTRA_INTERNAL
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&n)
        })
    });
    if internal {
        let _ = THREAD.try_with(|t| {
            t.internal.set(true);
            t.by_name.set(true);
        });
    }
    internal
}

/// Источник имени потока ОС для пути хука ([`set_thread_name_source`]).
static NAME_SOURCE: OnceLock<fn(&mut [u8]) -> usize> = OnceLock::new();

/// Источник имени текущего потока без `std::thread::current` (для пути
/// хука аллокатора): пишет имя UTF-8 в буфер и возвращает длину (0 — нет
/// имени). `prof-alloc` ставит имя ОС (`NtQueryInformationThread`,
/// `ThreadNameInformation`). Один раз на процесс; повтор игнорируется.
pub fn set_thread_name_source(source: fn(&mut [u8]) -> usize) {
    let _ = NAME_SOURCE.set(source);
}

/// Имя текущего потока: в пути хука — только от ОС
/// ([`set_thread_name_source`]; `std::thread::current` там запрещён), вне
/// его — имя `std`.
pub(crate) fn with_thread_name<R>(f: impl FnOnce(Option<&str>) -> R) -> R {
    if in_hook() {
        let mut buf = [0u8; 256];
        let n = NAME_SOURCE.get().map_or(0, |source| source(&mut buf));
        let name = std::str::from_utf8(&buf[..n.min(buf.len())])
            .ok()
            .filter(|s| !s.is_empty());
        return f(name);
    }
    let current = std::thread::current();
    f(current.name())
}

/// Поток внутри хука учёта (или TLS уже недоступен).
#[inline]
pub(crate) fn in_hook() -> bool {
    THREAD.try_with(|t| t.hook.get()).unwrap_or(true)
}

/// Поток сейчас «тихий» ([`quiet`], [`quiet_thread`], внутри хука).
#[must_use]
pub fn is_quiet() -> bool {
    THREAD
        .try_with(|t| t.quiet.get() != 0 || t.hook.get() || t.internal.get())
        .unwrap_or(true)
}

/// Вход в хук учёта для записи выделения (ручной учёт и тесты): `None` —
/// поток «тихий» (вложенный вход, «тихий» участок, внутренний поток).
/// Пока жив [`Entered`], поток внутри хука: выделения самого профайлера
/// (привязка кольца при первой записи потока) не пишутся.
#[inline]
#[must_use]
pub fn enter() -> Option<Entered> {
    THREAD
        .try_with(|t| {
            if t.hook.get() || t.quiet.get() != 0 || t.internal.get() {
                return None;
            }
            t.hook.set(true);
            Some(Entered {
                pool: t.pool.get(),
                _not_send: PhantomData,
            })
        })
        .ok()
        .flatten()
}

/// Хук выделения `ptr` (учёт пишется, блок уже выделен): `Some` —
/// выделение программы, писать ([`Entered::sample`], [`Entered::alloc`]);
/// `None` — внутренний блок (вложенный вход, «тихий» участок или поток,
/// буфер имени `std`), он уже в множестве внутренних.
#[inline]
#[must_use]
pub fn alloc_hook(ptr: usize, align: usize) -> Option<Entered> {
    THREAD
        .try_with(|t| {
            if t.hook.get() {
                // Вложенное: выделение самого профайлера (таблица может
                // заводиться прямо сейчас — без неё).
                internal_insert(TABLE.get(), ptr);
                return None;
            }
            let first = !t.seen.replace(true);
            if t.quiet.get() != 0 || t.internal.get() || (first && align == 2) {
                internal_insert(Some(table()), ptr);
                return None;
            }
            t.hook.set(true);
            Some(Entered {
                pool: t.pool.get(),
                _not_send: PhantomData,
            })
        })
        .ok()
        .flatten()
}

/// Хук освобождения `ptr` (звать **до** возврата блока аллокатору):
/// внутренний блок снимается молча, блок программы — пишется (с
/// семплингом — только образец). `true` — записано.
#[inline]
pub fn free_hook(ptr: usize) -> bool {
    let found = TABLE.get().map_or(Found::None, |t| t.remove(ptr as u64));
    if found == Found::Internal {
        return false;
    }
    let entered = THREAD
        .try_with(|t| {
            t.seen.set(true);
            if t.hook.get() {
                return None;
            }
            t.hook.set(true);
            Some(Entered {
                pool: 0,
                _not_send: PhantomData,
            })
        })
        .ok()
        .flatten();
    let Some(_entered) = entered else {
        return false;
    };
    if found != Found::Sampled && SAMPLE_BYTES.load(Ordering::Relaxed) != 0 {
        return false;
    }
    installed().is_some_and(|p| p.mem_raw_free(0, ptr as u64))
}

/// Хук перевыделения `old` (звать **до** вызова аллокатора): план записи
/// ([`Realloc`]).
pub fn realloc_hook(old: usize) -> Realloc {
    let found = TABLE.get().map_or(Found::None, |t| t.remove(old as u64));
    let plan = THREAD.try_with(|t| {
        t.seen.set(true);
        let nested = t.hook.get();
        if nested || found == Found::Internal {
            // Внутренний блок остаётся внутренним. Блок программы внутри
            // хука профайлер не перевыделяет (записать освобождение там
            // нельзя — рекурсия).
            return Plan::Internal { nested };
        }
        t.hook.set(true);
        let entered = Entered {
            pool: t.pool.get(),
            _not_send: PhantomData,
        };
        let tracked = found == Found::Sampled || SAMPLE_BYTES.load(Ordering::Relaxed) == 0;
        let free_tick = if tracked {
            installed().map_or(0, Profiler::now_ticks)
        } else {
            0
        };
        let start = ReallocStart {
            free_tick,
            old,
            tracked,
        };
        if t.quiet.get() != 0 || t.internal.get() {
            Plan::Quiet { entered, start }
        } else {
            Plan::Record { entered, start }
        }
    });
    Realloc {
        plan: plan.unwrap_or(Plan::Internal { nested: true }),
        old,
        found,
    }
}

/// Решение семплинга для выделения ([`Entered::sample`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Sample {
    /// Не писать (не образец).
    Skip,
    /// Писать с весом = размеру (семплинг выключен).
    Full,
    /// Писать образец с учётным весом, байт (адрес — в таблицу образцов).
    Weighted(u64),
}

impl Sample {
    /// Писать ли выделение.
    #[inline]
    #[must_use]
    pub const fn is_recorded(self) -> bool {
        !matches!(self, Self::Skip)
    }
}

/// Начало перевыделения ([`Entered::realloc_begin`]): тик освобождения
/// прежнего блока (до вызова аллокатора — иначе другой поток мог бы
/// получить этот адрес раньше записанного освобождения) и отслеживался
/// ли он.
#[derive(Copy, Clone, Debug)]
pub struct ReallocStart {
    free_tick: u64,
    old: usize,
    tracked: bool,
}

/// План перевыделения ([`realloc_hook`]).
#[derive(Debug)]
enum Plan {
    /// Внутренний блок (или вложенный вход): новый — внутренний.
    Internal { nested: bool },
    /// Блок программы на «тихом» участке: освобождение старого, новый —
    /// внутренний.
    Quiet {
        entered: Entered,
        start: ReallocStart,
    },
    /// Перевыделение программы.
    Record {
        entered: Entered,
        start: ReallocStart,
    },
}

/// Перевыделение в хуке ([`realloc_hook`]): после вызова аллокатора —
/// [`Realloc::finish`] или [`Realloc::failed`].
#[derive(Debug)]
#[must_use = "перевыделение завершается finish или failed"]
pub struct Realloc {
    plan: Plan,
    old: usize,
    found: Found,
}

impl Realloc {
    /// Поток внутри хука (план пишет): можно настраивать обёртку.
    #[must_use]
    pub const fn is_recorded(&self) -> bool {
        !matches!(self.plan, Plan::Internal { .. })
    }

    /// Решение семплинга для нового размера: не [`Sample::Skip`] только у
    /// перевыделения программы (тогда нужен стек).
    #[must_use]
    pub fn sample(&self, new_size: usize) -> Sample {
        match &self.plan {
            Plan::Record { entered, .. } => entered.sample(new_size),
            _ => Sample::Skip,
        }
    }

    /// Аллокатор вернул null: прежний блок жив — вернуть его учёт.
    pub fn failed(self) {
        let kind = match self.found {
            Found::None => return,
            Found::Internal => true,
            Found::Sampled => false,
        };
        if let Some(t) = TABLE.get() {
            let _ = t.insert(self.old as u64, kind);
        }
    }

    /// Новый блок `new` (`new_size` байт) со стеком `stack` и решением
    /// семплинга `sample` ([`Realloc::sample`]). `true` — что-то записано.
    #[allow(clippy::must_use_candidate)]
    pub fn finish(
        self,
        new: usize,
        new_size: usize,
        align: usize,
        stack: CallstackId,
        sample: Sample,
    ) -> bool {
        match self.plan {
            Plan::Internal { nested } => {
                internal_insert(if nested { TABLE.get() } else { Some(table()) }, new);
                false
            }
            Plan::Quiet { entered, start } => {
                internal_insert(Some(table()), new);
                let written = start.tracked
                    && installed()
                        .is_some_and(|p| p.mem_raw_free_at(0, start.old as u64, start.free_tick));
                drop(entered);
                written
            }
            Plan::Record { entered, start } => {
                entered.realloc_end(start, new, new_size, align, stack, sample)
            }
        }
    }
}

/// Вход в хук учёта ([`enter`], [`alloc_hook`]): поток внутри хука, пока
/// жив.
#[derive(Debug)]
pub struct Entered {
    pool: u32,
    _not_send: PhantomData<*const ()>,
}

impl Drop for Entered {
    #[inline]
    fn drop(&mut self) {
        let _ = THREAD.try_with(|t| t.hook.set(false));
    }
}

impl Entered {
    /// Пул учёта текущего потока ([`Pool::scope`]).
    #[inline]
    #[must_use]
    pub fn pool(&self) -> PoolId {
        PoolId(self.pool)
    }

    /// Семплинг: писать ли выделение `size` байт и с каким весом.
    #[inline]
    #[must_use]
    pub fn sample(&self, size: usize) -> Sample {
        let mean = SAMPLE_BYTES.load(Ordering::Relaxed);
        if mean == 0 {
            return Sample::Full;
        }
        sample_slow(size as u64, mean)
    }

    /// Записать выделение `ptr` (`size` байт, выравнивание `align`) со
    /// стеком `stack` и решением семплинга `sample`. `false` — не записано
    /// (профайлер не пишет, кольцо полно, таблица образцов полна).
    #[allow(clippy::must_use_candidate)]
    pub fn alloc(
        &self,
        ptr: usize,
        size: usize,
        align: usize,
        stack: CallstackId,
        sample: Sample,
    ) -> bool {
        let weight = match sample {
            Sample::Skip => return false,
            Sample::Full => 0,
            Sample::Weighted(w) => {
                if !track(ptr) {
                    return false;
                }
                w
            }
        };
        let written = installed().is_some_and(|p| {
            p.mem_raw_alloc(
                self.pool,
                false,
                ptr as u64,
                size as u64,
                align as u64,
                stack.0,
                weight,
            )
        });
        if !written {
            unrecorded(ptr, weight != 0);
        }
        written
    }

    /// Записать освобождение `ptr` (звать **до** освобождения блока
    /// аллокатором). Внутренний блок снимается молча; при семплинге
    /// пишется только освобождение выделения-образца.
    #[allow(clippy::must_use_candidate)]
    pub fn free(&self, ptr: usize) -> bool {
        let found = TABLE.get().map_or(Found::None, |t| t.remove(ptr as u64));
        match found {
            Found::Internal => return false,
            Found::None if SAMPLE_BYTES.load(Ordering::Relaxed) != 0 => return false,
            _ => {}
        }
        let Some(p) = installed() else { return false };
        p.mem_raw_free(0, ptr as u64)
    }

    /// Начало перевыделения `old` (звать **до** вызова аллокатора): тик
    /// освобождения и снятие прежнего блока с учёта образцов.
    #[must_use]
    pub fn realloc_begin(&self, old: usize) -> ReallocStart {
        let found = TABLE.get().map_or(Found::None, |t| t.remove(old as u64));
        let tracked = found == Found::Sampled || SAMPLE_BYTES.load(Ordering::Relaxed) == 0;
        let free_tick = installed().map_or(0, Profiler::now_ticks);
        ReallocStart {
            free_tick,
            old,
            tracked,
        }
    }

    /// Перевыделение не удалось (аллокатор вернул null): прежний блок
    /// жив — вернуть его в учёт образцов.
    pub fn realloc_failed(&self, start: ReallocStart) {
        if start.tracked && SAMPLE_BYTES.load(Ordering::Relaxed) != 0 {
            let _ = track(start.old);
        }
    }

    /// Конец перевыделения: новый блок `new` (`new_size` байт) со стеком и
    /// решением семплинга для нового размера. Пишет `MemRealloc`, либо
    /// только освобождение прежнего (новый — не образец), либо только
    /// выделение нового (прежний не отслеживался).
    #[allow(clippy::too_many_arguments, clippy::must_use_candidate)]
    pub fn realloc_end(
        &self,
        start: ReallocStart,
        new: usize,
        new_size: usize,
        align: usize,
        stack: CallstackId,
        sample: Sample,
    ) -> bool {
        let weight = match sample {
            Sample::Skip => None,
            Sample::Full => Some(0),
            Sample::Weighted(w) => track(new).then_some(w),
        };
        let Some(p) = installed() else {
            if let Some(w) = weight {
                unrecorded(new, w != 0);
            }
            return false;
        };
        let written = match (start.tracked, weight) {
            (true, Some(weight)) => p.mem_raw_realloc(
                self.pool,
                false,
                start.free_tick,
                start.old as u64,
                new as u64,
                new_size as u64,
                align as u64,
                stack.0,
                weight,
            ),
            (true, None) => p.mem_raw_free_at(0, start.old as u64, start.free_tick),
            (false, Some(weight)) => p.mem_raw_alloc(
                self.pool,
                false,
                new as u64,
                new_size as u64,
                align as u64,
                stack.0,
                weight,
            ),
            (false, None) => false,
        };
        if !written && let Some(w) = weight {
            unrecorded(new, w != 0);
        }
        written
    }
}

/// Выделение программы не записано (кольцо полно, поток без привязки —
/// например, выделение внутри записи самого профайлера): блок —
/// внутренний, его освобождение не пишется (иначе «освобождение без
/// выделения»; потеря выделения уже учтена счётчиком потерь).
fn unrecorded(ptr: usize, sampled: bool) {
    let Some(t) = TABLE.get().or_else(|| Some(table())) else {
        return;
    };
    if sampled {
        let _ = t.remove(ptr as u64);
    }
    internal_insert(Some(t), ptr);
}

// ── Семплинг ────────────────────────────────────────────────────────────

/// Отсчёт семплинга по байтам (состояние потока, см. модуль).
#[derive(Copy, Clone, Debug, Default)]
struct Sampler {
    /// Байт до следующего образца.
    until: i64,
    /// Генератор (0 — не засеян).
    rng: u64,
    /// Шаг, под который засеян отсчёт.
    mean: u64,
}

impl Sampler {
    /// Решение для выделения `size` байт при шаге `mean`. Отсчёт
    /// засевается **до** вычитания (первое выделение потока — не образец
    /// по построению, а с вероятностью `1 − e^(−size/mean)`, как любое).
    fn sample(&mut self, size: u64, mean: u64, seed: impl FnOnce() -> u64) -> Sample {
        if self.rng == 0 {
            self.rng = seed() | 1;
        }
        if self.mean != mean {
            self.mean = mean;
            self.until = exp_interval(&mut self.rng, mean);
        }
        let size_i = i64::try_from(size).unwrap_or(i64::MAX);
        let left = self.until.saturating_sub(size_i);
        if left > 0 {
            self.until = left;
            return Sample::Skip;
        }
        // Отсчёт без памяти: новый интервал с нуля (остаток не переносится).
        self.until = exp_interval(&mut self.rng, mean);
        Sample::Weighted(sample_weight(size, mean))
    }
}

/// Холодная часть [`Entered::sample`]: отсчёт байт потока.
#[cold]
#[inline(never)]
fn sample_slow(size: u64, mean: u64) -> Sample {
    THREAD
        .try_with(|t| {
            let mut s = Sampler {
                until: t.until_sample.get(),
                rng: t.rng.get(),
                mean: t.sample_mean.get(),
            };
            let decision = s.sample(size, mean, seed);
            t.until_sample.set(s.until);
            t.rng.set(s.rng);
            t.sample_mean.set(s.mean);
            decision
        })
        .unwrap_or(Sample::Skip)
}

/// Засев генератора потока (не ноль).
fn seed() -> u64 {
    let z = u64::from(crate::current_thread_id()).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ crate::clock::os_ns();
    mix(z) | 1
}

/// Перемешивание splitmix64.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Интервал до следующего образца: экспоненциальный со средним `mean`.
fn exp_interval(rng: &mut u64, mean: u64) -> i64 {
    // xorshift64*.
    let mut x = *rng;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *rng = x;
    let r = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
    // u ∈ (0, 1].
    let u = ((r >> 11) + 1) as f64 / (1u64 << 53) as f64;
    let v = -(mean as f64) * u.ln();
    // `as` насыщается.
    (v as i64).max(1)
}

/// Несмещённый вес образца размера `size` при среднем шаге `mean`:
/// `size / P(образец)`, `P = 1 − e^(−size/mean)`.
#[must_use]
pub fn sample_weight(size: u64, mean: u64) -> u64 {
    if mean == 0 || size == 0 {
        return size.max(1);
    }
    let x = size as f64 / mean as f64;
    let p = -(-x).exp_m1();
    if p <= 0.0 {
        return mean;
    }
    ((size as f64 / p).round() as u64).max(size)
}

// ── Таблица блоков: внутренние и образцы ───────────────────────────────

/// Корзин таблицы (степень двойки).
const BUCKETS: usize = 1 << 16;
/// Слотов в корзине: 8 × 8 байт — одна строка кэша.
const WAYS: usize = 8;
/// Адрес — младшие 48 бит слота (пользовательские адреса x86-64 и
/// AArch64 Windows < 2^47).
const ADDR_MASK: u64 = (1 << 48) - 1;
/// Бит вида: внутренний блок (иначе — образец семплинга).
const KIND_INTERNAL: u64 = 1 << 48;
/// Поколение — старшие 15 бит слота.
const GEN_SHIFT: u32 = 49;
const GEN_MASK: u64 = (1 << 15) - 1;

/// Найденный в таблице блок.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Found {
    /// Нет (блок программы).
    None,
    /// Внутренний блок профайлера.
    Internal,
    /// Выделение-образец семплинга.
    Sampled,
}

/// Таблица адресов внутренних блоков и выделений-образцов: корзины по 8
/// слотов (строка кэша), без блокировок; слот — `поколение << 49 | вид
/// << 48 | адрес`, 0 — пусто. Устаревшее поколение — пустой слот.
/// 2^16 корзин × 64 байт = 4 МиБ, заводится при первой нужде (первый
/// внутренний блок при включённом учёте, включение семплинга).
struct Table {
    slots: Box<[AtomicU64]>,
    /// Первый слот, выровненный на строку кэша.
    base: usize,
}

static TABLE: OnceLock<Table> = OnceLock::new();
/// Поколение таблицы ([`new_generation`]).
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Таблица (завести при первом вызове). Выделение самой таблицы идёт
/// внутри хука (флаг потока): вложенные хуки её не ждут.
fn table() -> &'static Table {
    if let Some(t) = TABLE.get() {
        return t;
    }
    init_table()
}

#[cold]
#[inline(never)]
fn init_table() -> &'static Table {
    let was = THREAD.try_with(|t| t.hook.replace(true)).unwrap_or(true);
    let t = TABLE.get_or_init(|| {
        // +7 слотов: начало выравнивается на 64 байта.
        let slots: Box<[AtomicU64]> = (0..BUCKETS * WAYS + WAYS - 1)
            .map(|_| AtomicU64::new(0))
            .collect();
        let addr = slots.as_ptr() as usize;
        let base = ((64 - addr % 64) % 64) / 8;
        Table { slots, base }
    });
    let _ = THREAD.try_with(|th| th.hook.set(was));
    t
}

/// Новое поколение таблицы: перезапуск учёта (адреса прежнего поколения
/// — устаревшие, см. модуль).
pub(crate) fn new_generation() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

#[inline]
fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire) & GEN_MASK
}

impl Table {
    #[inline]
    fn bucket(&self, ptr: u64) -> &[AtomicU64] {
        // Младшие биты адреса — выравнивание: перемешать.
        let h = (ptr.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize;
        let at = self.base + (h & (BUCKETS - 1)) * WAYS;
        &self.slots[at..at + WAYS]
    }

    /// Поставить адрес на учёт (`internal` — внутренний блок, иначе
    /// образец). `false` — корзина полна (или адрес вне 48 бит).
    fn insert(&self, ptr: u64, internal: bool) -> bool {
        if ptr == 0 || ptr > ADDR_MASK {
            return false;
        }
        let g = generation();
        let v = (g << GEN_SHIFT) | if internal { KIND_INTERNAL } else { 0 } | ptr;
        self.bucket(ptr).iter().any(|slot| {
            let cur = slot.load(Ordering::Relaxed);
            (cur == 0 || cur >> GEN_SHIFT != g)
                && slot
                    .compare_exchange(cur, v, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
        })
    }

    /// Снять адрес: вид найденного блока текущего поколения (устаревшие
    /// слоты с этим адресом тоже очищаются).
    fn remove(&self, ptr: u64) -> Found {
        let g = generation();
        let mut found = Found::None;
        for slot in self.bucket(ptr) {
            let cur = slot.load(Ordering::Acquire);
            if cur == 0 || cur & ADDR_MASK != ptr {
                continue;
            }
            if slot
                .compare_exchange(cur, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
                && cur >> GEN_SHIFT == g
            {
                found = if cur & KIND_INTERNAL != 0 {
                    Found::Internal
                } else {
                    Found::Sampled
                };
            }
        }
        found
    }
}

/// Внутренний блок — в таблицу (`table` — `None`: таблица заводится,
/// блок — сама таблица или её обвязка).
#[inline]
fn internal_insert(table: Option<&Table>, ptr: usize) {
    if let Some(t) = table
        && !t.insert(ptr as u64, true)
        && ptr != 0
    {
        INTERNAL_FULL.fetch_add(1, Ordering::Relaxed);
    }
}

/// Поставить адрес образца на учёт; `false` — корзина полна (образец не
/// пишется, счётчик).
fn track(ptr: usize) -> bool {
    if ptr == 0 {
        return false;
    }
    if table().insert(ptr as u64, false) {
        true
    } else {
        SAMPLE_TABLE_FULL.fetch_add(1, Ordering::Relaxed);
        false
    }
}

/// Образцов не записано: корзина таблицы была полна.
static SAMPLE_TABLE_FULL: AtomicU64 = AtomicU64::new(0);
/// Внутренних блоков не поставлено на учёт: корзина была полна.
static INTERNAL_FULL: AtomicU64 = AtomicU64::new(0);

/// Счётчики учёта памяти процесса.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MemStats {
    /// Образцов семплинга не записано: корзина таблицы блоков была полна
    /// (оценка занижена на их вес; отсчёт потока не сбрасывается).
    pub sample_table_full: u64,
    /// Внутренних блоков не поставлено на учёт: корзина таблицы была
    /// полна — их освобождение запишется как освобождение неизвестного
    /// адреса.
    pub internal_table_full: u64,
}

/// Счётчики учёта памяти процесса.
#[must_use]
pub fn stats() -> MemStats {
    MemStats {
        sample_table_full: SAMPLE_TABLE_FULL.load(Ordering::Relaxed),
        internal_table_full: INTERNAL_FULL.load(Ordering::Relaxed),
    }
}

// ── Пулы ────────────────────────────────────────────────────────────────

/// Id пула учёта: колсайт с ролью [`Role::Pool`]; [`PoolId::GLOBAL`] —
/// общий пул кучи.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PoolId(pub u32);

impl PoolId {
    /// Общий пул кучи.
    pub const GLOBAL: Self = Self(0);

    /// Сырой id (0 — общий, иначе id колсайта пула).
    #[inline]
    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Именованный пул учёта памяти: выделения кучи на потоке внутри
/// [`Pool::scope`] приписываются пулу (ряд занятой памяти, пик, утечки —
/// по пулам); свой аллокатор или арену учитывают вручную
/// ([`Pool::record_alloc`] и соседи) — у такого пула своё адресное
/// пространство (адреса блоков арены могут совпадать с блоком кучи под
/// ней).
///
/// Обычно — через `pool!`:
///
/// ```
/// let textures = prof_core::pool!("textures");
/// let _in_pool = textures.scope(); // выделения кучи потока — в пул
/// let data = vec![0u8; 1024];
/// # drop(data);
/// ```
#[derive(Debug)]
pub struct Pool {
    slot: LocationSlot,
    name: &'static str,
    file: &'static str,
    line: u32,
}

impl Pool {
    /// Пул с именем и местом определения (для `static`).
    #[must_use]
    pub const fn new(name: &'static str, file: &'static str, line: u32) -> Self {
        Self {
            slot: LocationSlot::new(),
            name,
            file,
            line,
        }
    }

    /// Имя.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Id пула (колсайт с ролью [`Role::Pool`], интернируется при первом
    /// обращении).
    pub fn id(&self) -> PoolId {
        let id = self.slot.get_or_intern(|| {
            let _quiet = quiet();
            Location::new(self.name, self.file, self.line, "").with_role(Role::Pool)
        });
        PoolId(id.raw())
    }

    /// Выделения кучи текущего потока до конца гарда приписываются пулу
    /// (вложенные — внутреннему). Освобождение приписывается пулу
    /// выделения, где бы оно ни случилось.
    pub fn scope(&self) -> PoolScope {
        let id = self.id().0;
        let prev = THREAD.try_with(|t| t.pool.replace(id)).unwrap_or_default();
        PoolScope {
            prev,
            _not_send: PhantomData,
        }
    }

    /// Ручной учёт: блок `ptr` (`size` байт) выделен своим аллокатором
    /// пула. Без `#[global_allocator]`. `false` — не записано (учёт
    /// выключен, поток «тихий», кольцо полно).
    pub fn record_alloc(&self, ptr: usize, size: usize) -> bool {
        self.record_alloc_with(ptr, size, 1, CallstackId::NONE)
    }

    /// [`Pool::record_alloc`] с выравниванием и стеком (например,
    /// `prof_alloc::callstack`).
    pub fn record_alloc_with(
        &self,
        ptr: usize,
        size: usize,
        align: usize,
        stack: CallstackId,
    ) -> bool {
        let pool = self.id().0;
        let (Some(_e), Some(p)) = (Self::entry(), installed()) else {
            return false;
        };
        p.mem_raw_alloc(
            pool,
            true,
            ptr as u64,
            size as u64,
            align as u64,
            stack.0,
            0,
        )
    }

    /// Ручной учёт: блок `ptr` пула освобождён.
    pub fn record_free(&self, ptr: usize) -> bool {
        let pool = self.id().0;
        let (Some(_e), Some(p)) = (Self::entry(), installed()) else {
            return false;
        };
        p.mem_raw_free(pool, ptr as u64)
    }

    /// Ручной учёт: блок `old` пула перевыделен в `new` (`new_size` байт).
    pub fn record_realloc(&self, old: usize, new: usize, new_size: usize) -> bool {
        let pool = self.id().0;
        let (Some(_e), Some(p)) = (Self::entry(), installed()) else {
            return false;
        };
        let now = p.now_ticks();
        p.mem_raw_realloc(
            pool,
            true,
            now,
            old as u64,
            new as u64,
            new_size as u64,
            1,
            0,
            0,
        )
    }

    fn entry() -> Option<Entered> {
        if is_recording() { enter() } else { None }
    }
}

/// Гард [`Pool::scope`]: восстанавливает прежний пул потока.
#[derive(Debug)]
#[must_use = "пул действует, пока жив гард"]
pub struct PoolScope {
    prev: u32,
    _not_send: PhantomData<*const ()>,
}

impl Drop for PoolScope {
    fn drop(&mut self) {
        let prev = self.prev;
        let _ = THREAD.try_with(|t| t.pool.set(prev));
    }
}

/// Пул учёта памяти в `static` по месту вызова: `pool!("textures")` —
/// `&'static` [`mem::Pool`](crate::mem::Pool).
#[macro_export]
macro_rules! pool {
    ($name:literal) => {{
        static POOL: $crate::mem::Pool = $crate::mem::Pool::new($name, file!(), line!());
        &POOL
    }};
}

// ── Стеки и определения расширений ─────────────────────────────────────

/// Id стека вызовов (`DefCallstack`); [`CallstackId::NONE`] — стека нет.
/// Стеки захватывает и нумерует расширение (`prof-alloc`), определения
/// отдаёт через [`DefSource`].
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CallstackId(pub u32);

impl CallstackId {
    /// Стека нет.
    pub const NONE: Self = Self(0);

    /// Сырой id.
    #[inline]
    #[must_use]
    pub const fn raw(self) -> u32 {
        self.0
    }
}

/// Наибольшее число кадров в `DefCallstack` на проводе (PROTOCOL §3.5):
/// длиннее источник не отдаёт, коллектор и транспорт обрезают (ближние к
/// событию кадры остаются). Источник стеков — таблица процесса
/// `prof-stack` (стек ≤ 255 кадров); захват у всех (`prof-alloc`, зоны,
/// сообщения, ожидания) — не больше 62.
pub const MAX_CALLSTACK_FRAMES: usize = 255;

/// Наибольший id стека (`DefCallstack`) на проводе (PROTOCOL §3.5):
/// читатель отвергает больше. Таблица стеков процесса `prof-stack` (одна
/// у выделений, зон, сообщений и ожиданий) заводит не больше 2^20 (предел
/// настраивается: `prof_stack::configure`).
pub const MAX_CALLSTACK_ID: u32 = 1 << 20;

/// Определение расширения для системного потока.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Definition<'a> {
    /// Модуль образа процесса (`DefModule`).
    Module {
        /// Id модуля.
        id: u32,
        /// Адрес загрузки.
        base: u64,
        /// Размер образа, байт.
        size: u64,
        /// Путь к файлу.
        path: &'a str,
        /// Идентичность сборки (PDB, build-id; `Unknown` — не известна).
        identity: &'a crate::format::ModuleIdentity,
    },
    /// Стек вызовов (`DefCallstack`): адреса от места события наружу.
    Callstack {
        /// Id стека.
        id: u32,
        /// Адреса.
        frames: &'a [u64],
    },
}

/// Источник определений расширения (стеки, модули): коллектор
/// профайлера забирает новые при каждом сливе (системный блок) и все —
/// для преамбулы позднего синка. Определения не теряются: источник
/// хранит их сам (append-only журнал), у каждого потребителя — своя
/// позиция.
pub trait DefSource: Send + Sync + 'static {
    /// Отдать `emit` определения с позиции `from` (0 — с начала) и
    /// вернуть новую позицию. Зовётся из потока коллектора («тихого»),
    /// может выделять память и звать ОС.
    fn definitions(&self, from: u64, emit: &mut dyn FnMut(Definition<'_>)) -> u64;
}

static SOURCES: Mutex<Vec<&'static dyn DefSource>> = Mutex::new(Vec::new());

/// Зарегистрировать источник определений (один раз на источник, на
/// процесс; повторная регистрация того же объекта игнорируется).
///
/// «Тот же» — тот же адрес **и** тот же тип (указатель с таблицей
/// методов): источники — обычно статики типов без полей, а статики
/// нулевого размера разных типов могут лежать по одному адресу —
/// сравнение только адресов молча теряло второй источник (аудит 5b).
pub fn register_definitions(source: &'static dyn DefSource) {
    let _quiet = quiet();
    let mut list = SOURCES.lock().unwrap_or_else(PoisonError::into_inner);
    if !list
        .iter()
        .any(|s| std::ptr::eq(*s as *const dyn DefSource, source as *const dyn DefSource))
    {
        list.push(source);
    }
}

/// Зарегистрированные источники определений расширений (снимок списка) —
/// для транспорта, который пересылает определения вне сливов (`prof-shm`,
/// сообщение `DEFS`).
#[must_use]
pub fn def_sources() -> Vec<&'static dyn DefSource> {
    SOURCES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// ── Слова сырых записей ────────────────────────────────────────────────

/// Слова выделения: заголовок, тик (заполняет писатель), адрес, размер,
/// `align | стек << 32`, `[вес]`. Возвращает число слов.
#[allow(clippy::too_many_arguments)]
pub(crate) fn alloc_words(
    out: &mut [u64; 8],
    pool: u32,
    own_space: bool,
    ptr: u64,
    size: u64,
    align: u64,
    stack: u32,
    weight: u64,
) -> usize {
    let weighted = weight != 0 && weight != size;
    let n = 5 + usize::from(weighted);
    let aux = raw::MEM_ALLOC
        | if weighted { raw::MEM_WEIGHTED } else { 0 }
        | if own_space { raw::MEM_OWN_SPACE } else { 0 };
    out[0] = raw::header(raw::MEM, (n - 1) as u8, aux, pool);
    out[2] = ptr;
    out[3] = size;
    out[4] = align.min(u64::from(u32::MAX)) | (u64::from(stack) << 32);
    out[5] = weight;
    n
}

/// Слова перевыделения (см. [`raw::MEM`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn realloc_words(
    out: &mut [u64; 8],
    pool: u32,
    own_space: bool,
    free_tick: u64,
    old: u64,
    new: u64,
    size: u64,
    align: u64,
    stack: u32,
    weight: u64,
) -> usize {
    let weighted = weight != 0 && weight != size;
    let n = 7 + usize::from(weighted);
    let aux = raw::MEM_REALLOC
        | if weighted { raw::MEM_WEIGHTED } else { 0 }
        | if own_space { raw::MEM_OWN_SPACE } else { 0 };
    out[0] = raw::header(raw::MEM, (n - 1) as u8, aux, pool);
    out[2] = old;
    out[3] = new;
    out[4] = size;
    out[5] = align.min(u64::from(u32::MAX)) | (u64::from(stack) << 32);
    out[6] = free_tick;
    out[7] = weight;
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Источники-статики нулевого размера разных типов могут лежать по
    /// одному адресу — регистрируются оба; повтор того же — нет.
    #[test]
    fn zero_sized_sources_of_different_types_are_both_registered() {
        struct A;
        struct B;
        impl DefSource for A {
            fn definitions(&self, from: u64, _: &mut dyn FnMut(Definition<'_>)) -> u64 {
                from
            }
        }
        impl DefSource for B {
            fn definitions(&self, from: u64, _: &mut dyn FnMut(Definition<'_>)) -> u64 {
                from
            }
        }
        static SA: A = A;
        static SB: B = B;
        register_definitions(&SA);
        register_definitions(&SB);
        register_definitions(&SA);
        let count = |x: &'static dyn DefSource| {
            def_sources()
                .iter()
                .filter(|s| std::ptr::eq(**s as *const dyn DefSource, x as *const dyn DefSource))
                .count()
        };
        assert_eq!((count(&SA), count(&SB)), (1, 1));
    }

    #[test]
    fn weights_are_unbiased_bounds() {
        // Мелкое выделение весит ≈ шаг, крупное — ≈ себя.
        let mean = 512 * 1024;
        let small = sample_weight(16, mean);
        assert!((small as f64 - mean as f64).abs() / (mean as f64) < 0.001);
        let big = sample_weight(64 << 20, mean);
        assert_eq!(big, 64 << 20);
        assert_eq!(sample_weight(100, 0), 100);
    }

    #[test]
    fn quiet_nests_and_enter_is_not_reentrant() {
        assert!(!is_quiet());
        {
            let e = enter().expect("вход");
            assert!(is_quiet());
            assert!(enter().is_none(), "рекурсия");
            drop(e);
        }
        assert!(!is_quiet());
        let a = quiet();
        let b = quiet();
        assert!(enter().is_none());
        drop(b);
        assert!(is_quiet());
        drop(a);
        assert!(enter().is_some());
    }

    /// Прогон `body`, за время которого поколение таблицы блоков не
    /// менялось: таблица и поколение — общие на процесс, а другие тесты
    /// того же бинаря перезапускают учёт (профайлеры включают запись,
    /// `new_generation`) — адреса, поставленные до смены поколения,
    /// законно «не находятся». Проверки — по результату прогона.
    fn stable_generation<R>(mut body: impl FnMut() -> R) -> R {
        loop {
            let g = GENERATION.load(Ordering::Acquire);
            let r = body();
            if GENERATION.load(Ordering::Acquire) == g {
                return r;
            }
        }
    }

    #[test]
    fn nested_and_quiet_allocations_become_internal_blocks() {
        // Поток теста уже «видел» хук (буфер имени std — не про него).
        THREAD.with(|t| t.seen.set(true));
        let t = table();
        let got = stable_generation(|| {
            let nested = {
                let _e = enter().expect("вход");
                alloc_hook(0x7000_0010, 8).is_none()
            };
            let quiet_ = {
                let _q = quiet();
                alloc_hook(0x7000_0020, 8).is_none()
            };
            let removed = [
                t.remove(0x7000_0010),
                t.remove(0x7000_0020),
                t.remove(0x7000_0020),
            ];
            let program = alloc_hook(0x7000_0030, 8).is_some();
            (nested, quiet_, removed, program, t.remove(0x7000_0030))
        });
        let (nested, quiet_, removed, program, program_removed) = got;
        assert!(nested, "вложенное");
        assert!(quiet_, "тихий участок");
        assert_eq!(
            removed,
            [Found::Internal, Found::Internal, Found::None],
            "снят"
        );
        assert!(program, "поток программы");
        assert_eq!(program_removed, Found::None, "блок программы");
    }

    #[test]
    fn first_align_two_allocation_of_a_thread_is_std_name_buffer() {
        let (first, removed, second) = stable_generation(|| {
            std::thread::spawn(|| {
                // Первое выделение потока с выравниванием 2 — внутреннее
                // (буфер имени `std`), дальше — как у всех.
                let first = alloc_hook(0x7100_0002, 2).is_none();
                let removed = table().remove(0x7100_0002);
                (first, removed, alloc_hook(0x7100_0004, 2).is_some())
            })
            .join()
            .unwrap()
        });
        assert!(first);
        assert_eq!(removed, Found::Internal);
        assert!(second);
    }

    #[test]
    fn table_keeps_kinds_and_forgets_old_generations() {
        let t = table();
        let got = stable_generation(|| {
            (
                t.insert(0x5000, true),
                t.insert(0x5040, false),
                t.remove(0x5040),
                t.remove(0x5000),
                t.remove(0x5000),
                t.insert(1 << 50, true),
            )
        });
        assert_eq!(
            got,
            (
                true,
                true,
                Found::Sampled,
                Found::Internal,
                Found::None,
                false
            ),
            "виды; уже снят; адрес вне 48 бит"
        );
        // Устаревшее поколение: не находится, место занимает новый.
        assert!(t.insert(0x6000, true));
        new_generation();
        assert_eq!(t.remove(0x6000), Found::None);
        let again = stable_generation(|| (t.insert(0x6000, true), t.remove(0x6000)));
        assert_eq!(again, (true, Found::Internal));
    }

    #[test]
    fn full_bucket_is_reported_not_overwritten() {
        let t = table();
        let bucket =
            |p: u64| (p.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & (BUCKETS - 1);
        let base = 0x20_0000u64;
        let same: Vec<u64> = (1..)
            .map(|k| base + k * 16)
            .filter(|&p| bucket(p) == bucket(base))
            .take(WAYS + 1)
            .collect();
        let (inserted, overflow, removed) = stable_generation(|| {
            let inserted: Vec<bool> = same[..WAYS].iter().map(|&p| t.insert(p, true)).collect();
            let overflow = t.insert(same[WAYS], true);
            let removed: Vec<Found> = same[..WAYS].iter().map(|&p| t.remove(p)).collect();
            // Смена поколения посреди прогона — корзину очистить от
            // устаревших слотов для повтора.
            let _ = t.remove(same[WAYS]);
            (inserted, overflow, removed)
        });
        assert!(inserted.iter().all(|&b| b));
        assert!(!overflow, "корзина полна");
        assert!(removed.iter().all(|&f| f == Found::Internal));
    }

    /// Дефект аудита фазы 6 (п. 1): отсчёт не засевался до первого
    /// выделения — первое выделение каждого потока всегда было образцом
    /// (200 потоков × 16 Б давали оценку 13 МБ вместо 3,2 КБ). Здесь —
    /// много «потоков» (свежих отсчётов) по одному выделению: оценка
    /// несмещённа (в пределах статистического допуска).
    #[test]
    fn first_allocation_of_each_thread_is_not_biased() {
        let (mean, size, threads) = (64 * 1024u64, 4096u64, 200_000u64);
        let mut state = 0x1234_5678_9ABC_DEF1u64;
        let mut estimate = 0u64;
        let mut samples = 0u64;
        for _ in 0..threads {
            state = mix(state.wrapping_add(0x9E37_79B9_7F4A_7C15));
            let mut s = Sampler::default();
            if let Sample::Weighted(w) = s.sample(size, mean, || state) {
                estimate += w;
                samples += 1;
            }
        }
        let actual = (threads * size) as f64;
        let rel = (estimate as f64 - actual) / actual;
        // p = 1 − e^(−1/16) ≈ 0,0606: ≈ 12 100 образцов, σ ≈ 0,9 %.
        assert!(rel.abs() < 0.05, "смещение {rel:.4}, образцов {samples}");
        // И мелкие выделения: 200 потоков × 16 Б — почти никогда не образец.
        let mut hits = 0;
        for k in 0..200u64 {
            let mut s = Sampler::default();
            if s.sample(16, 512 * 1024, || mix(k + 1)).is_recorded() {
                hits += 1;
            }
        }
        assert!(hits <= 2, "первое выделение потока — не образец: {hits}");
    }

    #[test]
    fn sampler_restarts_on_mean_change_and_is_memoryless() {
        let mut s = Sampler::default();
        let _ = s.sample(1, 1000, || 7);
        let until = s.until;
        let _ = s.sample(1, 2000, || 7);
        assert_eq!(s.mean, 2000);
        assert_ne!(s.until, until - 1, "новый отсчёт под новый шаг");
        // Крупное выделение — почти всегда образец с весом ≈ размеру.
        let mut hits = 0;
        for k in 0..100u64 {
            let mut s = Sampler::default();
            if let Sample::Weighted(w) = s.sample(64 << 20, 4096, || mix(k + 1)) {
                assert_eq!(w, 64 << 20);
                hits += 1;
            }
        }
        assert_eq!(hits, 100);
    }
}
