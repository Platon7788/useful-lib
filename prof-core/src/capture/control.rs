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
#[derive(Clone, Debug, Default)]
pub(super) struct ControlState {
    states: FastMap<u32, CallsiteControl>,
    /// Журнал смен (под `Arc`: снимок его не копирует, запись — копией
    /// при записи; смены редки).
    changes: Arc<Vec<StateChange>>,
    filtered: FastMap<u32, FilteredZones>,
    filtered_total: FilteredZones,
    settings: Option<RecordingSettings>,
}

impl ControlState {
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
                        c.rate = rate.or(c.rate);
                        c.mean_ns = mean_ns.or(c.mean_ns);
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
                self.filtered.entry(callsite.raw()).or_default().add(f);
                self.filtered_total.add(f);
            }
            ControlRecord::RecordingConfig {
                tick,
                min_zone_ns,
                on_demand,
                auto_mute,
            } => {
                let since_ns = info.ticks_to_ns(tick);
                if self.settings.is_none_or(|s| s.since_ns <= since_ns) {
                    self.settings = Some(RecordingSettings {
                        since_ns,
                        min_zone_ns,
                        on_demand,
                        auto_mute,
                    });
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
        }
    }

    /// Очистка истории: действующие состояния и настройки — факты о
    /// производителе, остаются; журнал и счётчики фильтра обнуляются.
    pub(super) fn clear_history(&mut self) {
        self.changes = Arc::default();
        self.filtered.clear();
        self.filtered_total = FilteredZones::default();
    }
}
