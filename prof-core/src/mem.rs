//! Учёт памяти (SPEC §3.4, §5.6, фаза 6): запись выделений и
//! освобождений в поток установленного профайлера — точка подключения
//! обёртки `#[global_allocator]` (крейт `prof-alloc`, в нём весь
//! `unsafe`) и ручного учёта своих аллокаторов и арен ([`Pool`]).
//!
//! # Горячий путь хука аллокатора
//!
//! ```text
//! is_recording()          одна Relaxed-загрузка слова макросов (ENABLED | MEMORY)
//! enter()                 TLS: поток не «тихий» (рекурсия, внутренние потоки)
//! sample(size)            семплинг по байтам (выключен — без работы)
//! alloc / free / realloc  4–8 слов в кольцо потока, как запись зоны
//! ```
//!
//! Ни одной аллокации в установившемся режиме: запись — слова в кольцо
//! потока (как у зоны), кодирование в формат — у коллектора. Однократные
//! выделения (кольцо потока при первой записи, таблица семплинга при его
//! включении) идут мимо учёта: вход в хук ставит флаг потока, и
//! выделения внутри профайлера не пишутся — рекурсии нет.
//!
//! # «Тихие» потоки и участки
//!
//! Выделения внутри профайлера (слив колец, приём истории, транспорт) не
//! пишутся: иначе коллектор, разбирая события памяти, порождал бы новые
//! — и не засыпал никогда. Внутренние потоки prof-core (коллектор,
//! приём [`crate::LiveCapture`]) помечены [`quiet_thread`], участки
//! внутри API профайлера на потоках программы — гардом [`quiet`].
//! Цена: объект, выделенный программой и освобождённый внутренним
//! потоком профайлера (синк, снятый с профайлера), в истории остаётся
//! живым.
//!
//! # Перезапуск учёта
//!
//! Пока учёт выключен (запись профайлера, [`set_enabled`], семплинг
//! сменился), освобождения не пишутся: живые до паузы выделения могли
//! быть освобождены. При возобновлении коллектор пишет отметку
//! `MemSampleMark` — история считает живые до неё выделения
//! «неизвестной судьбы» (не утечки, не в живой памяти).
//!
//! # Семплинг по байтам
//!
//! [`set_sample_bytes`]`(n > 0)` — как jemalloc/tcmalloc prof: каждый
//! поток отсчитывает байты до следующего выделения-образца по
//! экспоненциальному распределению со средним `n`; образец весит
//! `size / (1 − e^(−size/n))` байт (несмещённая оценка), крупные
//! выделения (≫ `n`) попадают почти всегда с весом ≈ своего размера.
//! Освобождения пишутся только для выделений-образцов: их адреса — в
//! таблице (без блокировок, 2 МиБ, заводится при включении семплинга).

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
/// судьбы»). Включение семплинга заводит таблицу образцов (2 МиБ, один
/// раз на процесс).
pub fn set_sample_bytes(bytes: u64) {
    let _quiet = quiet();
    if bytes > 0 {
        let _ = sampled_table();
    }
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
    /// Глубина «тишины»: > 0 — выделения потока не пишутся.
    quiet: Cell<u32>,
    /// Пул учёта ([`Pool::scope`]); 0 — общий.
    pool: Cell<u32>,
    /// Байт до следующего выделения-образца (семплинг).
    until_sample: Cell<i64>,
    /// Генератор семплинга (xorshift64*; 0 — не засеян).
    rng: Cell<u64>,
}

