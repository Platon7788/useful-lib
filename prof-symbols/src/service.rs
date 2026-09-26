//! `SymbolService`: фоновая символизация для UI. Небольшой пул рабочих
//! потоков ждёт запросов на условной переменной (в простое — ни одного
//! пробуждения), берёт их пачками **одного модуля**, символизирует через
//! общий [`Symbolizer`] и сообщает колбэком «символы готовы» — UI
//! перерисовывается по событию (`ctx.request_repaint()` в колбэке).
//!
//! Очередь — по модулям: адрес ищется за O(1) (таблица модуля по адресу),
//! модуль в работе у одного потока. Выбор пачки: сначала модули с
//! **свежими** видимыми адресами, среди них — уже открытые (их адреса —
//! микросекунды), затем фон. Холодный модуль (загрузка большого PDB)
//! занимает один поток — видимые адреса открытых модулей обслуживают
//! остальные.
//!
//! Видимые адреса стареют: UI повторяет запрос каждого видимого ещё не
//! готового адреса в каждом кадре, а кадр рисуется по каждому событию.
//! Адрес, не запрошенный снова за [`STALE_EVENTS`] событий (ушёл с
//! экрана), уходит в фон — не обгоняет то, что на экране сейчас.
//!
//! Остановка — `Drop`: не ждёт (пачка в работе может грузить PDB секунды)
//! — потоки видят флаг остановки перед каждым адресом и завершаются сами;
//! колбэк после остановки не вызывается.

use std::collections::hash_map::Entry as MapEntry;
use std::collections::{HashMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::cache::Resolution;
use crate::error::SymbolError;
use crate::frame::{Frame, ModuleInfo};
use crate::symbolizer::{Symbolizer, panic_text};

/// Ранг модуля при выборе пачки: свежие видимые, открыт, дольше ждёт.
type Rank = (bool, bool, std::cmp::Reverse<u64>);

/// Адресов на пачку: небольшая, чтобы видимые адреса, пришедшие во время
/// фоновой работы, ждали не дольше одной пачки.
const BATCH: usize = 64;

/// Видимый адрес, не запрошенный снова за столько событий, — в фон.
const STALE_EVENTS: u64 = 2;

/// Потоков по умолчанию: половина ядер, от 2 до 4.
fn default_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(2, |n| n.get() / 2)
        .clamp(2, 4)
}

/// Приоритет запроса.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Priority {
    /// Видимые на экране адреса: вперёд очереди.
    Visible,
    /// Остальное (предзагрузка, экспорт).
    #[default]
    Background,
}

/// Что за адрес.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum AddressKind {
    /// Адрес инструкции.
    Instruction,
    /// Адрес возврата (кадры стеков `DefCallstack`): ищется `адрес − 1`.
    #[default]
    Return,
}

/// Id пакетного запроса.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(u64);

impl RequestId {
    /// Одиночные запросы [`SymbolService::lookup`] (общий id).
    pub const LOOKUP: Self = Self(0);

    /// Число id.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Ответ без ожидания.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// Символизирован.
    Ready(Arc<Frame>),
    /// Символа нет (причина).
    Failed(SymbolError),
    /// В очереди: ответ придёт событием [`ReadyEvent`].
    Pending,
}

impl From<Resolution> for Lookup {
    fn from(r: Resolution) -> Self {
        match r {
            Ok(f) => Self::Ready(f),
            Err(e) => Self::Failed(e),
        }
    }
}

/// Событие «символы готовы»: пачка символизирована (колбэк вызывается в
/// рабочем потоке, без замков сервиса; потоков несколько — колбэк может
/// идти параллельно).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadyEvent {
    /// Символизировано в пачке.
    pub resolved: usize,
    /// Без символа в пачке.
    pub failed: usize,
    /// Осталось в очереди.
    pub remaining: usize,
    /// Пакетные запросы, выполненные целиком этой пачкой.
    pub finished: Vec<RequestId>,
}

