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
//! источника и время от времени публикует снимок `Arc<Capture>` — клон,
//! разделяющий неизменные куски зон (единицы миллисекунд на 10 млн зон).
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
//! нет.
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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    /// Возвращает, сколько ждать до отложенной публикации.
    fn maybe_publish(&self, w: &mut Work, force: bool) -> Option<Duration> {
        if !w.dirty {
            return None;
        }
        let interval = Self::interval(w.last_clone);
        if !force && let Some(at) = w.last_publish {
            let since = at.elapsed();
            if since < interval {
                return Some(interval - since);
            }
        }
        let started = Instant::now();
        let snap = Arc::new(w.capture.clone());
        w.last_clone = started.elapsed();
        {
            let mut st = lock(&self.stats);
            st.publishes += 1;
            st.last_publish_ns = u64::try_from(w.last_clone.as_nanos()).unwrap_or(u64::MAX);
        }
        w.last_publish = Some(Instant::now());
        w.dirty = false;
        *lock(&self.published) = snap;
        self.version.fetch_add(1, Ordering::Release);
        let hook = lock(&self.on_change).clone();
        if let Some(hook) = hook {
            hook();
        }
        None
    }

    /// Забрать у источника, принять, удержать; опубликовать, если пора.
    /// Возвращает дедлайн отложенной публикации.
    fn pump(&self, flush: bool) -> Option<Duration> {
        let mut guard = lock(&self.work);
        let w = &mut *guard;
        if flush {
            w.source.prepare_flush();
        }
        w.source.take(&mut w.snapshot, &mut lock(&self.stats));
        let bytes = w.snapshot.byte_len() as u64;
        if self.paused.load(Ordering::Relaxed) {
            lock(&self.stats).discarded_bytes += bytes;
        } else {
            lock(&self.stats).bytes += bytes;
            let started = Instant::now();
            if !w.snapshot.is_empty() {
                w.capture.ingest(&w.snapshot);
                w.dirty = true;
            }
            let retention = *lock(&self.retention);
            if w.capture.enforce(&retention).is_some() {
                w.dirty = true;
            }
            lock(&self.stats).ingest_ns += u64::try_from(started.elapsed().as_nanos()).unwrap_or(0);
        }
        self.maybe_publish(w, flush)
    }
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
        });
        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("prof-ingest".into())
                .spawn(move || {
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
                })?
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
            guard: lock(&self.shared.work),
            shared: &self.shared,
        }
    }

    /// Растёт с каждой публикацией снимка — повод перерисовать вид.
    #[inline]
    #[must_use]
    pub fn version(&self) -> u64 {
        self.shared.version.load(Ordering::Acquire)
    }

    /// Событие «опубликован новый снимок» (из потока приёма; в простое —
    /// никогда). UI вешает сюда запрос перерисовки — без таймеров.
    /// `None` — снять.
    pub fn set_on_change(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.shared.on_change) = hook;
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

    /// Пауза: данные забираются у источника, но выбрасываются — история
    /// замирает.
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
    guard: MutexGuard<'a, Work>,
    shared: &'a Shared,
}

impl std::fmt::Debug for LiveWrite<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveWrite").finish_non_exhaustive()
    }
}

impl Deref for LiveWrite<'_> {
    type Target = Capture;

    fn deref(&self) -> &Capture {
        &self.guard.capture
    }
}

impl DerefMut for LiveWrite<'_> {
    fn deref_mut(&mut self) -> &mut Capture {
        self.guard.dirty = true;
        &mut self.guard.capture
    }
}

impl Drop for LiveWrite<'_> {
    fn drop(&mut self) {
        let _ = self.shared.maybe_publish(&mut self.guard, true);
    }
}

impl Drop for LiveCapture {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.signal.notify();
        if let Some(thread) = self.thread.take() {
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
}

impl LiveCollector {
    /// Коллектор с удержанием по умолчанию и потоком приёма. Если у
    /// профайлера нет фонового коллектора, он запускается (1 мс): каждый
    /// его слив будит приём — ни опроса, ни `update` в UI.
    ///
    /// # Errors
    ///
    /// Поток не создан (ОС отказала).
    pub fn new(profiler: Profiler) -> std::io::Result<Self> {
        if !profiler.collector_running() {
            let _ = profiler.start_collector(Duration::from_millis(1));
        }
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
            }),
            Err(e) => {
                detach_backlog(&profiler, sink, &backlog);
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
