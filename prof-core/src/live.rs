//! Живая история с приёмом в своём потоке: [`LiveCapture`] (любой
//! источник данных, [`LiveSource`]) и [`LiveCollector`] (источник —
//! профайлер этого процесса).
//!
//! [`crate::Collector`] принимает сливы в потоке, который зовёт `update`
//! — обычно UI. При плотной записи (миллионы зон в секунду) приём —
//! десятки миллисекунд на кадр (≈ 90 нс на зону), и UI не держит 60 fps.
//!
//! Здесь история устроена как **публикация снимков** (RCU): поток
//! `prof-ingest` один владеет изменяемой историей, принимает данные
//! источника и время от времени публикует снимок `Arc<Capture>`
//! ([`Capture::snapshot`]): он делит с историей всё неизменное — куски
//! хранилищ, дорожки и ряды без новых данных — и копирует только открытые
//! части хранилищ (≤ 64 элементов), `O(дорожки × глубины)`, без `O(n)`.
//! UI берёт последний снимок ([`LiveCapture::read`] — копия указателя)
//! и рисует его сколько угодно долго: **UI никогда не ждёт приём, приём
//! никогда не ждёт UI** (блокировку записи, которую мог бы удерживать
//! вытесненный планировщиком поток, UI не берёт вовсе).
//!
//! Всё по событиям: поток спит, пока источник не разбудит его
//! ([`LiveWaker`]); снимок публикуется после принятой партии, не чаще
//! [`LiveCapture::MIN_PUBLISH_INTERVAL`] и не чаще, чем раз в восемь
//! своих цен клонирования (≤ 12 % потока приёма); отложенная публикация
//! ждёт дедлайна, а не опроса. Публикация зовёт обработчик
//! [`LiveCapture::set_on_change`] — UI заказывает кадр; в простое кадров
//! нет. Приложение, профилирующее собственный кадр UI, регистрирует поток
//! UI ([`LiveCapture::set_ignore_thread`]): публикации, в которых
//! изменились только его данные, обработчик не зовут — иначе кадр → зоны →
//! публикация → кадр крутились бы вечно.
//!
//! ```
//! use prof_core::{LiveCollector, Location, LocationSlot, Profiler};
//!
//! let profiler = Profiler::manual();
//! profiler.set_enabled(true);
//! let live = LiveCollector::new(profiler.clone()).expect("поток приёма");
//! {
//!     let slot = LocationSlot::new();
//!     let _zone = profiler.zone(&slot, Location::new("work", file!(), line!(), "doc"));
//!     profiler.advance(10);
//! }
//! live.flush(); // принять и опубликовать всё записанное
//! assert_eq!(live.read().zone_count(), 1);
//! ```

use std::collections::HashSet;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::{Annotation, Capture, Retention};
use crate::collector::{
    Backlog, CollectorStats, Signal, attach_backlog, detach_backlog, lock, take_backlog,
};
use crate::format::{BlockReader, BlockWriter, StreamInfo};
use crate::profiler::Profiler;
use crate::sink::SinkId;
use crate::snapshot::{Snapshot, WireBlock};

/// Источник данных живой истории. Методы зовутся из потока приёма (и из
/// [`LiveCapture::flush`]) — по одному, под общим мьютексом.
pub trait LiveSource: Send + 'static {
    /// Забрать накопленное в `into` (прежнее содержимое `into` уходит),
    /// учесть его в `stats`.
    fn take(&mut self, into: &mut Snapshot, stats: &mut CollectorStats);

    /// Перед синхронным [`LiveCapture::flush`]: сделать всё записанное к
    /// этому моменту доступным для `take` (профайлер — слить кольца).
    fn prepare_flush(&mut self) {}
}

/// Разбудить поток приёма: у источника появились данные.
#[derive(Clone, Debug)]
pub struct LiveWaker(Arc<Signal>);

impl LiveWaker {
    /// Разбудить.
    pub fn wake(&self) {
        self.0.notify();
    }
}

/// Обработчик события «опубликован новый снимок».
type OnChange = Arc<dyn Fn() + Send + Sync>;

/// Изменяемая сторона: история, рабочий слив, источник, состояние
/// публикации. Мьютекс сериализует приём, `flush` и правки.
struct Work {
    capture: Capture,
    snapshot: Snapshot,
    source: Box<dyn LiveSource>,
    /// Есть неопубликованные изменения.
    dirty: bool,
    /// Среди них есть значимые — обработчик `on_change` нужно позвать
    /// (не только данные игнорируемого потока, см.
    /// [`LiveCapture::set_ignore_thread`]).
    significant: bool,
    last_publish: Option<Instant>,
    last_clone: Duration,
    /// Отсоединение от источника и возвращение
    /// ([`LiveCollector::detach`] / [`LiveCollector::attach`]).
    resync: Resync,
}

/// Цвет отметки «отсоединено» (`0xRRGGBB`).
const DETACHED_COLOR: u32 = 0x80_80_80;

/// Разрыв «отсоединено»: пропуск осознанный — не потеря блоков, не
/// висящие открытые зоны, не ложные утечки.
#[derive(Debug, Default)]
struct Resync {
    /// Отсоединена: конец истории в момент отсоединения, нс.
    detached_at: Option<u64>,
    /// Подключена снова, данных ещё не было: отметка «отсоединено» и
    /// перезапуск учёта памяти ждут первого блока потока (его время —
    /// конец разрыва). Значение — начало разрыва, нс.
    pending_mark: Option<u64>,
    /// Потоки истории, чей первый блок после подключения ещё не пришёл:
    /// их разрыв `seq` — отсоединение, а не потеря транспорта.
    streams: HashSet<u32>,
}

/// Пустой блок потока `stream_id` с номером `seq` — повод для
/// [`Capture::ingest_paused`] закрыть открытые зоны и удержания потока и
/// ждать следующим блок `seq + 1`.
fn empty_block(stream_id: u32, seq: u64) -> WireBlock {
    let mut w = BlockWriter::new();
    w.begin(Vec::new(), stream_id, seq, 0);
    let (bytes, meta) = w.finish_with_meta();
    WireBlock {
        stream_id,
        bytes,
        meta,
    }
}

/// Слив из готовых блоков с шапкой `info` (для [`Capture::ingest_paused`]).
fn crafted(info: Arc<StreamInfo>, blocks: Vec<WireBlock>) -> Snapshot {
    let mut s = Snapshot::new();
    s.info = info;
    s.blocks = blocks;
    s
}

impl Resync {
    /// Отсоединение (всё принятое уже в истории): открытые зоны и
    /// удержания блокировок закрываются в последний известный момент
    /// потока — как на паузе, их концы не придут. `true` — история
    /// изменилась.
    fn detach(&mut self, capture: &mut Capture) -> bool {
        self.pending_mark = None;
        self.streams.clear();
        let Some(info) = capture.info().cloned() else {
            // Ничего не принято — и отмечать нечего.
            self.detached_at = Some(0);
            return false;
        };
        let blocks: Vec<WireBlock> = capture
            .lanes()
            .filter(|l| !l.exited)
            .map(|l| empty_block(l.thread_id, l.next_seq.unwrap_or(1).saturating_sub(1)))
            .collect();
        let changed = !blocks.is_empty() && capture.ingest_paused(&crafted(Arc::new(info), blocks));
        self.detached_at = Some(capture.last_event_ns());
        changed
    }

    /// Возвращение: известные потоки ждут первого блока (их разрыв `seq`
    /// — отсоединение), отметка — первых данных.
    fn attach(&mut self, capture: &Capture) {
        let Some(from) = self.detached_at.take() else {
            return;
        };
        self.streams = capture.lanes().map(|l| l.thread_id).collect();
        self.pending_mark = (capture.lanes().len() > 0).then_some(from);
    }

    /// Перед приёмом слива `snapshot`: первым после подключения блокам
    /// известных потоков — пустой блок с предыдущим номером (история
    /// ждёт именно их `seq`); с первыми данными — отметка «отсоединено» и
    /// перезапуск учёта памяти (выделения до разрыва — «судьба
    /// неизвестна», их освобождения после — «до начала учёта», а не
    /// утечки и не аномалии). `true` — история изменилась.
    fn before_ingest(&mut self, capture: &mut Capture, snapshot: &Snapshot) -> bool {
        if self.streams.is_empty() && self.pending_mark.is_none() {
            return false;
        }
        let mut blocks = Vec::new();
        let mut first_ns: Option<u64> = None;
        for b in &snapshot.blocks {
            if b.stream_id == 0 {
                continue;
            }
            let Ok(reader) = BlockReader::new(&b.bytes) else {
                continue;
            };
            let header = reader.header();
            let t = snapshot.info.ticks_to_ns(header.base_tick);
            first_ns = Some(first_ns.map_or(t, |f| f.min(t)));
            if self.streams.remove(&b.stream_id) && header.seq > 0 {
                blocks.push(empty_block(b.stream_id, header.seq - 1));
            }
        }
        let mut changed = false;
        if let (Some(from), Some(to)) = (self.pending_mark, first_ns) {
            self.pending_mark = None;
            if !capture.mem().is_empty() {
                // Перезапуск учёта сразу после начала разрыва: всё до
                // него уже принято, всё после — позже.
                let mut w = BlockWriter::new();
                w.begin(Vec::new(), 0, 0, 0);
                w.mem_sample_mark(snapshot.info.ns_to_ticks(from).saturating_add(1), 0);
                let (bytes, meta) = w.finish_with_meta();
                blocks.push(WireBlock {
                    stream_id: 0,
                    bytes,
                    meta,
                });
            }
            capture.add_annotation(Annotation {
                start_ns: from,
                end_ns: to.max(from),
                color: Some(DETACHED_COLOR),
                text: LiveCollector::DETACHED_ANNOTATION.to_owned(),
                thread_id: 0,
                user: false,
            });
            changed = true;
        }
        if !blocks.is_empty() {
            changed |= capture.ingest_paused(&crafted(Arc::clone(&snapshot.info), blocks));
        }
        changed
    }
}

