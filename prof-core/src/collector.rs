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
//! своём потоке, UI читает опубликованные снимки.
//!
//! Событие «есть новые данные» — [`Collector::set_on_data`]: UI заказывает
//! кадр по нему, без опроса по таймеру. Без фонового коллектора `update`,
//! слив всё, засыпает по протоколу ворот ([`crate::gate`]) — будит первая
//! запись после сна; с фоновым — событие даёт синк, когда в бэклог пришли
//! данные после того, как `update` его опустошил.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::capture::{Capture, Retention};
use crate::format::{BlockMeta, has_memory_records, strip_memory_records};
use crate::gate::Sleep;
use crate::profiler::{DataHook, Profiler};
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
    /// Блоков выброшено из переполненного бэклога (UI не успевал) — вместе
    /// с зонами этих блоков: история видит разрыв (`Integrity::lost_blocks`).
    /// Бэклог сначала прореживает память ([`CollectorStats::backlog_thinned_events`])
    /// и блоки выбрасывает, только когда этого не хватило.
    pub backlog_dropped_blocks: u64,
    /// Записей учёта памяти, убранных из блоков переполненного бэклога
    /// (зоны и прочее в этих блоках сохранены; убранное видно в истории
    /// как потеря: `Integrity::dropped_events`, «запись памяти неполная»).
    pub backlog_thinned_events: u64,
    /// Опубликовано снимков ([`crate::LiveCapture`]).
    pub publishes: u64,
    /// Цена последнего снимка (клон истории), нс.
    pub last_publish_ns: u64,
    /// Время приёма (разбор блоков, удержание), нс — всего.
    pub ingest_ns: u64,
}

impl CollectorStats {
    /// Добавить счётчики `other` (накопленные отдельно, вне мьютекса);
    /// цена последнего снимка — заменить, если она есть в `other`.
    pub(crate) fn accumulate(&mut self, other: &Self) {
        self.syncs += other.syncs;
        self.bytes += other.bytes;
        self.discarded_bytes += other.discarded_bytes;
        self.dropped_events += other.dropped_events;
        self.backlog_dropped_blocks += other.backlog_dropped_blocks;
        self.backlog_thinned_events += other.backlog_thinned_events;
        self.publishes += other.publishes;
        self.ingest_ns += other.ingest_ns;
        if other.last_publish_ns != 0 {
            self.last_publish_ns = other.last_publish_ns;
        }
    }
}

/// Бэклог между коллектором профайлера и приёмом в историю.
#[derive(Default)]
pub(crate) struct Backlog {
    pending: Snapshot,
    reserved: usize,
    dropped_blocks: u64,
    /// Записей памяти, убранных прореживанием.
    thinned_events: u64,
    /// Первые столько блоков `pending` уже без записей памяти (повторный
    /// просмотр при следующем переполнении не нужен).
    thinned_prefix: usize,
    /// Обработчик «есть новые данные» ([`Collector::set_on_data`]).
    on_data: Option<DataHook>,
    /// Потребитель забрал всё (`update`) и ждёт события: следующий
    /// значимый слив зовёт `on_data` (один раз, потом — до следующего
    /// `update`).
    armed: bool,
    /// Поток, данные которого сами по себе событие не дают (0 — нет).
    ignore: u32,
}

impl std::fmt::Debug for Backlog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backlog")
            .field("reserved", &self.reserved)
            .field("dropped_blocks", &self.dropped_blocks)
            .field("armed", &self.armed)
            .finish_non_exhaustive()
    }
}

impl Backlog {
    /// Забыть накопленное (бюджет возвращает вызывающий).
    fn clear_pending(&mut self) {
        self.pending.clear();
        self.thinned_prefix = 0;
    }

    /// Убрать записи памяти из накопленных блоков потоков: зоны остаются.
    /// Освободившиеся байты возвращаются бюджету.
    fn thin_pending(&mut self, budget: &Budget) {
        let mut scratch = Vec::new();
        for block in &mut self.pending.blocks[self.thinned_prefix..] {
            if block.stream_id == 0 {
                continue;
            }
            if let Some(n) = strip_memory_records(&block.bytes, &mut scratch) {
                // Новый блок — свой буфер по его размеру; прежний большой
                // буфер освобождается (бюджет считает байты блоков, а не
                // ёмкость чужих буферов).
                let thin = std::mem::take(&mut scratch);
                let freed = block.bytes.len().saturating_sub(thin.len());
                block.meta = BlockMeta::scan(&thin);
                block.bytes = thin;
                budget.release(freed);
                self.reserved = self.reserved.saturating_sub(freed);
                self.thinned_events += n;
            }
        }
        self.thinned_prefix = self.pending.blocks.len();
    }

    /// Слив пришёл в бэклог: если потребитель ждёт события и слив значим —
    /// снять ожидание и вернуть обработчик (звать вне блокировки).
    fn fire(&mut self, snapshot: &Snapshot) -> Option<DataHook> {
        if !self.armed || !significant(snapshot, self.ignore) {
            return None;
        }
        self.armed = false;
        self.on_data.clone()
    }
}

