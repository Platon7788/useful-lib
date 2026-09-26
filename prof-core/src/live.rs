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

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::{Capture, Retention};
use crate::collector::{
    Backlog, CollectorStats, Signal, attach_backlog, detach_backlog, lock, take_backlog,
};
use crate::profiler::Profiler;
use crate::sink::SinkId;
use crate::snapshot::Snapshot;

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
    if ignore == 0 {
        return !snapshot.is_empty() || snapshot.dropped_events > 0;
    }
    snapshot.dropped_events > 0
        || snapshot
            .blocks
            .iter()
            .any(|b| b.stream_id != 0 && b.stream_id != ignore)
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

/// Источник — бэклог синка профайлера.
struct ProfilerSource {
    profiler: Profiler,
    backlog: Arc<Mutex<Backlog>>,
}

impl LiveSource for ProfilerSource {
    fn take(&mut self, into: &mut Snapshot, stats: &mut CollectorStats) {
        take_backlog(&self.profiler, &self.backlog, into, stats);
    }

    fn prepare_flush(&mut self) {
        self.profiler.drain_now();
    }
}

/// Живая история профайлера этого процесса с приёмом в потоке
/// `prof-ingest` (см. модуль): [`LiveCapture`] с источником — синком
/// профайлера (бэклог в бюджете, drop-oldest, §4.3).
#[derive(Debug)]
pub struct LiveCollector {
    live: LiveCapture,
    profiler: Profiler,
    sink: SinkId,
    backlog: Arc<Mutex<Backlog>>,
    /// Поколение арендованного фонового коллектора профайлера (вернуть в
    /// `drop`; `None` — аренды нет).
    leased: Option<u64>,
}

impl LiveCollector {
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
        let source = ProfilerSource {
            profiler: profiler.clone(),
            backlog: Arc::clone(&backlog),
        };
        match LiveCapture::new(Box::new(source), &waker) {
            Ok(live) => Ok(Self {
                live,
                profiler,
                sink,
                backlog,
                leased,
            }),
            Err(e) => {
                detach_backlog(&profiler, sink, &backlog);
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
    /// моменту, в вызывающем потоке.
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
}

impl Drop for LiveCollector {
    fn drop(&mut self) {
        // Поток приёма останавливается в `LiveCapture::drop` (поле); синк
        // — здесь, до этого, чтобы профайлер не писал в ушедший бэклог.
        detach_backlog(&self.profiler, self.sink, &self.backlog);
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
    fn ignored_thread_changes_do_not_call_on_change() {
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
        assert_eq!(calls.load(Ordering::SeqCst), 0, "но события нет");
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
        assert!(seen >= 1, "чужой поток — событие");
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
}