struct Shared {
    work: Mutex<Work>,
    /// Последний опубликованный снимок (держится наносекунды — только
    /// копия указателя).
    published: Mutex<Arc<Capture>>,
    stats: Mutex<CollectorStats>,
    retention: Mutex<Retention>,
    paused: AtomicBool,
    stop: AtomicBool,
    version: AtomicU64,
    signal: Arc<Signal>,
    on_change: Mutex<Option<OnChange>>,
    /// Кто сейчас выполняет обработчик и была ли за это время публикация
    /// из другого потока (см. [`Shared::after_publish`]).
    hook_state: Mutex<HookState>,
    /// Поток (`stream_id`), изменения которого сами по себе обработчик
    /// не зовут (0 — нет).
    ignore: AtomicU32,
}

/// Состояние вызова обработчика `on_change`.
#[derive(Debug, Default)]
struct HookState {
    /// Поток, выполняющий обработчик.
    running: Option<std::thread::ThreadId>,
    /// Во время выполнения была публикация из другого потока: позвать
    /// обработчик ещё раз.
    again: bool,
}

/// Значимы ли для обработчика данные слива: события потоков, кроме
/// игнорируемого, и потери. Без фильтра — любой непустой слив. С фильтром
/// системные блоки (определения, калибровка часов, приходящая вместе с
/// данными) сами по себе не значимы: иначе поток UI, профилирующий свой
/// кадр, раз в секунду (калибровка) заказывал бы себе кадр вечно.
fn significant(snapshot: &Snapshot, ignore: u32) -> bool {
    if snapshot.malformed_blocks > 0 || snapshot.transport_dropped_blocks > 0 {
        return true;
    }
    if ignore == 0 {
        return !snapshot.is_empty() || snapshot.dropped_events > 0;
    }
    snapshot.dropped_events > 0
        || snapshot
            .blocks
            .iter()
            .any(|b| b.stream_id != 0 && b.stream_id != ignore)
}

/// Редкий append-only путь: quiet допустим лишь при доказанном использовании
/// КАЖДОГО нового id текущими ignored records. Без происхождения metadata
/// неизвестное считается значимым; не выводим владельца из наличия stream0.
fn new_definitions_used_by_ignored(
    snapshot: &Snapshot,
    start: usize,
    end: usize,
    ignore: u32,
) -> bool {
    use crate::format::{BlockReader, Record};
    if end <= start || end - start > crate::capture::MAX_CALLSITE_INDEX {
        return false;
    }
    let mut referenced = vec![false; end - start];
    // Только точная локальная provenance: tables и origins одной версии.
    // Transport/файл/неполная пара не дают права считать определения UI-событием.
    if snapshot.location_origins.len() == snapshot.locations.len() {
        for (i, bit) in referenced.iter_mut().enumerate() {
            *bit = snapshot.location_origin(start + i) == Some(ignore);
        }
    }

    let mut mark = |id: crate::LocationId| {
        if let Some(index) = id.index().and_then(|i| i.checked_sub(start))
            && let Some(bit) = referenced.get_mut(index)
        {
            *bit = true;
        }
    };
    for block in snapshot.blocks.iter().filter(|b| b.stream_id == ignore) {
        let Ok(reader) = BlockReader::new(&block.bytes) else {
            return false;
        };
        for record in reader.with_minor(snapshot.info.minor) {
            let Ok(record) = record else {
                return false;
            };
            match record {
                Record::ZoneBegin { callsite, .. } | Record::Message { callsite, .. } => {
                    mark(callsite)
                }
                Record::FrameMark { frame_set, .. }
                | Record::FrameStart { frame_set, .. }
                | Record::FrameEnd { frame_set, .. } => mark(frame_set),
                Record::Plot { plot, .. } => mark(plot),
                Record::LockWait { lock, .. }
                | Record::LockObtain { lock, .. }
                | Record::LockRelease { lock, .. } => mark(lock),
                Record::LockMark { lock, site, .. } => {
                    mark(lock);
                    mark(site);
                }
                Record::MemAlloc { alloc, .. } => mark(crate::LocationId::from_raw(alloc.zone)),
                Record::MemRealloc { realloc, .. } => {
                    mark(crate::LocationId::from_raw(realloc.zone))
                }
                Record::MemFree { zone, .. } => mark(crate::LocationId::from_raw(zone)),
                _ => {}
            }
        }
    }
    referenced.into_iter().all(|used| used)
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("paused", &self.paused)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl Shared {
    /// Интервал публикации при цене клона `clone`.
    fn interval(clone: Duration) -> Duration {
        LiveCapture::MIN_PUBLISH_INTERVAL.max(clone * 8)
    }

    /// Опубликовать, если есть что и пора (`force` — немедленно).
    ///
    /// Возвращает, сколько ждать до отложенной публикации, и
    /// [`Published`] — его отдают в [`Shared::after_publish`] **после**
    /// снятия блокировки `work`.
    fn maybe_publish(&self, w: &mut Work, force: bool) -> (Option<Duration>, Published) {
        if !w.dirty {
            return (None, Published::NONE);
        }
        let interval = Self::interval(w.last_clone);
        if !force && let Some(at) = w.last_publish {
            let since = at.elapsed();
            if since < interval {
                return (Some(interval - since), Published::NONE);
            }
        }
        let started = Instant::now();
        // Снимок, а не `clone`: дорожки без новых данных до следующей
        // публикации не копируются вовсе.
        let snap = Arc::new(w.capture.snapshot());
        w.last_clone = started.elapsed();
        {
            let mut st = lock(&self.stats);
            st.publishes += 1;
            st.last_publish_ns = u64::try_from(w.last_clone.as_nanos()).unwrap_or(u64::MAX);
        }
        w.last_publish = Some(Instant::now());
        w.dirty = false;
        let notify = std::mem::take(&mut w.significant);
        // Под `published` — только обмен указателей: прежний снимок
        // (у последнего владельца — освобождение всей истории)
        // освобождается вне блокировок, `read` его не ждёт.
        let old = std::mem::replace(&mut *lock(&self.published), snap);
        self.version.fetch_add(1, Ordering::Release);
        (
            None,
            Published {
                old: Some(old),
                notify,
            },
        )
    }

    /// Завершить публикацию вне блокировок: освободить прежний снимок и
    /// позвать обработчик `on_change` (он может звать `read`, `flush`,
    /// `write`, `clear` — блокировки `work` на нём нет).
    ///
    /// Без рекурсии: публикация, случившаяся **внутри** обработчика (он
    /// сам позвал `flush`/`write`/`clear`), обработчик повторно не зовёт —
    /// о своей правке он знает. Публикация из **другого** потока, пока
    /// обработчик выполняется, ставит отметку — выполняющий поток зовёт
    /// обработчик ещё раз (в цикле, не рекурсией), так что последняя
    /// публикация не остаётся без события.
    fn after_publish(&self, published: Published) {
        let Published {
            old: Some(old),
            notify,
        } = published
        else {
            return;
        };
        drop(old);
        if !notify {
            return;
        }
        let me = std::thread::current().id();
        {
            let mut st = lock(&self.hook_state);
            match st.running {
                Some(t) if t == me => return,
                Some(_) => {
                    st.again = true;
                    return;
                }
                None => st.running = Some(me),
            }
        }
        // Паника обработчика не должна навсегда оставить «выполняется».
        struct Running<'a>(&'a Mutex<HookState>);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                let mut st = lock(self.0);
                st.running = None;
                st.again = false;
            }
        }
        let _running = Running(&self.hook_state);
        loop {
            let hook = lock(&self.on_change).clone();
            if let Some(hook) = hook {
                hook();
            }
            let mut st = lock(&self.hook_state);
            if !std::mem::take(&mut st.again) {
                break;
            }
        }
    }

    /// Правка изменяемой стороны под блокировкой `work`; `f` вернул
    /// `true` — изменение значимо (событие), в любом случае накопленное
    /// публикуется сразу.
    fn edit(&self, f: impl FnOnce(&mut Work) -> bool) {
        let mut guard = lock(&self.work);
        if f(&mut guard) {
            guard.dirty = true;
            guard.significant = true;
        }
        let (_, published) = self.maybe_publish(&mut guard, true);
        drop(guard);
        self.after_publish(published);
    }

    /// Забрать у источника, принять, удержать; опубликовать, если пора.
    /// Возвращает дедлайн отложенной публикации.
    fn pump(&self, flush: bool) -> Option<Duration> {
        // Память истории — не память программы: её выделения не пишутся
        // (иначе приём событий памяти порождал бы новые, вечно).
        let _quiet = crate::mem::quiet();
        let mut guard = lock(&self.work);
        let w = &mut *guard;
        if flush {
            w.source.prepare_flush();
        }
        // Источник считает в свои счётчики, не под мьютексом `stats`:
        // `take` может быть долгим (без фонового коллектора — слив
        // профайлера со всеми синками), а `stats()` из UI ждать не должен.
        let mut taken = CollectorStats::default();
        w.source.take(&mut w.snapshot, &mut taken);
        let bytes = w.snapshot.byte_len() as u64;
        let started = Instant::now();
        let integrity_before = w.capture.integrity();
        let definitions_before = w.capture.locations_revision();
        let definitions_len_before = w.capture.locations().len();
        let control_before = w.capture.control_revision();
        let ignore = self.ignore.load(Ordering::Relaxed);
        let names_before = w.capture.thread_names_revision_except(ignore);
        if w.resync.before_ingest(&mut w.capture, &w.snapshot) {
            w.dirty = true;
            w.significant = true;
        }
        let paused = self.paused.load(Ordering::Relaxed);
        if !paused && significant(&w.snapshot, self.ignore.load(Ordering::Relaxed)) {
            w.significant = true;
        }
        if paused {
            taken.discarded_bytes += bytes;
            // События потоков выбрасываются, определения и служебные
            // записи — нет: после паузы колсайты и потоки известны.
            if !w.snapshot.is_empty() && w.capture.ingest_paused(&w.snapshot) {
                w.dirty = true;
            }
        } else {
            taken.bytes += bytes;
            if !w.snapshot.is_empty() {
                w.capture.ingest(&w.snapshot);
                w.dirty = true;
            }
            let retention = *lock(&self.retention);
            if w.capture.enforce(&retention).is_some() {
                w.dirty = true;
            }
            taken.ingest_ns += u64::try_from(started.elapsed().as_nanos()).unwrap_or(0);
        }
        // Ошибка записи становится известна только внутри wire-декодера:
        // snapshot stream0/игнорируемого UI-потока заранее выглядит как
        // тихие определения. Пробуждаем по изменению integrity, а не по
        // каждому clock/defs блоку. Integrity/control/names сравниваются O(1);
        // только новые определения требуют O(newdefs + ignored wire bytes).
        let ignored_only = ignore != 0
            && w.snapshot.blocks.iter().any(|b| b.stream_id == ignore)
            && !w
                .snapshot
                .blocks
                .iter()
                .any(|b| b.stream_id != 0 && b.stream_id != ignore);
        let local_self_definitions = ignore != 0
            && w.capture.can_extend_locations_from(definitions_before)
            && w.snapshot.location_origins.len() == w.snapshot.locations.len()
            && w.capture.locations().len() > definitions_len_before
            && (definitions_len_before..w.capture.locations().len())
                .all(|i| w.snapshot.location_origin(i) == Some(ignore));
        let definitions_changed = w.capture.locations_revision() != definitions_before
            && !local_self_definitions
            && (!ignored_only
                || !w.capture.can_extend_locations_from(definitions_before)
                || !new_definitions_used_by_ignored(
                    &w.snapshot,
                    definitions_len_before,
                    w.capture.locations().len(),
                    ignore,
                ));
        if w.capture.integrity() != integrity_before
            || definitions_changed
            || w.capture.thread_names_revision_except(ignore) != names_before
            || w.capture.control_revision() != control_before
        {
            w.dirty = true;
            w.significant = true;
        }
        lock(&self.stats).accumulate(&taken);
        let (wait, published) = self.maybe_publish(w, flush);
        drop(guard);
        self.after_publish(published);
        wait
    }
}

