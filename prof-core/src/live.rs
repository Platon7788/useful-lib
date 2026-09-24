//! [`LiveCollector`]: живая история с приёмом в своём потоке.
//!
//! [`crate::Collector`] принимает сливы в потоке, который зовёт `update`
//! — обычно UI. При плотной записи (миллионы зон в секунду) приём —
//! десятки миллисекунд на кадр (≈ 90 нс на зону), и UI не держит 60 fps.
//! Здесь приём идёт в потоке `prof-ingest`: сливы профайлера копятся в
//! том же ограниченном бэклоге (drop-oldest, §4.3), поток забирает их и
//! принимает **порциями не длиннее [`LiveCollector::INGEST_SLICE`]** под
//! блокировкой записи, отпуская её между порциями. UI читает историю под
//! блокировкой чтения ([`LiveCollector::read`]) и ждёт писателя не дольше
//! одной порции: `RwLock` ОС не обязан пропускать ждущего читателя
//! вперёд писателя (SRWLock в Windows — не пропускает), поэтому читатель
//! отмечается в счётчике, и поток приёма перед каждой порцией уступает
//! ему очередь.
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
//! live.flush(); // дождаться приёма всего записанного
//! assert_eq!(live.read().zone_count(), 1);
//! ```

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::{Capture, Retention};
use crate::collector::{
    Backlog, CollectorStats, Signal, attach_backlog, detach_backlog, lock, take_backlog,
};
use crate::profiler::Profiler;
use crate::sink::SinkId;
use crate::snapshot::Snapshot;

/// Сколько поток приёма спит без сигнала (тогда он сам сливает
/// профайлер, если у того нет фонового коллектора).
const IDLE_WAIT: Duration = Duration::from_millis(2);

/// Зон за одну порцию удержания (≈ 0,5–1 мс под блокировкой записи).
const RETAIN_STEP: usize = 5_000;

/// Общее состояние коллектора и потока приёма.
#[derive(Debug)]
struct Shared {
    capture: RwLock<Capture>,
    /// Рабочий снимок; его мьютекс сериализует приём (поток и `flush`).
    work: Mutex<Snapshot>,
    stats: Mutex<CollectorStats>,
    retention: Mutex<Retention>,
    paused: AtomicBool,
    stop: AtomicBool,
    version: AtomicU64,
    signal: Arc<Signal>,
    /// Читателей, ждущих блокировку: писатель им уступает.
    readers_waiting: AtomicUsize,
}

impl Shared {
    fn write(&self) -> RwLockWriteGuard<'_, Capture> {
        self.capture.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self) -> RwLockReadGuard<'_, Capture> {
        self.readers_waiting.fetch_add(1, Ordering::SeqCst);
        let guard = self.capture.read().unwrap_or_else(PoisonError::into_inner);
        self.readers_waiting.fetch_sub(1, Ordering::SeqCst);
        guard
    }

    /// Блокировка записи для порции приёма: сперва пропустить ждущих
    /// читателей (кадр UI важнее порции).
    fn write_after_readers(&self) -> RwLockWriteGuard<'_, Capture> {
        while self.readers_waiting.load(Ordering::SeqCst) > 0 {
            std::thread::yield_now();
        }
        self.write()
    }

    /// Забрать бэклог и принять его порциями. `true` — история изменилась.
    fn pump(&self, profiler: &Profiler, backlog: &Mutex<Backlog>) -> bool {
        let mut work = lock(&self.work);
        take_backlog(profiler, backlog, &mut work, &mut lock(&self.stats));
        let bytes = work.byte_len() as u64;
        if self.paused.load(Ordering::Relaxed) {
            lock(&self.stats).discarded_bytes += bytes;
            return false;
        }
        lock(&self.stats).bytes += bytes;
        let n = work.blocks.len();
        let mut changed = false;
        if n == 0 {
            if !work.is_empty() {
                // Только таблицы (блоки выброшены бэклогом).
                self.write_after_readers().ingest_part(&work, 0..0);
                changed = true;
            }
        } else {
            let mut i = 0;
            while i < n {
                let mut cap = self.write_after_readers();
                let started = Instant::now();
                loop {
                    cap.ingest_part(&work, i..i + 1);
                    i += 1;
                    if i == n || started.elapsed() >= LiveCollector::INGEST_SLICE {
                        break;
                    }
                }
                drop(cap);
                self.version.fetch_add(1, Ordering::Release);
            }
            changed = true;
        }
        // Удержание частями: каждая порция — не больше RETAIN_STEP зон.
        let retention = *lock(&self.retention);
        let target = self.read().retention_cut(&retention);
        while let Some(cut) = target {
            let mut cap = self.write_after_readers();
            let done = cap.retain_toward(cut, RETAIN_STEP);
            drop(cap);
            changed = true;
            self.version.fetch_add(1, Ordering::Release);
            if done {
                break;
            }
        }
        if changed {
            self.version.fetch_add(1, Ordering::Release);
        }
        changed
    }
}

