//! Служебные записи §4.6 в истории: состояние колсайтов, журнал смен,
//! зоны, выброшенные фильтром `min_zone_ns`, настройки записи.
//!
//! Производитель пишет их как записи служебных видов `0x67–0x69`
//! ([`crate::control::ControlRecord`]); `Capture` разбирает их при приёме,
//! и вьюер показывает, что часть данных не записана **намеренно**:
//! колсайт выключен или прорежен, короткие листья отфильтрованы.

use std::sync::Arc;

use crate::control::{AutoMute, CallsiteState, ControlRecord, StateReason};
use crate::format::StreamInfo;
use crate::location::LocationId;

use super::FastMap;

/// Текущее (последнее известное) состояние колсайта у производителя.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct CallsiteControl {
    /// Состояние.
    pub state: CallsiteState,
    /// Кто его задал.
    pub reason: StateReason,
    /// С какого момента, нс от эпохи.
    pub since_ns: u64,
    /// Частота, вызовов/с (авто-приглушение).
    pub rate: Option<f64>,
    /// Средняя длительность зоны, нс (авто-приглушение).
    pub mean_ns: Option<f64>,
}

/// Смена состояния колсайта (журнал).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct StateChange {
    /// Момент, нс от эпохи.
    pub time_ns: u64,
    /// Колсайт.
    pub callsite: LocationId,
    /// Прежнее состояние.
    pub from: CallsiteState,
    /// Новое состояние.
    pub to: CallsiteState,
    /// Кто изменил.
    pub reason: StateReason,
    /// Частота, вызовов/с (авто-приглушение).
    pub rate: Option<f64>,
    /// Средняя длительность зоны, нс (авто-приглушение).
    pub mean_ns: Option<f64>,
}

/// Зоны колсайта, не попавшие в поток из-за фильтра `min_zone_ns`.
///
/// Счётчик приёма, как [`super::Integrity`]: считается за всё время
/// приёма, удержание истории его не уменьшает (у агрегата нет времени
/// отдельных зон), [`super::Capture::clear`] — обнуляет.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FilteredZones {
    /// Сколько зон.
    pub count: u64,
    /// Их суммарная длительность, нс.
    pub total_ns: u64,
    /// Самая длинная, нс.
    pub max_ns: u64,
}

impl FilteredZones {
    fn add(&mut self, other: Self) {
        self.count = self.count.saturating_add(other.count);
        self.total_ns = self.total_ns.saturating_add(other.total_ns);
        self.max_ns = self.max_ns.max(other.max_ns);
    }
}

/// Настройки записи производителя (последняя запись `RecordingConfig`).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct RecordingSettings {
    /// С какого момента действуют, нс от эпохи.
    pub since_ns: u64,
    /// Порог фильтра коротких зон, нс (0 — фильтра нет).
    pub min_zone_ns: u64,
    /// Запись только при подключённом синке.
    pub on_demand: bool,
    /// Авто-приглушение (`None` — выключено).
    pub auto_mute: Option<AutoMute>,
}

/// Состояние служебных записей в истории.
#[derive(Clone, Debug)]
pub(super) struct ControlState {
    revision: (u64, u64),
    states: FastMap<u32, CallsiteControl>,
    /// Журнал смен (под `Arc`: снимок его не копирует, запись — копией
    /// при записи; смены редки).
    changes: Arc<Vec<StateChange>>,
    filtered: FastMap<u32, FilteredZones>,
    filtered_total: FilteredZones,
    settings: Option<RecordingSettings>,
}

impl Default for ControlState {
    fn default() -> Self {
        Self {
            revision: super::metadata::new_revision(),
            states: FastMap::default(),
            changes: Arc::default(),
            filtered: FastMap::default(),
            filtered_total: FilteredZones::default(),
            settings: None,
        }
    }
}

// Побитное равенство не превращает повтор одного NaN payload в бесконечные wake.
fn float_bits(value: Option<f64>) -> Option<u64> {
    value.map(f64::to_bits)
}
fn settings_equal(a: RecordingSettings, b: RecordingSettings) -> bool {
    let auto_equal = match (a.auto_mute, b.auto_mute) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.max_rate == b.max_rate
                && float_bits(a.max_mean_ns) == float_bits(b.max_mean_ns)
                && a.target_rate == b.target_rate
                && a.off == b.off
                && a.window == b.window
        }
        _ => false,
    };
    a.since_ns == b.since_ns
        && a.min_zone_ns == b.min_zone_ns
        && a.on_demand == b.on_demand
        && auto_equal
}

impl ControlState {
    /// Точная ревизия наблюдаемого состояния; clone сохраняет линию истории.
    pub(super) fn revision(&self) -> (u64, u64) {
        self.revision
    }
    fn touch(&mut self) {
        self.revision = self
            .revision
            .1
            .checked_add(1)
            .map_or_else(super::metadata::new_revision, |n| (self.revision.0, n));
    }