/// Прежний снимок после публикации (`None` — публикации не было) и
/// нужно ли звать обработчик.
#[must_use]
struct Published {
    old: Option<Arc<Capture>>,
    notify: bool,
}

impl Published {
    const NONE: Self = Self {
        old: None,
        notify: false,
    };
}

/// Живая история с приёмом в потоке `prof-ingest` из [`LiveSource`] и
/// публикацией снимков (см. модуль).
#[derive(Debug)]
pub struct LiveCapture {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl LiveCapture {
    /// Наименьший интервал публикации снимков (≈ 60 кадров в секунду).
    pub const MIN_PUBLISH_INTERVAL: Duration = Duration::from_millis(16);

    /// История с удержанием по умолчанию и потоком приёма из `source`.
    /// Поток просыпается **только** по `waker` (источник зовёт
    /// [`LiveWaker::wake`], когда у него есть данные), по дедлайну
    /// отложенной публикации и при остановке.
    ///
    /// # Errors
    ///
    /// Поток не создан (ОС отказала).
    pub fn new(source: Box<dyn LiveSource>, waker: &LiveWaker) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            work: Mutex::new(Work {
                capture: Capture::new(),
                snapshot: Snapshot::new(),
                source,
                dirty: false,
                significant: false,
                last_publish: None,
                last_clone: Duration::ZERO,
                resync: Resync::default(),
            }),
            published: Mutex::new(Arc::new(Capture::new())),
            stats: Mutex::new(CollectorStats::default()),
            retention: Mutex::new(Retention::default()),
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            version: AtomicU64::new(0),
            signal: Arc::clone(&waker.0),
            on_change: Mutex::new(None),
            hook_state: Mutex::new(HookState::default()),
            ignore: AtomicU32::new(0),
        });
        let thread = {
            let shared = Arc::clone(&shared);
            // Поток приёма — внутренний для учёта памяти (создан «тихо»,
            // сам «тихий» с первой строки).
            crate::mem::spawn_internal(
                std::thread::Builder::new().name("prof-ingest".into()),
                move || {
                    let mut deadline: Option<Duration> = None;
                    while !shared.stop.load(Ordering::Acquire) {
                        // По событию; таймаут — только когда есть
                        // неопубликованные изменения.
                        match deadline {
                            None => shared.signal.wait_forever(),
                            Some(d) => shared.signal.wait(d),
                        }
                        if shared.stop.load(Ordering::Acquire) {
                            break;
                        }
                        deadline = shared.pump(false);
                    }
                },
            )?
        };
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Новый будильник для источника.
    #[must_use]
    pub fn waker() -> LiveWaker {
        LiveWaker(Arc::new(Signal::default()))
    }

    /// Последний опубликованный снимок истории. Дёшево (копия указателя),
    /// никогда не ждёт приём; держите сколько нужно — приём идёт дальше.
    #[must_use]
    pub fn read(&self) -> Arc<Capture> {
        Arc::clone(&lock(&self.shared.published))
    }

    /// Изменить живую историю (аннотации, ручное удержание). Пока guard
    /// жив, приём ждёт; при сбросе изменения публикуются сразу.
    #[must_use]
    pub fn write(&self) -> LiveWrite<'_> {
        LiveWrite {
            guard: Some(lock(&self.shared.work)),
            shared: &self.shared,
        }
    }

    /// Растёт с каждой публикацией снимка — повод перерисовать вид.
    #[inline]
    #[must_use]
    pub fn version(&self) -> u64 {
        self.shared.version.load(Ordering::Acquire)
    }

    /// Событие «опубликован новый снимок» (из потока приёма, а после
    /// `flush`/`write`/`clear` — из вызвавшего их потока; в простое —
    /// никогда). UI вешает сюда запрос перерисовки — без таймеров.
    /// Зовётся без внутренних блокировок: обработчику можно звать `read`,
    /// `flush`, `write`, `clear`. `None` — снять.
    pub fn set_on_change(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.shared.on_change) = hook;
    }

    /// Поток (`stream_id` = [`crate::current_thread_id`] на нём), чьи
    /// изменения сами по себе обработчик [`LiveCapture::set_on_change`] не
    /// зовут: публикация, в которой изменились только его дорожки (и
    /// служебные записи, приходящие с ними), проходит без события. Для
    /// приложения, профилирующего собственный кадр UI: иначе кадр → зоны
    /// → публикация → кадр крутились бы на частоте перерисовки вечно.
    /// Данные потока не теряются — они видны в следующем кадре, который
    /// закажет что-то другое. `None` — снять фильтр.
    pub fn set_ignore_thread(&self, stream_id: Option<u32>) {
        self.shared
            .ignore
            .store(stream_id.unwrap_or(0), Ordering::Relaxed);
    }

    /// Принять всё, что источник накопил к этому моменту, и опубликовать
    /// — в вызывающем потоке (тесты, сохранение, завершение).
    pub fn flush(&self) {
        let _ = self.shared.pump(true);
    }

    /// Политика удержания.
    #[must_use]
    pub fn retention(&self) -> Retention {
        *lock(&self.shared.retention)
    }

    /// Задать политику удержания (применится со следующей партией).
    pub fn set_retention(&self, retention: Retention) {
        *lock(&self.shared.retention) = retention;
        self.shared.signal.notify();
    }

    /// Пауза: данные забираются у источника, но события потоков
    /// выбрасываются — история замирает. Определения (колсайты, потоки,
    /// графики) и служебные записи принимаются: после паузы история
    /// знает всё, что появилось во время неё. Зоны, открытые к паузе,
    /// закрываются незавершёнными — их концы выброшены.
    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
    }

    /// На паузе.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Relaxed)
    }

    /// Забыть историю (публикуется сразу).
    pub fn clear(&self) {
        self.write().clear();
    }

    /// Счётчики.
    #[must_use]
    pub fn stats(&self) -> CollectorStats {
        *lock(&self.shared.stats)
    }
}

