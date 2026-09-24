//! Чтение счётчика тактов (TSC) одной инструкцией `rdtsc`.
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
}