/// Статистика сервиса.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ServiceStats {
    /// В очереди сейчас.
    pub queued: usize,
    /// Символизировано рабочими потоками (адресов).
    pub processed: u64,
    /// Пачек (событий).
    pub batches: u64,
    /// Отменено адресов.
    pub cancelled: u64,
    /// Видимых адресов ушло в фон (не запрошены снова — ушли с экрана).
    pub demoted: u64,
    /// Рабочих потоков.
    pub workers: usize,
}

/// Адрес в очереди модуля.
#[derive(Debug, Default)]
struct Entry {
    /// Пакетные запросы, ждущие адрес.
    requests: Vec<RequestId>,
    /// Поставлен одиночным [`SymbolService::lookup`] (отмена пакета его не
    /// убирает).
    lookup: bool,
    /// Эпоха последнего видимого запроса (0 — фоновый).
    vis_epoch: u64,
    /// Номер последней постановки: элементы дек с другим номером —
    /// устаревшие копии (ленивое удаление).
    seq: u64,
    /// В пачке у рабочего потока.
    in_flight: bool,
}

/// Очередь одного модуля.
#[derive(Debug, Default)]
struct ModQueue {
    entries: HashMap<u64, Entry, foldhash::fast::RandomState>,
    /// (адрес, номер постановки) — по возрастанию номера.
    visible: VecDeque<(u64, u64)>,
    background: VecDeque<(u64, u64)>,
    /// Адресов в очереди (не в работе).
    queued: usize,
    /// Модуль в работе у потока.
    busy: bool,
}

impl ModQueue {
    fn live(&self, ip: u64, seq: u64) -> bool {
        self.entries
            .get(&ip)
            .is_some_and(|e| !e.in_flight && e.seq == seq)
    }
}

#[derive(Default)]
struct State {
    modules: HashMap<ModuleInfo, ModQueue>,
    /// Адресов в очереди (не в работе), всех модулей.
    queued: usize,
    /// Адресов в работе (включая доставку события).
    in_flight: usize,
    /// Неготовых адресов пакетного запроса.
    outstanding: HashMap<RequestId, usize>,
    /// Адреса пакетного запроса (для отмены).
    by_request: HashMap<RequestId, Vec<(ModuleInfo, u64)>>,
    /// Эпоха видимых запросов: растёт с каждым событием.
    epoch: u64,
    seq: u64,
    next_id: u64,
    shutdown: bool,
    stats: ServiceStats,
}

impl State {
    fn has_work(&self) -> bool {
        self.modules.values().any(|q| !q.busy && q.queued > 0)
    }

    /// Поставить адрес; `true` — появилась работа (новый адрес или подъём
    /// в видимые).
    fn enqueue(
        &mut self,
        module: &ModuleInfo,
        ip: u64,
        priority: Priority,
        request: Option<RequestId>,
    ) -> bool {
        self.seq += 1;
        let (seq, epoch) = (self.seq, self.epoch);
        let q = self.modules.entry(module.clone()).or_default();
        match q.entries.entry(ip) {
            MapEntry::Occupied(mut o) => {
                let e = o.get_mut();
                match request {
                    Some(id) if !e.requests.contains(&id) => e.requests.push(id),
                    Some(_) => {}
                    None => e.lookup = true,
                }
                // Уже видимый в этой эпохе — ничего; иначе — поднять (старая
                // копия в деке станет устаревшей).
                if priority == Priority::Visible && !e.in_flight && e.vis_epoch != epoch {
                    e.vis_epoch = epoch;
                    e.seq = seq;
                    q.visible.push_back((ip, seq));
                    return true;
                }
                false
            }
            MapEntry::Vacant(v) => {
                v.insert(Entry {
                    requests: request.into_iter().collect(),
                    lookup: request.is_none(),
                    vis_epoch: if priority == Priority::Visible {
                        epoch
                    } else {
                        0
                    },
                    seq,
                    in_flight: false,
                });
                match priority {
                    Priority::Visible => q.visible.push_back((ip, seq)),
                    Priority::Background => q.background.push_back((ip, seq)),
                }
                q.queued += 1;
                self.queued += 1;
                true
            }
        }
    }

