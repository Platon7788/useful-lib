//! Бюджеты (SPEC §6): пороги, по которым правила выносят `Error`.
//!
//! Схема TOML (фича `serde` даёт `Deserialize`; неизвестные ключи —
//! ошибка, чтобы опечатка не выключала проверку молча):
//!
//! ```toml
//! [frame.main]              # "main" — главный набор; иначе имя набора
//! budget_ms = 16.6          # кадр длиннее — фриз (и счёт over-budget)
//! p95_ms = 18               # пороги распределения кадра
//! p99_ms = 20
//! mean_ms = 12
//! max_ms = 100
//! hitch_k = 2.0             # фриз: > k × скользящая медиана
//! max_hitches = 5           # больше фризов — Error
//! max_hitch_pct = 1.0       # или больше доли фризов, %
//!
//! [zone."render::draw"]     # имя колсайта (или путь функции)
//! p95_us = 800
//! p99_us = 1500
//! mean_us = 300
//! max_us = 5000
//! per_frame_ms = 2          # среднее инклюзивное время на кадр
//! calls_per_frame = 64      # среднее число вызовов на кадр
//!
//! [data]
//! max_drop_pct = 0.1        # потерянных событий, % от всех
//!
//! [regression]              # нужен --baseline
//! rel = 0.10                # значимое ухудшение больше 10 % — Error
//! min_abs_us = 50           # и больше 50 мкс
//! sigma = 3
//!
//! [overhead]
//! max_pct = 5               # оценка инструментации, % от занятого времени
//! parent_share_pct = 5      # колсайт дороже 5 % родителя — Warn
//!
//! [thread]
//! max_idle_main_pct = 60    # простой главного потока внутри кадров
//!
//! [hygiene]
//! noisy_ratio = 4           # p99/p50 ≥ 4 — «шумный» колсайт (Info)
//!
//! [alloc]                   # учёт памяти (prof-alloc): alloc.churn, alloc.leak
//! per_frame_max = 200       # выделений потока кадров на кадр главного набора — Error
//! bytes_per_frame_max = 1048576   # байт выделений потока кадров на кадр — Error
//! leak_frames = 120         # «рост без возврата» — по последним N кадрам
//! leak_min_bytes = 1048576  # рост не меньше — Error (без бюджета — Warn от 1 МиБ);
//!                           # живые на выходе от порога — Warn, меньше — Info
//! live_at_exit_max_bytes = 0  # живых на конец записи больше — Error
//! [lock."assets"]           # имя блокировки prof_core::sync (Mutex::named)
//! wait_total_pct = 1        # поток ждёт ≥ 1 % своего времени жизни — Error
//! max_hold_us = 2000        # удержание дольше 2 мс — Error
//! ```

use std::collections::BTreeMap;

use super::Severity;

/// Все бюджеты.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct Budgets {
    /// Бюджеты наборов кадров: `"main"` или имя набора.
    pub frame: BTreeMap<String, FrameBudget>,
    /// Бюджеты колсайтов: имя колсайта или путь функции.
    pub zone: BTreeMap<String, ZoneBudget>,
    /// Потери.
    pub data: DataBudget,
    /// Регрессии относительно базового захвата.
    pub regression: RegressionBudget,
    /// Накладные расходы инструментации.
    pub overhead: OverheadBudget,
    /// Потоки.
    pub thread: ThreadBudget,
    /// Пороги «гигиены» (только `Info`).
    pub hygiene: HygieneBudget,
    /// Учёт памяти (`alloc.churn`, `alloc.leak`).
    pub alloc: Option<AllocBudget>,
    /// Блокировки `prof_core::sync` по имени (`lock.hotspot`,
    /// `lock.long_hold`).
    pub lock: BTreeMap<String, LockBudget>,
}

