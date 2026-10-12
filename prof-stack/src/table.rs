//! Таблица стеков процесса: дедупликация без блокировок и выделений на
//! горячем пути и журнал определений (`DefCallstack`, `DefModule`) для
//! коллектора prof-core. Одна на процесс — общая у стеков выделений
//! (`prof-alloc`) и стеков зон, сообщений и ожиданий блокировок
//! (`prof-core`, фича `callstack`): один стек — один id, откуда бы его ни
//! захватили.
//!
//! # Таблица
//!
//! Стек — адреса возврата; ключ — 64-битный хеш адресов. Открытая
//! адресация по массиву ключей: поток, первым поставивший ключ (CAS
//! `0 → хеш`), получает id (плотные, с 1), кладёт адреса в арену и
//! публикует запись id (`Release`), затем id в слоте (`Release`).
//! Остальные находят слот, читают id (`Acquire`) и сверяют адреса
//! (коллизия хеша — дальше по пробам). Слот, чей id ещё не опубликован
//! (другой поток в середине записи), — стек этого события не пишется
//! (редкая гонка первого появления одного стека). Память таблицы
//! выделяется один раз, при включении стеков ([`table`]), а не на горячем
//! пути, — обнулённой у ОС (`crate::zeroed`): физические страницы
//! появляются по мере роста.
//!
//! Таблица полна (id кончились или арена адресов) — флаг `full`: новый
//! стек на пустом слоте получает 0, **не захватывая** слот. Проба
//! кончается на первом пустом слоте, заполнено не больше половины слотов
//! — поиск остаётся `O(1)` и после переполнения (раньше каждый новый стек
//! захватывал слот, и через `2^18` попыток `intern` проходил всю таблицу:
//! десятки микросекунд в хуке `GlobalAlloc`).
//!
//! Журнал определений — сами записи по id: коллектор (поток «тихий»)
//! читает их по порядку до первой неопубликованной ([`definitions`]),
//! модули адресов — по требованию ([`crate::module_of`]). Запись, не
//! опубликованная дольше [`GIVE_UP`] при опубликованных следующих (поток
//! убит между выдачей id и публикацией), журнал помечает пропущенной (CAS
//! `0 → пропуск`) и идёт дальше; опоздавший публикатор это видит (его CAS
//! не проходит) и отдаёт событию «без стека» — id без определения в
//! событиях не появляется.
//!
//! Модули различаются по базе, пути **и** идентичности сборки: поколение
//! загрузчика ([`crate::module_generation`]) сбрасывает кэш диапазонов, и
//! модуль, загруженный по базе выгруженного, получает новый id.
//!
//! # Модуль адреса — на момент захвата
//!
//! Запись стека хранит поколение загрузчика на момент заведения (модули
//! адресов живого стека потока выгрузиться до этого не могут: код в них
//! ещё выполняется). Журнал разрешает модули при сливе: если с тех пор
//! загрузчик что-то загружал или выгружал, события с этого поколения
//! (`sys::module_events` — кольцо снимков уведомлений) решают, чем был
//! адрес при захвате: выгруженный модуль — его снимок (база, размер,
//! путь), загруженный позже — «модуля не было»; адрес, которого события
//! не касаются, — текущий модуль. Так выгрузка и перезагрузка DLL между
//! захватом и сливом не дают неверной привязки (аудит 5b). Кольцо
//! перезаписано (больше `sys::EVENTS` событий между захватом и сливом) —
//! по текущему состоянию, как раньше, со счётом `Stats::stale_modules`.

use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::atomics::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::sys;
use crate::zeroed::Zeroed;

/// Предел числа стеков таблицы (id — `1..=MAX_STACKS`): проводной предел
/// `DefCallstack` (PROTOCOL §3.5, `prof_core::mem::MAX_CALLSTACK_ID`).
pub const MAX_STACKS: u32 = 1 << 20;
/// Стеков по умолчанию ([`StackTableConfig::max_stacks`]).
pub const DEFAULT_MAX_STACKS: u32 = 1 << 18;
/// Адресов в арене по умолчанию ([`StackTableConfig::max_frames`]):
/// 512 МиБ — предел роста; страницы появляются по мере заполнения.
pub const DEFAULT_MAX_FRAMES: u64 = 1 << 26;
/// Предел `max_frames` (массив кусков — по 8 Б на 1 Mi адресов).
const MAX_FRAMES_LIMIT: u64 = 1 << 32;
/// Адресов в куске арены (степень двойки, 8 МиБ): арена растёт кусками.
const SEGMENT_FRAMES: usize = 1 << 20;
/// Кадров в одном стеке не больше (запись id хранит длину в 8 битах).
pub const MAX_STACK_FRAMES: usize = 255;
/// Запись id: стек не поместился (арена полна) — пропускается.
const SKIPPED: u64 = u64::MAX;
/// Id в слоте: стек не поместился — не пишется.
const FULL: u32 = u32::MAX;
/// Запись, не опубликованная так долго при опубликованных следующих, —
/// брошена (поток убит посреди публикации): журнал её пропускает.
pub const GIVE_UP: Duration = Duration::from_secs(1);

/// Таблица стеков (см. модуль): процессная — [`table`].
pub struct StackTable {
    keys: Zeroed<AtomicU64>,
    ids: Zeroed<AtomicU32>,
    /// По id: `смещение << 8 | длина`; 0 — ещё не опубликована.
    entries: Zeroed<AtomicU64>,
    /// По id: поколение загрузчика при заведении (пишется до публикации
    /// записи, читается после неё).
    gens: Zeroed<AtomicU64>,
    frames: Arena,
    next_id: AtomicU32,
    next_frame: AtomicU64,
    /// Id или арена кончились: новые стеки не заводятся, слоты не
    /// захватываются.
    full: AtomicBool,
    dropped: AtomicU64,
    /// Записей брошено (журнал пропустил неопубликованную).
    abandoned: AtomicU64,
}

