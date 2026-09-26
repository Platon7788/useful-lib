//! Приоритет служебных потоков профайлера.
//!
//! Коллектор prof-core (поток `prof-collector` и рабочие слива) спит, пока
//! нет данных, а когда они идут — его работа не терпит отставания: кольца
//! потоков-писателей переполняются, события теряются. На машине, где
//! писателей больше, чем ядер, планировщик делит время поровну, и
//! коллектор получает долю одного писателя. [`raise_current_thread`]
//! поднимает приоритет текущего потока на ступень выше обычного: в
//! простое это ничего не стоит (поток спит), под нагрузкой коллектор
//! вытесняет писателей ровно на время перекодирования.
//!
//! Windows — `SetThreadPriority(GetCurrentThread(), ABOVE_NORMAL)`. Другие
//! системы — ничего (повысить приоритет без прав там нельзя): `false`.

/// Поднять приоритет текущего потока на ступень выше обычного. `false` —
/// не поднят (не Windows или отказ ОС).
#[must_use]
pub fn raise_current_thread() -> bool {
    #[cfg(all(windows, not(loom)))]
    {
        windows::raise()
    }
    #[cfg(not(all(windows, not(loom))))]
    {
        false
    }
}

#[cfg(all(windows, not(loom)))]
mod windows {
    use std::ffi::c_void;

    /// `THREAD_PRIORITY_ABOVE_NORMAL`.
    const ABOVE_NORMAL: i32 = 1;
    /// Псевдодескриптор текущего потока (`GetCurrentThread()` возвращает
    /// именно его: `(HANDLE)-2`, закрывать не нужно).
    const CURRENT_THREAD: isize = -2;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// `BOOL SetThreadPriority(HANDLE hThread, int nPriority)`.
        fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
    }

    pub(super) fn raise() -> bool {
        // SAFETY: псевдодескриптор текущего потока всегда действителен и
        // не закрывается; приоритет — документированная константа. Функция
        // не трогает память вызывающего, ошибку сообщает нулём.
        let ok = unsafe { SetThreadPriority(CURRENT_THREAD as *mut c_void, ABOVE_NORMAL) };
        ok != 0
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    #[test]
    fn raises_on_windows() {
        let raised = std::thread::spawn(super::raise_current_thread)
            .join()
            .expect("поток");
        assert_eq!(raised, cfg!(windows));
    }
}
