//! `SymbolService`: фоновая символизация для UI. Один рабочий поток ждёт
//! запросов на условной переменной (в простое — ни одного пробуждения),
//! берёт их пачками (сначала видимые, затем фоновые), символизирует через
//! общий [`Symbolizer`] и сообщает колбэком «символы готовы» — UI
//! перерисовывается по событию (`ctx.request_repaint()` в колбэке).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use crate::cache::Resolution;
use crate::error::SymbolError;
use crate::frame::{Frame, ModuleInfo};
use crate::symbolizer::Symbolizer;

/// Адресов на пачку: небольшая, чтобы видимые адреса, пришедшие во время
/// фоновой работы, ждали не дольше одной пачки.
const BATCH: usize = 64;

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
/// рабочем потоке, без замков сервиса).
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
    /// Символизировано рабочим потоком (адресов).
    pub processed: u64,
    /// Пачек (событий).
    pub batches: u64,
    /// Отменено адресов.
    pub cancelled: u64,
}

struct Item {
    id: RequestId,
    module: ModuleInfo,
    /// Адрес инструкции.
    addr: u64,
}

#[derive(Default)]
struct State {
    visible: VecDeque<Item>,
    background: VecDeque<Item>,
    /// В очереди или в работе: (путь модуля, адрес инструкции).
    pending: HashSet<(Arc<str>, u64)>,
    /// Неготовых адресов пакетного запроса.
    outstanding: HashMap<RequestId, usize>,
    /// Пачка в работе.
    in_flight: usize,
    next_id: u64,
    shutdown: bool,
    stats: ServiceStats,
}

impl State {
    fn queued(&self) -> usize {
        self.visible.len() + self.background.len()
    }
}

type Callback = Box<dyn Fn(&ReadyEvent) + Send + Sync>;

struct Shared {
    symbolizer: Arc<Symbolizer>,
    state: Mutex<State>,
    /// Рабочему потоку: есть работа или стоп.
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

/// Фоновый символизатор (см. модуль). Остановка — `Drop` (ждёт текущую
/// пачку, очередь отбрасывается).
pub struct SymbolService {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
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
    /// Запустить рабочий поток (`prof-symbols`, внутренний поток
    /// профайлера: его выделения не пишутся в учёт памяти программы).
    /// `on_ready` — после каждой пачки.
    ///
    /// # Errors
    ///
    /// Поток не создан.
    pub fn new(
        symbolizer: Arc<Symbolizer>,
        on_ready: impl Fn(&ReadyEvent) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            symbolizer,
            state: Mutex::new(State {
                next_id: 1,
                ..State::default()
            }),
            work: Condvar::new(),
            idle: Condvar::new(),
            on_ready: Box::new(on_ready),
        });
        let s = shared.clone();
        let worker = prof_core::mem::spawn_internal(
            std::thread::Builder::new().name("prof-symbols".into()),
            move || run(&s),
        )?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Общий символизатор (синхронные запросы, статистика модулей).
    #[must_use]
    pub fn symbolizer(&self) -> &Arc<Symbolizer> {
        &self.shared.symbolizer
    }

    /// Ответ из кэша или постановка в очередь (для кадра UI: не
    /// блокирует на символизацию). Адрес, уже стоящий в фоновой очереди,
    /// с приоритетом [`Priority::Visible`] поднимается вперёд.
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
        let key = (module.path.clone(), ip);
        let fresh = st.pending.insert(key);
        if fresh || priority == Priority::Visible {
            let item = Item {
                id: RequestId::LOOKUP,
                module: module.clone(),
                addr: ip,
            };
            match priority {
                Priority::Visible if !fresh => {
                    // Уже в фоне: поднять вперёд (фоновая копия потом —
                    // попадание в кэш).
                    if !st
                        .visible
                        .iter()
                        .any(|i| i.addr == ip && i.module == *module)
                    {
                        st.visible.push_back(item);
                    }
                }
                Priority::Visible => st.visible.push_back(item),
                Priority::Background => st.background.push_back(item),
            }
            drop(st);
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
        let mut n = 0;
        for (module, ip) in wanted {
            st.pending.insert((module.path.clone(), ip));
            let item = Item {
                id,
                module,
                addr: ip,
            };
            match priority {
                Priority::Visible => st.visible.push_back(item),
                Priority::Background => st.background.push_back(item),
            }
            n += 1;
        }
        st.outstanding.insert(id, n);
        drop(st);
        self.shared.work.notify_one();
        Some(id)
    }