impl std::fmt::Debug for StackTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StackTable")
            .field("stacks", &self.len())
            .field("frames_used", &self.frames_used())
            .field("dropped", &self.dropped())
            .field("abandoned", &self.abandoned())
            .finish_non_exhaustive()
    }
}

/// `n` нулевых `AtomicU64` (см. `crate::zeroed`).
#[cfg(not(loom))]
fn atomics64(n: usize) -> Zeroed<AtomicU64> {
    Zeroed::new(n)
}

/// `n` нулевых `AtomicU32`.
#[cfg(not(loom))]
fn atomics32(n: usize) -> Zeroed<AtomicU32> {
    Zeroed::new(n)
}

#[cfg(loom)]
fn atomics64(n: usize) -> Zeroed<AtomicU64> {
    (0..n).map(|_| AtomicU64::new(0)).collect()
}

#[cfg(loom)]
fn atomics32(n: usize) -> Zeroed<AtomicU32> {
    (0..n).map(|_| AtomicU32::new(0)).collect()
}

/// Хеш адресов стека (не ноль).
fn hash(frames: &[u64]) -> u64 {
    let mut h = 0x9E37_79B9_7F4A_7C15u64 ^ frames.len() as u64;
    for &f in frames {
        h = (h.rotate_left(5) ^ f).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
    h ^= h >> 29;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (h ^ (h >> 32)) | 1
}

/// Арена адресов: растёт кусками по [`SEGMENT_FRAMES`] (меньше — у
/// малых тестовых таблиц), каждый выделяется обнулённым у ОС при первом
/// обращении. Читатели и писатели уже выделенных кусков не ждут никого
/// (`OnceLock::get` — загрузка `Acquire`); выделение куска — раз на 8 МиБ
/// адресов (≈ 100 тыс. стеков), конкурент того же куска ждёт его
/// выделения (микросекунды). Стек целиком лежит в одном куске.
struct Arena {
    segments: Box<[Segment]>,
    /// log2 длины куска.
    shift: u32,
    capacity: u64,
    /// Выделенных кусков (для `stats()` без прохода по массиву).
    allocated: AtomicU64,
}

/// Кусок арены. Под loom — выделенный сразу (модель не знает `OnceLock`).
#[cfg(not(loom))]
type Segment = OnceLock<Zeroed<AtomicU64>>;
#[cfg(loom)]
type Segment = Zeroed<AtomicU64>;

impl Arena {
    /// Арена на `frames` адресов.
    fn new(frames: usize) -> Self {
        let seg_len = frames.next_power_of_two().clamp(1, SEGMENT_FRAMES);
        let count = frames.div_ceil(seg_len).max(1);
        Self {
            #[cfg(not(loom))]
            segments: (0..count).map(|_| OnceLock::new()).collect(),
            #[cfg(loom)]
            segments: (0..count).map(|_| atomics64(seg_len)).collect(),
            shift: seg_len.trailing_zeros(),
            capacity: frames as u64,
            allocated: AtomicU64::new(0),
        }
    }

    const fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Длина куска.
    const fn seg_len(&self) -> u64 {
        1 << self.shift
    }

    /// Лежат ли адреса `off..off + n` в одном куске.
    const fn fits(&self, off: u64, n: u64) -> bool {
        (off & (self.seg_len() - 1)) + n <= self.seg_len()
    }

    /// Выделить кусок с адресами `off..` (`fits`), если его ещё нет.
    fn ensure(&self, off: u64) {
        #[cfg(not(loom))]
        if let Some(seg) = self.segments.get((off >> self.shift) as usize) {
            let len = usize::try_from(self.seg_len()).unwrap_or(usize::MAX);
            seg.get_or_init(|| {
                self.allocated.fetch_add(1, Ordering::Relaxed);
                atomics64(len)
            });
        }
        #[cfg(loom)]
        let _ = off;
    }

    /// Кусков выделено.
    #[cfg(not(loom))]
    fn allocated(&self) -> usize {
        usize::try_from(self.allocated.load(Ordering::Relaxed)).unwrap_or(usize::MAX)
    }

    #[cfg(loom)]
    fn allocated(&self) -> usize {
        self.segments.len()
    }

    fn cell(&self, off: u64) -> Option<&AtomicU64> {
        let seg = self.segments.get((off >> self.shift) as usize)?;
        #[cfg(not(loom))]
        let seg = seg.get()?;
        seg.get((off & (self.seg_len() - 1)) as usize)
    }

    /// Записать адрес (после `ensure` для его куска).
    fn store(&self, off: u64, v: u64) {
        if let Some(c) = self.cell(off) {
            c.store(v, Ordering::Relaxed);
        }
    }

    /// Прочитать адрес (кусок выделен записью — запись опубликована
    /// `Release`, читатель видит её по `Acquire`).
    fn load(&self, off: u64) -> u64 {
        self.cell(off).map_or(0, |c| c.load(Ordering::Relaxed))
    }
}

/// Размеры таблицы стеков процесса ([`configure`]).
///
/// Таблица резервирует память у ОС обнулённой: страницы появляются по
/// мере заполнения, поэтому большой предел стоит адресного пространства,
/// а не оперативной памяти.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct StackTableConfig {
    /// Не больше стеков (1 ..= [`MAX_STACKS`]): таблица ключей —
    /// `2 × max_stacks` слотов, ≈ 40 байт на стек вперёд.
    pub max_stacks: u32,
    /// Не больше адресов в арене (предел роста): арена выделяется кусками
    /// по 1 Mi адресов (8 МиБ) по мере заполнения, по 8 байт на адрес.
    pub max_frames: u64,
}