/// Правка живой истории ([`LiveCapture::write`]): при сбросе —
/// немедленная публикация.
pub struct LiveWrite<'a> {
    /// `Some` до `drop` (там блокировка снимается раньше, чем зовётся
    /// обработчик публикации).
    guard: Option<MutexGuard<'a, Work>>,
    shared: &'a Shared,
}

impl LiveWrite<'_> {
    fn work(&self) -> &Work {
        match &self.guard {
            Some(guard) => guard,
            None => unreachable!("блокировка снимается только в drop"),
        }
    }

    fn work_mut(&mut self) -> &mut Work {
        match &mut self.guard {
            Some(guard) => guard,
            None => unreachable!("блокировка снимается только в drop"),
        }
    }
}

impl std::fmt::Debug for LiveWrite<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveWrite").finish_non_exhaustive()
    }
}

impl Deref for LiveWrite<'_> {
    type Target = Capture;

    fn deref(&self) -> &Capture {
        &self.work().capture
    }
}

impl DerefMut for LiveWrite<'_> {
    fn deref_mut(&mut self) -> &mut Capture {
        let w = self.work_mut();
        // Правка пользователя (очистка, аннотация) — всегда событие.
        w.dirty = true;
        w.significant = true;
        &mut w.capture
    }
}

impl Drop for LiveWrite<'_> {
    fn drop(&mut self) {
        if let Some(mut guard) = self.guard.take() {
            let (_, published) = self.shared.maybe_publish(&mut guard, true);
            drop(guard);
            self.shared.after_publish(published);
        }
    }
}

impl Drop for LiveCapture {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.signal.notify();
        if let Some(thread) = self.thread.take() {
            // Последнюю ссылку отпустил сам поток приёма (обработчик
            // `on_change` держал её): ждать себя нельзя — поток и так
            // выходит, увидев `stop`.
            if thread.thread().id() == std::thread::current().id() {
                return;
            }
            // Паника потока приёма уже видна как «история не растёт»;
            // пробрасывать её в `drop` незачем.
            let _ = thread.join();
        }
    }
}

/// Подключение истории к профайлеру: синк и его бэклог.
#[derive(Debug)]
struct Attachment {
    sink: SinkId,
    backlog: Arc<Mutex<Backlog>>,
}

/// Подключение, общее для [`LiveCollector`] и его источника (`None` —
/// отсоединена).
type AttachSlot = Arc<Mutex<Option<Attachment>>>;

/// Источник — бэклог синка профайлера (отсоединённая история — пустой
/// источник).
struct ProfilerSource {
    profiler: Profiler,
    attachment: AttachSlot,
}

impl LiveSource for ProfilerSource {
    fn take(&mut self, into: &mut Snapshot, stats: &mut CollectorStats) {
        let backlog = lock(&self.attachment)
            .as_ref()
            .map(|a| Arc::clone(&a.backlog));
        match backlog {
            Some(backlog) => take_backlog(&self.profiler, &backlog, into, stats),
            None => into.clear(),
        }
    }

    fn prepare_flush(&mut self) {
        if lock(&self.attachment).is_some() {
            self.profiler.drain_now();
        }
    }
}

/// Живая история профайлера этого процесса с приёмом в потоке
/// `prof-ingest` (см. модуль): [`LiveCapture`] с источником — синком
/// профайлера (бэклог в бюджете, drop-oldest, §4.3).
///
/// # Отсоединение
///
/// [`LiveCollector::detach`] снимает синк, сохраняя историю: профайлер в
/// неё больше не пишет (в режиме «по требованию» без других синков —
/// запись выключается), поток приёма не просыпается, память бэклога
/// возвращается бюджету. [`LiveCollector::attach`] подключает снова: новый
/// синк получает преамбулу со всеми определениями (колсайты, потоки,
/// стеки, появившиеся за разрыв, известны), а разрыв помечается
/// осознанно — отметка [`LiveCollector::DETACHED_ANNOTATION`] на интервале, без потерь
/// блоков, без висящих открытых зон и ложных утечек (подробнее —
/// [`LiveCollector::detach`]).
#[derive(Debug)]
pub struct LiveCollector {
    live: LiveCapture,
    profiler: Profiler,
    attachment: AttachSlot,
    /// Сериализует `detach` / `attach`.
    switch: Mutex<()>,
    /// Поколение арендованного фонового коллектора профайлера (вернуть в
    /// `drop`; `None` — аренды нет).
    leased: Option<u64>,
}

impl LiveCollector {
    /// Текст отметки разрыва «отсоединено» ([`crate::Annotation::text`],
    /// `user: false`, `thread_id: 0`): интервал, пока история была
    /// отсоединена от профайлера ([`LiveCollector::detach`]). UI узнаёт
    /// отметку по этому тексту и подписывает её на своём языке.
    pub const DETACHED_ANNOTATION: &str = "prof:detached";

    /// Коллектор с удержанием по умолчанию и потоком приёма. Арендует
    /// фоновый коллектор профайлера (нет его — запускает с интервалом
    /// 1 мс): непустой слив будит приём — ни опроса, ни `update` в UI.
    /// Коллектор, запущенный так неявно, останавливается, когда уходит
    /// последний `LiveCollector` профайлера; запущенный явно
    /// ([`Profiler::start_collector`]) — остаётся.
    ///
    /// # Errors
    ///
    /// Поток не создан (ОС отказала).
    pub fn new(profiler: Profiler) -> std::io::Result<Self> {
        let leased = profiler.lease_collector(Duration::from_millis(1));
        let waker = LiveCapture::waker();
        let (sink, backlog) = attach_backlog(&profiler, Some(Arc::clone(&waker.0)));
        let attachment: AttachSlot = Arc::new(Mutex::new(Some(Attachment { sink, backlog })));
        let source = ProfilerSource {
            profiler: profiler.clone(),
            attachment: Arc::clone(&attachment),
        };
        match LiveCapture::new(Box::new(source), &waker) {
            Ok(live) => Ok(Self {
                live,
                profiler,
                attachment,
                switch: Mutex::new(()),
                leased,
            }),
            Err(e) => {
                if let Some(a) = lock(&attachment).take() {
                    detach_backlog(&profiler, a.sink, &a.backlog);
                }
                if let Some(generation) = leased {
                    profiler.release_collector(generation);
                }
                Err(e)
            }
        }
    }

    /// Профайлер.
    #[inline]
    #[must_use]
    pub fn profiler(&self) -> &Profiler {
        &self.profiler
    }

    /// Живая история (все операции [`LiveCapture`]).
    #[inline]
    #[must_use]
    pub fn live(&self) -> &LiveCapture {
        &self.live
    }

    /// См. [`LiveCapture::read`].
    #[must_use]
    pub fn read(&self) -> Arc<Capture> {
        self.live.read()
    }

    /// См. [`LiveCapture::write`].
    #[must_use]
    pub fn write(&self) -> LiveWrite<'_> {
        self.live.write()
    }

    /// См. [`LiveCapture::version`].
    #[must_use]
    pub fn version(&self) -> u64 {
        self.live.version()
    }

    /// См. [`LiveCapture::set_on_change`].
    pub fn set_on_change(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.live.set_on_change(hook);
    }

    /// См. [`LiveCapture::set_ignore_thread`].
    pub fn set_ignore_thread(&self, stream_id: Option<u32>) {
        self.live.set_ignore_thread(stream_id);
    }

    /// Принять и опубликовать всё, что профайлер записал к этому
    /// моменту, в вызывающем потоке (отсоединённая история — ничего).
    pub fn flush(&self) {
        self.live.flush();
    }

    /// См. [`LiveCapture::retention`].
    #[must_use]
    pub fn retention(&self) -> Retention {
        self.live.retention()
    }

    /// См. [`LiveCapture::set_retention`].
    pub fn set_retention(&self, retention: Retention) {
        self.live.set_retention(retention);
    }

    /// См. [`LiveCapture::set_paused`].
    pub fn set_paused(&self, paused: bool) {
        self.live.set_paused(paused);
    }

    /// На паузе.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.live.is_paused()
    }

    /// Забыть историю (профайлер продолжает писать).
    pub fn clear(&self) {
        self.live.clear();
    }

    /// Счётчики.
    #[must_use]
    pub fn stats(&self) -> CollectorStats {
        self.live.stats()
    }

    /// Отсоединить историю от профайлера, сохранив её: снять синк (в
    /// режиме «по требованию» без других синков запись выключается;
    /// остальные синки — `prof-shm`, запись в файл — получают данные как
    /// прежде). Всё записанное до вызова принимается в историю; дальше
    /// поток приёма не просыпается, обработчик `on_change` не зовётся,
    /// бэклог не держит память. Чтение ([`LiveCollector::read`]), правки,
    /// очистка и сохранение отсоединённой истории работают как обычно.
    ///
    /// Разрыв осознанный: открытые зоны и удержания блокировок
    /// закрываются в последний известный момент потока (как на паузе, их
    /// концы не придут); после [`LiveCollector::attach`] разрыв номеров
    /// блоков — не потеря транспорта (`Integrity::lost_blocks` не растёт),
    /// учёт памяти перезапускается (выделения до разрыва — «судьба
    /// неизвестна», их освобождения после — «до начала учёта»: не утечки
    /// и не аномалии), а интервал отмечается аннотацией
    /// [`LiveCollector::DETACHED_ANNOTATION`]. Аренда фонового коллектора сохраняется.
    ///
    /// `false` — уже отсоединена.
    #[allow(clippy::must_use_candidate)]
    pub fn detach(&self) -> bool {
        let _quiet = crate::mem::quiet();
        let _switch = lock(&self.switch);
        let Some(sink) = lock(&self.attachment).as_ref().map(|a| a.sink) else {
            return false;
        };
        // Записанное к этому моменту — синкам (и этому), затем данных
        // больше не будет.
        self.profiler.drain_now();
        drop(self.profiler.detach_sink(sink));
        // Хвост бэклога — в историю обычным приёмом (пауза, удержание).
        let _ = self.live.shared.pump(false);
        self.live.shared.edit(|w| {
            // Под `work` (порядок блокировок — как у приёма): источник
            // больше ничего не отдаёт.
            *lock(&self.attachment) = None;
            // Событие — только если история изменилась (закрыты открытые
            // зоны): само отсоединение UI не будит.
            w.resync.detach(&mut w.capture)
        });
        true
    }

    /// Подключить историю снова ([`LiveCollector::detach`]): новый синк
    /// получает преамбулу со всеми определениями, приём продолжается в ту
    /// же историю. `false` — уже подключена.
    #[allow(clippy::must_use_candidate)]
    pub fn attach(&self) -> bool {
        let _quiet = crate::mem::quiet();
        let _switch = lock(&self.switch);
        if lock(&self.attachment).is_some() {
            return false;
        }
        // Разметка — до синка: первые же данные уже различают разрыв.
        self.live.shared.edit(|w| {
            w.resync.attach(&w.capture);
            false
        });
        let mut slot = lock(&self.attachment);
        let (sink, backlog) =
            attach_backlog(&self.profiler, Some(Arc::clone(&self.live.shared.signal)));
        *slot = Some(Attachment { sink, backlog });
        true
    }

    /// [`LiveCollector::attach`] (`true`) или [`LiveCollector::detach`]
    /// (`false`); повтор текущего состояния — ничего.
    pub fn set_attached(&self, attached: bool) {
        if attached {
            let _ = self.attach();
        } else {
            let _ = self.detach();
        }
    }

    /// Подключена к профайлеру (синк на месте).
    #[must_use]
    pub fn is_attached(&self) -> bool {
        lock(&self.attachment).is_some()
    }
}

