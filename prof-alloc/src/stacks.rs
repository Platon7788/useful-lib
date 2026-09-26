//! Стеки выделений: таблица дедупликации без блокировок и выделений на
//! горячем пути, калибровка пропуска кадров аллокатора, журнал
//! определений (`DefCallstack`, `DefModule`) для коллектора prof-core.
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
//! выделяется один раз, при включении стеков, а не на горячем пути.
//!
//! Журнал определений — сами записи по id: коллектор (поток «тихий»)
//! читает их по порядку до первой неопубликованной и отдаёт prof-core
//! (`DefSource`), модули адресов — по требованию (`sys::module_of`).
//! Запись, не опубликованная дольше [`GIVE_UP`] при опубликованных
//! следующих (поток убит между выдачей id и публикацией), журнал
//! помечает пропущенной (CAS `0 → пропуск`) и идёт дальше; опоздавший
//! публикатор это видит (его CAS не проходит) и отдаёт событию «без
//! стека» — id без определения в событиях не появляется.
//!
//! Модули различаются по базе **и** пути: поколение загрузчика
//! (`sys::module_generation`) сбрасывает кэш диапазонов, и модуль,
//! загруженный по базе выгруженного, получает новый id.

use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use prof_core::mem::{CallstackId, DefSource, Definition, MAX_CALLSTACK_FRAMES};

use crate::atomics::{AtomicU32, AtomicU64, Ordering};
use crate::sys;

/// Слотов ключей (степень двойки): не больше половины заполняется.
const SLOTS: usize = 1 << 18;
/// Стеков не больше.
const MAX_STACKS: usize = SLOTS / 2;
/// Адресов в арене не больше (16 МиБ).
const MAX_FRAMES: usize = 1 << 21;
/// Запись id: стек не поместился (арена полна) — пропускается.
const SKIPPED: u64 = u64::MAX;
/// Id в слоте: стек не поместился — не пишется.
const FULL: u32 = u32::MAX;
/// Запись, не опубликованная так долго при опубликованных следующих, —
/// брошена (поток убит посреди публикации): журнал её пропускает.
pub(crate) const GIVE_UP: Duration = Duration::from_secs(1);

/// Таблица стеков (см. модуль).
pub(crate) struct StackTable {
    keys: Box<[AtomicU64]>,
    ids: Box<[AtomicU32]>,
    /// По id: `смещение << 8 | длина`; 0 — ещё не опубликована.
    entries: Box<[AtomicU64]>,
    frames: Box<[AtomicU64]>,
    next_id: AtomicU32,
    next_frame: AtomicU64,
    dropped: AtomicU64,
    /// Записей брошено (журнал пропустил неопубликованную).
    abandoned: AtomicU64,
}