impl StackTableConfig {
    /// Размеры по умолчанию: [`DEFAULT_MAX_STACKS`] стеков и
    /// [`DEFAULT_MAX_FRAMES`] адресов.
    pub const DEFAULT: Self = Self {
        max_stacks: DEFAULT_MAX_STACKS,
        max_frames: DEFAULT_MAX_FRAMES,
    };

    /// Приведённые к допустимым значения.
    fn clamped(self) -> Self {
        Self {
            max_stacks: self.max_stacks.clamp(1, MAX_STACKS),
            max_frames: self.max_frames.clamp(1, MAX_FRAMES_LIMIT),
        }
    }
}

impl Default for StackTableConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Таблица уже заведена: размеры менять поздно ([`configure`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AlreadyCreated;

impl std::fmt::Display for AlreadyCreated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("таблица стеков процесса уже заведена")
    }
}

impl std::error::Error for AlreadyCreated {}

impl StackTable {
    /// Пустая таблица на `slots` ключей (степень двойки), `stacks`
    /// стеков и `frames` адресов.
    pub(crate) fn new(slots: usize, stacks: usize, frames: usize) -> Self {
        debug_assert!(slots.is_power_of_two());
        Self {
            keys: atomics64(slots),
            ids: atomics32(slots),
            entries: atomics64(stacks + 1),
            gens: atomics64(stacks + 1),
            frames: Arena::new(frames),
            next_id: AtomicU32::new(0),
            next_frame: AtomicU64::new(0),
            full: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
            abandoned: AtomicU64::new(0),
        }
    }

    /// Таблица заданных размеров.
    pub(crate) fn with_config(config: StackTableConfig) -> Self {
        let config = config.clamped();
        let slots = (config.max_stacks as usize * 2).next_power_of_two();
        Self::new(
            slots,
            config.max_stacks as usize,
            usize::try_from(config.max_frames).unwrap_or(usize::MAX),
        )
    }

    /// Id стека `frames` (завести, если нового). 0 — без стека (пусто,
    /// длиннее [`MAX_STACK_FRAMES`], таблица полна, стек публикуется другим
    /// потоком прямо сейчас). Найти заведённый стек — без выделений и
    /// блокировок; завести новый — тоже, кроме первого стека в новом куске
    /// арены (раз на 8 МиБ адресов): тот выделяет кусок у `System`
    /// (не у аллокатора программы — для хука `GlobalAlloc` безопасно), и
    /// поток, которому нужен тот же кусок, ждёт конца выделения
    /// (`OnceLock`). `O(1)` в среднем и после переполнения таблицы.
    #[inline]
    #[must_use]
    pub fn intern(&self, frames: &[u64]) -> u32 {
        self.intern_probed(frames).0
    }

    /// [`StackTable::intern`] и число просмотренных слотов (тесты).
    fn intern_probed(&self, frames: &[u64]) -> (u32, usize) {
        if frames.is_empty() || frames.len() > MAX_STACK_FRAMES {
            return (0, 0);
        }
        let h = hash(frames);
        let mask = self.keys.len() - 1;
        let mut i = (h as usize) & mask;
        for probe in 1..=self.keys.len() {
            let mut k = self.keys[i].load(Ordering::Acquire);
            if k == 0 {
                // Пустой слот — конец пробы: стека в таблице нет. Полная
                // таблица слот не захватывает (иначе слоты кончились бы
                // один за другим, а проба — прошла бы всю таблицу).
                if self.full.load(Ordering::Relaxed) {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    return (0, probe);
                }
                match self.keys[i].compare_exchange(0, h, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return (self.publish(i, frames), probe),
                    Err(current) => k = current,
                }
            }
            if k == h {
                match self.ids[i].load(Ordering::Acquire) {
                    // Публикуется другим потоком / не поместился.
                    0 | FULL => return (0, probe),
                    id if self.same(id, frames) => return (id, probe),
                    // Коллизия хеша — дальше.
                    _ => {}
                }
            }
            i = (i + 1) & mask;
        }
        self.dropped.fetch_add(1, Ordering::Relaxed);
        (0, self.keys.len())
    }

    /// Записать стек в слот `slot` (ключ уже наш).
    fn publish(&self, slot: usize, frames: &[u64]) -> u32 {
        let id = self
            .next_id
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let Some(entry) = self.entries.get(id as usize) else {
            // Id кончились: дальше новые стеки слотов не захватывают.
            self.full.store(true, Ordering::Relaxed);
            self.ids[slot].store(FULL, Ordering::Release);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return 0;
        };
        let n = frames.len() as u64;
        let Some(off) = self.reserve(n) else {
            // Арена полна (счётчик без отката — места больше не будет):
            // запись помечена пропущенной — читатель журнала не встанет на
            // ней; новые стеки слотов не захватывают.
            self.full.store(true, Ordering::Relaxed);
            entry.store(SKIPPED, Ordering::Release);
            self.ids[slot].store(FULL, Ordering::Release);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return 0;
        };
        // Кусок арены с этим местом — выделить, если ещё нет (раз на
        // кусок; остальное — без выделений и ожиданий).
        self.frames.ensure(off);
        for (k, &f) in frames.iter().enumerate() {
            self.frames.store(off + k as u64, f);
        }
        // Поколение загрузчика — модули адресов на момент захвата (до
        // публикации записи: журнал читает его после `Acquire` записи).
        self.gens[id as usize].store(sys::module_generation(), Ordering::Relaxed);
        if entry
            .compare_exchange(0, (off << 8) | n, Ordering::Release, Ordering::Relaxed)
            .is_err()
        {
            // Журнал счёл запись брошенной и прошёл дальше: определения не
            // будет — событию без стека, слот — «не пишется».
            self.ids[slot].store(FULL, Ordering::Release);
            return 0;
        }
        self.ids[slot].store(id, Ordering::Release);
        id
    }

