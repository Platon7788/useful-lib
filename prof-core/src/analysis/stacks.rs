//! «Горячие стеки» (SPEC §5, фаза 5b): из каких стеков вызывается колсайт
//! зоны, откуда пишутся сообщения, где потоки ждут блокировки. Группы —
//! по id стека (`DefCallstack`, один журнал на процесс): число событий,
//! суммарное и наибольшее время, потоки; события без стека — отдельным
//! счётчиком. Символы кадров — вьюер (`prof-symbols`, `FrameNames`),
//! здесь — только id.

use crate::callstack::CallstackId;
use foldhash::fast::FixedState;

use crate::capture::{Capture, LockKey, TimeRange};
use crate::format::Level;
use crate::location::LocationId;

/// Группа событий одного стека.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HotStack {
    /// Стек (адреса — [`Capture::callstack`]).
    pub stack: CallstackId,
    /// Событий (зон, сообщений, ожиданий) с этим стеком.
    pub count: u64,
    /// Суммарная длительность, нс (зоны, ожидания; у сообщений — 0).
    /// Идущие — до конца истории.
    pub total_ns: u64,
    /// Наибольшая длительность, нс.
    pub max_ns: u64,
    /// Различных потоков.
    pub threads: u32,
}

/// Горячие стеки: группы по убыванию суммарного времени (у сообщений — по
/// числу), затем по числу и id стека.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HotStacks {
    /// Группы.
    pub rows: Vec<HotStack>,
    /// Всего событий (со стеком и без).
    pub total: u64,
    /// Событий без стека (стек не запрошен, выключен или не поместился).
    pub without_stack: u64,
    /// Суммарная длительность всех событий, нс.
    pub total_ns: u64,
}

impl HotStacks {
    /// Доля событий со стеком, 0..=1.
    #[must_use]
    pub fn coverage(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.total - self.without_stack) as f64 / self.total as f64
        }
    }
}

/// Накопитель групп.
#[derive(Default)]
struct Acc {
    groups: std::collections::HashMap<u32, (HotStack, Vec<u32>), FixedState>,
    total: u64,
    without: u64,
    total_ns: u64,
}

impl Acc {
    fn add(&mut self, stack: CallstackId, thread: u32, ns: u64) {
        self.total += 1;
        self.total_ns = self.total_ns.saturating_add(ns);
        if stack == CallstackId::NONE {
            self.without += 1;
            return;
        }
        let (row, threads) = self.groups.entry(stack.raw()).or_insert_with(|| {
            (
                HotStack {
                    stack,
                    ..HotStack::default()
                },
                Vec::new(),
            )
        });
        row.count += 1;
        row.total_ns = row.total_ns.saturating_add(ns);
        row.max_ns = row.max_ns.max(ns);
        if !threads.contains(&thread) {
            threads.push(thread);
        }
    }

    fn finish(self) -> HotStacks {
        let mut rows: Vec<HotStack> = self
            .groups
            .into_values()
            .map(|(mut row, threads)| {
                row.threads = u32::try_from(threads.len()).unwrap_or(u32::MAX);
                row
            })
            .collect();
        rows.sort_by(|a, b| {
            b.total_ns
                .cmp(&a.total_ns)
                .then(b.count.cmp(&a.count))
                .then(a.stack.cmp(&b.stack))
        });
        HotStacks {
            rows,
            total: self.total,
            without_stack: self.without,
            total_ns: self.total_ns,
        }
    }
}

/// Стеки зон колсайта `callsite`, начавшихся в окне `range` (все потоки,
/// все глубины). Длительность открытой зоны — до конца истории.
/// `O(зон в окне)`: фоновая задача вьюера на снимке.
#[must_use]
pub fn zone_stacks(capture: &Capture, callsite: LocationId, range: TimeRange) -> HotStacks {
    let mut acc = Acc::default();
    let now = capture.last_event_ns();
    for lane in capture.lanes() {
        for depth in 0..lane.depth_count() {
            let zones = lane.zones_in(depth, range);
            for zone in zones.iter() {
                if zone.location != callsite || !range.contains(zone.start_ns) {
                    continue;
                }
                let stack = lane.zone_callstack(zone).unwrap_or_default();
                acc.add(stack, lane.thread_id(), zone.duration_or(now));
            }
        }
    }
    acc.finish()
}

/// Стеки сообщений окна уровня не ниже `min_level` (и колсайта
/// `callsite`, если задан). `O(сообщений в окне)`.
#[must_use]
pub fn message_stacks(
    capture: &Capture,
    range: TimeRange,
    min_level: Level,
    callsite: Option<LocationId>,
) -> HotStacks {
    let mut acc = Acc::default();
    for lane in capture.lanes() {
        for m in lane.messages_in(range).iter() {
            if m.level < min_level || callsite.is_some_and(|c| c != m.location) {
                continue;
            }
            acc.add(m.callstack, lane.thread_id(), 0);
        }
    }
    acc.finish()
}

/// Стеки мест ожидания блокировок, начавшихся в окне (экземпляра `lock`
/// или всех), с идущими — длительность до конца истории.
/// `O(ожиданий в окне)`.
#[must_use]
pub fn lock_wait_stacks(capture: &Capture, lock: Option<LockKey>, range: TimeRange) -> HotStacks {
    let mut acc = Acc::default();
    let now = capture.last_event_ns();
    for track in capture.locks() {
        if lock.is_some_and(|k| k != track.key()) {
            continue;
        }
        let waits = track.waits_in(range);
        for w in waits.iter().chain(track.ongoing_waits()) {
            if !range.contains(w.start_ns) {
                continue;
            }
            acc.add(w.callstack, w.thread_id, w.duration_or(now));
        }
    }
    acc.finish()
}