fn atomics64(n: usize) -> Box<[AtomicU64]> {
    (0..n).map(|_| AtomicU64::new(0)).collect()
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

impl StackTable {
    /// Пустая таблица на `slots` ключей (степень двойки), `stacks`
    /// стеков и `frames` адресов.
    pub(crate) fn new(slots: usize, stacks: usize, frames: usize) -> Self {
        debug_assert!(slots.is_power_of_two());
        Self {
            keys: atomics64(slots),
            ids: (0..slots).map(|_| AtomicU32::new(0)).collect(),
            entries: atomics64(stacks + 1),
            frames: atomics64(frames),
            next_id: AtomicU32::new(0),
            next_frame: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            abandoned: AtomicU64::new(0),
        }
    }

    /// Id стека `frames` (завести, если нового). 0 — без стека (пусто,
    /// таблица полна, стек публикуется другим потоком прямо сейчас).
    pub(crate) fn intern(&self, frames: &[u64]) -> u32 {
        if frames.is_empty() || frames.len() > MAX_CALLSTACK_FRAMES {
            return 0;
        }
        let h = hash(frames);
        let mask = self.keys.len() - 1;
        let mut i = (h as usize) & mask;
        for _ in 0..self.keys.len() {
            let mut k = self.keys[i].load(Ordering::Acquire);
            if k == 0 {
                match self.keys[i].compare_exchange(0, h, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return self.publish(i, frames),
                    Err(current) => k = current,
                }
            }
            if k == h {
                match self.ids[i].load(Ordering::Acquire) {
                    // Публикуется другим потоком / не поместился.
                    0 | FULL => return 0,
                    id if self.same(id, frames) => return id,
                    // Коллизия хеша — дальше.
                    _ => {}
                }
            }
            i = (i + 1) & mask;
        }
        self.dropped.fetch_add(1, Ordering::Relaxed);
        0
    }

    /// Записать стек в слот `slot` (ключ уже наш).
    fn publish(&self, slot: usize, frames: &[u64]) -> u32 {
        let id = self
            .next_id
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        let Some(entry) = self.entries.get(id as usize) else {
            self.ids[slot].store(FULL, Ordering::Release);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return 0;
        };
        let n = frames.len() as u64;
        let off = self.next_frame.fetch_add(n, Ordering::Relaxed);
        if off + n > self.frames.len() as u64 {
            // Арена полна: запись помечена пропущенной — читатель журнала
            // не встанет на ней.
            entry.store(SKIPPED, Ordering::Release);
            self.ids[slot].store(FULL, Ordering::Release);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return 0;
        }
        for (k, &f) in frames.iter().enumerate() {
            self.frames[off as usize + k].store(f, Ordering::Relaxed);
        }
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
                .all(|(k, &f)| self.frames[(off as usize) + k].load(Ordering::Relaxed) == f)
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

    /// Адреса стека `id` в `out` (очищается). `false` — нет такого.
    pub(crate) fn read(&self, id: u32, out: &mut Vec<u64>) -> bool {
        out.clear();
        let Some(e) = self.entry(id) else {
            return false;
        };
        let (off, n) = (e >> 8, e & 0xFF);
        out.extend((0..n).map(|k| self.frames[(off + k) as usize].load(Ordering::Relaxed)));
        true
    }

    /// Стеков заведено (с неопубликованными).
    pub(crate) fn len(&self) -> u32 {
        self.next_id
            .load(Ordering::Relaxed)
            .min(u32::try_from(self.entries.len() - 1).unwrap_or(u32::MAX))
    }

    /// Адресов в арене.
    pub(crate) fn frames_used(&self) -> u64 {
        self.next_frame
            .load(Ordering::Relaxed)
            .min(self.frames.len() as u64)
    }

    /// Стеков не записано (таблица или арена полна).
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Записей журнала брошено (не опубликованы — поток убит).
    pub(crate) fn abandoned(&self) -> u64 {
        self.abandoned.load(Ordering::Relaxed)
    }

    /// Журнал: опубликованные стеки с id после `from` по порядку до
    /// первого неопубликованного — `f(id, адреса)` (пропущенные — без
    /// вызова). Неопубликованную запись, за которой уже заведены
    /// следующие, `give_up(id)` может объявить брошенной — журнал её
    /// пропускает. Возвращает последний пройденный id.
    pub(crate) fn scan(
        &self,
        from: u32,
        mut give_up: impl FnMut(u32) -> bool,
        mut f: impl FnMut(u32, &[u64]),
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
                        f(id, &buf);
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

// ── Процессная таблица и калибровка ────────────────────────────────────

static TABLE: OnceLock<StackTable> = OnceLock::new();

/// Таблица стеков процесса (заводится при включении стеков).
pub(crate) fn table() -> &'static StackTable {
    TABLE.get_or_init(|| StackTable::new(SLOTS, MAX_STACKS, MAX_FRAMES))
}

/// Таблица, если уже заведена.
pub(crate) fn table_if_ready() -> Option<&'static StackTable> {
    TABLE.get()
}

// Калибровка — вне модели loom: обычные атомики процесса.
use std::sync::atomic::{AtomicU32 as StdU32, AtomicU64 as StdU64, Ordering as StdOrdering};

/// Кадров аллокатора над кадром, вызвавшим выделение (калибровка).
static SKIP: StdU32 = StdU32::new(0);
/// Калибровка выполнена (`SKIP` верен).
static CALIBRATED: StdU32 = StdU32::new(0);
/// Поток, идущий калибровкой (`current_thread_id`; 0 — никто).
static CALIBRATING: StdU32 = StdU32::new(0);
/// Сырой стек калибровочного выделения (пишет вложенный хук — без
/// выделений и блокировок: он внутри аллокатора).
static CALIB_FRAMES: [StdU64; 64] = [const { StdU64::new(0) }; 64];
static CALIB_LEN: StdU32 = StdU32::new(0);

/// Пропуск кадров аллокатора для захвата стека выделения.
#[inline]
pub(crate) fn skip() -> u32 {
    SKIP.load(StdOrdering::Relaxed)
}

/// Калибровка выполнена: пропуск кадров.
pub(crate) fn calibrated() -> Option<u32> {
    (CALIBRATED.load(StdOrdering::Acquire) != 0).then(skip)
}

/// Текущий поток идёт калибровкой (вложенный хук сохраняет стек).
#[inline]
pub(crate) fn calibrating_here() -> bool {
    let t = CALIBRATING.load(StdOrdering::Relaxed);
    t != 0 && t == prof_core::current_thread_id()
}

/// Вложенный хук калибровки: сохранить сырой стек (без выделений).
pub(crate) fn store_calibration(frames: &[u64]) {
    let n = frames.len().min(CALIB_FRAMES.len());
    for (slot, &f) in CALIB_FRAMES.iter().zip(&frames[..n]) {
        slot.store(f, StdOrdering::Relaxed);
    }
    CALIB_LEN.store(n as u32, StdOrdering::Release);
}

/// Попыток калибровки было.
static CALIB_ATTEMPTS: StdU32 = StdU32::new(0);
/// Попыток калибровки не больше: не вышла (нет таблиц раскрутки, прямой
/// вызов хука мимо глобального аллокатора — бенч) — стеки с кадрами
/// аллокатора наверху, без цены на каждом захвате.
const CALIB_MAX_ATTEMPTS: u32 = 4;

/// Калибровка, если её ещё нет и попытки не исчерпаны (настройка
/// обёртки и захват стека — повтор, если прошлая не вышла: другой поток
/// шёл калибровкой, учёт выключился). Звать внутри хука.
pub(crate) fn calibrate_lazily() -> bool {
    if calibrated().is_some() {
        return true;
    }
    if CALIB_ATTEMPTS.fetch_add(1, StdOrdering::Relaxed) >= CALIB_MAX_ATTEMPTS {
        return false;
    }
    calibrate()
}

/// Откалибровать пропуск кадров: выделение из известной функции через
/// глобальный аллокатор; во вложенном хуке (поток «тихий») сохраняется
/// сырой стек, в нём ищется кадр этой функции (по границам функций из
/// таблиц раскрутки). Кадры над ним — машинерия аллокатора (хук,
/// `GlobalAlloc`, `__rust_alloc`), их и пропускает захват. Звать под
/// `prof_core::mem::quiet` при включённом учёте. `false` — не вышло
/// (нет таблиц раскрутки, учёт выключился): пропуск 0 — стеки с кадрами
/// аллокатора наверху.
pub(crate) fn calibrate() -> bool {
    if !sys::SUPPORTED {
        return false;
    }
    let me = prof_core::current_thread_id();
    if CALIBRATING
        .compare_exchange(0, me, StdOrdering::AcqRel, StdOrdering::Relaxed)
        .is_err()
    {
        return false;
    }
    CALIB_LEN.store(0, StdOrdering::Relaxed);
    let here = calibration_alloc();
    CALIBRATING.store(0, StdOrdering::Release);
    let n = CALIB_LEN.load(StdOrdering::Acquire) as usize;
    let frames: Vec<u64> = CALIB_FRAMES[..n]
        .iter()
        .map(|f| f.load(StdOrdering::Relaxed))
        .collect();
    let target = sys::function_start(here);
    let found = target.and_then(|target| {
        frames
            .iter()
            .position(|&f| sys::function_start(f) == Some(target))
    });
    match found.and_then(|i| u32::try_from(i).ok()) {
        Some(i) => {
            SKIP.store(i, StdOrdering::Relaxed);
            CALIBRATED.store(1, StdOrdering::Release);
            true
        }
        None => false,
    }
}

/// Выделение для калибровки: адрес внутри этой функции и выделение через
/// глобальный аллокатор самым коротким путём программы
/// (`std::alloc::alloc` → `__rust_alloc` → хук): пропускается ровно
/// машинерия аллокатора, первый кадр стека — тот, кто позвал
/// `alloc::alloc::alloc` (`RawVec`, `Box::new` или код программы).
#[inline(never)]
fn calibration_alloc() -> u64 {
    let mut here = [0u64; 1];
    sys::capture(0, &mut here);
    let layout = std::alloc::Layout::new::<[u64; 3]>();
    // SAFETY: размер макета ненулевой; блок сразу освобождается тем же
    // макетом (или не освобождается, если выделение не удалось).
    let p = unsafe { std::alloc::alloc(layout) };
    if !p.is_null() {
        std::hint::black_box(p);
        // SAFETY: `p` выделен выше этим же макетом и ещё не освобождён.
        unsafe { std::alloc::dealloc(p, layout) };
    }
    here[0]
}

/// Захватить стек вызывающего `callstack` (для ручного учёта пулов):
/// до `depth` кадров, дедупликация в таблице.
#[inline(never)]
pub(crate) fn capture_here(depth: usize) -> CallstackId {
    let mut buf = [0u64; 64];
    let depth = depth.min(sys::MAX_FRAMES).min(buf.len());
    // Пропустить эту функцию и `callstack` (оба не встраиваются): первый
    // кадр — вызвавший `callstack`.
    let n = sys::capture(2, &mut buf[..depth]);
    CallstackId(table().intern(&buf[..n]))
}

// ── Журнал определений ─────────────────────────────────────────────────

/// Модули, найденные для адресов стеков (коллектор).
struct Modules {
    /// Кэш диапазонов по адресу загрузки: `(база, размер, id)`; сброс —
    /// при смене поколения загрузчика.
    ranges: Vec<(u64, u64, u32)>,
    /// По id: база, размер, путь (для повторной отдачи с начала журнала).
    list: Vec<(u64, u64, String)>,
    /// Поколение загрузчика, при котором заполнен кэш диапазонов.
    generation: u64,
}

impl Modules {
    /// Модуль адреса (найти у ОС, если нового). Загрузка или выгрузка
    /// модулей (поколение) сбрасывает кэш диапазонов: модуль по базе
    /// выгруженного с другим путём или размером — новый id; тот же
    /// модуль — прежний id.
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
        let known = self
            .list
            .iter()
            .position(|(base, size, path)| *base == m.base && *size == m.size && *path == m.path);
        let id = match known {
            Some(k) => u32::try_from(k + 1).unwrap_or(u32::MAX),
            None => {
                self.list.push((m.base, m.size, m.path));
                u32::try_from(self.list.len()).unwrap_or(u32::MAX)
            }
        };
        // Прежний диапазон той же базы (выгруженный модуль) — заменить.
        self.ranges.retain(|r| r.0 != m.base);
        let at = self.ranges.partition_point(|r| r.0 <= m.base);
        self.ranges.insert(at, (m.base, m.size, id));
    }
}

static MODULES: Mutex<Modules> = Mutex::new(Modules {
    ranges: Vec::new(),
    list: Vec::new(),
    generation: 0,
});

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

/// Источник определений стеков и модулей для prof-core.
pub(crate) struct Stacks;

/// Экземпляр источника.
pub(crate) static STACKS: Stacks = Stacks;

impl DefSource for Stacks {
    /// Позиция — `модулей отдано << 32 | последний отданный id стека`.
    fn definitions(&self, from: u64, emit: &mut dyn FnMut(Definition<'_>)) -> u64 {
        let Some(table) = table_if_ready() else {
            return from;
        };
        let (mods_sent, stacks_sent) = ((from >> 32) as usize, from as u32);
        // Новые стеки и модули их адресов (модули — раньше стеков).
        let mut fresh: Vec<(u32, Vec<u64>)> = Vec::new();
        let last = table.scan(stacks_sent, give_up, |id, frames| {
            fresh.push((id, frames.to_vec()));
        });
        let mut modules = MODULES.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, frames) in &fresh {
            for &f in frames {
                modules.resolve(f);
            }
        }
        for (i, (base, size, path)) in modules.list.iter().enumerate().skip(mods_sent) {
            emit(Definition::Module {
                id: u32::try_from(i + 1).unwrap_or(u32::MAX),
                base: *base,
                size: *size,
                path,
            });
        }
        let mods = modules.list.len();
        drop(modules);
        for (id, frames) in &fresh {
            emit(Definition::Callstack { id: *id, frames });
        }
        ((mods as u64) << 32) | u64::from(last)
    }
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
        let last = t.scan(0, |_| false, |id, f| seen.push((id, f.to_vec())));
        assert_eq!(last, 2);
        assert_eq!(seen, [(1, vec![1, 2, 3]), (2, vec![4, 5])]);
        assert_eq!(t.scan(2, |_| false, |_, _| panic!("нового нет")), 2);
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
        // Пропущенные id 2 и 3 журнал проходит, не вставая на них.
        assert_eq!(t.scan(0, |_| false, |id, _| ids.push(id)), 3);
        assert_eq!(ids, [1]);
        assert_eq!(t.dropped(), 2);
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
        assert_eq!(t.scan(0, |_| false, |id, _| ids.push(id)), 0, "ждёт");
        assert!(ids.is_empty());
        assert_eq!(t.scan(0, |id| id == 1, |id, _| ids.push(id)), 2);
        assert_eq!(ids, [2]);
        assert_eq!(t.abandoned(), 1);
        // Опоздавший публикатор той же записи: его CAS `0 → запись` не
        // проходит — запись остаётся пропущенной.
        assert_eq!(t.entries[1].load(Ordering::Relaxed), SKIPPED);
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
/// RUSTFLAGS="--cfg loom" cargo test -p prof-alloc --lib --release loom_model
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
                    t.scan(0, |_| false, |id, f| seen.push((id, f.to_vec())));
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
            t.scan(0, |_| false, |id, _| all.push(id));
            assert_eq!(all.len(), 2);
        });
    }
}