    /// Место под `n` адресов в арене: стек целиком лежит в одном куске
    /// (запись, пересекающая границу, бросается — остаток куска тратится,
    /// не больше 255 адресов). `None` — арена кончилась.
    fn reserve(&self, n: u64) -> Option<u64> {
        loop {
            let off = self.next_frame.fetch_add(n, Ordering::Relaxed);
            if off.saturating_add(n) > self.frames.capacity() {
                return None;
            }
            if self.frames.fits(off, n) {
                return Some(off);
            }
        }
    }

    /// Совпадают ли адреса опубликованного стека `id` с `frames`.
    fn same(&self, id: u32, frames: &[u64]) -> bool {
        let Some(e) = self.entry(id) else {
            return false;
        };
        let (off, n) = (e >> 8, e & 0xFF);
        n == frames.len() as u64
            && frames
                .iter()
                .enumerate()
                .all(|(k, &f)| self.frames.load(off + k as u64) == f)
    }

    /// Запись id: `None` — не опубликована или пропущена.
    fn entry(&self, id: u32) -> Option<u64> {
        let e = self.entries.get(id as usize)?.load(Ordering::Acquire);
        (e != 0 && e != SKIPPED).then_some(e)
    }

    /// Состояние записи id: `Some(None)` — пропущена, `None` — ещё не
    /// опубликована (или вне таблицы).
    fn state(&self, id: u32) -> Option<Option<u64>> {
        let e = self.entries.get(id as usize)?.load(Ordering::Acquire);
        match e {
            0 => None,
            SKIPPED => Some(None),
            e => Some(Some(e)),
        }
    }

    /// Адреса стека `id` в `out` (очищается). `false` — нет такого (не
    /// заведён, не опубликован или пропущен).
    pub fn read(&self, id: u32, out: &mut Vec<u64>) -> bool {
        out.clear();
        let Some(e) = self.entry(id) else {
            return false;
        };
        let (off, n) = (e >> 8, e & 0xFF);
        out.extend((0..n).map(|k| self.frames.load(off + k)));
        true
    }

    /// Стеков заведено (с неопубликованными).
    #[must_use]
    pub fn len(&self) -> u32 {
        self.next_id
            .load(Ordering::Relaxed)
            .min(u32::try_from(self.entries.len() - 1).unwrap_or(u32::MAX))
    }

    /// Ни одного стека не заведено.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Адресов в арене.
    #[must_use]
    pub fn frames_used(&self) -> u64 {
        self.next_frame
            .load(Ordering::Relaxed)
            .min(self.frames.capacity())
    }

    /// Предел числа стеков таблицы.
    #[must_use]
    pub fn max_stacks(&self) -> u32 {
        u32::try_from(self.entries.len() - 1).unwrap_or(u32::MAX)
    }

    /// Предел адресов арены.
    #[must_use]
    pub fn max_frames(&self) -> u64 {
        self.frames.capacity()
    }

    /// Кусков арены, под которые память уже выделена (арена растёт по
    /// мере заполнения, [`StackTableConfig::max_frames`]).
    #[must_use]
    pub fn arena_segments(&self) -> usize {
        self.frames.allocated()
    }

    /// Стеков не записано (таблица или арена полна).
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Записей журнала брошено (не опубликованы — поток убит).
    #[must_use]
    pub fn abandoned(&self) -> u64 {
        self.abandoned.load(Ordering::Relaxed)
    }

    /// Таблица полна: новые стеки не заводятся.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.full.load(Ordering::Relaxed)
    }

    /// Журнал: опубликованные стеки с id после `from` по порядку до
    /// первого неопубликованного — `f(id, адреса, поколение загрузчика
    /// при заведении)` (пропущенные — без вызова). Неопубликованную
    /// запись, за которой уже заведены следующие, `give_up(id)` может
    /// объявить брошенной — журнал её пропускает. Возвращает последний
    /// пройденный id.
    pub(crate) fn scan(
        &self,
        from: u32,
        mut give_up: impl FnMut(u32) -> bool,
        mut f: impl FnMut(u32, &[u64], u64),
    ) -> u32 {
        let mut buf = Vec::new();
        let mut last = from;
        let end = self.len();
        while last < end {
            let id = last + 1;
            match self.state(id) {
                None => {
                    if !give_up(id) || !self.abandon(id) {
                        break;
                    }
                    // Брошена — или опубликована в этот миг: перечитать.
                    continue;
                }
                Some(None) => {}
                Some(Some(_)) => {
                    if self.read(id, &mut buf) {
                        f(id, &buf, self.gens[id as usize].load(Ordering::Relaxed));
                    }
                }
            }
            last = id;
        }
        last
    }

    /// Пометить неопубликованную запись `id` пропущенной. `true` — запись
    /// больше не «в публикации» (пропущена или только что опубликована).
    fn abandon(&self, id: u32) -> bool {
        let Some(entry) = self.entries.get(id as usize) else {
            return false;
        };
        match entry.compare_exchange(0, SKIPPED, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                self.abandoned.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(_) => true,
        }
    }
}