thread_local! {
    static THREAD: ThreadMem = const {
        ThreadMem {
            quiet: Cell::new(0),
            pool: Cell::new(0),
            until_sample: Cell::new(0),
            rng: Cell::new(0),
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

/// Выделения текущего потока до конца гарда не пишутся (вложенные гарды
/// складываются). Для кода самого профайлера на потоках программы
/// (слив, приём, UI вьюера): его память — не память программы, а запись
/// о ней породила бы новые события.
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

/// Сделать текущий поток «тихим» навсегда (внутренние потоки
/// профайлера: коллектор, приём истории, транспорт).
pub fn quiet_thread() {
    std::mem::forget(quiet());
}

/// Имена внутренних потоков профайлера (prof-core, prof-shm).
const INTERNAL_THREADS: [&str; 3] = ["prof-collector", "prof-ingest", "prof-shm"];

/// Имена внутренних потоков расширений и вьюеров
/// ([`register_internal_thread`]).
static EXTRA_INTERNAL: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// Объявить потоки с именем `name` внутренними (как потоки самого
/// профайлера): поток становится «тихим» на первой же записи — раньше, чем
/// его код успеет вызвать [`quiet_thread`]. Нужно для потоков, которые
/// выделяют память до первой строки своего кода (`std` на старте потока:
/// имя потока ОС, TLS), например потока фоновых расчётов панели
/// (`egui-prof`): без этого его стартовые выделения попали бы в учёт
/// программы, а в истории появилась бы его дорожка. Регистрировать до
/// создания потока; повтор безвреден.
pub fn register_internal_thread(name: &'static str) {
    let _quiet = quiet();
    let mut list = EXTRA_INTERNAL
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !list.contains(&name) {
        list.push(name);
    }
}

/// Первая запись потока (привязка кольца): внутренний поток профайлера,
/// ещё не ставший «тихим», — `std` выделяет память на старте потока (имя
/// потока ОС) до первой строки его кода. Такой поток становится «тихим»
/// сразу, и записи от него нет (иначе в истории появлялась бы дорожка
/// внутреннего потока с одним выделением). Холодный путь.
pub(crate) fn quiet_internal_thread() -> bool {
    let internal = std::thread::current().name().is_some_and(|n| {
        INTERNAL_THREADS.contains(&n)
            || EXTRA_INTERNAL
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&n)
    });
    if internal {
        quiet_thread();
    }
    internal
}

/// Поток сейчас «тихий» ([`quiet`], [`quiet_thread`], внутри хука).
#[must_use]
pub fn is_quiet() -> bool {
    THREAD.try_with(|t| t.quiet.get() != 0).unwrap_or(true)
}

/// Вход в хук учёта: `None` — поток «тихий» (рекурсия изнутри
/// профайлера, внутренний поток) или завершается. Пока жив [`Entered`],
/// поток «тихий»: выделения самого профайлера (привязка кольца при первой
/// записи потока) не пишутся.
#[inline]
#[must_use]
pub fn enter() -> Option<Entered> {
    THREAD
        .try_with(|t| {
            if t.quiet.get() != 0 {
                return None;
            }
            t.quiet.set(1);
            Some(Entered {
                pool: t.pool.get(),
                _not_send: PhantomData,
            })
        })
        .ok()
        .flatten()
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

/// Вход в хук учёта ([`enter`]): поток «тихий», пока жив.
#[derive(Debug)]
pub struct Entered {
    pool: u32,
    _not_send: PhantomData<*const ()>,
}

impl Drop for Entered {
    #[inline]
    fn drop(&mut self) {
        let _ = THREAD.try_with(|t| t.quiet.set(0));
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
                    // Таблица образцов полна: следующий — снова образец.
                    let _ = THREAD.try_with(|t| t.until_sample.set(0));
                    return false;
                }
                w
            }
        };
        let Some(p) = installed() else { return false };
        p.mem_raw_alloc(
            self.pool,
            false,
            ptr as u64,
            size as u64,
            align as u64,
            stack.0,
            weight,
        )
    }

    /// Записать освобождение `ptr` (звать **до** освобождения блока
    /// аллокатором). При семплинге пишется только освобождение
    /// выделения-образца.
    #[allow(clippy::must_use_candidate)]
    pub fn free(&self, ptr: usize) -> bool {
        if !untrack_or_full(ptr) {
            return false;
        }
        let Some(p) = installed() else { return false };
        p.mem_raw_free(0, ptr as u64)
    }

    /// Начало перевыделения `old` (звать **до** вызова аллокатора): тик
    /// освобождения и снятие прежнего блока с учёта образцов.
    #[must_use]
    pub fn realloc_begin(&self, old: usize) -> ReallocStart {
        let tracked = untrack_or_full(old);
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
        let Some(p) = installed() else { return false };
        let weight = match sample {
            Sample::Skip => None,
            Sample::Full => Some(0),
            Sample::Weighted(w) => {
                if track(new) {
                    Some(w)
                } else {
                    let _ = THREAD.try_with(|t| t.until_sample.set(0));
                    None
                }
            }
        };
        match (start.tracked, weight) {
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
        }
    }
}

// ── Семплинг ────────────────────────────────────────────────────────────

/// Холодная часть [`Entered::sample`]: отсчёт байт потока.
#[cold]
#[inline(never)]
fn sample_slow(size: u64, mean: u64) -> Sample {
    THREAD
        .try_with(|t| {
            let size_i = i64::try_from(size).unwrap_or(i64::MAX);
            let left = t.until_sample.get().saturating_sub(size_i);
            if t.rng.get() != 0 && left > 0 {
                t.until_sample.set(left);
                return Sample::Skip;
            }
            let first = t.rng.get() == 0;
            if first {
                t.rng.set(seed());
            }
            let next = exp_interval(&t.rng, mean);
            t.until_sample.set(next);
            if first && left > 0 {
                // Первый отсчёт потока: не делать образцом первое же
                // выделение (смещение к старту потока).
                return Sample::Skip;
            }
            Sample::Weighted(sample_weight(size, mean))
        })
        .unwrap_or(Sample::Skip)
}

