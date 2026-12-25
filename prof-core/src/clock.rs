//! Часы профайлера. Горячий путь читает **сырые тики**; перевод в
//! наносекунды делает потребитель по [`StreamInfo`].
//!
//! TSC (фича `tsc`, по умолчанию): `rdtsc` без перевода в нс
//! (`prof_fast::tsc::now` — одна инструкция, весь `unsafe` там). Берётся
//! только при инвариантном TSC (CPUID `0x8000_0007`, EDX бит 8) на x86-64;
//! иначе — откат на `Instant` (заголовок потока скажет `clock=instant`,
//! `invariant_tsc=false`).
//!
//! # Калибровка TSC — отложенная
//!
//! Отношение «нс на тик» меряется по монотонным часам ОС (`Instant`): пара
//! «тик — нс ОС» при создании первого TSC-профайлера процесса
//! (микросекунды) и пара не раньше чем через [`CALIBRATION_WINDOW`] —
//! когда отношение понадобится впервые. Создание профайлера не ждёт
//! (прежде `quanta::Clock::new` держал поток-создатель до 200 мс), своего
//! потока у калибровки нет. Калибровка одна на процесс, как и была у
//! `quanta`.
//!
//! Запись идёт сразу, сырыми тиками: перевод в нс нужен только
//! потребителю, а он получает заголовок потока ([`StreamInfo`]) с
//! **итоговым** отношением. Первый, кому оно нужно (слив коллектора,
//! `Profiler::stream_info`), досчитывает его: раньше окна — ждёт его
//! остаток, позже — только снимает вторую пару (микросекунды; окно тогда
//! длиннее, отношение точнее). Все времена потока — и записанные до конца
//! калибровки — переводятся одним и тем же отношением.
//!
//! Потока нет намеренно: служебный поток, завершающийся через окно после
//! старта, освобождал бы свои блоки запуска (выделенные до начала учёта
//! памяти) в случайный момент — «освобождения до начала учёта» в истории
//! памяти. Ожидание от этого не длиннее: ждущий и с потоком ждал бы конца
//! окна.
//!
//! Пара снимается на фронте показаний ОС: у `Instant` на Windows шаг
//! 100 нс (QPC), и чтение посередине шага ошибалось бы на его половину.
//! Мы ждём смены показания между двумя `rdtsc` и берём середину окна, где
//! она произошла; из нескольких фронтов — самый узкий (поток могли
//! вытеснить). Погрешность пары — десятки нс, отношения — доли ppm.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::format::{ClockKind, StreamInfo};

/// Окно калибровки TSC: между парами «тик — нс ОС». Погрешность пары —
/// десятки нс, значит отношение — до ≈ 1 ppm (3,6 мс на час записи).
pub const CALIBRATION_WINDOW: Duration = Duration::from_millis(50);