// ── Процессная таблица ─────────────────────────────────────────────────

static TABLE: OnceLock<StackTable> = OnceLock::new();

/// Размеры до заведения таблицы: `Frozen` — таблица читает их сейчас или
/// уже заведена.
enum Sizes {
    Open(StackTableConfig),
    Frozen,
}

static SIZES: Mutex<Sizes> = Mutex::new(Sizes::Open(StackTableConfig::DEFAULT));

/// Задать размеры таблицы стеков процесса — **до** первого [`table`]
/// (приложение: в начале `main`, до включения стеков в `prof-alloc` /
/// `prof-core`). Можно звать несколько раз — действует последний вызов.
/// Значения приводятся к допустимым (`max_stacks` ≤ [`MAX_STACKS`]).
/// Возвращает действующие размеры.
///
/// # Errors
///
/// Таблица уже заведена — размеры не меняются ([`AlreadyCreated`]).
pub fn configure(config: StackTableConfig) -> Result<StackTableConfig, AlreadyCreated> {
    let config = config.clamped();
    let mut sizes = SIZES.lock().unwrap_or_else(PoisonError::into_inner);
    match &mut *sizes {
        Sizes::Open(current) => {
            *current = config;
            Ok(config)
        }
        Sizes::Frozen => Err(AlreadyCreated),
    }
}

/// Размеры, с которыми заведена таблица (или будет заведена).
#[must_use]
pub fn config() -> StackTableConfig {
    match TABLE.get() {
        Some(t) => StackTableConfig {
            max_stacks: t.max_stacks(),
            max_frames: t.max_frames(),
        },
        None => match &*SIZES.lock().unwrap_or_else(PoisonError::into_inner) {
            Sizes::Open(c) => *c,
            Sizes::Frozen => StackTableConfig::DEFAULT,
        },
    }
}

/// Таблица стеков процесса; первый вызов заводит её с размерами
/// [`configure`] (по умолчанию ≈ 10 МиБ адресного пространства у ОС под
/// ключи, id и записи; арена адресов растёт кусками по 8 МиБ до
/// [`StackTableConfig::max_frames`]; мимо аллокатора программы,
/// обнулённой: физические страницы появляются по мере роста, заведение не
/// пишет в них). Первый вызов выделяет память (`System`) — звать вне хука
/// аллокатора; в учёт памяти программы таблица не попадает. Рост арены —
/// выделение куска у `System` внутри `intern` (раз на 8 МиБ адресов).
pub fn table() -> &'static StackTable {
    TABLE.get_or_init(|| {
        let config = {
            let mut sizes = SIZES.lock().unwrap_or_else(PoisonError::into_inner);
            match std::mem::replace(&mut *sizes, Sizes::Frozen) {
                Sizes::Open(c) => c,
                Sizes::Frozen => StackTableConfig::DEFAULT,
            }
        };
        StackTable::with_config(config)
    })
}

/// Таблица, если уже заведена ([`table`]). Без выделений.
#[inline]
#[must_use]
pub fn table_if_ready() -> Option<&'static StackTable> {
    TABLE.get()
}

// ── Журнал определений ─────────────────────────────────────────────────

/// Модули, найденные для адресов стеков (коллектор).
struct Modules {
    /// Кэш диапазонов по адресу загрузки: `(база, размер, id)`; сброс —
    /// при смене поколения загрузчика.
    ranges: Vec<(u64, u64, u32)>,
    /// По id: модуль (для повторной отдачи с начала журнала).
    list: Vec<sys::ModuleInfo>,
    /// Поколение загрузчика, при котором заполнен кэш диапазонов.
    generation: u64,
    /// Стеков, чьи модули разрешены по текущему состоянию, хотя с захвата
    /// событий загрузчика было больше, чем помнит кольцо.
    stale: u64,
}

/// Попыток разрешить модули стека, пока загрузчик меняет модули прямо во
/// время разрешения.
const RESOLVE_TRIES: usize = 4;

impl Modules {
    /// Модули адресов стека `frames`, заведённого при поколении загрузчика
    /// `captured` (см. модуль, «Модуль адреса — на момент захвата»).
    fn resolve_stack(&mut self, frames: &[u64], captured: u64) {
        for _ in 0..RESOLVE_TRIES {
            let now = sys::module_generation();
            let events = if captured < now {
                sys::module_events(captured, now)
            } else {
                Some(Vec::new())
            };
            let Some(events) = events else {
                // Кольцо перезаписано: точной картины на момент захвата
                // нет — по текущему состоянию.
                self.stale += 1;
                for &f in frames {
                    self.resolve(f);
                }
                return;
            };
            for &f in frames {
                match events.iter().find(|e| f.wrapping_sub(e.base) < e.size) {
                    // Выгружен после захвата — модуль из снимка.
                    Some(e) if e.unloaded => self.unloaded(e),
                    // Загружен после захвата — тогда модуля там не было.
                    Some(_) => {}
                    None => self.resolve(f),
                }
            }
            // Загрузчик не менялся во время разрешения — картина точна.
            if sys::module_generation() == now {
                return;
            }
        }
    }

    /// Модуль, выгруженный после захвата стека: прежний id, если модуль
    /// с той же базой, размером и путём уже известен (с его
    /// идентичностью), иначе — новый из снимка события (идентичность
    /// неизвестна: образ уже выгружен).
    fn unloaded(&mut self, e: &sys::ModuleEvent) {
        if self
            .list
            .iter()
            .any(|m| m.base == e.base && m.size == e.size && m.path == e.path)
        {
            return;
        }
        self.list.push(sys::ModuleInfo {
            base: e.base,
            size: e.size,
            path: e.path.clone(),
            identity: sys::ModuleIdentity::Unknown,
        });
    }