/// Бюджет набора кадров.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct FrameBudget {
    /// Бюджет кадра, мс: длиннее — фриз.
    pub budget_ms: Option<f64>,
    /// Предел среднего кадра, мс.
    pub mean_ms: Option<f64>,
    /// Предел p95 кадра, мс.
    pub p95_ms: Option<f64>,
    /// Предел p99 кадра, мс.
    pub p99_ms: Option<f64>,
    /// Предел самого длинного кадра, мс.
    pub max_ms: Option<f64>,
    /// `k` критерия фриза (по умолчанию 2).
    pub hitch_k: Option<f64>,
    /// Предел числа фризов.
    pub max_hitches: Option<u64>,
    /// Предел доли фризов, %.
    pub max_hitch_pct: Option<f64>,
}

/// Бюджет колсайта.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct ZoneBudget {
    /// Предел среднего вызова, мкс.
    pub mean_us: Option<f64>,
    /// Предел p95 вызова, мкс.
    pub p95_us: Option<f64>,
    /// Предел p99 вызова, мкс.
    pub p99_us: Option<f64>,
    /// Предел самого долгого вызова, мкс.
    pub max_us: Option<f64>,
    /// Предел среднего инклюзивного времени на кадр главного набора, мс.
    pub per_frame_ms: Option<f64>,
    /// Предел среднего числа вызовов на кадр главного набора.
    pub calls_per_frame: Option<f64>,
}

/// Бюджет потерь.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct DataBudget {
    /// Предел доли потерянных событий, %. Без него потери — `Warn`.
    pub max_drop_pct: Option<f64>,
}

/// Пороги регрессий.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct RegressionBudget {
    /// Относительный порог (0.10 = 10 %).
    pub rel: f64,
    /// Абсолютный порог, мкс.
    pub min_abs_us: f64,
    /// Сколько σ шума.
    pub sigma: f64,
    /// Серьёзность значимой регрессии.
    pub severity: Severity,
}

impl Default for RegressionBudget {
    /// 10 %, 50 мкс, 3σ, `Error`.
    fn default() -> Self {
        Self {
            rel: 0.10,
            min_abs_us: 50.0,
            sigma: 3.0,
            severity: Severity::Error,
        }
    }
}

/// Пороги накладных расходов.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct OverheadBudget {
    /// Предел оценки всей инструментации, % от занятого времени потоков.
    pub max_pct: Option<f64>,
    /// Колсайт дороже этой доли родителя — `Warn`, %.
    pub parent_share_pct: f64,
}

impl Default for OverheadBudget {
    /// Без предела, 5 %.
    fn default() -> Self {
        Self {
            max_pct: None,
            parent_share_pct: 5.0,
        }
    }
}

/// Пороги потоков.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct ThreadBudget {
    /// Предел простоя главного потока внутри кадров, % (`Error`).
    pub max_idle_main_pct: Option<f64>,
    /// Простой больше — `Info`, %.
    pub info_idle_main_pct: f64,
}

impl Default for ThreadBudget {
    /// Без предела, `Info` от 50 %.
    fn default() -> Self {
        Self {
            max_idle_main_pct: None,
            info_idle_main_pct: 50.0,
        }
    }
}

/// Пороги «гигиены».
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct HygieneBudget {
    /// «Шумный» колсайт: `p99 / p50` не меньше.
    pub noisy_ratio: f64,
    /// … и вызовов не меньше.
    pub noisy_min_count: u64,
    /// … и доля собственного времени от занятого не меньше, %.
    pub noisy_min_share_pct: f64,
}

impl Default for HygieneBudget {
    /// 4×, 50 вызовов, 1 %.
    fn default() -> Self {
        Self {
            noisy_ratio: 4.0,
            noisy_min_count: 50,
            noisy_min_share_pct: 1.0,
        }
    }
}

