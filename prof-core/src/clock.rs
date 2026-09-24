//! Часы профайлера. Горячий путь читает **сырые тики**; перевод в
//! наносекунды делает потребитель по [`StreamInfo`].
//!
//! TSC (фича `tsc`, по умолчанию): `quanta` читает `rdtsc` без перевода в
//! нс. Берётся только при инвариантном TSC (CPUID `0x8000_0007`, EDX бит 8)
//! и если `quanta` действительно выбрала счётчик; иначе — откат на
//! `Instant` (заголовок потока скажет `clock=instant`,
//! `invariant_tsc=false`).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::format::{ClockKind, StreamInfo};

/// Какие часы взять для [`crate::Profiler`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClockSource {
    /// `std::time::Instant` (QPC на Windows, ~20 нс на чтение).
    Instant,
    /// Ручные часы: стоят на месте до [`crate::Profiler::advance`].
    Manual,
    /// TSC через `quanta` (фича `tsc`, ~7 нс на чтение). Без инвариантного
    /// TSC — откат на [`ClockSource::Instant`].
    #[cfg(feature = "tsc")]
    Tsc,
}

impl Default for ClockSource {
    /// Лучшие доступные: TSC с фичей `tsc` (по умолчанию), иначе `Instant`.
    fn default() -> Self {
        #[cfg(feature = "tsc")]
        {
            Self::Tsc
        }
        #[cfg(not(feature = "tsc"))]
        {
            Self::Instant
        }
    }
}

#[derive(Debug)]
pub(crate) enum Clock {
    Instant(Instant),
    Manual(AtomicU64),
    #[cfg(feature = "tsc")]
    Tsc(quanta::Clock),
}

/// Общая эпоха процесса для `Instant`-часов: тики разных профайлеров
/// сопоставимы, а `ClockCalib.os_ns` считается от неё же.
pub(crate) fn process_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Монотонное время ОС, нс от эпохи процесса.
pub(crate) fn os_ns() -> u64 {
    u64::try_from(process_epoch().elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// TSC инвариантен (не зависит от частоты и C-состояний).
#[must_use]
pub fn invariant_tsc() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let max = std::arch::x86_64::__cpuid(0x8000_0000).eax;
        max >= 0x8000_0007 && std::arch::x86_64::__cpuid(0x8000_0007).edx & (1 << 8) != 0
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Марка процессора (CPUID `0x8000_0002..4`), пусто — не известна.
fn cpu_brand() -> String {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::__cpuid;
        if __cpuid(0x8000_0000).eax < 0x8000_0004 {
            return String::new();
        }
        let mut bytes = Vec::with_capacity(48);
        for leaf in 0x8000_0002u32..=0x8000_0004 {
            let r = __cpuid(leaf);
            for reg in [r.eax, r.ebx, r.ecx, r.edx] {
                bytes.extend_from_slice(&reg.to_le_bytes());
            }
        }
        let text = crate::format::utf8_prefix(&bytes);
        text.trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_owned()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        String::new()
    }
}

impl Clock {
    pub(crate) fn new(source: ClockSource) -> Self {
        match source {
            ClockSource::Instant => Self::Instant(process_epoch()),
            ClockSource::Manual => Self::Manual(AtomicU64::new(0)),
            #[cfg(feature = "tsc")]
            ClockSource::Tsc => {
                if !invariant_tsc() {
                    return Self::Instant(process_epoch());
                }
                let clock = quanta::Clock::new();
                // `quanta` без поддержки счётчика отдаёт монотонные нс:
                // отношение ровно 1 — значит, TSC не выбран.
                const SPAN: u64 = 1 << 40;
                if clock.delta_as_nanos(0, SPAN) == SPAN {
                    return Self::Instant(process_epoch());
                }
                Self::Tsc(clock)
            }
        }
    }

    /// Сырые тики.
    #[inline(always)]
    pub(crate) fn now(&self) -> u64 {
        match self {
            Self::Instant(epoch) => {
                // u128 → u64: 584 года аптайма.
                epoch.elapsed().as_nanos() as u64
            }
            Self::Manual(ticks) => ticks.load(Ordering::Relaxed),
            #[cfg(feature = "tsc")]
            Self::Tsc(clock) => clock.raw(),
        }
    }

    pub(crate) fn advance(&self, delta: u64) -> bool {
        match self {
            Self::Manual(ticks) => {
                ticks.fetch_add(delta, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn kind(&self) -> ClockKind {
        match self {
            Self::Instant(_) => ClockKind::Instant,
            Self::Manual(_) => ClockKind::Manual,
            #[cfg(feature = "tsc")]
            Self::Tsc(_) => ClockKind::Tsc,
        }
    }

    pub(crate) fn ns_per_tick(&self) -> f64 {
        match self {
            Self::Instant(_) | Self::Manual(_) => 1.0,
            #[cfg(feature = "tsc")]
            Self::Tsc(clock) => {
                // `delta_as_nanos` линейна (умножение со сдвигом): берём
                // большую дельту, чтобы не терять точность.
                const SPAN: u64 = 1 << 40;
                let ns = clock.delta_as_nanos(0, SPAN);
                if ns == 0 {
                    1.0
                } else {
                    ns as f64 / SPAN as f64
                }
            }
        }
    }

    pub(crate) fn stream_info(&self, epoch_ticks: u64) -> StreamInfo {
        let wall_unix_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let exe_path = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let logical_cores = std::thread::available_parallelism()
            .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX))
            .unwrap_or(0);
        let cmdline = std::env::args_os()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_default();
        let manual = matches!(self, Self::Manual(_));
        StreamInfo {
            clock: self.kind(),
            epoch_ticks,
            ns_per_tick: self.ns_per_tick(),
            invariant_tsc: !manual && invariant_tsc(),
            wall_unix_ns,
            pid: std::process::id(),
            exe_path: exe_path.into(),
            cmdline: cmdline.into(),
            host: host.into(),
            os: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH).into(),
            cpu_brand: cpu_brand().into(),
            logical_cores,
            ..StreamInfo::default()
        }
    }
}