/// Какие часы взять для [`crate::Profiler`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClockSource {
    /// `std::time::Instant` (QPC на Windows, ~20 нс на чтение).
    Instant,
    /// Ручные часы: стоят на месте до [`crate::Profiler::advance`].
    Manual,
    /// TSC (`rdtsc`, фича `tsc`, ~7 нс на чтение) с отложенной
    /// калибровкой (см. модуль): создание профайлера не ждёт, запись идёт
    /// сразу. Без
    /// инвариантного TSC — откат на [`ClockSource::Instant`].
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
    /// Сырой `rdtsc`; отношение к нс — калибровка (процесса; в тестах —
    /// своя).
    #[cfg(feature = "tsc")]
    Tsc(&'static Calibration),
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

// ── Калибровка TSC ──────────────────────────────────────────────────────

/// Пара калибровки: тик TSC и нс ОС от эпохи процесса в один момент.
#[cfg(feature = "tsc")]
#[derive(Copy, Clone, Debug)]
struct Pair {
    tick: u64,
    os_ns: u64,
}

/// Фронтов на пару: берётся самый узкий.
#[cfg(feature = "tsc")]
const PAIR_EDGES: usize = 5;
/// Чтений ОС в поиске одного фронта. На Windows шаг QPC — 100 нс, фронт
/// находится за несколько чтений; часы грубее — пара берётся без фронта.
#[cfg(feature = "tsc")]
const EDGE_SPINS: usize = 4096;

/// Пара «тик — нс ОС» на фронте показаний ОС (см. модуль).
#[cfg(feature = "tsc")]
fn sample_pair() -> Pair {
    let mut best: Option<(u64, Pair)> = None;
    for _ in 0..PAIR_EDGES {
        let mut before = prof_fast::tsc::now();
        let mut last = os_ns();
        for _ in 0..EDGE_SPINS {
            let t0 = prof_fast::tsc::now();
            let ns = os_ns();
            let t1 = prof_fast::tsc::now();
            if ns != last {
                // Фронт — после прошлого чтения (не раньше `before`) и не
                // позже этого (не позже `t1`).
                let width = t1.wrapping_sub(before);
                let pair = Pair {
                    tick: before + width / 2,
                    os_ns: ns,
                };
                if best.is_none_or(|(w, _)| width < w) {
                    best = Some((width, pair));
                }
                break;
            }
            before = t0;
            last = ns;
        }
    }
    best.map_or_else(
        || {
            // Фронта не нашлось (грубые часы ОС): середина одного чтения.
            let t0 = prof_fast::tsc::now();
            let ns = os_ns();
            let t1 = prof_fast::tsc::now();
            Pair {
                tick: t0 + t1.wrapping_sub(t0) / 2,
                os_ns: ns,
            }
        },
        |(_, pair)| pair,
    )
}

/// Калибровка TSC: начальная пара и итог «нс на тик». Одна на процесс
/// ([`PROCESS`]); тесты заводят свою, чтобы видеть, досчитана ли она.
#[cfg(feature = "tsc")]
#[derive(Debug)]
pub(crate) struct Calibration {
    start: OnceLock<Pair>,
    ns_per_tick: OnceLock<f64>,
    window: Duration,
}

/// Калибровка процесса.
#[cfg(feature = "tsc")]
static PROCESS: Calibration = Calibration::new(CALIBRATION_WINDOW);

#[cfg(feature = "tsc")]
impl Calibration {
    pub(crate) const fn new(window: Duration) -> Self {
        Self {
            start: OnceLock::new(),
            ns_per_tick: OnceLock::new(),
            window,
        }
    }

    fn window_ns(&self) -> u64 {
        u64::try_from(self.window.as_nanos()).unwrap_or(u64::MAX)
    }

    /// Начать (идемпотентно): начальная пара — сейчас, конечная — при
    /// первом [`Calibration::ns_per_tick`]. Не ждёт.
    pub(crate) fn start(&self) {
        if self.ns_per_tick.get().is_none() {
            self.start.get_or_init(sample_pair);
        }
    }

    /// Нс на тик. Первый вызов снимает конечную пару: раньше окна от
    /// начальной — после ожидания его остатка (одно на калибровку, не
    /// опрос).
    pub(crate) fn ns_per_tick(&self) -> f64 {
        *self.ns_per_tick.get_or_init(|| {
            let start = *self.start.get_or_init(sample_pair);
            let window = self.window_ns();
            let elapsed = os_ns().saturating_sub(start.os_ns);
            if elapsed < window {
                std::thread::sleep(Duration::from_nanos(window - elapsed));
            }
            let end = sample_pair();
            ratio(start, end)
        })
    }

    /// Итог уже посчитан.
    pub(crate) fn is_done(&self) -> bool {
        self.ns_per_tick.get().is_some()
    }

    /// Не заставит ждать: итог есть, окно прошло или калибровка не
    /// начата.
    pub(crate) fn is_ready(&self) -> bool {
        self.is_done()
            || self
                .start
                .get()
                .is_none_or(|s| os_ns().saturating_sub(s.os_ns) >= self.window_ns())
    }
}

/// Отношение пар; вырожденное (часы стояли) — 1.0.
#[cfg(feature = "tsc")]
fn ratio(start: Pair, end: Pair) -> f64 {
    let ticks = end.tick.saturating_sub(start.tick);
    let ns = end.os_ns.saturating_sub(start.os_ns);
    if ticks == 0 || ns == 0 {
        return 1.0;
    }
    let r = ns as f64 / ticks as f64;
    if r.is_finite() && r > 0.0 { r } else { 1.0 }
}

/// Калибровка TSC процесса не заставит ждать: итог уже есть или окно
/// [`CALIBRATION_WINDOW`] от начальной пары прошло (заголовок потока
/// досчитается за микросекунды). До создания первого TSC-профайлера и без
/// фичи `tsc` — `true`.
#[must_use]
pub fn clock_calibrated() -> bool {
    #[cfg(feature = "tsc")]
    {
        PROCESS.is_ready()
    }
    #[cfg(not(feature = "tsc"))]
    {
        true
    }
}

impl Clock {
    pub(crate) fn new(source: ClockSource) -> Self {
        match source {
            ClockSource::Instant => Self::Instant(process_epoch()),
            ClockSource::Manual => Self::Manual(AtomicU64::new(0)),
            #[cfg(feature = "tsc")]
            ClockSource::Tsc => Self::tsc_with(&PROCESS),
        }
    }

    /// TSC со своей калибровкой (тесты: видно, досчитана ли она); без
    /// инвариантного TSC — `Instant`.
    #[cfg(feature = "tsc")]
    pub(crate) fn tsc_with(calibration: &'static Calibration) -> Self {
        if !prof_fast::tsc::NATIVE || !invariant_tsc() {
            return Self::Instant(process_epoch());
        }
        // Эпоха процесса — до начальной пары: её `os_ns` от неё.
        let _ = process_epoch();
        calibration.start();
        Self::Tsc(calibration)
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
            Self::Tsc(_) => prof_fast::tsc::now(),
        }
    }

    /// Сырые тики, прочитанные после завершения всех предыдущих чтений
    /// потока (`prof_fast::tsc::now_ordered`: почему и какой ценой). Нужны
    /// событиям, которые приём сопоставляет между потоками по времени:
    /// памяти (освобождение блока, полученного от другого потока, не
    /// окажется раньше его выделения) и блокировкам.
    /// Прочим событиям достаточно [`Clock::now`].
    #[inline(always)]
    pub(crate) fn now_ordered(&self) -> u64 {
        match self {
            #[cfg(feature = "tsc")]
            Self::Tsc(_) => prof_fast::tsc::now_ordered(),
            Self::Instant(_) | Self::Manual(_) => self.now(),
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

    /// Готово ли отношение «нс на тик» без ожидания.
    pub(crate) fn is_calibrated(&self) -> bool {
        match self {
            Self::Instant(_) | Self::Manual(_) => true,
            #[cfg(feature = "tsc")]
            Self::Tsc(c) => c.is_ready(),
        }
    }

    /// Нс на тик. У TSC первый вызов досчитывает калибровку
    /// ([`Calibration::ns_per_tick`]).
    pub(crate) fn ns_per_tick(&self) -> f64 {
        match self {
            Self::Instant(_) | Self::Manual(_) => 1.0,
            #[cfg(feature = "tsc")]
            Self::Tsc(c) => c.ns_per_tick(),
        }
    }

    /// Заголовок потока без отношения «нс на тик» (`ns_per_tick = 1.0`;
    /// итог ставит [`Clock::ns_per_tick`], у TSC — после калибровки).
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
            ns_per_tick: 1.0,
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

#[cfg(all(test, feature = "tsc"))]
mod tests {
    use super::*;

    #[test]
    fn ratio_of_degenerate_pairs_is_one() {
        let p = Pair { tick: 5, os_ns: 7 };
        assert_eq!(ratio(p, p), 1.0);
        let later = Pair {
            tick: 3_005,
            os_ns: 1_007,
        };
        assert!((ratio(p, later) - 1.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn pairs_follow_the_os_clock() {
        if !prof_fast::tsc::NATIVE || !invariant_tsc() {
            return;
        }
        let a = sample_pair();
        std::thread::sleep(Duration::from_millis(5));
        let b = sample_pair();
        assert!(b.tick > a.tick && b.os_ns > a.os_ns);
    }
}
