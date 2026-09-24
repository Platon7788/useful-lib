//! Коллектор в процессе: синк профайлера, владеющий живым [`Capture`].
//!
//! [`Collector::new`] регистрирует синк в профайлере. Сливы (фоновый
//! поток `prof-collector` или сам [`Collector::update`], если фонового нет)
//! копятся в ограниченном бэклоге; `update` раз в кадр UI принимает их в
//! историю. Бэклог берёт память из бюджета профайлера: не помещается —
//! выбрасываются **старейшие** накопленные блоки (drop-oldest, §4.3), а
//! [`Capture`] видит разрыв `seq` и честно закрывает оборванные зоны.
//!
//! Несколько коллекторов на одном профайлере получают одинаковые данные
//! (раздача всем синкам), но каждый держит свою копию истории.
//!
//! Приём идёт в потоке, который зовёт `update` (обычно UI). Для плотных
//! сессий (миллионы зон в секунду) — [`crate::LiveCollector`]: приём в
//! своём потоке, история под `RwLock`.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::capture::{Capture, Retention};
use crate::profiler::Profiler;
use crate::ring::Budget;
use crate::sink::{Sink, SinkId};
use crate::snapshot::Snapshot;

/// Счётчики коллектора.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectorStats {
    /// Вызовов `update`.
    pub syncs: u64,
    /// Принято байт wire-блоков.
    pub bytes: u64,
    /// Слито и выброшено на паузе, байт.
    pub discarded_bytes: u64,
    /// Потеряно событий производителями (кольца были полны).
    pub dropped_events: u64,
    /// Блоков выброшено из переполненного бэклога (UI не успевал).
    pub backlog_dropped_blocks: u64,
    /// Опубликовано снимков ([`crate::LiveCapture`]).
    pub publishes: u64,
    /// Цена последнего снимка (клон истории), нс.
    pub last_publish_ns: u64,
    /// Время приёма (разбор блоков, удержание), нс — всего.
    pub ingest_ns: u64,
}

/// Бэклог между коллектором профайлера и приёмом в историю.
#[derive(Debug, Default)]
pub(crate) struct Backlog {
    pending: Snapshot,
    reserved: usize,
    dropped_blocks: u64,
}

/// Сигнал «в бэклоге есть данные» для потока приёма.
#[derive(Debug, Default)]
pub(crate) struct Signal {
    ready: Mutex<bool>,
    cv: Condvar,
}

impl Signal {
    pub(crate) fn notify(&self) {
        *lock(&self.ready) = true;
        self.cv.notify_one();
    }

    /// Ждать сигнала не дольше `timeout`; сбрасывает его.
    pub(crate) fn wait(&self, timeout: std::time::Duration) {
        let guard = lock(&self.ready);
        let (mut ready, _) = self
            .cv
            .wait_timeout_while(guard, timeout, |r| !*r)
            .unwrap_or_else(PoisonError::into_inner);
        *ready = false;
    }

    /// Ждать сигнала (без таймаута); сбрасывает его.
    pub(crate) fn wait_forever(&self) {
        let guard = lock(&self.ready);
        let mut ready = self
            .cv
            .wait_while(guard, |r| !*r)
            .unwrap_or_else(PoisonError::into_inner);
        *ready = false;
    }
}

/// Синк коллектора: копирует сливы в бэклог.
pub(crate) struct BacklogSink {
    backlog: Arc<Mutex<Backlog>>,
    budget: Arc<Budget>,
    wake: Option<Arc<Signal>>,
}

/// Зарегистрировать синк бэклога в профайлере.
pub(crate) fn attach_backlog(
    profiler: &Profiler,
    wake: Option<Arc<Signal>>,
) -> (SinkId, Arc<Mutex<Backlog>>) {
    let backlog = Arc::new(Mutex::new(Backlog::default()));
    let sink = profiler.add_sink(Box::new(BacklogSink {
        backlog: Arc::clone(&backlog),
        budget: Arc::clone(profiler.budget()),
        wake,
    }));
    (sink, backlog)
}

/// Забрать накопленное в `into` (прежнее содержимое `into` уходит) и
/// вернуть память бюджету. Без фонового коллектора сперва сливает
/// профайлер сам.
pub(crate) fn take_backlog(
    profiler: &Profiler,
    backlog: &Mutex<Backlog>,
    into: &mut Snapshot,
    stats: &mut CollectorStats,
) {
    if !profiler.collector_running() {
        profiler.drain_now();
    }
    {
        let mut b = lock(backlog);
        std::mem::swap(&mut b.pending, into);
        b.pending.clear();
        profiler.budget().release(b.reserved);
        b.reserved = 0;
        stats.backlog_dropped_blocks += std::mem::take(&mut b.dropped_blocks);
    }
    stats.syncs += 1;
    stats.dropped_events += into.dropped_events;
}

/// Отцепить синк и вернуть бюджету память бэклога.
pub(crate) fn detach_backlog(profiler: &Profiler, sink: SinkId, backlog: &Mutex<Backlog>) {
    // Без слива: коллектор уходит, данные ему больше не нужны.
    drop(profiler.detach_sink(sink));
    let mut b = lock(backlog);
    profiler.budget().release(b.reserved);
    b.reserved = 0;
    b.pending.clear();
}