/// Владелец живой истории с приёмом в потоке `prof-ingest` (см. модуль).
///
/// Как [`crate::Collector`]: синк профайлера, бэклог в бюджете, пауза,
/// очистка, удержание, счётчики; но история — за `RwLock`
/// ([`LiveCollector::read`]), а `update` не нужен: поток принимает сам и
/// сообщает об изменениях через [`LiveCollector::version`].
#[derive(Debug)]
pub struct LiveCollector {
    profiler: Profiler,
    sink: SinkId,
    backlog: Arc<Mutex<Backlog>>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl LiveCollector {
    /// Наибольшая порция приёма под блокировкой записи: столько UI может
    /// ждать чтения в худшем случае (плюс удержание).
    pub const INGEST_SLICE: Duration = Duration::from_micros(500);

    /// Коллектор с удержанием по умолчанию ([`Retention::default`]) и
    /// потоком приёма.
    ///
    /// # Errors
    ///
    /// Поток не создан (ОС отказала).
    pub fn new(profiler: Profiler) -> std::io::Result<Self> {
        let signal = Arc::new(Signal::default());
        let (sink, backlog) = attach_backlog(&profiler, Some(Arc::clone(&signal)));
        let shared = Arc::new(Shared {
            capture: RwLock::new(Capture::new()),
            work: Mutex::new(Snapshot::new()),
            stats: Mutex::new(CollectorStats::default()),
            retention: Mutex::new(Retention::default()),
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            version: AtomicU64::new(0),
            signal,
            readers_waiting: AtomicUsize::new(0),
        });
        let thread = {
            let shared = Arc::clone(&shared);
            let backlog = Arc::clone(&backlog);
            let profiler = profiler.clone();
            std::thread::Builder::new()
                .name("prof-ingest".into())
                .spawn(move || {
                    while !shared.stop.load(Ordering::Acquire) {
                        shared.signal.wait(IDLE_WAIT);
                        if shared.stop.load(Ordering::Acquire) {
                            break;
                        }
                        shared.pump(&profiler, &backlog);
                    }
                })
        };
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                detach_backlog(&profiler, sink, &backlog);
                return Err(e);
            }
        };
        Ok(Self {
            profiler,
            sink,
            backlog,
            shared,
            thread: Some(thread),
        })
    }

    /// Профайлер.
    #[inline]
    #[must_use]
    pub fn profiler(&self) -> &Profiler {
        &self.profiler
    }

    /// Живая история для чтения. Ждёт не дольше одной порции приёма;
    /// держите блокировку только на время кадра — пока она взята, приём
    /// стоит. Не зовите [`LiveCollector::write`] / [`LiveCollector::clear`]
    /// / [`LiveCollector::flush`], держа её в том же потоке, —
    /// взаимоблокировка.
    pub fn read(&self) -> RwLockReadGuard<'_, Capture> {
        self.shared.read()
    }

    /// Живая история для изменения (аннотации, ручное удержание).
    pub fn write(&self) -> RwLockWriteGuard<'_, Capture> {
        self.shared.write()
    }

    /// Растёт при каждом изменении истории потоком приёма — повод
    /// перерисовать вид (сравнивайте с прошлым значением).
    #[inline]
    #[must_use]
    pub fn version(&self) -> u64 {
        self.shared.version.load(Ordering::Acquire)
    }

    /// Принять всё, что профайлер записал к этому моменту, в вызывающем
    /// потоке (для тестов, сохранения, завершения).
    pub fn flush(&self) {
        self.profiler.drain_now();
        self.shared.pump(&self.profiler, &self.backlog);
    }

    /// Политика удержания.
    #[must_use]
    pub fn retention(&self) -> Retention {
        *lock(&self.shared.retention)
    }

    /// Задать политику удержания (применится после следующей порции).
    pub fn set_retention(&self, retention: Retention) {
        *lock(&self.shared.retention) = retention;
        self.shared.signal.notify();
    }

    /// Пауза: сливы забираются (память программы не растёт), но
    /// выбрасываются — история замирает.
    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
    }

    /// На паузе.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Relaxed)
    }

    /// Забыть историю (профайлер продолжает писать).
    pub fn clear(&self) {
        // Приём не должен вклиниться между очисткой и своей порцией.
        let _work = lock(&self.shared.work);
        self.shared.write().clear();
        self.shared.version.fetch_add(1, Ordering::Release);
    }

    /// Счётчики.
    #[must_use]
    pub fn stats(&self) -> CollectorStats {
        *lock(&self.shared.stats)
    }
}

impl Drop for LiveCollector {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.signal.notify();
        if let Some(thread) = self.thread.take() {
            // Паника потока приёма уже видна как «история не растёт»;
            // коллектор уходит — пробрасывать её в `drop` незачем.
            let _ = thread.join();
        }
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
        // Без `flush`: поток сам сливает профайлер (фонового коллектора
        // у ручного профайлера нет) и принимает.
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
}