impl Drop for LiveCollector {
    fn drop(&mut self) {
        // Поток приёма останавливается в `LiveCapture::drop` (поле); синк
        // — здесь, до этого, чтобы профайлер не писал в ушедший бэклог.
        if let Some(a) = lock(&self.attachment).take() {
            detach_backlog(&self.profiler, a.sink, &a.backlog);
        }
        // Неявно запущенный коллектор без арендаторов больше не нужен:
        // иначе он просыпался бы (при включённой записи) без получателя.
        if let Some(generation) = self.leased {
            self.profiler.release_collector(generation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::location::{Location, LocationSlot};

    fn at(name: &'static str) -> Location {
        Location::new(name, file!(), line!(), "live")
    }

    #[test]
    fn ingests_in_background_without_update() {
        let p = Profiler::manual();
        p.set_enabled(true);
        let live = LiveCollector::new(p.clone()).unwrap();
        let slot = LocationSlot::new();
        for _ in 0..1_000 {
            let _z = p.zone(&slot, at("live.bg"));
            p.advance(10);
        }
        let v0 = live.version();
        // Без `flush`: поток сам заглядывает в бэклог; слив — по сигналу
        // синка или вручную (у ручного профайлера нет фонового
        // коллектора).
        p.drain_now();
        let deadline = Instant::now() + Duration::from_secs(5);
        while live.read().zone_count() < 1_000 {
            assert!(Instant::now() < deadline, "поток приёма не принял данные");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(live.version() > v0);
        assert!(live.stats().bytes > 0);
    }

    #[test]
    fn pause_clear_and_retention() {
        let p = Profiler::manual();
        p.set_enabled(true);
        let live = LiveCollector::new(p.clone()).unwrap();
        let slot = LocationSlot::new();
        let zone = |n: usize| {
            for _ in 0..n {
                let _z = p.zone(&slot, at("live.ctl"));
                p.advance(10);
            }
        };
        zone(10);
        live.flush();
        assert_eq!(live.read().zone_count(), 10);
        live.set_paused(true);
        zone(10);
        live.flush();
        assert_eq!(live.read().zone_count(), 10, "на паузе история замерла");
        assert!(live.stats().discarded_bytes > 0);
        live.set_paused(false);
        live.clear();
        assert_eq!(live.read().zone_count(), 0);
        live.set_retention(Retention {
            max_age_ns: None,
            max_zones: Some(5),
        });
        zone(20);
        live.flush();
        assert!(live.read().zone_count() <= 5, "удержание применено");
    }

    #[test]
    fn many_threads_read_while_ingesting() {
        let p = Profiler::manual();
        p.set_enabled(true);
        let live = Arc::new(LiveCollector::new(p.clone()).unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let live = Arc::clone(&live);
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut last = 0;
                    while !stop.load(Ordering::Relaxed) {
                        let n = live.read().zone_count();
                        assert!(n >= last, "история не откатывается");
                        last = n;
                    }
                })
            })
            .collect();
        let slot = LocationSlot::new();
        for i in 0..20_000 {
            let _z = p.zone(&slot, at("live.rw"));
            p.advance(5);
            if i % 2_000 == 0 {
                p.drain_now();
            }
        }
        live.flush();
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }
        assert_eq!(live.read().zone_count(), 20_000);
    }

    #[test]
    fn on_change_may_call_back_into_live() {
        let p = Profiler::manual();
        p.set_enabled(true);
        let live = Arc::new(LiveCollector::new(p.clone()).unwrap());
        let calls = Arc::new(AtomicU64::new(0));
        {
            let weak = Arc::downgrade(&live);
            let calls = Arc::clone(&calls);
            live.set_on_change(Some(Arc::new(move || {
                calls.fetch_add(1, Ordering::Relaxed);
                if let Some(live) = weak.upgrade() {
                    // Всё это раньше ждало блокировку `work`, которую
                    // держал сам вызывающий обработчик.
                    let _ = live.read().zone_count();
                    let _ = live.stats();
                    live.flush();
                    drop(live.write());
                }
            })));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = {
            let live = Arc::clone(&live);
            let p = p.clone();
            std::thread::spawn(move || {
                let slot = LocationSlot::new();
                for _ in 0..100 {
                    let _z = p.zone(&slot, at("live.hook"));
                    p.advance(10);
                }
                live.flush();
                let n = live.read().zone_count();
                live.clear();
                tx.send((n, live.read().zone_count())).unwrap();
            })
        };
        let (before, after) = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("обработчик on_change заблокировал живую историю");
        worker.join().unwrap();
        assert_eq!((before, after), (100, 0));
        assert!(calls.load(Ordering::Relaxed) >= 2, "публикации были");
        live.set_on_change(None);
    }

    /// Источник без данных: публикуют только правки теста (профайлер
    /// дал бы определения колсайтов параллельных тестов процесса в
    /// произвольный момент — лишние публикации и события).
    struct Empty;

    impl LiveSource for Empty {
        fn take(&mut self, into: &mut Snapshot, _stats: &mut CollectorStats) {
            into.clear();
        }
    }

    #[test]
    fn on_change_publishing_from_inside_is_not_recursive() {
        let live = Arc::new(LiveCapture::new(Box::new(Empty), &LiveCapture::waker()).unwrap());
        let depth = Arc::new(AtomicU64::new(0));
        let max_depth = Arc::new(AtomicU64::new(0));
        let calls = Arc::new(AtomicU64::new(0));
        {
            let weak = Arc::downgrade(&live);
            let (depth, max_depth, calls) = (
                Arc::clone(&depth),
                Arc::clone(&max_depth),
                Arc::clone(&calls),
            );
            live.set_on_change(Some(Arc::new(move || {
                let d = depth.fetch_add(1, Ordering::SeqCst) + 1;
                max_depth.fetch_max(d, Ordering::SeqCst);
                calls.fetch_add(1, Ordering::SeqCst);
                if let Some(live) = weak.upgrade() {
                    // Каждый вызов публикует снова: раньше — рекурсия без
                    // предела (переполнение стека).
                    live.clear();
                    live.flush();
                }
                depth.fetch_sub(1, Ordering::SeqCst);
            })));
        }
        // Правка пользователя — публикация и событие.
        live.clear();
        assert_eq!(max_depth.load(Ordering::SeqCst), 1, "без вложенных вызовов");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "своя правка — не повод");
        live.set_on_change(None);
    }

