//! Асимметричный барьер памяти: «лёгкая» половина на горячем пути
//! производителя и «тяжёлая» — у потребителя, который собирается уснуть.
//!
//! # Зачем
//!
//! Событийный коллектор prof-core спит без таймера, пока в кольцах нет
//! данных, а будит его первый писатель после сна. Это схема Деккера:
//!
//! ```text
//! потребитель                         производитель
//! S: слово |= «спит» (SeqCst)          W: голова кольца = h (Release)
//! H: барьер                            L: барьер; читать слово
//! R: читать головы колец               если «спит» — снять и разбудить
//! пусто — спать
//! ```
//!
//! Потерянное пробуждение — исход «R не видит W **и** L не видит S». В
//! модели памяти C11 его исключают только два `SeqCst`-барьера (или
//! `SeqCst`-операции) по обе стороны: на x86 барьер производителя — это
//! `mfence`/`lock`-инструкция, 5–8 нс на **каждое** событие — треть цены
//! зоны. Асимметричный барьер переносит всю цену на редкую сторону:
//!
//! * [`light`] производителя — только барьер компилятора (ноль инструкций):
//!   порядок W → L в машинном коде сохранён, процессор может отложить W в
//!   буфере записи;
//! * [`heavy`] потребителя — системный вызов, который заставляет **каждый**
//!   процессор, исполняющий потоки процесса, выполнить сериализующее
//!   событие (межпроцессорное прерывание): Windows —
//!   `NtFlushProcessWriteBuffers` (ntdll, прямая линковка — как в xshm,
//!   без kernel32), Linux — `membarrier(PRIVATE_EXPEDITED)`.
//!
//! Гарантия пары (та же, что у `folly::asymmetricHeavyBarrier`, .NET GC и
//! `liburcu`): для любой пары «[`light`] в потоке A — [`heavy`] в потоке
//! B» выполнение эквивалентно тому, будто на месте обоих стоял
//! `fence(SeqCst)`. Значит, исход «оба чтения промахнулись» невозможен —
//! ровно как в модели с двумя `SeqCst`-барьерами; её и проверяет loom
//! (под `--cfg loom` обе половины — `fence(SeqCst)`).
//!
//! Цена [`heavy`] — единицы микросекунд (прерывание процессоров,
//! исполняющих потоки процесса); зовётся один раз на переход в сон, не на
//! событие.
//!
//! # Где барьера нет
//!
//! * Цели кроме Windows и Linux: [`ASYMMETRIC`] = `false`, [`light`] —
//!   настоящий `fence(SeqCst)` (корректно, но дороже), [`heavy`] — тоже.
//! * Linux без `membarrier` (ядро < 4.14, запрет seccomp): [`heavy`]
//!   возвращает `false` — вызывающий обязан не спать без таймера (prof-core
//!   тогда опрашивает кольца, как раньше).

#[cfg(loom)]
use loom::sync::atomic::{Ordering, fence};
#[cfg(not(loom))]
use std::sync::atomic::{Ordering, compiler_fence, fence};

/// Есть ли на этой цели дешёвая [`light`] (барьер компилятора) в паре с
/// системным [`heavy`].
pub const ASYMMETRIC: bool = cfg!(all(not(loom), any(windows, target_os = "linux")));

/// Лёгкая половина (горячий путь производителя): между записью данных и
/// чтением слова состояния.
#[inline(always)]
pub fn light() {
    #[cfg(loom)]
    fence(Ordering::SeqCst);
    #[cfg(all(not(loom), any(windows, target_os = "linux")))]
    compiler_fence(Ordering::SeqCst);
    #[cfg(all(not(loom), not(any(windows, target_os = "linux"))))]
    fence(Ordering::SeqCst);
}