    /// Модуль адреса по текущему состоянию (найти у ОС, если нового).
    /// Загрузка или выгрузка модулей (поколение) сбрасывает кэш
    /// диапазонов: модуль по базе выгруженного с другим путём, размером
    /// или идентичностью — новый id; тот же модуль — прежний id.
    fn resolve(&mut self, addr: u64) {
        let generation = sys::module_generation();
        if generation != self.generation {
            self.generation = generation;
            self.ranges.clear();
        }
        let i = self.ranges.partition_point(|r| r.0 <= addr);
        if let Some(&(base, size, _)) = i.checked_sub(1).map(|j| &self.ranges[j])
            && addr - base < size
        {
            return;
        }
        let Some(m) = sys::module_of(addr) else {
            return;
        };
        let known = self.list.iter().position(|k| *k == m);
        let (base, size) = (m.base, m.size);
        let id = match known {
            Some(k) => u32::try_from(k + 1).unwrap_or(u32::MAX),
            None => {
                self.list.push(m);
                u32::try_from(self.list.len()).unwrap_or(u32::MAX)
            }
        };
        // Прежний диапазон той же базы (выгруженный модуль) — заменить.
        self.ranges.retain(|r| r.0 != base);
        let at = self.ranges.partition_point(|r| r.0 <= base);
        self.ranges.insert(at, (base, size, id));
    }
}

static MODULES: Mutex<Modules> = Mutex::new(Modules {
    ranges: Vec::new(),
    list: Vec::new(),
    generation: 0,
    stale: 0,
});

/// Стеков, чьи модули разрешены по текущему состоянию, а не на момент
/// захвата (событий загрузчика между захватом и сливом больше, чем помнит
/// кольцо).
pub(crate) fn stale_modules() -> u64 {
    MODULES.lock().unwrap_or_else(PoisonError::into_inner).stale
}

/// Неопубликованная запись журнала, замеченная первой: `(id, когда)`.
static STUCK: Mutex<Option<(u32, Instant)>> = Mutex::new(None);

/// Политика журнала: запись `id` брошена, если она неопубликована дольше
/// [`GIVE_UP`] (замер — по сливам коллектора, без таймеров).
fn give_up(id: u32) -> bool {
    let now = Instant::now();
    let mut stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
    match *stuck {
        Some((seen, since)) if seen == id => now.duration_since(since) >= GIVE_UP,
        _ => {
            *stuck = Some((id, now));
            false
        }
    }
}

/// Определение журнала для системного потока профайлера.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Definition<'a> {
    /// Модуль образа процесса (`DefModule`).
    Module {
        /// Id модуля (плотные, с 1).
        id: u32,
        /// Адрес загрузки.
        base: u64,
        /// Размер образа, байт.
        size: u64,
        /// Путь к файлу.
        path: &'a str,
        /// Идентичность сборки (CodeView `RSDS`; `Unknown` — нет записи).
        identity: &'a sys::ModuleIdentity,
    },
    /// Стек вызовов (`DefCallstack`): адреса возврата от места события
    /// наружу.
    Callstack {
        /// Id стека.
        id: u32,
        /// Адреса.
        frames: &'a [u64],
    },
}