impl Sink for BacklogSink {
    fn on_snapshot(&mut self, snapshot: &Snapshot) {
        let bytes = snapshot.byte_len();
        let mut b = lock(&self.backlog);
        if !self.budget.try_reserve(bytes) {
            // Drop-oldest: выбрасываем накопленное, свежее важнее.
            self.budget.release(b.reserved);
            b.reserved = 0;
            b.dropped_blocks += b.pending.blocks.len() as u64;
            b.pending.clear();
            if !self.budget.try_reserve(bytes) {
                b.dropped_blocks += snapshot.blocks.len() as u64;
                // Таблицы определений нужны и без блоков.
                let mut tables = Snapshot::new();
                tables.info = Arc::clone(&snapshot.info);
                tables.locations = Arc::clone(&snapshot.locations);
                tables.plots = Arc::clone(&snapshot.plots);
                tables.threads = Arc::clone(&snapshot.threads);
                tables.dropped_events = snapshot.dropped_events;
                b.pending.append_copy(&tables);
                return;
            }
        }
        b.reserved += bytes;
        b.pending.append_copy(snapshot);
        drop(b);
        if let Some(wake) = &self.wake {
            wake.notify();
        }
    }
}

/// Владелец живой истории: синк профайлера, приём раз в кадр, удержание.
///
/// ```
/// use prof_core::{Collector, Profiler};
///
/// let profiler = Profiler::manual();
/// profiler.set_enabled(true);
/// let mut collector = Collector::new(profiler.clone());
/// {
///     let slot = prof_core::LocationSlot::new();
///     let _zone = profiler.zone(&slot, prof_core::Location::new("work", file!(), line!(), "doc"));
///     profiler.advance(10);
/// }
/// assert!(collector.update());
/// assert_eq!(collector.capture().zone_count(), 1);
/// ```
#[derive(Debug)]
pub struct Collector {
    profiler: Profiler,
    sink: SinkId,
    backlog: Arc<Mutex<Backlog>>,
    capture: Capture,
    snapshot: Snapshot,
    retention: Retention,
    paused: bool,
    stats: CollectorStats,
}

impl Collector {
    /// Коллектор с удержанием по умолчанию ([`Retention::default`]).
    #[must_use]
    pub fn new(profiler: Profiler) -> Self {
        let (sink, backlog) = attach_backlog(&profiler, None);
        Self {
            profiler,
            sink,
            backlog,
            capture: Capture::new(),
            snapshot: Snapshot::new(),
            retention: Retention::default(),
            paused: false,
            stats: CollectorStats::default(),
        }
    }

    /// Профайлер.
    #[inline]
    #[must_use]
    pub fn profiler(&self) -> &Profiler {
        &self.profiler
    }

    /// Живая история.
    #[inline]
    #[must_use]
    pub fn capture(&self) -> &Capture {
        &self.capture
    }

    /// Живая история для изменения (очистка, ручное удержание).
    #[inline]
    pub fn capture_mut(&mut self) -> &mut Capture {
        &mut self.capture
    }

    /// Последние принятые сливы (слитые в один снимок).
    #[inline]
    #[must_use]
    pub fn last_snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Политика удержания.
    #[inline]
    #[must_use]
    pub fn retention(&self) -> Retention {
        self.retention
    }

    /// Задать политику удержания (применится на следующем `update`).
    #[inline]
    pub fn set_retention(&mut self, retention: Retention) {
        self.retention = retention;
    }

    /// Пауза: `update` продолжает забирать сливы (память программы не
    /// растёт), но выбрасывает их — история замирает. Вьюер на паузе
    /// показывает то, что было до неё.
    #[inline]
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// На паузе.
    #[inline]
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Счётчики.
    #[inline]
    #[must_use]
    pub fn stats(&self) -> CollectorStats {
        self.stats
    }

    /// Принять накопленные сливы. Без фонового коллектора сперва сливает
    /// профайлер сам. `true` — история изменилась.
    pub fn update(&mut self) -> bool {
        self.update_with(|_| {})
    }

    /// Как [`Collector::update`], но сперва показывает принятое `tee`
    /// (например, запись в свой файл) — и на паузе тоже.
    pub fn update_with(&mut self, tee: impl FnOnce(&Snapshot)) -> bool {
        take_backlog(
            &self.profiler,
            &self.backlog,
            &mut self.snapshot,
            &mut self.stats,
        );
        tee(&self.snapshot);
        let bytes = self.snapshot.byte_len() as u64;
        if self.paused {
            self.stats.discarded_bytes += bytes;
            return false;
        }
        self.stats.bytes += bytes;
        let changed = !self.snapshot.is_empty();
        if changed {
            self.capture.ingest(&self.snapshot);
        }
        let retained = self.capture.enforce(&self.retention).is_some();
        changed || retained
    }

    /// Забыть историю (профайлер продолжает писать).
    pub fn clear(&mut self) {
        self.capture.clear();
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        detach_backlog(&self.profiler, self.sink, &self.backlog);
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