    #[test]
    fn publication_from_another_thread_during_the_hook_repeats_it() {
        let live = Arc::new(LiveCapture::new(Box::new(Empty), &LiveCapture::waker()).unwrap());
        let calls = Arc::new(AtomicU64::new(0));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let go_rx = Mutex::new(go_rx);
        {
            let calls = Arc::clone(&calls);
            live.set_on_change(Some(Arc::new(move || {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    lock(&entered_tx).send(()).unwrap();
                    lock(&go_rx).recv().unwrap();
                }
            })));
        }
        let first = {
            let live = Arc::clone(&live);
            std::thread::spawn(move || live.clear())
        };
        entered_rx.recv().unwrap();
        // Публикация, пока обработчик выполняется в другом потоке: этот
        // поток его не зовёт (и не ждёт), выполняющий позовёт ещё раз.
        live.clear();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        go_tx.send(()).unwrap();
        first.join().unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "повтор после чужой публикации"
        );
        live.set_on_change(None);
    }

    #[test]
    fn live_collector_accepts_ignored_data_and_notifies_other_threads() {
        let p = Profiler::manual();
        p.set_enabled(true);
        let live = LiveCollector::new(p.clone()).unwrap();
        // Фильтр — до обработчика: преамбула (определения колсайтов
        // процесса) с фильтром событием не считается.
        live.set_ignore_thread(Some(crate::current_thread_id()));
        live.flush();
        let calls = Arc::new(AtomicU64::new(0));
        {
            let calls = Arc::clone(&calls);
            live.set_on_change(Some(Arc::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
            })));
        }
        let slot = LocationSlot::new();
        {
            let _z = p.zone(&slot, at("live.ui"));
            p.advance(10);
        }
        live.flush();
        assert_eq!(live.read().zone_count(), 1, "данные потока UI приняты");
        // Глобальный реестр также принимает определения параллельных продюсеров:
        // чужая metadata законно будит UI. Точный zero oracle проверяется ниже
        // контролируемым источником, а здесь — реальная доставка и чужой поток.
        let before_worker = calls.load(Ordering::SeqCst);
        {
            let p = p.clone();
            std::thread::spawn(move || {
                let slot = LocationSlot::new();
                let _z = p.zone(&slot, at("live.worker"));
                p.advance(10);
            })
            .join()
            .unwrap();
        }
        live.flush();
        // Сколько публикаций (начало и конец зоны могут прийти разными
        // сливами) — дело приёма; важно, что событие было.
        let seen = calls.load(Ordering::SeqCst);
        assert!(seen > before_worker, "чужой поток — новое событие");
        assert_eq!(live.read().zone_count(), 2, "обе зоны доставлены");
        live.clear();
        assert!(
            calls.load(Ordering::SeqCst) > seen,
            "правка пользователя — событие"
        );
        let seen = calls.load(Ordering::SeqCst);
        live.set_ignore_thread(None);
        {
            let _z = p.zone(&slot, at("live.ui"));
            p.advance(10);
        }
        live.flush();
        assert!(calls.load(Ordering::SeqCst) > seen, "фильтр снят");
        live.set_on_change(None);
    }

    /// Источник без таблиц (как транспорт из другого процесса): имена
    /// колсайтов и потоков — только в системных блоках.
    struct Stripped(Arc<Mutex<Vec<Snapshot>>>);

    impl LiveSource for Stripped {
        fn take(&mut self, into: &mut Snapshot, _stats: &mut CollectorStats) {
            into.clear();
            for s in lock(&self.0).drain(..) {
                into.append_copy(&s);
            }
        }
    }

    fn stripped(s: &Snapshot) -> Snapshot {
        let mut out = Snapshot::new();
        out.info = Arc::clone(&s.info);
        out.blocks.clone_from(&s.blocks);
        out
    }

    #[test]
    fn pause_keeps_definitions_and_closes_open_zones() {
        let p = Profiler::manual();
        p.set_enabled(true);
        let queue = Arc::new(Mutex::new(Vec::new()));
        let waker = LiveCapture::waker();
        let live = LiveCapture::new(Box::new(Stripped(Arc::clone(&queue))), &waker).unwrap();
        let push = |s: Snapshot| lock(&queue).push(stripped(&s));

        let (slot_a, slot_b) = (LocationSlot::new(), LocationSlot::new());
        let outer = p.zone(&slot_a, at("live.pause.outer"));
        p.advance(10);
        push(p.sync());
        live.flush();
        assert_eq!(live.read().open_zones().count(), 1);

        live.set_paused(true);
        drop(outer);
        {
            // Колсайт впервые виден на паузе.
            let _z = p.zone(&slot_b, at("live.pause.new"));
            p.advance(10);
        }
        push(p.sync());
        live.flush();
        let c = live.read();
        assert_eq!(c.zone_count(), 1, "события паузы выброшены");
        assert_eq!(
            c.open_zones().count(),
            0,
            "зона, открытая к паузе, не висит открытой навсегда"
        );
        let b = slot_b.get().unwrap();
        assert_eq!(
            c.location(b).map(|l| l.name.as_ref()),
            Some("live.pause.new"),
            "определение с паузы принято"
        );
        assert!(live.stats().discarded_bytes > 0);

        live.set_paused(false);
        {
            let _z = p.zone(&slot_b, at("live.pause.new"));
            p.advance(10);
        }
        push(p.sync());
        live.flush();
        let c = live.read();
        assert_eq!(c.zone_count(), 2);
        let lane = c.lanes().next().unwrap();
        assert!(!lane.name().is_empty(), "поток известен");
        let last = lane.zones(0).last().unwrap();
        assert_eq!(last.location, b);
        assert_eq!(c.integrity().lost_blocks, 0, "пауза — не потеря транспорта");
    }

    #[test]
    fn custom_source_feeds_a_live_capture() {
        /// Источник — готовые слива в очереди (как сообщения транспорта).
        struct Queue(Arc<Mutex<Vec<Snapshot>>>);
        impl LiveSource for Queue {
            fn take(&mut self, into: &mut Snapshot, _stats: &mut CollectorStats) {
                into.clear();
                for s in lock(&self.0).drain(..) {
                    into.append_copy(&s);
                }
            }
        }
        let p = Profiler::manual();
        p.set_enabled(true);
        let slot = LocationSlot::new();
        for _ in 0..5 {
            let _z = p.zone(&slot, at("live.src"));
            p.advance(10);
        }
        let queue = Arc::new(Mutex::new(vec![p.sync()]));
        let waker = LiveCapture::waker();
        let live = LiveCapture::new(Box::new(Queue(Arc::clone(&queue))), &waker).unwrap();
        waker.wake();
        let deadline = Instant::now() + Duration::from_secs(5);
        while live.read().zone_count() < 5 {
            assert!(Instant::now() < deadline, "источник не принят");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn loss_only_snapshot_publishes_and_wakes_even_when_thread_is_ignored() {
        struct Queue(Arc<Mutex<Vec<Snapshot>>>);
        impl LiveSource for Queue {
            fn take(&mut self, into: &mut Snapshot, _: &mut CollectorStats) {
                into.clear();
                for snapshot in lock(&self.0).drain(..) {
                    into.append_copy(&snapshot);
                }
            }
        }
        let queue = Arc::new(Mutex::new(Vec::new()));
        let waker = LiveCapture::waker();
        let live = LiveCapture::new(Box::new(Queue(Arc::clone(&queue))), &waker).unwrap();
        live.set_ignore_thread(Some(123));
        let (tx, rx) = std::sync::mpsc::channel();
        live.set_on_change(Some(Arc::new(move || {
            let _ = tx.send(());
        })));
        let mut snapshot = Snapshot::new();
        snapshot.malformed_blocks = 1;
        assert!(!snapshot.is_empty());
        lock(&queue).push(snapshot);
        waker.wake();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("потеря должна пробудить UI");
        assert_eq!(live.read().integrity().malformed_records, 1);
        let mut overload = Snapshot::new();
        overload.transport_dropped_blocks = 1;
        lock(&queue).push(overload);
        waker.wake();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("перегрузка должна пробудить UI");
        assert_eq!(live.read().integrity().transport_dropped_blocks, 1);
        assert_eq!(live.read().zone_count(), 0);
    }

    #[test]
    fn malformed_record_in_system_or_ignored_stream_still_wakes_ui() {
        struct Queue(Arc<Mutex<Vec<Snapshot>>>);
        impl LiveSource for Queue {
            fn take(&mut self, into: &mut Snapshot, _: &mut CollectorStats) {
                into.clear();
                for snapshot in lock(&self.0).drain(..) {
                    into.append_copy(&snapshot);
                }
            }
        }
        for stream in [0, 123] {
            let queue = Arc::new(Mutex::new(Vec::new()));
            let waker = LiveCapture::waker();
            let live = LiveCapture::new(Box::new(Queue(Arc::clone(&queue))), &waker).unwrap();
            live.set_ignore_thread(Some(123));
            let (tx, rx) = std::sync::mpsc::channel();
            live.set_on_change(Some(Arc::new(move || {
                let _ = tx.send(());
            })));
            let mut writer = crate::format::BlockWriter::new();
            writer.begin(Vec::new(), stream, 0, 0);
            writer.raw(crate::format::kind::APP_INFO, &[0x80]);
            let mut snapshot = Snapshot::new();
            snapshot.blocks.push(WireBlock {
                stream_id: stream,
                bytes: writer.finish(),
                meta: crate::format::BlockMeta::default(),
            });
            lock(&queue).push(snapshot);
            waker.wake();
            let deadline = Instant::now() + Duration::from_secs(5);
            while live.read().integrity().malformed_records == 0 {
                assert!(Instant::now() < deadline, "ошибка должна попасть в модель");
                std::thread::sleep(Duration::from_millis(1));
            }
            rx.recv_timeout(Duration::from_secs(1))
                .expect("ошибка модели должна пробудить UI");
        }
    }

    fn detached_marks(c: &Capture) -> Vec<(u64, u64)> {
        c.annotations()
            .iter()
            .filter(|a| !a.user && a.text == LiveCollector::DETACHED_ANNOTATION)
            .map(|a| (a.start_ns, a.end_ns))
            .collect()
    }

    #[test]
    fn detach_keeps_history_and_attach_marks_the_gap() {
        let p = Profiler::manual();
        p.set_enabled(true);
        let live = LiveCollector::new(p.clone()).unwrap();
        let sinks = p.sink_count();
        let calls = Arc::new(AtomicU64::new(0));
        {
            let calls = Arc::clone(&calls);
            live.set_on_change(Some(Arc::new(move || {
                calls.fetch_add(1, Ordering::SeqCst);
            })));
        }
        let (before, during) = (LocationSlot::new(), LocationSlot::new());
        {
            let _z = p.zone(&before, at("live.detach.before"));
            p.advance(10);
        }
        // Зона, открытая через разрыв: её конец придёт, когда история
        // отсоединена.
        let open = p.zone(&before, at("live.detach.before"));
        p.advance(10);
        live.flush();
        assert_eq!(live.read().zone_count(), 2, "с открытой");
        assert_eq!(live.read().open_zones().count(), 1);

        assert!(live.detach());
        assert!(!live.detach(), "повтор — ничего");
        assert!(!live.is_attached());
        assert_eq!(p.sink_count(), sinks - 1, "синк снят");
        let c = live.read();
        assert_eq!(
            c.open_zones().count(),
            0,
            "открытая зона закрыта в момент отсоединения, не висит"
        );
        assert_eq!(c.zone_count(), 2);
        let (version, syncs) = (live.version(), live.stats().syncs);
        let seen = calls.load(Ordering::SeqCst);

        drop(open);
        for _ in 0..5 {
            // Колсайт впервые виден за разрывом.
            let _z = p.zone(&during, at("live.detach.during"));
            p.advance(10);
        }
        // Слив за разрывом (у приложения это делает фоновый коллектор):
        // синков нет — данные ушли мимо истории.
        p.drain_now();
        live.flush();
        assert_eq!(
            live.version(),
            version,
            "отсоединённая история не публикует"
        );
        assert_eq!(live.stats().syncs, syncs, "и не принимает");
        assert_eq!(calls.load(Ordering::SeqCst), seen, "и не зовёт on_change");
        assert_eq!(live.read().zone_count(), 2, "история сохранена");

        assert!(live.attach());
        assert!(!live.attach(), "повтор — ничего");
        assert!(live.is_attached());
        assert_eq!(p.sink_count(), sinks);
        {
            let _z = p.zone(&during, at("live.detach.during"));
            p.advance(10);
        }
        live.flush();
        let c = live.read();
        assert_eq!(c.zone_count(), 3, "приём продолжился");
        assert_eq!(c.open_zones().count(), 0);
        let i = c.integrity();
        assert_eq!(i.lost_blocks, 0, "разрыв — не потеря транспорта");
        assert_eq!(i.unmatched_ends, 0, "конец зоны за разрывом не пришёл");
        let id = during.get().unwrap();
        assert_eq!(
            c.location(id).map(|l| l.name.as_ref()),
            Some("live.detach.during"),
            "определение из-за разрыва — из преамбулы нового синка"
        );
        let marks = detached_marks(&c);
        assert_eq!(marks.len(), 1, "одна отметка «отсоединено»");
        let (from, to) = marks[0];
        assert!(from <= to && to <= c.end_ns(), "{from}..{to}");
        assert!(
            calls.load(Ordering::SeqCst) > seen,
            "после подключения — события"
        );
        live.set_on_change(None);
    }

    #[test]
    fn detach_restarts_memory_accounting_without_false_leaks() {
        let p = Profiler::manual();
        p.set_enabled(true);
        let live = LiveCollector::new(p.clone()).unwrap();
        let alloc = |ptr: u64, size: u64| crate::format::AllocRecord {
            ptr,
            size,
            align: 8,
            ..crate::format::AllocRecord::default()
        };
        assert!(p.record_mem_alloc(&alloc(0x1000, 100)));
        assert!(p.record_mem_alloc(&alloc(0x3000, 30)));
        p.advance(10);
        live.flush();
        assert_eq!(live.read().mem().live_bytes(), 130);

        assert!(live.detach());
        // Освобождение за разрывом не записано в историю.
        assert!(p.record_mem_free(0x1000, 0));
        p.advance(10);
        p.drain_now();
        assert!(live.attach());
        p.advance(10);
        assert!(p.record_mem_alloc(&alloc(0x2000, 50)));
        // Освобождение блока, выделенного до разрыва.
        assert!(p.record_mem_free(0x3000, 0));
        p.advance(10);
        live.flush();

        let c = live.read();
        let m = c.mem();
        assert_eq!(m.live_bytes(), 50, "до разрыва — не утечки, после — точно");
        let stale = m.live().filter(|a| m.is_fate_unknown(a)).count();
        assert_eq!(stale, 1, "0x1000 — судьба неизвестна");
        let mi = m.integrity();
        assert_eq!(mi.unknown_frees, 0, "не аномалия");
        assert_eq!(mi.lost_frees, 0, "не потеря");
        assert_eq!(mi.pre_start_frees, 0);
        assert!(
            m.live_at(0, 0x3000).is_none(),
            "выделенное до разрыва и освобождённое после — освобождено"
        );
        assert_eq!(c.integrity().lost_blocks, 0);
        assert_eq!(detached_marks(&c).len(), 1);
    }

    #[test]
    fn detach_of_an_empty_history_leaves_no_mark() {
        let p = Profiler::manual();
        p.set_enabled(true);
        let live = LiveCollector::new(p.clone()).unwrap();
        live.set_attached(false);
        assert!(!live.is_attached());
        live.set_attached(true);
        assert!(live.is_attached());
        let slot = LocationSlot::new();
        {
            let _z = p.zone(&slot, at("live.detach.empty"));
            p.advance(10);
        }
        live.flush();
        let c = live.read();
        assert_eq!(c.zone_count(), 1);
        assert!(detached_marks(&c).is_empty(), "до разрыва истории не было");
    }
}

#[cfg(test)]
mod definitions_wake_tests {
    use super::*;
    use crate::{
        Location, LocationId, WireBlock,
        format::{BlockMeta, BlockWriter},
    };
    struct Queue(Arc<Mutex<Vec<Snapshot>>>);
    impl LiveSource for Queue {
        fn take(&mut self, into: &mut Snapshot, _: &mut CollectorStats) {
            into.clear();
            for s in lock(&self.0).drain(..) {
                into.append_copy(&s);
            }
        }
    }
    fn definition(queue: &Arc<Mutex<Vec<Snapshot>>>, id: u32, name: &'static str) {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 0, 0);
        w.def_callsite(LocationId::from_raw(id), &Location::new(name, "", 0, ""));
        let mut s = Snapshot::new();
        s.blocks.push(WireBlock {
            stream_id: 0,
            bytes: w.finish(),
            meta: BlockMeta::default(),
        });
        lock(queue).push(s);
    }
    #[test]
    fn equal_length_definition_replacement_wakes_live_receiver_even_when_paused() {
        for paused in [false, true] {
            let queue = Arc::new(Mutex::new(Vec::new()));
            let wake = LiveCapture::waker();
            let live = LiveCapture::new(Box::new(Queue(queue.clone())), &wake).unwrap();
            live.set_ignore_thread(Some(123));
            definition(&queue, 3, "third");
            live.flush();
            live.set_paused(paused);
            let (tx, rx) = std::sync::mpsc::channel();
            live.set_on_change(Some(Arc::new(move || {
                let _ = tx.send(());
            })));
            definition(&queue, 1, "first");
            live.flush();
            assert_eq!(live.read().locations().len(), 3);
            assert_eq!(live.read().locations()[0].name, "first");
            rx.recv_timeout(Duration::from_millis(100))
                .expect("точная смена определений будит UI");
        }
    }
}

#[cfg(test)]
mod thread_name_wake_tests {
    use super::*;
    use crate::{
        WireBlock,
        format::{BlockMeta, BlockWriter},
    };
    struct Queue(Arc<Mutex<Vec<Snapshot>>>);
    impl LiveSource for Queue {
        fn take(&mut self, into: &mut Snapshot, _: &mut CollectorStats) {
            into.clear();
            for s in lock(&self.0).drain(..) {
                into.append_copy(&s);
            }
        }
    }
    fn push(queue: &Arc<Mutex<Vec<Snapshot>>>, mut build: impl FnMut(&mut BlockWriter)) {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 0, 0);
        build(&mut w);
        let mut s = Snapshot::new();
        s.blocks.push(WireBlock {
            stream_id: 0,
            bytes: w.finish(),
            meta: BlockMeta::default(),
        });
        lock(queue).push(s);
    }
    #[test]
    fn actual_other_thread_name_change_wakes_but_duplicate_clock_and_ignored_name_stay_quiet() {
        let queue = Arc::new(Mutex::new(Vec::new()));
        let wake = LiveCapture::waker();
        let live = LiveCapture::new(Box::new(Queue(queue.clone())), &wake).unwrap();
        live.set_ignore_thread(Some(123));
        push(&queue, |w| {
            w.def_thread(1, 1, "worker");
            w.def_thread(123, 123, "ui");
        });
        live.flush();
        let (tx, rx) = std::sync::mpsc::channel();
        live.set_on_change(Some(Arc::new(move || {
            let _ = tx.send(());
        })));
        push(&queue, |w| w.thread_rename(1, "renamed"));
        live.flush();
        rx.recv_timeout(Duration::from_millis(100))
            .expect("имя worker будит UI");
        assert_eq!(live.read().lane(1).unwrap().name(), "renamed");
        push(&queue, |w| w.thread_rename(1, "renamed"));
        live.flush();
        assert!(rx.try_recv().is_err(), "duplicate тихий");
        push(&queue, |w| w.clock_calib(1, 1));
        live.flush();
        assert!(rx.try_recv().is_err(), "clock тихий");
        push(&queue, |w| w.thread_rename(123, "new ui"));
        live.flush();
        assert!(
            rx.try_recv().is_err(),
            "имя исключённого UI не запускает цикл"
        );
        assert_eq!(live.read().lane(123).unwrap().name(), "new ui");
    }
}