/// Тяжёлая половина (потребитель перед сном): после записи «спит» и до
/// проверки колец. `false` — системный барьер недоступен: пара с [`light`]
/// не гарантирована, спать без таймера нельзя.
#[must_use]
pub fn heavy() -> bool {
    #[cfg(loom)]
    {
        fence(Ordering::SeqCst);
        true
    }
    #[cfg(all(not(loom), windows))]
    {
        fence(Ordering::SeqCst);
        win::flush_process_write_buffers();
        true
    }
    #[cfg(all(not(loom), target_os = "linux"))]
    {
        fence(Ordering::SeqCst);
        linux::membarrier()
    }
    #[cfg(all(not(loom), not(any(windows, target_os = "linux"))))]
    {
        fence(Ordering::SeqCst);
        true
    }
}

#[cfg(all(not(loom), windows))]
mod win {
    // Прямая линковка с ntdll (как весь NT-слой xshm): без kernel32 и без
    // зависимости от номеров системных вызовов — стабильный экспорт.
    #[link(name = "ntdll")]
    unsafe extern "system" {
        /// `NtFlushProcessWriteBuffers` (ntdll, Windows Vista+): сбрасывает
        /// буферы записи всех процессоров, исполняющих потоки процесса
        /// (межпроцессорное прерывание). kernel32 `FlushProcessWriteBuffers`
        /// — переходник к ней. Аргументов нет; возвращает `NTSTATUS`
        /// (всегда `STATUS_SUCCESS`).
        fn NtFlushProcessWriteBuffers() -> i32;
    }

    pub(super) fn flush_process_write_buffers() {
        // SAFETY: функция без аргументов, не трогает память вызывающего и не
        // может завершиться ошибкой (ядро всегда возвращает
        // STATUS_SUCCESS). Объявление совпадает с `ntddk`/phnt
        // (`NTSTATUS NTAPI NtFlushProcessWriteBuffers(VOID)`; `system` =
        // `stdcall` на x86 и обычный вызов на x64/ARM64).
        let status = unsafe { NtFlushProcessWriteBuffers() };
        debug_assert!(status >= 0, "NtFlushProcessWriteBuffers: {status:#x}");
    }
}

#[cfg(all(not(loom), target_os = "linux"))]
mod linux {
    use std::sync::atomic::{AtomicU8, Ordering};

    /// `membarrier(2)`: команды из `linux/membarrier.h`.
    const CMD_GLOBAL: libc::c_int = 1;
    const CMD_PRIVATE_EXPEDITED: libc::c_int = 1 << 3;
    const CMD_REGISTER_PRIVATE_EXPEDITED: libc::c_int = 1 << 4;

    /// 0 — не пробовали, 1 — `PRIVATE_EXPEDITED`, 2 — `GLOBAL`, 3 — нет.
    static MODE: AtomicU8 = AtomicU8::new(0);

    fn call(cmd: libc::c_int) -> bool {
        let flags: libc::c_uint = 0;
        let cpu_id: libc::c_int = 0;
        // SAFETY: `membarrier(cmd, flags = 0, cpu_id = 0)` — системный вызов
        // без указателей: память процесса он не читает и не пишет, ошибка
        // возвращается кодом (-1, errno), а не сигналом.
        let r = unsafe { libc::syscall(libc::SYS_membarrier, cmd, flags, cpu_id) };
        r == 0
    }

    pub(super) fn membarrier() -> bool {
        let mode = match MODE.load(Ordering::Relaxed) {
            0 => {
                // Регистрация — один раз на процесс (повтор безвреден).
                let mode = if call(CMD_REGISTER_PRIVATE_EXPEDITED) {
                    1
                } else if call(CMD_GLOBAL) {
                    2
                } else {
                    3
                };
                MODE.store(mode, Ordering::Relaxed);
                mode
            }
            m => m,
        };
        match mode {
            1 => call(CMD_PRIVATE_EXPEDITED),
            2 => call(CMD_GLOBAL),
            _ => false,
        }
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    // miri не исполняет внешние функции ОС.
    #[cfg_attr(miri, ignore)]
    fn heavy_barrier_works_on_supported_targets() {
        // Windows — всегда; Linux — на ядрах с `membarrier` (CI — да).
        if cfg!(windows) {
            assert!(heavy());
        } else {
            let _ = heavy();
        }
        light();
    }
}
