//! Стеки выделений: калибровка пропуска кадров аллокатора и захват стека
//! для ручного учёта пулов. Раскрутка, таблица стеков процесса (общая с
//! зонами prof-core) и журнал определений — в `prof-stack`.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use prof_core::mem::CallstackId;

/// Кадров аллокатора над кадром, вызвавшим выделение (калибровка).
static SKIP: AtomicU32 = AtomicU32::new(0);
/// Калибровка выполнена (`SKIP` верен).
static CALIBRATED: AtomicU32 = AtomicU32::new(0);
/// Поток, идущий калибровкой (`current_thread_id`; 0 — никто).
static CALIBRATING: AtomicU32 = AtomicU32::new(0);
/// Сырой стек калибровочного выделения (пишет вложенный хук — без
/// выделений и блокировок: он внутри аллокатора).
static CALIB_FRAMES: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
static CALIB_LEN: AtomicU32 = AtomicU32::new(0);

/// Пропуск кадров аллокатора для захвата стека выделения.
#[inline]
pub(crate) fn skip() -> u32 {
    SKIP.load(Ordering::Relaxed)
}

/// Калибровка выполнена: пропуск кадров.
pub(crate) fn calibrated() -> Option<u32> {
    (CALIBRATED.load(Ordering::Acquire) != 0).then(skip)
}

/// Текущий поток идёт калибровкой (вложенный хук сохраняет стек).
#[inline]
pub(crate) fn calibrating_here() -> bool {
    let t = CALIBRATING.load(Ordering::Relaxed);
    t != 0 && t == prof_core::current_thread_id()
}

/// Вложенный хук калибровки: сохранить сырой стек (без выделений).
pub(crate) fn store_calibration(frames: &[u64]) {
    let n = frames.len().min(CALIB_FRAMES.len());
    for (slot, &f) in CALIB_FRAMES.iter().zip(&frames[..n]) {
        slot.store(f, Ordering::Relaxed);
    }
    CALIB_LEN.store(n as u32, Ordering::Release);
}

/// Попыток калибровки было.
static CALIB_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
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
    if CALIB_ATTEMPTS.fetch_add(1, Ordering::Relaxed) >= CALIB_MAX_ATTEMPTS {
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
    if !prof_stack::SUPPORTED {
        return false;
    }
    let me = prof_core::current_thread_id();
    if CALIBRATING
        .compare_exchange(0, me, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    CALIB_LEN.store(0, Ordering::Relaxed);
    let here = calibration_alloc();
    CALIBRATING.store(0, Ordering::Release);
    let n = CALIB_LEN.load(Ordering::Acquire) as usize;
    let frames: Vec<u64> = CALIB_FRAMES[..n]
        .iter()
        .map(|f| f.load(Ordering::Relaxed))
        .collect();
    let target = prof_stack::function_start(here);
    let found = target.and_then(|target| {
        frames
            .iter()
            .position(|&f| prof_stack::function_start(f) == Some(target))
    });
    match found.and_then(|i| u32::try_from(i).ok()) {
        Some(i) => {
            SKIP.store(i, Ordering::Relaxed);
            CALIBRATED.store(1, Ordering::Release);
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
    prof_stack::capture(0, &mut here);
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
    // Предел `MAX_FRAMES` ставит сам захват.
    let depth = depth.min(buf.len());
    // Пропустить эту функцию и `callstack` (оба не встраиваются): первый
    // кадр — вызвавший `callstack`.
    let n = prof_stack::capture(2, &mut buf[..depth]);
    CallstackId(prof_stack::table().intern(&buf[..n]))
}