#[cfg(test)]
mod definition_attribution_tests {
    use super::*;
    use crate::{
        Location, LocationId, WireBlock,
        format::{BlockMeta, BlockWriter},
    };
    struct Queue(Arc<Mutex<Vec<Snapshot>>>);
    impl LiveSource for Queue {
        fn take(&mut self, into: &mut Snapshot, _: &mut CollectorStats) {
            into.clear();
            for s in lock(&self.0).drain(..) {
                into.append_copy(&s);
            }
        }
    }
    fn definitions(ids: &[u32]) -> WireBlock {
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 0, 0);
        for &id in ids {
            w.def_callsite(
                LocationId::from_raw(id),
                &Location::new("defined", "", 0, ""),
            );
        }
        WireBlock {
            stream_id: 0,
            bytes: w.finish(),
            meta: BlockMeta::default(),
        }
    }
    #[test]
    fn mixed_metadata_quiet_requires_every_new_definition_used_by_ignored_records() {
        for (initial, defs, used, wake_expected) in [
            (&[1][..], &[2][..], Some(1), true),
            (&[1][..], &[2, 3][..], Some(2), true),
            (&[1][..], &[2][..], Some(2), false),
            (&[3][..], &[1][..], Some(1), true),
            (&[1][..], &[2][..], None, true),
        ] {
            let queue = Arc::new(Mutex::new(Vec::new()));
            let waker = LiveCapture::waker();
            let live = LiveCapture::new(Box::new(Queue(queue.clone())), &waker).unwrap();
            live.set_ignore_thread(Some(123));
            let mut first = Snapshot::new();
            first.blocks.push(definitions(initial));
            lock(&queue).push(first);
            live.flush();
            let (tx, rx) = std::sync::mpsc::channel();
            live.set_on_change(Some(Arc::new(move || {
                let _ = tx.send(());
            })));
            let mut next = Snapshot::new();
            next.blocks.push(definitions(defs));
            if let Some(id) = used {
                let mut w = BlockWriter::new();
                w.begin(Vec::new(), 123, 0, 0);
                w.zone_begin(1, LocationId::from_raw(id));
                w.zone_end(2, false);
                next.blocks.push(WireBlock {
                    stream_id: 123,
                    bytes: w.finish(),
                    meta: BlockMeta::default(),
                });
            }
            lock(&queue).push(next);
            live.flush();
            assert_eq!(
                rx.try_recv().is_ok(),
                wake_expected,
                "initial={initial:?} defs={defs:?} used={used:?}"
            );
        }
    }
}

