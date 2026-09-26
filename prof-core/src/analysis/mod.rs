//! Анализ захвата без UI (SPEC §5): кадры и фризы, статистика и разрезы,
//! «найти зону», накладные расходы и потери, сравнение двух захватов,
//! синтетические захваты для тестов.
//!
//! Всё здесь — функции над готовым [`Capture`]: они не меняют его и не
//! держат состояния между вызовами, поэтому вьюер запускает их в фоновом
//! потоке над снимком, а CLI и CI — напрямую. Правила «гигиены» поверх
//! этих результатов — модуль [`crate::insights`].
//!
//! | Что | Функция | Стоимость |
//! |---|---|---|
//! | кадры, фризы, виновники | [`analyze_frames`], [`analyze_all_frames`] | `O(зон)` один раз на набор |
//! | таблица «колсайт × кадр» | [`FrameTable::build`] | `O(зон)` |
//! | статистика «на кадр» | [`per_frame_stats`] | `O(ячеек таблицы)` |
//! | загрузка потоков | [`thread_usage`] | `O(потоков × log n)` (префиксные суммы) |
//! | статистика по потокам | [`thread_stats`] | `O(зон в окне)` |
//! | точные перцентили окна | [`exact_percentiles`], [`quantile_exact`] | `O(зон в окне)` |
//! | найти зону | [`find_zones`] | `O(зон в окне)` |
//! | накладные расходы | [`overhead`] | `O(узлов дерева вызовов)` |
//! | потери | [`data_loss`] | `O(потоков + Gap)` |
//! | сравнение | [`compare`] | `O(зон)` обоих захватов |
//! | память: сводка, колсайты, стеки, пулы, утечки, churn, рост | [`memory_report`] | `O(событий окна + живых)` |
//! | то же досчётом при живой записи | [`MemoryReportCache::report`] | `O(новых событий + колсайтов + кадров + живых)` |
//! | дерево стеков выделений (top-down, bottom-up) | [`StackTree::build`] | `O(стеков × глубина)` |
//! | список выделений окна | [`alloc_list`] | `O(событий от начала окна)` |
//! | горячие стеки зоны, сообщений, ожиданий блокировок | [`zone_stacks`], [`message_stacks`], [`lock_wait_stacks`] | `O(событий окна)` |
//!
//! [`Capture`]: crate::Capture

mod breakdown;
mod compare;
mod find;
mod frames;
mod locks;
mod memory;
mod overhead;
mod perframe;
mod quantile;
mod stacks;
pub mod synth;

pub(crate) use breakdown::busy_in;
pub use breakdown::{ThreadStats, ThreadUsage, thread_stats, thread_usage};
pub use compare::{
    CallsiteKey, CaptureDiff, CompareMetric, CompareOptions, DiffRow, FrameDiff, SideStats,
    Verdict, compare,
};
pub use find::{
    FindGroup, FindQuery, FindResult, FindSummary, GroupBy, GroupKey, ZoneHit, ZoneMatcher,
    find_zones,
};
pub use frames::{
    Culprit, FrameAnalysis, FrameOptions, FrameStats, Hitch, analyze_all_frames, analyze_frames,
    frame_set_name, resolve_frame_set,
};
pub use locks::{LockSummary, lock_report, thread_lifetimes};
pub use memory::{
    ALLOC_LIVE, AllocList, AllocListQuery, AllocRow, CallsiteMemRow, ChurnSummary,
    DEFAULT_LEAK_FRAMES, FrameMem, FrameNames, Growth, LeakGroup, MemOrder, MemSummary,
    MemoryCacheStats, MemoryQuery, MemoryReport, MemoryReportCache, NO_STACK_NODE, NoSymbols,
    PoolMemRow, StackMemRow, StackNode, StackTree, StackTreeOptions, alloc_list, callstack_text,
    callstack_text_with, fmt_bytes, memory_report, pool_name, write_frame_label,
};
pub use overhead::{
    CallsiteOverhead, DataLoss, OverheadFlag, OverheadOptions, OverheadReport, PairSource,
    ThreadLoss, data_loss, overhead,
};
pub use perframe::{FrameCell, FrameTable, PerFrameStats, per_frame_stats};
pub use quantile::{exact_percentiles, quantile_exact, quantiles_exact};
pub use stacks::{HotStack, HotStacks, lock_wait_stacks, message_stacks, zone_stacks};

/// SplitMix64 — маленький детерминированный генератор (bootstrap,
/// синтетические захваты): одинаковое зерно — одинаковый результат на
/// любой платформе.
#[derive(Clone, Debug)]
pub(crate) struct SplitMix(pub(crate) u64);

impl SplitMix {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Равномерно в `0..n` (умножение Лемира без отбраковки: смещение
    /// `n / 2^64` пренебрежимо).
    pub(crate) fn below(&mut self, n: usize) -> usize {
        ((u128::from(self.next()) * n as u128) >> 64) as usize
    }

    /// Равномерно в `[0, 1)`.
    pub(crate) fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Длительность для людей: `850 ns`, `12.4 us`, `1.23 ms`, `2.50 s`
/// (три значащие цифры, ASCII — таблицы CLI и заголовки insights).
#[must_use]
pub fn fmt_ns(ns: f64) -> String {
    let a = ns.abs();
    let (v, unit) = if !a.is_finite() {
        return if ns.is_nan() {
            "n/a".into()
        } else if ns > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    } else if a < 1e3 {
        return format!("{ns:.0} ns");
    } else if a < 1e6 {
        (ns / 1e3, "us")
    } else if a < 1e9 {
        (ns / 1e6, "ms")
    } else {
        (ns / 1e9, "s")
    };
    let digits = if v.abs() >= 100.0 {
        0
    } else if v.abs() >= 10.0 {
        1
    } else {
        2
    };
    format!("{v:.digits$} {unit}")
}

#[cfg(test)]
mod tests {
    use super::fmt_ns;

    #[test]
    fn durations_are_human() {
        assert_eq!(fmt_ns(0.0), "0 ns");
        assert_eq!(fmt_ns(850.0), "850 ns");
        assert_eq!(fmt_ns(12_400.0), "12.4 us");
        assert_eq!(fmt_ns(1_234_000.0), "1.23 ms");
        assert_eq!(fmt_ns(250_000_000.0), "250 ms");
        assert_eq!(fmt_ns(2_500_000_000.0), "2.50 s");
        assert_eq!(fmt_ns(-3_000.0), "-3.00 us");
        assert_eq!(fmt_ns(f64::NAN), "n/a");
    }
}