/// Значимы ли данные слива для события: потери или блоки потоков, кроме
/// игнорируемого (системные блоки — определения и калибровка часов — сами
/// по себе события не дают).
pub(crate) fn significant(snapshot: &Snapshot, ignore: u32) -> bool {
    snapshot.dropped_events > 0
        || snapshot
            .blocks
            .iter()
            .any(|b| b.stream_id != 0 && (ignore == 0 || b.stream_id != ignore))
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
        b.thinned_prefix = 0;
        stats.backlog_dropped_blocks += std::mem::take(&mut b.dropped_blocks);
        stats.backlog_thinned_events += std::mem::take(&mut b.thinned_events);
        // Всё забрано: следующий значимый слив — событие.
        b.armed = true;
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
    b.clear_pending();
}

impl Sink for BacklogSink {
    fn on_snapshot(&mut self, snapshot: &Snapshot) {
        // Пустой слив (пустая преамбула) — ни копии, ни пробуждения
        // потока приёма.
        if snapshot.is_empty() && snapshot.dropped_events == 0 {
            return;
        }
        let bytes = snapshot.byte_len();
        let mut b = lock(&self.backlog);
        if self.budget.try_reserve(bytes) {
            b.reserved += bytes;
            b.pending.append_copy(snapshot);
        } else {
            self.overflow(&mut b, snapshot, bytes);
        }
        let hook = b.fire(snapshot);
        drop(b);
        // Потери — тоже событие: приём должен их увидеть.
        if let Some(wake) = &self.wake {
            wake.notify();
        }
        if let Some(hook) = hook {
            hook();
        }
    }
}

impl BacklogSink {
    /// Слив `snapshot` (`bytes` байт) не помещается в бюджет (UI не
    /// успевает). Политика (SPEC §4.3): записи памяти на порядки объёмнее
    /// зон, поэтому сперва прореживаем их — убираем из накопленного, затем
    /// из нового слива; блоки с зонами выбрасываем (drop-oldest, свежее
    /// важнее), только если и так не помещается.
    fn overflow(&self, b: &mut Backlog, snapshot: &Snapshot, bytes: usize) {
        b.thin_pending(&self.budget);
        if self.budget.try_reserve(bytes) {
            b.reserved += bytes;
            b.pending.append_copy(snapshot);
            return;
        }
        // Копия без памяти — только если в сливе есть что убирать.
        let thin = snapshot
            .blocks
            .iter()
            .any(|blk| blk.stream_id != 0 && has_memory_records(&blk.bytes))
            .then(|| {
                let mut thin = Snapshot::new();
                let removed = thin.append_copy_thin(snapshot);
                (thin, removed)
            })
            .filter(|(_, removed)| *removed > 0);
        if let Some((thin, removed)) = &thin {
            let thin_bytes = thin.byte_len();
            if self.budget.try_reserve(thin_bytes) {
                b.thinned_events += removed;
                b.reserved += thin_bytes;
                b.pending.append_copy(thin);
                return;
            }
        }
        // Зоны тоже не помещаются: выбрасываем накопленное (его
        // прореженные события в `dropped_blocks` уже учтены блоками).
        self.budget.release(b.reserved);
        b.reserved = 0;
        b.dropped_blocks += b.pending.blocks.len() as u64;
        b.clear_pending();
        if self.budget.try_reserve(bytes) {
            b.reserved += bytes;
            b.pending.append_copy(snapshot);
        } else if let Some((thin, removed)) = thin
            && self.budget.try_reserve(thin.byte_len())
        {
            b.thinned_events += removed;
            b.reserved += thin.byte_len();
            b.pending.append_copy(&thin);
        } else {
            b.dropped_blocks += snapshot.blocks.len() as u64;
            // Таблицы определений нужны и без блоков.
            let mut tables = Snapshot::new();
            tables.info = Arc::clone(&snapshot.info);
            tables.locations = Arc::clone(&snapshot.locations);
            tables.location_origins = Arc::clone(&snapshot.location_origins);
            tables.location_origins_key = snapshot.location_origins_key.clone();
            tables.plots = Arc::clone(&snapshot.plots);
            tables.threads = Arc::clone(&snapshot.threads);
            tables.dropped_events = snapshot.dropped_events;
            b.pending.append_copy(&tables);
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
    /// Обработчик «данные появились» в профайлере (без фонового
    /// коллектора) — номер для снятия.
    waker: Option<u64>,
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
            waker: None,
        }
    }