    /// Применить служебную запись.
    pub(super) fn apply(&mut self, record: ControlRecord, info: &StreamInfo) {
        match record {
            ControlRecord::CallsiteState {
                tick,
                callsite,
                state,
                reason,
                rate,
                mean_ns,
            } => {
                let time_ns = info.ticks_to_ns(tick);
                let key = callsite.raw();
                let from = self.states.get(&key).map_or(CallsiteState::On, |c| c.state);
                // Повтор известного (снимок в преамбуле позднего синка,
                // повторный приём) — не смена: журнал не растёт, момент
                // «с какого времени» не сдвигается.
                if from == state {
                    if let Some(c) = self.states.get_mut(&key) {
                        let next_rate = rate.or(c.rate);
                        let next_mean = mean_ns.or(c.mean_ns);
                        let changed = float_bits(next_rate) != float_bits(c.rate)
                            || float_bits(next_mean) != float_bits(c.mean_ns);
                        c.rate = next_rate;
                        c.mean_ns = next_mean;
                        if changed {
                            self.touch();
                        }
                    }
                    return;
                }
                // Снимок сообщает состояние, заданное раньше начала
                // истории: это знание, а не событие — в журнал не идёт.
                if reason != StateReason::Snapshot {
                    let at = self.changes.partition_point(|c| c.time_ns <= time_ns);
                    Arc::make_mut(&mut self.changes).insert(
                        at,
                        StateChange {
                            time_ns,
                            callsite,
                            from,
                            to: state,
                            reason,
                            rate,
                            mean_ns,
                        },
                    );
                }
                if state == CallsiteState::On {
                    self.states.remove(&key);
                } else {
                    self.states.insert(
                        key,
                        CallsiteControl {
                            state,
                            reason,
                            since_ns: time_ns,
                            rate,
                            mean_ns,
                        },
                    );
                }
                self.touch();
            }
            ControlRecord::FilteredZones {
                callsite,
                count,
                total_ticks,
                max_ticks,
            } => {
                let f = FilteredZones {
                    count,
                    total_ns: info.span_to_ns(total_ticks),
                    max_ns: info.span_to_ns(max_ticks),
                };
                let previous = self.filtered.get(&callsite.raw()).copied();
                let total = self.filtered_total;
                let next = self.filtered.entry(callsite.raw()).or_default();
                next.add(f);
                let changed = previous != Some(*next);
                self.filtered_total.add(f);
                if changed || total != self.filtered_total {
                    self.touch();
                }
            }
            ControlRecord::RecordingConfig {
                tick,
                min_zone_ns,
                on_demand,
                auto_mute,
            } => {
                let since_ns = info.ticks_to_ns(tick);
                if self.settings.is_none_or(|s| s.since_ns <= since_ns) {
                    let next = RecordingSettings {
                        since_ns,
                        min_zone_ns,
                        on_demand,
                        auto_mute,
                    };
                    if self.settings.is_none_or(|old| !settings_equal(old, next)) {
                        self.settings = Some(next);
                        self.touch();
                    }
                }
            }
        }
    }

    pub(super) fn state(&self, callsite: LocationId) -> CallsiteState {
        self.states
            .get(&callsite.raw())
            .map_or(CallsiteState::On, |c| c.state)
    }

    pub(super) fn control(&self, callsite: LocationId) -> Option<&CallsiteControl> {
        self.states.get(&callsite.raw())
    }

    pub(super) fn non_default(&self) -> impl Iterator<Item = (LocationId, &CallsiteControl)> {
        self.states
            .iter()
            .map(|(&k, c)| (LocationId::from_raw(k), c))
    }

    pub(super) fn changes(&self) -> &[StateChange] {
        &self.changes
    }

    pub(super) fn filtered(&self, callsite: LocationId) -> Option<FilteredZones> {
        self.filtered.get(&callsite.raw()).copied()
    }

    pub(super) fn filtered_all(&self) -> impl Iterator<Item = (LocationId, FilteredZones)> + '_ {
        self.filtered
            .iter()
            .map(|(&k, &f)| (LocationId::from_raw(k), f))
    }

    pub(super) fn filtered_total(&self) -> FilteredZones {
        self.filtered_total
    }

    pub(super) fn settings(&self) -> Option<RecordingSettings> {
        self.settings
    }

    /// Удержание: журнал смен старше среза удаляется, текущие состояния
    /// и настройки остаются (они по-прежнему действуют).
    pub(super) fn retain_since(&mut self, cut_ns: u64) {
        let k = self.changes.partition_point(|c| c.time_ns < cut_ns);
        if k > 0 {
            Arc::make_mut(&mut self.changes).drain(..k);
            self.touch();
        }
    }

    /// Очистка истории: действующие состояния и настройки — факты о
    /// производителе, остаются; журнал и счётчики фильтра обнуляются.
    pub(super) fn clear_history(&mut self) {
        let changed = !self.changes.is_empty()
            || !self.filtered.is_empty()
            || self.filtered_total != FilteredZones::default();
        self.changes = Arc::default();
        self.filtered.clear();
        self.filtered_total = FilteredZones::default();
        if changed {
            self.touch();
        }
    }
}