    /// Отменить пакетный запрос: его адреса убираются из очереди (пачка в
    /// работе досчитывается). Возвращает, сколько убрано.
    #[allow(clippy::must_use_candidate)] // отмена — ради действия, число — справка
    pub fn cancel(&self, id: RequestId) -> usize {
        let mut guard = self.shared.lock();
        let st = &mut *guard;
        let before = st.queued();
        let mut dropped = Vec::new();
        for q in [&mut st.visible, &mut st.background] {
            q.retain(|i| {
                let keep = i.id != id;
                if !keep {
                    dropped.push((i.module.path.clone(), i.addr));
                }
                keep
            });
        }
        for k in &dropped {
            st.pending.remove(k);
        }
        st.outstanding.remove(&id);
        let n = before - st.queued();
        st.stats.cancelled += n as u64;
        let empty = st.queued() == 0 && st.in_flight == 0;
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
        let n = st.queued();
        st.visible.clear();
        st.background.clear();
        st.pending.clear();
        st.outstanding.clear();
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
        st.queued() + st.in_flight
    }

    /// Дождаться пустой очереди (CLI, тесты). Ждёт событие, не опрашивает.
    pub fn wait_idle(&self) {
        let st = self.shared.lock();
        let _st = self
            .shared
            .idle
            .wait_while(st, |s| (s.queued() > 0 || s.in_flight > 0) && !s.shutdown)
            .unwrap_or_else(PoisonError::into_inner);
    }

    /// Статистика.
    #[must_use]
    pub fn stats(&self) -> ServiceStats {
        let st = self.shared.lock();
        ServiceStats {
            queued: st.queued(),
            ..st.stats
        }
    }
}

impl Drop for SymbolService {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.work.notify_all();
        self.shared.idle.notify_all();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

/// Пачка из очереди: сначала видимые, затем фоновые, не больше [`BATCH`].
fn take_batch(st: &mut State) -> Vec<Item> {
    let mut batch = Vec::with_capacity(BATCH.min(st.queued()));
    while batch.len() < BATCH {
        let Some(item) = st.visible.pop_front().or_else(|| st.background.pop_front()) else {
            break;
        };
        batch.push(item);
    }
    batch
}

fn run(shared: &Shared) {
    loop {
        let batch: Vec<Item> = {
            let st = shared.lock();
            let mut st = shared
                .work
                .wait_while(st, |s| s.queued() == 0 && !s.shutdown)
                .unwrap_or_else(PoisonError::into_inner);
            if st.shutdown {
                return;
            }
            let batch = take_batch(&mut st);
            st.in_flight = batch.len();
            batch
        };
        let mut ev = ReadyEvent::default();
        let mut done: Vec<(RequestId, (Arc<str>, u64))> = Vec::with_capacity(batch.len());
        for item in batch {
            match shared.symbolizer.resolve(&item.module, item.addr) {
                Ok(_) => ev.resolved += 1,
                Err(_) => ev.failed += 1,
            }
            done.push((item.id, (item.module.path, item.addr)));
        }
        {
            let mut st = shared.lock();
            for (id, key) in done {
                st.pending.remove(&key);
                if id != RequestId::LOOKUP
                    && let Some(n) = st.outstanding.get_mut(&id)
                {
                    *n -= 1;
                    if *n == 0 {
                        st.outstanding.remove(&id);
                        ev.finished.push(id);
                    }
                }
            }
            st.stats.processed += (ev.resolved + ev.failed) as u64;
            st.stats.batches += 1;
            ev.remaining = st.queued();
        }
        (shared.on_ready)(&ev);
        // Пачка «в работе» до конца колбэка: `wait_idle` возвращается, когда
        // событие уже доставлено.
        let idle = {
            let mut st = shared.lock();
            st.in_flight = 0;
            st.queued() == 0
        };
        if idle {
            shared.idle.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, addr: u64) -> Item {
        Item {
            id: RequestId(id),
            module: ModuleInfo::new("m.exe", 0, 0),
            addr,
        }
    }

    #[test]
    fn visible_addresses_go_first_and_batches_are_bounded() {
        let mut st = State::default();
        for a in 0..100 {
            st.background.push_back(item(1, a));
        }
        st.visible.push_back(item(2, 1000));
        st.visible.push_back(item(2, 1001));
        let b = take_batch(&mut st);
        assert_eq!(b.len(), BATCH);
        assert_eq!((b[0].addr, b[1].addr), (1000, 1001), "видимые — первыми");
        assert_eq!(b[2].addr, 0);
        assert_eq!(st.queued(), 102 - BATCH);
        // Видимый, пришедший посреди фоновой работы, — в следующей пачке первым.
        st.visible.push_back(item(3, 2000));
        assert_eq!(take_batch(&mut st)[0].addr, 2000);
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