#[cfg(test)]
mod local_provenance_tests {
    use super::*;
    use crate::{
        Location, LocationId, WireBlock,
        format::{BlockMeta, BlockWriter},
    };
    struct Queue(Arc<Mutex<Vec<Snapshot>>>);
    impl LiveSource for Queue {
        fn take(&mut self, into: &mut Snapshot, _: &mut CollectorStats) {
            into.clear();
            for s in lock(&self.0).drain(..) {
                into.append_copy(&s);
            }
        }
    }
    #[test]
    fn ignored_thread_changes_do_not_call_on_change() {
        let queue = Arc::new(Mutex::new(Vec::new()));
        let wake = LiveCapture::waker();
        let live = LiveCapture::new(Box::new(Queue(queue.clone())), &wake).unwrap();
        live.set_ignore_thread(Some(123));
        live.flush();
        let calls = Arc::new(AtomicU64::new(0));
        let out = calls.clone();
        live.set_on_change(Some(Arc::new(move || {
            out.fetch_add(1, Ordering::SeqCst);
        })));
        let mut s = Snapshot::new();
        s.locations = Arc::from([Location::new("self", "", 0, "")]);
        s.location_origins = Arc::from([123]);
        s.location_origins_key = Some(Arc::downgrade(&s.locations));
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 0, 0);
        w.def_callsite(LocationId::from_raw(1), &s.locations[0]);
        s.blocks.push(WireBlock {
            stream_id: 0,
            bytes: w.finish(),
            meta: BlockMeta::default(),
        });
        lock(&queue).push(s.clone());
        live.flush();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "отдельный локальный Def до зоны тихий"
        );
        s.clear();
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 123, 0, 0);
        w.zone_begin(1, LocationId::from_raw(1));
        w.zone_end(2, false);
        s.blocks.push(WireBlock {
            stream_id: 123,
            bytes: w.finish(),
            meta: BlockMeta::default(),
        });
        lock(&queue).push(s);
        live.flush();
        assert_eq!(live.read().zone_count(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "но события нет");
        let mut s = Snapshot::new();
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 124, 0, 0);
        w.zone_begin(3, LocationId::from_raw(1));
        w.zone_end(4, false);
        s.blocks.push(WireBlock {
            stream_id: 124,
            bytes: w.finish(),
            meta: BlockMeta::default(),
        });
        lock(&queue).push(s);
        live.flush();
        assert!(calls.load(Ordering::SeqCst) > 0, "чужой поток — событие");
    }
    #[test]
    fn provenance_cannot_follow_replaced_table_even_equal_length() {
        let mut s = Snapshot::new();
        s.locations = Arc::from([Location::new("self", "", 0, "")]);
        s.location_origins = Arc::from([123]);
        s.location_origins_key = Some(Arc::downgrade(&s.locations));
        assert_eq!(s.location_origin(0), Some(123));
        s.locations = Arc::from([Location::new("remote", "", 0, "")]);
        assert_eq!(s.location_origin(0), None);
        let mut dst = Snapshot::new();
        dst.append_copy(&s);
        assert_eq!(dst.location_origin(0), None);
    }
}

#[cfg(test)]
mod control_wake_tests {
    use super::*;
    use crate::{
        LocationId, WireBlock,
        control::{CallsiteState, ControlRecord, StateReason},
        format::{BlockMeta, BlockWriter},
    };
    struct Queue(Arc<Mutex<Vec<Snapshot>>>);
    impl LiveSource for Queue {
        fn take(&mut self, into: &mut Snapshot, _: &mut CollectorStats) {
            into.clear();
            for s in lock(&self.0).drain(..) {
                into.append_copy(&s);
            }
        }
    }
    fn push(queue: &Arc<Mutex<Vec<Snapshot>>>, record: ControlRecord) {
        let (kind, payload) = record.encode();
        let mut w = BlockWriter::new();
        w.begin(Vec::new(), 0, 0, 0);
        w.raw(kind, &payload);
        let mut s = Snapshot::new();
        s.blocks.push(WireBlock {
            stream_id: 0,
            bytes: w.finish(),
            meta: BlockMeta::default(),
        });
        lock(queue).push(s);
    }
    #[test]
    fn idle_control_actual_changes_wake_duplicates_stay_quiet_including_pause() {
        for paused in [false, true] {
            let queue = Arc::new(Mutex::new(Vec::new()));
            let wake = LiveCapture::waker();
            let live = LiveCapture::new(Box::new(Queue(queue.clone())), &wake).unwrap();
            live.set_ignore_thread(Some(123));
            live.set_paused(paused);
            live.flush();
            let calls = Arc::new(AtomicU64::new(0));
            let out = calls.clone();
            live.set_on_change(Some(Arc::new(move || {
                out.fetch_add(1, Ordering::SeqCst);
            })));
            let state = ControlRecord::CallsiteState {
                tick: 1,
                callsite: LocationId::from_raw(1),
                state: CallsiteState::Off,
                reason: StateReason::Api,
                rate: Some(f64::from_bits(0x7ff8000000000001)),
                mean_ns: Some(f64::from_bits(0x7ff8000000000002)),
            };
            let settings = ControlRecord::RecordingConfig {
                tick: 2,
                min_zone_ns: 10,
                on_demand: false,
                auto_mute: None,
            };
            for record in [
                state,
                ControlRecord::FilteredZones {
                    callsite: LocationId::from_raw(1),
                    count: 1,
                    total_ticks: 10,
                    max_ticks: 10,
                },
                settings,
            ] {
                let old_calls = calls.load(Ordering::SeqCst);
                let generation = live.read().generation();
                let revision = live.read().control_revision();
                push(&queue, record);
                live.flush();
                assert!(calls.load(Ordering::SeqCst) > old_calls);
                assert!(live.read().generation() > generation);
                assert_ne!(live.read().control_revision(), revision);
            }
            for record in [state, settings] {
                let old_calls = calls.load(Ordering::SeqCst);
                let revision = live.read().control_revision();
                push(&queue, record);
                live.flush();
                assert_eq!(calls.load(Ordering::SeqCst), old_calls);
                assert_eq!(live.read().control_revision(), revision);
            }
        }
    }
}