    /// Убрать из головы дек устаревшие копии; видимые, не запрошенные
    /// снова за [`STALE_EVENTS`] событий, — в фон.
    fn purge(&mut self, module: &ModuleInfo) {
        let epoch = self.epoch;
        let Some(q) = self.modules.get_mut(module) else {
            return;
        };
        while let Some(&(ip, seq)) = q.visible.front() {
            if !q.live(ip, seq) {
                q.visible.pop_front();
                continue;
            }
            let e = q.entries.get_mut(&ip).expect("live");
            if e.vis_epoch + STALE_EVENTS > epoch {
                break; // эпохи в деке не убывают: дальше — свежие
            }
            q.visible.pop_front();
            self.seq += 1;
            e.vis_epoch = 0;
            e.seq = self.seq;
            q.background.push_back((ip, self.seq));
            self.stats.demoted += 1;
        }
        while let Some(&(ip, seq)) = q.background.front() {
            if q.live(ip, seq) {
                break;
            }
            q.background.pop_front();
        }
    }

    /// Пачка: модуль с лучшим рангом (свежие видимые, открыт, дольше
    /// ждёт), до [`BATCH`] его адресов — видимые (новые первыми), затем
    /// фоновые.
    fn take(&mut self, sym: &Symbolizer) -> Option<(ModuleInfo, Vec<u64>)> {
        let candidates: Vec<ModuleInfo> = self
            .modules
            .iter()
            .filter(|(_, q)| !q.busy && q.queued > 0)
            .map(|(m, _)| m.clone())
            .collect();
        let mut best: Option<(Rank, ModuleInfo)> = None;
        for m in candidates {
            self.purge(&m);
            let q = &self.modules[&m];
            let fresh = !q.visible.is_empty();
            let oldest = q
                .visible
                .front()
                .or_else(|| q.background.front())
                .map_or(u64::MAX, |e| e.1);
            let rank = (fresh, sym.is_warm(&m), std::cmp::Reverse(oldest));
            if best.as_ref().is_none_or(|b| rank > b.0) {
                best = Some((rank, m));
            }
        }
        let (_, module) = best?;
        let q = self.modules.get_mut(&module)?;
        let mut ips = Vec::with_capacity(BATCH.min(q.queued));
        while ips.len() < BATCH {
            let Some((ip, seq)) = q.visible.pop_back() else {
                break;
            };
            if q.live(ip, seq) {
                ips.push(ip);
                if let Some(e) = q.entries.get_mut(&ip) {
                    e.in_flight = true;
                }
            }
        }
        while ips.len() < BATCH {
            let Some((ip, seq)) = q.background.pop_front() else {
                break;
            };
            if q.live(ip, seq) {
                ips.push(ip);
                if let Some(e) = q.entries.get_mut(&ip) {
                    e.in_flight = true;
                }
            }
        }
        if ips.is_empty() {
            // Счётчик разошёлся с деками (не должно быть): починить, иначе
            // поток крутился бы вхолостую.
            debug_assert!(false, "очередь модуля без живых адресов");
            self.queued -= q.queued;
            q.queued = 0;
            return None;
        }
        q.queued -= ips.len();
        q.busy = true;
        self.queued -= ips.len();
        self.in_flight += ips.len();
        Some((module, ips))
    }