/// Бюджет учёта памяти (правила `alloc.churn`, `alloc.leak`).
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct AllocBudget {
    /// Предел выделений **потока кадров** на кадр главного набора (любой
    /// кадр; поток — чаще всех отмечавший кадры, выделения рабочих
    /// потоков не считаются) — `Error`.
    pub per_frame_max: Option<u64>,
    /// Предел байт выделений потока кадров на кадр — `Error`.
    pub bytes_per_frame_max: Option<u64>,
    /// Кадров для «роста без возврата» (по умолчанию 120).
    pub leak_frames: Option<u64>,
    /// Рост без возврата не меньше — `Error` (без бюджета — `Warn` от
    /// 1 МиБ). Он же — порог живых на выходе без `live_at_exit_max_bytes`:
    /// от него — `Warn`, меньше — `Info` (статики, `OnceLock`, TLS).
    pub leak_min_bytes: Option<u64>,
    /// Живых байт на конец записи больше — `Error` (без бюджета — `Warn`,
    /// если все потоки записи завершились: программа вышла).
    pub live_at_exit_max_bytes: Option<u64>,
}

/// Бюджет блокировки (правила `lock.*`).
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default, deny_unknown_fields))]
pub struct LockBudget {
    /// Предел ожидания самого ждущего потока, % его времени жизни в
    /// истории.
    pub wait_total_pct: Option<f64>,
    /// Самое долгое удержание, мкс.
    pub max_hold_us: Option<f64>,
}

impl Budgets {
    /// Проверить значения: все пороги конечны и неотрицательны.
    ///
    /// # Errors
    ///
    /// Описание первого неверного поля (`frame.main.p95_ms = -1`).
    pub fn validate(&self) -> Result<(), String> {
        fn check(path: &str, v: Option<f64>) -> Result<(), String> {
            match v {
                Some(v) if !v.is_finite() || v < 0.0 => {
                    Err(format!("{path} = {v}: ожидается конечное число ≥ 0"))
                }
                _ => Ok(()),
            }
        }
        for (k, f) in &self.frame {
            let p = |n: &str| format!("frame.{k}.{n}");
            check(&p("budget_ms"), f.budget_ms)?;
            check(&p("mean_ms"), f.mean_ms)?;
            check(&p("p95_ms"), f.p95_ms)?;
            check(&p("p99_ms"), f.p99_ms)?;
            check(&p("max_ms"), f.max_ms)?;
            check(&p("hitch_k"), f.hitch_k)?;
            check(&p("max_hitch_pct"), f.max_hitch_pct)?;
        }
        for (k, z) in &self.zone {
            let p = |n: &str| format!("zone.\"{k}\".{n}");
            check(&p("mean_us"), z.mean_us)?;
            check(&p("p95_us"), z.p95_us)?;
            check(&p("p99_us"), z.p99_us)?;
            check(&p("max_us"), z.max_us)?;
            check(&p("per_frame_ms"), z.per_frame_ms)?;
            check(&p("calls_per_frame"), z.calls_per_frame)?;
        }
        check("data.max_drop_pct", self.data.max_drop_pct)?;
        check("regression.rel", Some(self.regression.rel))?;
        check("regression.min_abs_us", Some(self.regression.min_abs_us))?;
        check("regression.sigma", Some(self.regression.sigma))?;
        check("overhead.max_pct", self.overhead.max_pct)?;
        check(
            "overhead.parent_share_pct",
            Some(self.overhead.parent_share_pct),
        )?;
        check("thread.max_idle_main_pct", self.thread.max_idle_main_pct)?;
        check(
            "thread.info_idle_main_pct",
            Some(self.thread.info_idle_main_pct),
        )?;
        for (k, l) in &self.lock {
            check(&format!("lock.\"{k}\".wait_total_pct"), l.wait_total_pct)?;
            check(&format!("lock.\"{k}\".max_hold_us"), l.max_hold_us)?;
        }
        check("hygiene.noisy_ratio", Some(self.hygiene.noisy_ratio))?;
        check(
            "hygiene.noisy_min_share_pct",
            Some(self.hygiene.noisy_min_share_pct),
        )?;
        Ok(())
    }
}