/// Журнал определений: `emit` получает определения с позиции `from` (0 —
/// с начала) и функция возвращает новую позицию. Модули адресов новых
/// стеков — раньше самих стеков (читатель видит модуль к моменту стека).
/// Позиция — `модулей отдано << 32 | последний отданный id стека`; у
/// каждого потребителя (синк, преамбула позднего синка, транспорт) —
/// своя. Зовётся из потока коллектора: выделяет память, спрашивает ОС о
/// модулях и берёт блокировку журнала модулей — не из хука аллокатора.
pub fn definitions(from: u64, emit: &mut dyn FnMut(Definition<'_>)) -> u64 {
    let Some(table) = table_if_ready() else {
        return from;
    };
    let (mods_sent, stacks_sent) = ((from >> 32) as usize, from as u32);
    let mut fresh: Vec<(u32, Vec<u64>, u64)> = Vec::new();
    let last = table.scan(stacks_sent, give_up, |id, frames, generation| {
        fresh.push((id, frames.to_vec(), generation));
    });
    let mut modules = MODULES.lock().unwrap_or_else(PoisonError::into_inner);
    for (_, frames, generation) in &fresh {
        modules.resolve_stack(frames, *generation);
    }
    for (i, m) in modules.list.iter().enumerate().skip(mods_sent) {
        emit(Definition::Module {
            id: u32::try_from(i + 1).unwrap_or(u32::MAX),
            base: m.base,
            size: m.size,
            path: &m.path,
            identity: &m.identity,
        });
    }
    let mods = modules.list.len();
    drop(modules);
    for (id, frames, _) in &fresh {
        emit(Definition::Callstack { id: *id, frames });
    }
    ((mods as u64) << 32) | u64::from(last)
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn stacks_are_deduplicated_and_journaled_in_order() {
        let t = StackTable::new(64, 16, 64);
        let a = t.intern(&[1, 2, 3]);
        let b = t.intern(&[4, 5]);
        assert_eq!((a, b), (1, 2));
        assert_eq!(t.intern(&[1, 2, 3]), 1, "повтор — тот же id");
        assert_eq!(t.intern(&[]), 0);
        let mut seen = Vec::new();
        let last = t.scan(0, |_| false, |id, f, _| seen.push((id, f.to_vec())));
        assert_eq!(last, 2);
        assert_eq!(seen, [(1, vec![1, 2, 3]), (2, vec![4, 5])]);
        assert_eq!(t.scan(2, |_| false, |_, _, _| panic!("нового нет")), 2);
    }

    #[test]
    fn full_arena_skips_without_blocking_the_journal() {
        let t = StackTable::new(64, 16, 4);
        assert_eq!(t.intern(&[1, 2, 3]), 1);
        assert_eq!(t.intern(&[7, 8]), 0, "арена полна");
        // Место арены не возвращается (счётчик без отката): дальше — тоже
        // без стеков, но и без блокировок.
        assert_eq!(t.intern(&[9]), 0);
        assert_eq!(t.intern(&[1, 2, 3]), 1, "заведённый стек находится");
        let mut ids = Vec::new();
        // Пропущенный id 2 журнал проходит; стек [9] id не получил
        // (таблица полна — слот не захвачен).
        assert_eq!(t.scan(0, |_| false, |id, _, _| ids.push(id)), 2);
        assert_eq!(ids, [1]);
        assert_eq!(t.dropped(), 2);
        assert!(t.is_full());
    }

    /// Поток убит между выдачей id и публикацией: журнал не встаёт
    /// навсегда — после отказа ждать (`give_up`) запись пропущена, а
    /// опоздавший публикатор отдаёт событию «без стека».
    #[test]
    fn abandoned_entry_does_not_stall_the_journal() {
        let t = StackTable::new(64, 16, 64);
        // «Убитый» поток: id 1 выдан, запись не опубликована.
        let dead = t.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        assert_eq!(dead, 1);
        assert_eq!(t.intern(&[4, 5]), 2);
        let mut ids = Vec::new();
        assert_eq!(t.scan(0, |_| false, |id, _, _| ids.push(id)), 0, "ждёт");
        assert!(ids.is_empty());
        assert_eq!(t.scan(0, |id| id == 1, |id, _, _| ids.push(id)), 2);
        assert_eq!(ids, [2]);
        assert_eq!(t.abandoned(), 1);
        // Опоздавший публикатор той же записи: его CAS `0 → запись` не
        // проходит — запись остаётся пропущенной.
        assert_eq!(t.entries[1].load(Ordering::Relaxed), SKIPPED);
    }

    /// Переполнение (id кончились): новые стеки не захватывают слоты —
    /// проба кончается на первом пустом, `intern` остаётся `O(1)`.
    /// Раньше каждый новый стек после переполнения захватывал слот: через
    /// число слотов попыток таблица забита, и каждый `intern` проходил её всю.
    #[test]
    fn overflowed_table_does_not_fill_its_slots() {
        let t = StackTable::new(1024, 16, 1 << 16);
        for k in 0..16u64 {
            assert_eq!(t.intern(&[k + 1, 7]), (k + 1) as u32);
        }
        assert!(!t.is_full());
        let mut worst = 0;
        for k in 0..100_000u64 {
            let (id, probes) = t.intern_probed(&[k + 1000, 9]);
            assert_eq!(id, 0, "таблица полна");
            worst = worst.max(probes);
        }
        assert!(t.is_full());
        let claimed = t
            .keys
            .iter()
            .filter(|k| k.load(Ordering::Relaxed) != 0)
            .count();
        // 16 стеков и один стек, открывший переполнение.
        assert_eq!(claimed, 17, "слоты после переполнения не захватываются");
        assert!(worst <= claimed + 1, "проба — до первого пустого: {worst}");
        // Заведённые стеки по-прежнему находятся.
        for k in 0..16u64 {
            assert_eq!(t.intern(&[k + 1, 7]), (k + 1) as u32);
        }
    }

    /// Процессная таблица (реальных размеров) после переполнения: время
    /// `intern` нового стека — как у пустой (раньше — сотни микросекунд на
    /// забитой таблице).
    #[test]
    fn overflowed_full_size_table_interns_in_constant_time() {
        let t = StackTable::with_config(StackTableConfig::DEFAULT);
        let slots = t.keys.len() as u64;
        for k in 0..u64::from(DEFAULT_MAX_STACKS) {
            assert_ne!(t.intern(&[k + 1, 3]), 0);
        }
        let mut worst = 0;
        let started = Instant::now();
        let n = 2 * slots;
        for k in 0..n {
            let (id, probes) = t.intern_probed(&[k + (1 << 40), 5]);
            assert_eq!(id, 0);
            worst = worst.max(probes);
        }
        let per = started.elapsed() / u32::try_from(n).unwrap();
        // Заполнено не больше половины слотов (+1): пробы — кластеры
        // линейной адресации при заполнении 1/2 (десятки слотов), а не
        // вся таблица (2^18).
        assert!(worst < 1024, "самая длинная проба: {worst}");
        eprintln!("intern после переполнения: {per:?}, проба ≤ {worst}");
    }

    /// Стек из `depth` адресов, различимый по `k`.
    fn stack_of(k: u64, depth: u64) -> Vec<u64> {
        (0..depth).map(|i| (k << 16) | (i + 1)).collect()
    }

    /// Арена растёт кусками: за прежний предел (2^21 адресов) и дальше, без
    /// потерь; каждый стек читается целиком, в том числе лежащие у границ
    /// кусков (стек не рвётся между кусками).
    #[test]
    fn arena_grows_past_the_old_limit_without_tearing_stacks() {
        let frames = 5 * SEGMENT_FRAMES;
        let t = StackTable::new(1 << 16, 1 << 15, frames);
        assert_eq!(t.arena_segments(), 0, "память — по мере роста");
        let mut ids = Vec::new();
        let mut k = 0u64;
        // 2^21 + запас адресов стеками по 200..255 адресов.
        while t.frames_used() < (1 << 21) + (1 << 19) {
            let depth = 200 + k % 56;
            let id = t.intern(&stack_of(k, depth));
            assert_ne!(id, 0, "стек {k}");
            ids.push((id, k, depth));
            k += 1;
        }
        assert_eq!(t.dropped(), 0);
        assert!(!t.is_full());
        assert!(t.arena_segments() >= 3, "{}", t.arena_segments());
        let mut buf = Vec::new();
        for &(id, k, depth) in &ids {
            assert!(t.read(id, &mut buf));
            assert_eq!(buf, stack_of(k, depth), "стек {k} цел");
            assert_eq!(t.intern(&stack_of(k, depth)), id, "повтор — тот же id");
        }
    }

    /// Предел арены ([`StackTableConfig::max_frames`]) держится: за ним
    /// стеки без id, счёт `dropped`, журнал не встаёт.
    #[test]
    fn configured_arena_limit_is_enforced() {
        let t = StackTable::with_config(StackTableConfig {
            max_stacks: 1 << 12,
            max_frames: 1 << 12,
        });
        let mut ok = 0;
        for k in 0..100u64 {
            if t.intern(&stack_of(k, 100)) != 0 {
                ok += 1;
            }
        }
        assert!((1..=41).contains(&ok), "поместилось {ok}");
        assert!(t.is_full());
        assert!(t.dropped() > 0);
        assert!(t.frames_used() <= t.max_frames());
        let mut seen = 0;
        t.scan(0, |_| false, |_, _, _| seen += 1);
        assert_eq!(seen, ok, "журнал отдаёт заведённые");
    }

    /// Рост арены при гонке потоков: каждый стек читается целиком тем id,
    /// что вернул `intern`.
    #[test]
    fn concurrent_growth_keeps_every_stack_whole() {
        use std::sync::Arc;
        let t = Arc::new(StackTable::new(1 << 17, 1 << 16, 4 * SEGMENT_FRAMES));
        let workers: Vec<_> = (0..8u64)
            .map(|w| {
                let t = Arc::clone(&t);
                std::thread::spawn(move || {
                    (0..1500u64)
                        .map(|i| {
                            let k = w * 10_000 + i;
                            (t.intern(&stack_of(k, 255)), k)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut buf = Vec::new();
        for w in workers {
            for (id, k) in w.join().unwrap() {
                assert_ne!(id, 0, "стек {k}");
                assert!(t.read(id, &mut buf));
                assert_eq!(buf, stack_of(k, 255));
            }
        }
        assert!(t.frames_used() > 2 * SEGMENT_FRAMES as u64);
        assert_eq!(t.dropped(), 0);
    }

    #[test]
    fn colliding_hashes_are_told_apart_by_frames() {
        // Узкая таблица: много проб по кругу, стеки различаются.
        let t = StackTable::new(8, 4, 64);
        let ids: Vec<u32> = (0..4u64).map(|k| t.intern(&[k, k + 100])).collect();
        assert_eq!(ids, [1, 2, 3, 4]);
        for k in 0..4u64 {
            assert_eq!(t.intern(&[k, k + 100]), ids[k as usize]);
        }
    }
}

/// Модель loom: два потока заводят один и тот же стек (и разные), третий
/// читает журнал. Один стек — один id (или 0 у проигравшего гонку первой
/// публикации — событие без стека, не чужой id); журнал отдаёт только
/// опубликованные стеки с их адресами и не встаёт на пропущенных.
///
/// ```text
/// RUSTFLAGS="--cfg loom" cargo test -p prof-stack --lib --release loom_model
/// ```
#[cfg(all(test, loom))]
mod loom_model {
    use super::StackTable;
    use loom::sync::Arc;
    use loom::thread;

    #[test]
    fn one_stack_one_id_and_the_journal_sees_whole_stacks() {
        loom::model(|| {
            let t = Arc::new(StackTable::new(4, 3, 8));
            let a = {
                let t = Arc::clone(&t);
                thread::spawn(move || (t.intern(&[1, 2]), t.intern(&[5])))
            };
            let b = {
                let t = Arc::clone(&t);
                thread::spawn(move || t.intern(&[1, 2]))
            };
            let reader = {
                let t = Arc::clone(&t);
                thread::spawn(move || {
                    let mut seen = Vec::new();
                    t.scan(0, |_| false, |id, f, _| seen.push((id, f.to_vec())));
                    seen
                })
            };
            let (a12, a5) = a.join().unwrap();
            let b12 = b.join().unwrap();
            let seen = reader.join().unwrap();
            // Один стек — не два разных id.
            assert!(a12 == b12 || a12 == 0 || b12 == 0, "{a12} {b12}");
            let id12 = a12.max(b12);
            assert_ne!(id12, 0, "кто-то опубликовал");
            assert_ne!(a5, id12);
            // Журнал: целые стеки своих id, по порядку.
            for (id, frames) in &seen {
                if *id == id12 {
                    assert_eq!(frames, &[1, 2]);
                } else {
                    assert_eq!(frames, &[5]);
                }
            }
            assert!(seen.windows(2).all(|w| w[0].0 < w[1].0));
            // После всех — полный журнал.
            let mut all = Vec::new();
            t.scan(0, |_| false, |id, _, _| all.push(id));
            assert_eq!(all.len(), 2);
        });
    }
}