    /// Пачка обработана: адреса — из очереди, запросы — досчитаны. Событие
    /// (без `resolved`/`failed`).
    fn finish(&mut self, module: &ModuleInfo, ips: &[u64]) -> ReadyEvent {
        let mut ev = ReadyEvent::default();
        if let Some(q) = self.modules.get_mut(module) {
            q.busy = false;
            for ip in ips {
                let Some(e) = q.entries.remove(ip) else {
                    continue;
                };
                for id in e.requests {
                    if let Some(n) = self.outstanding.get_mut(&id) {
                        *n -= 1;
                        if *n == 0 {
                            self.outstanding.remove(&id);
                            self.by_request.remove(&id);
                            ev.finished.push(id);
                        }
                    }
                }
            }
            if q.entries.is_empty() {
                self.modules.remove(module);
            }
        }
        self.epoch += 1;
        self.stats.processed += ips.len() as u64;
        self.stats.batches += 1;
        ev.remaining = self.queued;
        ev
    }
}

type Callback = Box<dyn Fn(&ReadyEvent) + Send + Sync>;

struct Shared {
    symbolizer: Arc<Symbolizer>,
    state: Mutex<State>,
    /// Флаг остановки без замка: проверяется перед каждым адресом.
    stop: AtomicBool,
    /// Рабочим потокам: есть работа или стоп.
    work: Condvar,
    /// Ждущим [`SymbolService::wait_idle`]: очередь пуста.
    idle: Condvar,
    on_ready: Callback,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Фоновый символизатор (см. модуль). Остановка — `Drop` (не блокирует:
/// потоки завершаются сами после текущего адреса, очередь отбрасывается).
pub struct SymbolService {
    shared: Arc<Shared>,
    workers: usize,
}

impl std::fmt::Debug for SymbolService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SymbolService")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

fn instruction(module: &ModuleInfo, addr: u64, kind: AddressKind) -> Option<u64> {
    match kind {
        AddressKind::Instruction => module.contains(addr).then_some(addr),
        AddressKind::Return => (addr > module.base && module.contains(addr)).then_some(addr - 1),
    }
}

impl SymbolService {
    /// Запустить рабочие потоки (по умолчанию половина ядер, от 2 до 4;
    /// `prof-symbols`, внутренние потоки профайлера: их выделения не
    /// пишутся в учёт памяти программы). `on_ready` — после каждой пачки.
    ///
    /// # Errors
    ///
    /// Поток не создан.
    pub fn new(
        symbolizer: Arc<Symbolizer>,
        on_ready: impl Fn(&ReadyEvent) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        Self::with_workers(symbolizer, default_workers(), on_ready)
    }

    /// Как [`SymbolService::new`] с заданным числом потоков (не меньше 1;
    /// с одним холодный модуль задерживает остальные).
    ///
    /// # Errors
    ///
    /// Поток не создан (уже созданные останавливаются).
    pub fn with_workers(
        symbolizer: Arc<Symbolizer>,
        workers: usize,
        on_ready: impl Fn(&ReadyEvent) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let workers = workers.max(1);
        let shared = Arc::new(Shared {
            symbolizer,
            state: Mutex::new(State {
                next_id: 1,
                epoch: 1,
                ..State::default()
            }),
            stop: AtomicBool::new(false),
            work: Condvar::new(),
            idle: Condvar::new(),
            on_ready: Box::new(on_ready),
        });
        let service = Self {
            shared: shared.clone(),
            workers,
        };
        for i in 0..workers {
            let s = shared.clone();
            // Поток отсоединён: `Drop` не ждёт, поток выходит по флагу.
            prof_core::mem::spawn_internal(
                std::thread::Builder::new().name(format!("prof-symbols-{i}")),
                move || run(&s),
            )?;
        }
        Ok(service)
    }

    /// Общий символизатор (синхронные запросы, статистика модулей).
    #[must_use]
    pub fn symbolizer(&self) -> &Arc<Symbolizer> {
        &self.shared.symbolizer
    }

    /// Ответ из кэша или постановка в очередь (для кадра UI: не
    /// блокирует на символизацию). Повторный запрос с [`Priority::Visible`]
    /// освежает адрес (он на экране) и поднимает его из фона.
    #[must_use]
    pub fn lookup(
        &self,
        module: &ModuleInfo,
        addr: u64,
        kind: AddressKind,
        priority: Priority,
    ) -> Lookup {
        let Some(ip) = instruction(module, addr, kind) else {
            return Lookup::Failed(SymbolError::OutsideModule);
        };
        if let Some(r) = self.shared.symbolizer.cached(module, ip) {
            return r.into();
        }
        let mut st = self.shared.lock();
        if st.shutdown {
            return Lookup::Failed(SymbolError::Stopped);
        }
        let wake = st.enqueue(module, ip, priority, None);
        drop(st);
        if wake {
            self.shared.work.notify_one();
        }
        Lookup::Pending
    }

    /// Пакетный запрос: адреса, которых нет в кэше, — в очередь. `None` —
    /// всё уже в кэше (событие не придёт). Готовность — [`ReadyEvent`] с
    /// этим id в `finished`.
    pub fn request<'a>(
        &self,
        items: impl IntoIterator<Item = (&'a ModuleInfo, u64)>,
        kind: AddressKind,
        priority: Priority,
    ) -> Option<RequestId> {
        let sym = &self.shared.symbolizer;
        let wanted: Vec<(ModuleInfo, u64)> = items
            .into_iter()
            .filter_map(|(m, a)| instruction(m, a, kind).map(|ip| (m, ip)))
            .filter(|(m, ip)| sym.cached(m, *ip).is_none())
            .map(|(m, ip)| (m.clone(), ip))
            .collect();
        if wanted.is_empty() {
            return None;
        }
        let mut st = self.shared.lock();
        if st.shutdown {
            return None;
        }
        let id = RequestId(st.next_id);
        st.next_id += 1;
        let mut keys = Vec::with_capacity(wanted.len());
        for (module, ip) in wanted {
            // Повтор адреса в том же запросе считается один раз.
            let before = st
                .modules
                .get(&module)
                .and_then(|q| q.entries.get(&ip))
                .is_some_and(|e| e.requests.contains(&id));
            if before {
                continue;
            }
            st.enqueue(&module, ip, priority, Some(id));
            keys.push((module, ip));
        }
        st.outstanding.insert(id, keys.len());
        st.by_request.insert(id, keys);
        drop(st);
        self.shared.work.notify_all();
        Some(id)
    }

    /// Отменить пакетный запрос: его адреса убираются из очереди (если их
    /// не ждут другие запросы; пачка в работе досчитывается). Возвращает,
    /// сколько убрано.
    #[allow(clippy::must_use_candidate)] // отмена — ради действия, число — справка
    pub fn cancel(&self, id: RequestId) -> usize {
        let mut guard = self.shared.lock();
        let st = &mut *guard;
        let keys = st.by_request.remove(&id).unwrap_or_default();
        st.outstanding.remove(&id);
        let mut n = 0;
        for (module, ip) in keys {
            let Some(q) = st.modules.get_mut(&module) else {
                continue;
            };
            let Some(e) = q.entries.get_mut(&ip) else {
                continue;
            };
            e.requests.retain(|r| *r != id);
            if e.requests.is_empty() && !e.lookup && !e.in_flight {
                q.entries.remove(&ip);
                q.queued -= 1;
                st.queued -= 1;
                n += 1;
                if q.entries.is_empty() && !q.busy {
                    st.modules.remove(&module);
                }
            }
        }
        st.stats.cancelled += n as u64;
        let empty = st.queued == 0 && st.in_flight == 0;
        drop(guard);
        if empty {
            self.shared.idle.notify_all();
        }
        n
    }

    /// Отменить всё в очереди; возвращает, сколько убрано.
    #[allow(clippy::must_use_candidate)] // отмена — ради действия, число — справка
    pub fn cancel_all(&self) -> usize {
        let mut st = self.shared.lock();
        let n = st.queued;
        for q in st.modules.values_mut() {
            q.entries.retain(|_, e| e.in_flight);
            for e in q.entries.values_mut() {
                e.requests.clear();
            }
            q.visible.clear();
            q.background.clear();
            q.queued = 0;
        }
        st.modules.retain(|_, q| q.busy);
        st.queued = 0;
        st.outstanding.clear();
        st.by_request.clear();
        st.stats.cancelled += n as u64;
        let empty = st.in_flight == 0;
        drop(st);
        if empty {
            self.shared.idle.notify_all();
        }
        n
    }

    /// Адресов в очереди и в работе.
    #[must_use]
    pub fn pending(&self) -> usize {
        let st = self.shared.lock();
        st.queued + st.in_flight
    }

    /// Дождаться пустой очереди (CLI, тесты). Ждёт событие, не опрашивает.
    pub fn wait_idle(&self) {
        let st = self.shared.lock();
        let _st = self
            .shared
            .idle
            .wait_while(st, |s| (s.queued > 0 || s.in_flight > 0) && !s.shutdown)
            .unwrap_or_else(PoisonError::into_inner);
    }

    /// Статистика.
    #[must_use]
    pub fn stats(&self) -> ServiceStats {
        let st = self.shared.lock();
        ServiceStats {
            queued: st.queued,
            workers: self.workers,
            ..st.stats
        }
    }
}

impl Drop for SymbolService {
    /// Не блокирует: флаг остановки и пробуждение; потоки (отсоединённые)
    /// завершаются сами — ждущий работы сразу, занятый — после текущего
    /// адреса (загрузку модуля, уже начатую, он доводит до конца в фоне).
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        {
            let mut st = self.shared.lock();
            st.shutdown = true;
            st.modules.clear();
            st.queued = 0;
        }
        self.shared.work.notify_all();
        self.shared.idle.notify_all();
    }
}

/// Пачка в работе: при выходе (в том числе паникой) — досчитать очередь и
/// снять `in_flight`, иначе `wait_idle` ждал бы вечно.
struct InFlight<'a> {
    shared: &'a Shared,
    module: ModuleInfo,
    ips: Vec<u64>,
    finished: bool,
}