/// Засев генератора потока (не ноль).
fn seed() -> u64 {
    let mut z = u64::from(crate::current_thread_id()).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ crate::clock::os_ns();
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (z ^ (z >> 31)) | 1
}

/// Интервал до следующего образца: экспоненциальный со средним `mean`.
fn exp_interval(rng: &Cell<u64>, mean: u64) -> i64 {
    // xorshift64*.
    let mut x = rng.get();
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    rng.set(x);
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

/// Таблица адресов выделений-образцов: корзины по 4 слота, без
/// блокировок (0 — пустой слот). 2^16 корзин × 4 × 8 байт = 2 МиБ.
struct SampledTable {
    slots: Box<[AtomicU64]>,
}

const SAMPLED_BUCKETS: usize = 1 << 16;
const SAMPLED_WAYS: usize = 4;

static SAMPLED: OnceLock<SampledTable> = OnceLock::new();

fn sampled_table() -> &'static SampledTable {
    SAMPLED.get_or_init(|| SampledTable {
        slots: (0..SAMPLED_BUCKETS * SAMPLED_WAYS)
            .map(|_| AtomicU64::new(0))
            .collect(),
    })
}

impl SampledTable {
    #[inline]
    fn bucket(&self, ptr: u64) -> &[AtomicU64] {
        // Младшие биты адреса — выравнивание: перемешать.
        let h = (ptr.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize;
        let at = (h & (SAMPLED_BUCKETS - 1)) * SAMPLED_WAYS;
        &self.slots[at..at + SAMPLED_WAYS]
    }

    fn insert(&self, ptr: u64) -> bool {
        self.bucket(ptr).iter().any(|slot| {
            slot.compare_exchange(0, ptr, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })
    }

    fn remove(&self, ptr: u64) -> bool {
        self.bucket(ptr).iter().any(|slot| {
            slot.compare_exchange(ptr, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })
    }
}

/// Поставить адрес образца на учёт; `false` — корзина полна.
fn track(ptr: usize) -> bool {
    if ptr == 0 {
        return false;
    }
    match SAMPLED.get() {
        Some(t) if t.insert(ptr as u64) => true,
        Some(_) => {
            SAMPLE_TABLE_FULL.fetch_add(1, Ordering::Relaxed);
            false
        }
        None => false,
    }
}

/// Писать ли освобождение `ptr`: без семплинга — всегда (адрес снимается
/// с учёта образцов, если таблица есть); с семплингом — только образцы.
#[inline]
fn untrack_or_full(ptr: usize) -> bool {
    let sampling = SAMPLE_BYTES.load(Ordering::Relaxed) != 0;
    match SAMPLED.get() {
        Some(t) => t.remove(ptr as u64) || !sampling,
        None => !sampling,
    }
}

/// Образцов не поставлено на учёт: корзина таблицы была полна.
static SAMPLE_TABLE_FULL: AtomicU64 = AtomicU64::new(0);

/// Счётчики учёта памяти процесса.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MemStats {
    /// Образцов пропущено: корзина таблицы образцов была полна
    /// (следующее выделение потока становится образцом).
    pub sample_table_full: u64,
}

/// Счётчики учёта памяти процесса.
#[must_use]
pub fn stats() -> MemStats {
    MemStats {
        sample_table_full: SAMPLE_TABLE_FULL.load(Ordering::Relaxed),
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
pub fn register_definitions(source: &'static dyn DefSource) {
    let _quiet = quiet();
    let mut list = SOURCES.lock().unwrap_or_else(PoisonError::into_inner);
    if !list
        .iter()
        .any(|s| std::ptr::addr_eq(*s as *const dyn DefSource, source as *const dyn DefSource))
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

    #[test]
    fn sampled_table_tracks_and_forgets() {
        let t = sampled_table();
        assert!(t.insert(0x1000));
        assert!(t.remove(0x1000));
        assert!(!t.remove(0x1000), "уже снят");
        // Корзина из четырёх: пятый адрес той же корзины не встаёт.
        let base = 0x10_0000u64;
        let bucket = |p: u64| (p.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & 0xFFFF;
        let same: Vec<u64> = (1..)
            .map(|k| base + k * 16)
            .filter(|&p| bucket(p) == bucket(base))
            .take(5)
            .collect();
        for &p in &same[..4] {
            assert!(t.insert(p));
        }
        assert!(!t.insert(same[4]));
        for &p in &same[..4] {
            assert!(t.remove(p));
        }
    }
}