    /// Событие «есть новые данные для [`Collector::update`]» — UI вешает
    /// сюда запрос перерисовки вместо опроса по таймеру (`None` — снять).
    ///
    /// Зовётся не чаще раза на период простоя, из чужого потока:
    ///
    /// * без фонового коллектора — из холодного пути записи: первая запись
    ///   после того, как `update` слил всё и уснул (протокол ворот,
    ///   [`crate::gate`]); сам `update`, нашедший данные после барьера, —
    ///   тоже (ещё один кадр);
    /// * с фоновым — из потока коллектора: первый значимый слив в бэклог
    ///   после того, как `update` его опустошил.
    ///
    /// Хвост после выключения записи (концы зон, открытых до него) и
    /// включение записи из кода приходят тем же событием. Обработчик
    /// может звать что угодно, кроме методов этого `Collector` (он занят
    /// в UI) — обычно `egui::Context::request_repaint`.
    pub fn set_on_data(&mut self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Some(id) = self.waker.take() {
            self.profiler.remove_data_waker(id);
        }
        let ignore = {
            let mut b = lock(&self.backlog);
            b.on_data.clone_from(&hook);
            b.ignore
        };
        if let Some(hook) = hook {
            self.waker = Some(self.profiler.add_data_waker(hook, ignore));
        }
    }

    /// Поток (`stream_id` = [`crate::current_thread_id`] на нём), записи
    /// которого сами по себе событие [`Collector::set_on_data`] не дают —
    /// поток UI, профилирующий собственный кадр (иначе кадр → зоны →
    /// событие → кадр крутились бы вечно). Его данные не теряются: их
    /// примет следующий `update`. `None` — снять.
    pub fn set_ignore_thread(&mut self, stream_id: Option<u32>) {
        let hook = {
            let mut b = lock(&self.backlog);
            b.ignore = stream_id.unwrap_or(0);
            b.on_data.clone()
        };
        // Перерегистрировать обработчик профайлера с новым фильтром.
        self.set_on_data(hook);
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
        // Приём истории — память профайлера, а не программы: не писать её
        // выделения (иначе каждый приём порождал бы новые события).
        let _quiet = crate::mem::quiet();
        take_backlog(
            &self.profiler,
            &self.backlog,
            &mut self.snapshot,
            &mut self.stats,
        );
        // Без фонового коллектора потребитель — сам `update`: слив всё,
        // засыпаем по протоколу ворот; первая запись после этого зовёт
        // `on_data`. Без обработчика спать незачем (некого будить).
        if self.waker.is_some()
            && !self.profiler.collector_running()
            && !matches!(self.profiler.try_sleep(), Sleep::Slept | Sleep::StillAsleep)
        {
            // Данные пришли между сливом и сном (или спать без таймера
            // нельзя): ещё один `update` — событием.
            let hook = lock(&self.backlog).on_data.clone();
            if let Some(hook) = hook {
                hook();
            }
        }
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
        if let Some(id) = self.waker.take() {
            self.profiler.remove_data_waker(id);
        }
        detach_backlog(&self.profiler, self.sink, &self.backlog);
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{AllocRecord, BlockWriter};
    use crate::location::LocationId;
    use crate::snapshot::WireBlock;

    /// Блок потока: много записей памяти и несколько зон.
    fn heavy_block(seq: u64) -> WireBlock {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 1, seq, 0);
        for k in 0..2_000u64 {
            let p = AllocRecord {
                ptr: 0x1000 + k * 64,
                size: 16,
                align: 8,
                weight: 16,
                ..AllocRecord::default()
            };
            w.mem_alloc(100 + k, &p);
            w.mem_free(100 + k, 0x1000 + k * 64, 0, 0);
        }
        for z in 0..5u64 {
            w.zone_begin(5_000 + z * 10, LocationId::from_raw(1));
            w.zone_end(5_005 + z * 10, false);
        }
        let meta = w.meta().clone();
        WireBlock {
            stream_id: 1,
            bytes: w.finish(),
            meta,
        }
    }

    /// Прореживание возвращает бюджету ровно разницу размеров и не держит
    /// большой буфер прежнего блока: бюджет по-прежнему ограничивает память.
    #[test]
    fn thin_pending_releases_the_freed_bytes_and_buffers() {
        let budget = Budget::new(1 << 20);
        let mut b = Backlog::default();
        for seq in 0..3 {
            let blk = heavy_block(seq);
            assert!(budget.try_reserve(blk.bytes.len()));
            b.reserved += blk.bytes.len();
            b.pending.blocks.push(blk);
        }
        let before = b.reserved;
        assert_eq!(budget.used(), before);
        b.thin_pending(&budget);
        let after: usize = b.pending.blocks.iter().map(|x| x.bytes.len()).sum();
        assert!(after < before / 10, "{after} из {before}");
        assert_eq!(b.reserved, after);
        assert_eq!(budget.used(), after, "бюджет вернул разницу");
        assert_eq!(b.thinned_events, 3 * 4_000);
        for blk in &b.pending.blocks {
            assert!(
                blk.bytes.capacity() <= blk.bytes.len() + 64,
                "буфер {} при длине {}",
                blk.bytes.capacity(),
                blk.bytes.len()
            );
            assert_eq!(blk.meta.records, BlockMeta::scan(&blk.bytes).records);
        }
        // Повтор — ничего не меняет (блоки уже без памяти).
        b.thin_pending(&budget);
        assert_eq!(budget.used(), after);
        assert_eq!(b.thinned_events, 3 * 4_000);
    }
}