impl InFlight<'_> {
    fn finish(&mut self) -> ReadyEvent {
        self.finished = true;
        let mut st = self.shared.lock();
        let ev = st.finish(&self.module, &self.ips);
        drop(st);
        // Модуль свободен — его остальные адреса может взять другой поток.
        self.shared.work.notify_all();
        ev
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.finish();
        }
        let idle = {
            let mut st = self.shared.lock();
            st.in_flight -= self.ips.len();
            st.queued == 0 && st.in_flight == 0
        };
        if idle {
            self.shared.idle.notify_all();
        }
    }
}

fn run(shared: &Shared) {
    loop {
        let (module, ips) = {
            let st = shared.lock();
            let mut st = shared
                .work
                .wait_while(st, |s| !s.shutdown && !s.has_work())
                .unwrap_or_else(PoisonError::into_inner);
            if st.shutdown {
                return;
            }
            match st.take(&shared.symbolizer) {
                Some(b) => b,
                None => continue,
            }
        };
        let mut batch = InFlight {
            shared,
            module,
            ips,
            finished: false,
        };
        let (mut resolved, mut failed) = (0, 0);
        for &ip in &batch.ips {
            if shared.stop.load(Relaxed) {
                break;
            }
            // `resolve` сам ловит паники разборщиков; эта ловушка — на
            // случай паники вне их (поток не должен умереть).
            let r = catch_unwind(AssertUnwindSafe(|| {
                shared.symbolizer.resolve(&batch.module, ip)
            }));
            match r {
                Ok(Ok(_)) => resolved += 1,
                Ok(Err(_)) => failed += 1,
                Err(p) => {
                    let _ = panic_text(&*p);
                    failed += 1;
                }
            }
        }
        let mut ev = batch.finish();
        ev.resolved = resolved;
        ev.failed = failed;
        if !shared.stop.load(Relaxed) {
            // Пачка «в работе» до конца колбэка: `wait_idle` возвращается,
            // когда событие уже доставлено. Паника колбэка — не смерть потока.
            let _ = catch_unwind(AssertUnwindSafe(|| (shared.on_ready)(&ev)));
        }
        drop(batch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(path: &str) -> ModuleInfo {
        ModuleInfo::new(path, 0, 0)
    }

    #[test]
    fn visible_addresses_go_first_and_batches_are_bounded() {
        let sym = Symbolizer::default();
        let mut st = State {
            epoch: 1,
            ..State::default()
        };
        let a = m("a.exe");
        for ip in 0..100 {
            st.enqueue(&a, ip, Priority::Background, None);
        }
        st.enqueue(&a, 1000, Priority::Visible, None);
        st.enqueue(&a, 1001, Priority::Visible, None);
        let (_, b) = st.take(&sym).unwrap();
        assert_eq!(b.len(), BATCH);
        assert_eq!(
            (b[0], b[1]),
            (1001, 1000),
            "видимые — первыми, новые раньше"
        );
        assert_eq!(b[2], 0);
        assert_eq!(st.queued, 102 - BATCH);
        assert!(st.take(&sym).is_none(), "модуль в работе у другого потока");
        st.finish(&a, &b);
        // Видимый, пришедший посреди фоновой работы, — в следующей пачке первым.
        st.enqueue(&a, 2000, Priority::Visible, None);
        assert_eq!(st.take(&sym).unwrap().1[0], 2000);
    }

    #[test]
    fn duplicate_requests_are_found_in_o1_and_promoted_once_per_epoch() {
        let mut st = State {
            epoch: 1,
            ..State::default()
        };
        let a = m("a.exe");
        assert!(st.enqueue(&a, 5, Priority::Background, None));
        assert!(st.enqueue(&a, 5, Priority::Visible, None), "подъём из фона");
        assert!(
            !st.enqueue(&a, 5, Priority::Visible, None),
            "в этой эпохе уже"
        );
        assert_eq!(st.queued, 1);
        let q = &st.modules[&a];
        assert_eq!(q.visible.len(), 1);
        assert_eq!(
            q.background.len(),
            1,
            "фоновая копия устарела, удалится лениво"
        );
    }

    #[test]
    fn stale_visible_addresses_are_demoted() {
        let sym = Symbolizer::default();
        let mut st = State {
            epoch: 1,
            ..State::default()
        };
        let (a, b) = (m("a.exe"), m("b.exe"));
        // Адрес a ушёл с экрана: не запрашивается снова, события идут.
        st.enqueue(&a, 1, Priority::Visible, None);
        st.epoch += STALE_EVENTS;
        // На экране сейчас — b.
        st.enqueue(&b, 2, Priority::Visible, None);
        let (module, ips) = st.take(&sym).unwrap();
        assert_eq!(
            (module, ips),
            (b.clone(), vec![2]),
            "свежий видимый — первым"
        );
        assert_eq!(st.stats.demoted, 1);
        let (module, _) = st.take(&sym).unwrap();
        assert_eq!(
            module, a,
            "ушедший с экрана — всё же символизируется, в фоне"
        );
    }

    #[test]
    fn return_addresses_look_up_the_call_instruction() {
        let m = ModuleInfo::new("m.exe", 0x1000, 0x100);
        assert_eq!(instruction(&m, 0x1010, AddressKind::Return), Some(0x100F));
        assert_eq!(
            instruction(&m, 0x1010, AddressKind::Instruction),
            Some(0x1010)
        );
        assert_eq!(instruction(&m, 0x1000, AddressKind::Return), None);
        assert_eq!(instruction(&m, 0x1100, AddressKind::Instruction), None);
    }
}