#[cfg(test)]
mod presentation_revision_tests {
    use super::*;
    fn state(id: u32, state: CallsiteState, rate: Option<f64>, mean: Option<f64>) -> ControlRecord {
        ControlRecord::CallsiteState {
            tick: 10,
            callsite: LocationId::from_raw(id),
            state,
            reason: StateReason::Snapshot,
            rate,
            mean_ns: mean,
        }
    }
    fn filtered(id: u32, n: u64) -> ControlRecord {
        ControlRecord::FilteredZones {
            callsite: LocationId::from_raw(id),
            count: n,
            total_ticks: n,
            max_ticks: n,
        }
    }
    fn settings(tick: u64, min: u64, auto: Option<AutoMute>) -> ControlRecord {
        ControlRecord::RecordingConfig {
            tick,
            min_zone_ns: min,
            on_demand: false,
            auto_mute: auto,
        }
    }
    #[test]
    fn same_state_actual_rate_changes_are_visible_but_duplicate_nan_and_none_are_quiet() {
        let mut c = ControlState::default();
        let info = StreamInfo::default();
        let initial = c.revision();
        c.apply(state(1, CallsiteState::On, None, None), &info);
        assert_eq!(c.revision(), initial);
        c.apply(state(1, CallsiteState::Off, Some(1.0), None), &info);
        let off = c.revision();
        assert_ne!(off, initial);
        c.apply(state(1, CallsiteState::Off, None, None), &info);
        assert_eq!(c.revision(), off);
        let nan = f64::from_bits(0x7ff8_0000_0000_0123);
        c.apply(state(1, CallsiteState::Off, Some(nan), Some(2.0)), &info);
        let changed = c.revision();
        assert_ne!(off, changed);
        c.apply(state(1, CallsiteState::Off, Some(nan), Some(2.0)), &info);
        assert_eq!(c.revision(), changed);
        assert!(c.changes().is_empty());
        c.apply(state(1, CallsiteState::On, None, None), &info);
        assert_ne!(c.revision(), changed);
    }
    #[test]
    fn per_callsite_filtered_changes_survive_saturated_total_and_noop_is_quiet() {
        let mut c = ControlState::default();
        let info = StreamInfo::default();
        c.apply(filtered(1, u64::MAX), &info);
        let saturated = c.revision();
        c.apply(filtered(1, 1), &info);
        assert_eq!(c.revision(), saturated);
        c.apply(filtered(2, 1), &info);
        assert_ne!(c.revision(), saturated);
        assert_eq!(c.filtered_total().count, u64::MAX);
        let new_entry = c.revision();
        c.apply(filtered(2, 0), &info);
        assert_eq!(c.revision(), new_entry);
        c.apply(filtered(3, 0), &info);
        assert_ne!(
            c.revision(),
            new_entry,
            "новый публичный элемент тоже изменение"
        );
    }
    #[test]
    fn recording_exact_changes_duplicates_stale_and_nan_are_distinguished() {
        let mut c = ControlState::default();
        let info = StreamInfo::default();
        let auto = AutoMute {
            max_mean_ns: Some(f64::NAN),
            ..AutoMute::default()
        };
        c.apply(settings(10, 100, Some(auto)), &info);
        let key = c.revision();
        c.apply(settings(10, 100, Some(auto)), &info);
        c.apply(settings(9, 999, None), &info);
        assert_eq!(c.revision(), key);
        c.apply(settings(10, 200, Some(auto)), &info);
        assert_ne!(c.revision(), key);
        let key = c.revision();
        c.apply(settings(11, 200, Some(auto)), &info);
        assert_ne!(c.revision(), key, "since_ns публично наблюдаем");
    }
    #[test]
    fn revision_wrap_renews_epoch_and_clone_preserves_key() {
        let mut c = ControlState::default();
        let initial = c.revision();
        assert_ne!(ControlState::default().revision().0, initial.0);
        assert_eq!(c.clone().revision(), initial);
        c.revision.1 = u64::MAX;
        c.touch();
        assert_ne!(c.revision().0, initial.0);
        assert_eq!(c.revision().1, 0);
    }
    #[test]
    fn history_changes_touch_only_when_data_is_removed_and_settings_survive_clear() {
        let mut c = ControlState::default();
        let info = StreamInfo::default();
        c.apply(settings(1, 5, None), &info);
        let key = c.revision();
        c.clear_history();
        c.retain_since(100);
        assert_eq!(c.revision(), key);
        c.apply(filtered(1, 2), &info);
        let key = c.revision();
        c.clear_history();
        assert_ne!(c.revision(), key);
        assert_eq!(c.settings().unwrap().min_zone_ns, 5);
        let key = c.revision();
        c.apply(
            ControlRecord::CallsiteState {
                tick: 10,
                callsite: LocationId::from_raw(1),
                state: CallsiteState::Off,
                reason: StateReason::Api,
                rate: None,
                mean_ns: None,
            },
            &info,
        );
        assert_ne!(c.revision(), key);
        let key = c.revision();
        c.retain_since(11);
        assert_ne!(c.revision(), key);
    }
}
