//! Чтение счётчика тактов (TSC): `rdtsc`, а где важен порядок с чтениями
//! памяти, — `rdtscp` (`now_ordered`).
//!
//! Значения совпадают с `quanta::Clock::raw()` (prof-core, фича `tsc`):
//! `quanta` на x86-64 читает тот же `_rdtsc`, поэтому калибровка тиков
//! профайлера (`StreamInfo::ns_per_tick`) подходит и сюда. Решение «TSC
//! инвариантен и годится» принимает prof-core; здесь только чтение.
//!
//! Вне x86-64 и под miri (интерпретатор не исполняет `rdtsc`) — запасные
//! монотонные наносекунды от первого вызова ([`NATIVE`] = `false`);
//! prof-core тогда отдаёт полосе свои часы ([`crate::lane::Clock::Func`]).

/// `true` — [`now`] читает настоящий TSC (x86-64, не miri).
pub const NATIVE: bool = cfg!(all(target_arch = "x86_64", not(miri)));

/// Сырые тики TSC.
#[inline(always)]
#[must_use]
pub fn now() -> u64 {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        // SAFETY: у `_rdtsc` нет предусловий по памяти и аргументам — она
        // только читает счётчик в EDX:EAX. Инструкция входит в базовый
        // набор x86-64 (CPUID.01H:EDX.TSC = 1 на любом x86-64), `unsafe` у
        // интринсика исторический. Единственный отказ — CR4.TSD = 1 (ОС
        // запретила `rdtsc` в user-mode): тогда #GP и аварийное завершение,
        // а не UB; Windows, Linux и macOS этот бит не ставят.
        unsafe { core::arch::x86_64::_rdtsc() }
    }
    #[cfg(not(all(target_arch = "x86_64", not(miri))))]
    {
        fallback()
    }
}

/// Сырые тики TSC, прочитанные **после** завершения всех предыдущих
/// чтений памяти этого потока. Шкала та же, что у [`now`].
///
/// Нужны событиям, чей порядок между потоками восстанавливается по
/// времени (учёт памяти, захват блокировки): поток получил адрес от
/// другого потока и пишет его освобождение. [`now`] процессор вправе
/// исполнить раньше, чем завершится чтение, принёсшее адрес, и
/// освобождение получает время раньше выделения. Так же захват получает
/// время раньше чужого отпускания.
///
/// `rdtscp`, а не `lfence; rdtsc`: первая ждёт предыдущие инструкции
/// безусловно и у Intel (SDM: «waits until all previous instructions have
/// executed and all previous loads are globally visible»), и у AMD (APM,
/// т. 3: «forces all older instructions to retire before reading the
/// time-stamp counter»). `lfence` у AMD останавливает `rdtsc`, только если
/// она dispatch serializing (CPUID `Fn8000_0021` EAX бит 2 или MSR
/// `C001_1029` бит 1, который выставляет ОС) — из программы второе не
/// проверить. Она остаётся запасным путём для процессоров без `rdtscp`.
///
/// Барьер после чтения не нужен: последующие записи (публикация события,
/// само освобождение, передача адреса) x86 делает видимыми другим потокам
/// только после завершения этой инструкции, то есть часы взяты раньше них.
#[doc(hidden)]
#[inline(always)]
#[must_use]
pub fn now_ordered() -> u64 {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    {
        if has_rdtscp() {
            let mut aux = 0;
            // SAFETY: наличие `rdtscp` проверено по CPUID строкой выше;
            // `aux` — живая локальная переменная, доступная на запись.
            // CR4.TSD — как у `now`: отказ, а не UB.
            unsafe { core::arch::x86_64::__rdtscp(&raw mut aux) }
        } else {
            // SAFETY: `lfence` входит в SSE2 — базовый набор x86-64;
            // предусловий по памяти у неё нет.
            unsafe { core::arch::x86_64::_mm_lfence() };
            now()
        }
    }
    #[cfg(not(all(target_arch = "x86_64", not(miri))))]
    {
        now()
    }
}

/// Есть ли `rdtscp` (CPUID `0x8000_0001`, EDX бит 27). Ответ хранится:
/// CPUID дорога, а в виртуальной машине ещё и выходит в гипервизор.
#[cfg(all(target_arch = "x86_64", not(miri)))]
#[inline(always)]
fn has_rdtscp() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    /// 0 — не проверено, 1 — нет, 2 — есть.
    static STATE: AtomicU8 = AtomicU8::new(0);

    #[cold]
    #[inline(never)]
    fn detect() -> u8 {
        use core::arch::x86_64::__cpuid;
        let has =
            __cpuid(0x8000_0000).eax >= 0x8000_0001 && __cpuid(0x8000_0001).edx & (1 << 27) != 0;
        let state = 1 + u8::from(has);
        // `Relaxed`: значение самодостаточно, гонка запишет то же самое.
        STATE.store(state, Ordering::Relaxed);
        state
    }

    match STATE.load(Ordering::Relaxed) {
        0 => detect() == 2,
        state => state == 2,
    }
}

/// Монотонные наносекунды от первого вызова (не x86-64, miri).
#[cfg(not(all(target_arch = "x86_64", not(miri))))]
fn fallback() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = *EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_do_not_go_backwards_on_one_thread() {
        let mut last = now();
        for _ in 0..1000 {
            let t = now();
            assert!(t >= last, "TSC пошёл назад: {last} → {t}");
            last = t;
        }
    }

    #[test]
    fn ordered_ticks_share_the_scale_of_plain_ticks() {
        for _ in 0..1000 {
            // `now` вправе исполниться раньше соседей, поэтому сравниваются
            // только упорядоченные чтения вокруг него.
            let before = now_ordered();
            let plain = now();
            let after = now_ordered();
            assert!(before <= after, "{before} → {after}");
            assert!(plain <= after, "{plain} → {after}");
        }
    }
}
