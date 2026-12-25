//! `Symbolizer`: адрес → кадр. Потокобезопасен (`Send + Sync`), один на
//! вьюер и CLI (`Arc<Symbolizer>`): модуль открывается один раз (первым
//! запросом, остальные потоки ждут ту же загрузку), результаты по адресу —
//! в LRU-кэше с лимитом памяти.
//!
//! Устойчивость к чужим файлам: паника разборщика (испорченный PDB — `pdb2`
//! режет срезы по полям файла) ловится (`catch_unwind`) и делает модуль
//! `Failed(Format)`, остальные модули работают. Файлы символов сверяются
//! по размеру и времени изменения (не чаще раза в секунду, только на
//! промахе кэша): пересобранный при открытом вьюере PDB перечитывается.
//! Контексты модулей (прочитанные потоки PDB, строки) — под лимитом памяти
//! [`SymbolConfig::modules_bytes`]: давно не нужные выгружаются (LRU).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

use crate::backend::{Loaded, Stamp, SymbolSource};
use crate::cache::{FrameCache, Key, Resolution};
use crate::config::SymbolConfig;
use crate::error::{ErrorKind, SymbolError};
use crate::frame::ModuleInfo;
use crate::source::Meter;

/// Как часто (не чаще) сверять файлы символов модуля с диском, мс.
const RECHECK_MS: u64 = 1000;

/// Состояние символов модуля в таблице.
enum SlotState {
    /// Не открывался (или сброшен после изменения файлов).
    Unloaded,
    /// Открыт; отметки файлов символов.
    Loaded(Arc<Loaded>, Vec<Stamp>),
    /// Выгружен по лимиту памяти: откроется заново по требованию.
    Evicted {
        source: SymbolSource,
        note: Option<SymbolError>,
    },
    /// Символов нет; отметки файлов, из-за которых (если есть).
    Failed(SymbolError, Vec<Stamp>),
}

/// Модуль в таблице символизатора.
struct Slot {
    /// Id модуля в ключах кэша кадров (новый после перезагрузки файлов).
    id: AtomicU32,
    /// Порядок первого обращения.
    order: u32,
    info: ModuleInfo,
    state: RwLock<SlotState>,
    /// Загрузка — одна: остальные потоки ждут её результата.
    loading: Mutex<()>,
    /// Такт последнего обращения (LRU контекстов).
    last_used: AtomicU64,
    /// Последняя сверка файлов, мс от создания символизатора.
    checked_ms: AtomicU64,
}

impl Slot {
    fn read(&self) -> RwLockReadGuard<'_, SlotState> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, SlotState> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Ключ модуля: путь (без учёта регистра ASCII для путей Windows),
/// размер образа и идентичность сборки (другая сборка по тому же пути —
/// другие символы). База не входит: один файл, загруженный по разным
/// адресам, — одни символы. Без выделений памяти на запрос.
#[derive(Clone, Debug)]
struct ModuleKey {
    path: Arc<str>,
    size: u64,
    identity: prof_core::ModuleIdentity,
}

impl ModuleKey {
    fn of(m: &ModuleInfo) -> Self {
        Self {
            path: m.path.clone(),
            size: m.size,
            identity: m.identity.clone(),
        }
    }

    fn insensitive(&self) -> bool {
        cfg!(windows) || self.path.contains('\\')
    }
}

impl PartialEq for ModuleKey {
    fn eq(&self, o: &Self) -> bool {
        self.size == o.size
            && self.identity == o.identity
            && if self.insensitive() {
                self.path.eq_ignore_ascii_case(&o.path)
            } else {
                self.path == o.path
            }
    }
}

impl Eq for ModuleKey {}

impl std::hash::Hash for ModuleKey {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.size.hash(h);
        self.identity.hash(h);
        if self.insensitive() {
            // Кусками по 64 байта: один вызов хешера на кусок, не на байт.
            let mut buf = [0u8; 64];
            for chunk in self.path.as_bytes().chunks(buf.len()) {
                let b = &mut buf[..chunk.len()];
                b.copy_from_slice(chunk);
                b.make_ascii_lowercase();
                h.write(b);
            }
            h.write_u8(0xFF);
        } else {
            self.path.hash(h);
        }
    }
}

/// Номера символизаторов (для кэша модулей потока).
static NEXT_UID: AtomicU64 = AtomicU64::new(1);

/// Недавние модули потока: (символизатор, эпоха id, указатель строки
/// пути, размер) → id модуля. Клон `Arc` пути держит указатель, пока
/// запись жива (он не переиспользуется другой строкой). Быстрый путь
/// попадания в кэш кадров — без хеширования пути и без общих замков.
struct RecentModule {
    uid: u64,
    epoch: u64,
    ptr: usize,
    size: u64,
    id: u32,
    _path: Arc<str>,
}

const RECENT: usize = 8;

thread_local! {
    static RECENT_MODULES: RefCell<([Option<RecentModule>; RECENT], usize)> =
        const { RefCell::new(([const { None }; RECENT], 0)) };
}

/// Состояние символов модуля.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModuleState {
    /// Ещё не загружался (или загружается сейчас).
    Pending,
    /// Загружен (или выгружен по лимиту памяти — откроется заново
    /// по требованию).
    Loaded {
        /// Откуда символы.
        source: SymbolSource,
        /// Почему источник хуже ожидаемого (например, PDB не найден —
        /// работает экспорт).
        note: Option<SymbolError>,
    },
    /// Символов нет.
    Failed(SymbolError),
}

/// Модуль и его символы.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleStatus {
    /// Модуль (как запрошен первым).
    pub module: ModuleInfo,
    /// Состояние.
    pub state: ModuleState,
}

/// Статистика символизатора.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SymbolStats {
    /// Модулей в таблице.
    pub modules: usize,
    /// Загружено с символами (включая только экспорт и выгруженные по
    /// лимиту памяти).
    pub modules_loaded: usize,
    /// Без символов.
    pub modules_failed: usize,
    /// Запросов адресов.
    pub lookups: u64,
    /// Из них ответ из кэша.
    pub cache_hits: u64,
    /// Из них символизировано заново (промах кэша).
    pub cache_misses: u64,
    /// Символизировано успешно (промахи кэша).
    pub resolved: u64,
    /// Неудачно (промахи кэша).
    pub failed: u64,
    /// Записей в кэше кадров.
    pub cache_entries: usize,
    /// Оценка памяти кэша кадров, байт.
    pub cache_bytes: usize,
    /// Интернированных строк модулей (имена, файлы) и их байт.
    pub interned: (usize, usize),
    /// Ошибки по видам: модулей (`Failed`) и адресов (неудачи промахов).
    pub errors: BTreeMap<ErrorKind, u64>,
    /// Оценка памяти открытых контекстов модулей (потоки PDB в памяти,
    /// строки), байт — под лимитом [`SymbolConfig::modules_bytes`].
    pub modules_bytes: u64,
    /// Выгрузок контекстов по лимиту памяти.
    pub evictions: u64,
    /// Перезагрузок модулей после изменения файлов символов.
    pub reloads: u64,
    /// Паник разборщиков, пойманных и превращённых в ошибку модуля.
    pub panics: u64,
}

/// Символизатор: адреса модулей → функции, файлы, строки, встроенные.
///
/// ```no_run
/// use prof_symbols::{ModuleInfo, SymbolConfig, Symbolizer};
///
/// let sym = Symbolizer::new(SymbolConfig::new().with_search_path(r"D:\symbols"));
/// let module = ModuleInfo::new(r"C:\app\app.exe", 0x7FF6_0000_0000, 0x5_0000);
/// match sym.resolve(&module, 0x7FF6_0000_1234) {
///     Ok(frame) => println!("{}", frame.label()),
///     Err(e) => println!("app.exe+0x1234 ({e})"),
/// }
/// ```
pub struct Symbolizer {
    config: SymbolConfig,
    modules: RwLock<HashMap<ModuleKey, Arc<Slot>, foldhash::fast::RandomState>>,
    /// Уникальный номер символизатора (ключ кэша модулей потока).
    uid: u64,
    /// Эпоха id модулей: растёт при смене id любого модуля — записи кэша
    /// модулей потоков со старой эпохой не используются.
    epoch: AtomicU64,
    next_id: AtomicU64,
    cache: FrameCache,
    resolved: AtomicU64,
    failed: AtomicU64,
    fail_kinds: RwLock<BTreeMap<ErrorKind, u64>>,
    /// Память открытых контекстов (сумма [`Meter`]-ов модулей).
    resident: Arc<AtomicU64>,
    /// Такт LRU (растёт на каждом промахе).
    tick: AtomicU64,
    born: Instant,
    evictions: AtomicU64,
    reloads: AtomicU64,
    panics: AtomicU64,
}

impl std::fmt::Debug for Symbolizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Symbolizer")
            .field("config", &self.config)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl Default for Symbolizer {
    fn default() -> Self {
        Self::new(SymbolConfig::default())
    }
}

/// Текст паники (для ошибки модуля).
pub(crate) fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    let msg = p
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned());
    format!("parser panicked: {msg}")
}

impl Symbolizer {
    /// Символизатор с настройками поиска.
    #[must_use]
    pub fn new(config: SymbolConfig) -> Self {
        Self {
            cache: FrameCache::new(config.cache_bytes),
            config,
            modules: RwLock::new(HashMap::default()),
            uid: NEXT_UID.fetch_add(1, Relaxed),
            epoch: AtomicU64::new(0),
            next_id: AtomicU64::new(1),
            resolved: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            fail_kinds: RwLock::new(BTreeMap::new()),
            resident: Arc::new(AtomicU64::new(0)),
            tick: AtomicU64::new(0),
            born: Instant::now(),
            evictions: AtomicU64::new(0),
            reloads: AtomicU64::new(0),
            panics: AtomicU64::new(0),
        }
    }

    /// Настройки.
    #[must_use]
    pub const fn config(&self) -> &SymbolConfig {
        &self.config
    }

    fn new_id(&self) -> u32 {
        u32::try_from(self.next_id.fetch_add(1, Relaxed)).unwrap_or(u32::MAX)
    }

    /// Id модуля из кэша потока (без замков).
    fn recent_id(&self, module: &ModuleInfo) -> Option<u32> {
        let ptr = Arc::as_ptr(&module.path).cast::<u8>() as usize;
        let epoch = self.epoch.load(Relaxed);
        RECENT_MODULES
            .try_with(|r| {
                r.borrow().0.iter().flatten().find_map(|m| {
                    (m.uid == self.uid && m.epoch == epoch && m.ptr == ptr && m.size == module.size)
                        .then_some(m.id)
                })
            })
            .ok()
            .flatten()
    }

    fn remember(&self, module: &ModuleInfo, slot: &Slot) {
        let epoch = self.epoch.load(Relaxed);
        let id = slot.id.load(Relaxed);
        let _ = RECENT_MODULES.try_with(|r| {
            let (list, next) = &mut *r.borrow_mut();
            list[*next % RECENT] = Some(RecentModule {
                uid: self.uid,
                epoch,
                ptr: Arc::as_ptr(&module.path).cast::<u8>() as usize,
                size: module.size,
                id,
                _path: module.path.clone(),
            });
            *next = (*next + 1) % RECENT;
        });
    }

    /// Id модуля: кэш потока, иначе таблица модулей (создаёт запись).
    fn module_id(&self, module: &ModuleInfo) -> u32 {
        if let Some(id) = self.recent_id(module) {
            return id;
        }
        self.slot(module).id.load(Relaxed)
    }

    /// Занять модулю место в [`Symbolizer::modules`] без загрузки.
    pub(crate) fn register(&self, module: &ModuleInfo) {
        self.slot(module);
    }

    fn slot(&self, module: &ModuleInfo) -> Arc<Slot> {
        let key = ModuleKey::of(module);
        let found = self
            .modules
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned();
        let slot = found.unwrap_or_else(|| {
            let mut map = self.modules.write().unwrap_or_else(PoisonError::into_inner);
            map.entry(key)
                .or_insert_with(|| {
                    let id = self.new_id();
                    Arc::new(Slot {
                        id: AtomicU32::new(id),
                        order: id,
                        info: module.clone(),
                        state: RwLock::new(SlotState::Unloaded),
                        loading: Mutex::new(()),
                        last_used: AtomicU64::new(0),
                        checked_ms: AtomicU64::new(0),
                    })
                })
                .clone()
        });
        self.remember(module, &slot);
        slot
    }

    fn peek_slot(&self, module: &ModuleInfo) -> Option<Arc<Slot>> {
        self.modules
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&ModuleKey::of(module))
            .cloned()
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.born.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Пора сверить файлы модуля (не чаще [`RECHECK_MS`]).
    fn due_check(&self, slot: &Slot) -> bool {
        let now = self.now_ms();
        let last = slot.checked_ms.load(Relaxed);
        now.saturating_sub(last) >= RECHECK_MS
            && slot
                .checked_ms
                .compare_exchange(last, now, Relaxed, Relaxed)
                .is_ok()
    }

    /// Готовый результат модуля без загрузки; `None` — модуль надо открыть
    /// (не открывался, выгружен, файлы символов изменились).
    fn current(&self, slot: &Slot, recheck: bool) -> Option<Result<Arc<Loaded>, SymbolError>> {
        let st = slot.read();
        let (r, stamps) = match &*st {
            SlotState::Loaded(l, stamps) => (Ok(l.clone()), stamps),
            SlotState::Failed(e, stamps) => (Err(e.clone()), stamps),
            SlotState::Unloaded | SlotState::Evicted { .. } => return None,
        };
        if !recheck || stamps.is_empty() || !self.due_check(slot) {
            return Some(r);
        }
        if !stamps.iter().any(Stamp::changed) {
            return Some(r);
        }
        drop(st);
        self.reset(slot);
        None
    }

    /// Сбросить модуль (файлы изменились): закрыть, новый id — кадры
    /// старой сборки в кэше больше не находятся.
    fn reset(&self, slot: &Slot) {
        let mut st = slot.write();
        if let SlotState::Loaded(l, _) = &*st {
            l.meter.detach();
        }
        *st = SlotState::Unloaded;
        slot.id.store(self.new_id(), Relaxed);
        self.epoch.fetch_add(1, Relaxed);
        self.reloads.fetch_add(1, Relaxed);
    }

    fn loaded(&self, slot: &Slot) -> Result<Arc<Loaded>, SymbolError> {
        slot.last_used
            .store(self.tick.fetch_add(1, Relaxed), Relaxed);
        if let Some(r) = self.current(slot, true) {
            return r;
        }
        let guard = slot.loading.lock().unwrap_or_else(PoisonError::into_inner);
        // Пока ждали замок, модуль мог открыть другой поток.
        if let Some(r) = self.current(slot, false) {
            return r;
        }
        let r = self.open_slot(slot);
        drop(guard);
        self.enforce_memory(slot);
        r
    }

    /// Открыть модуль; паника разборщика — `Failed(Format)`.
    fn open_slot(&self, slot: &Slot) -> Result<Arc<Loaded>, SymbolError> {
        let meter = Meter::new(self.resident.clone());
        let mut stamps = Vec::new();
        let opened = catch_unwind(AssertUnwindSafe(|| {
            Loaded::open(&self.config, &slot.info, meter.clone(), &mut stamps)
        }));
        let r = match opened {
            Ok(r) => r,
            Err(p) => {
                self.panics.fetch_add(1, Relaxed);
                Err(SymbolError::Format {
                    path: slot.info.path.clone(),
                    message: panic_text(&*p).into(),
                })
            }
        };
        slot.checked_ms.store(self.now_ms(), Relaxed);
        let mut st = slot.write();
        match r {
            Ok(l) => {
                let l = Arc::new(l);
                *st = SlotState::Loaded(l.clone(), stamps);
                Ok(l)
            }
            Err(e) => {
                meter.detach();
                *st = SlotState::Failed(e.clone(), stamps);
                Err(e)
            }
        }
    }

    /// Паника разборщика посреди поиска: модуль — `Failed(Format)` (если
    /// его ещё не сменили).
    fn fail_loaded(&self, slot: &Slot, loaded: &Arc<Loaded>, error: &SymbolError) {
        self.panics.fetch_add(1, Relaxed);
        let mut st = slot.write();
        if let SlotState::Loaded(l, stamps) = &*st
            && Arc::ptr_eq(l, loaded)
        {
            let stamps = stamps.clone();
            l.meter.detach();
            *st = SlotState::Failed(error.clone(), stamps);
        }
    }

    /// Лимит памяти контекстов: выгрузить давно не нужные модули (кроме
    /// `keep` — с ним работают сейчас).
    fn enforce_memory(&self, keep: &Slot) {
        let limit = self.config.modules_bytes;
        if self.resident.load(Relaxed) <= limit {
            return;
        }
        let mut loaded: Vec<(u64, Arc<Slot>)> = self
            .modules
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|s| !std::ptr::eq(&***s, keep) && matches!(*s.read(), SlotState::Loaded(..)))
            .map(|s| (s.last_used.load(Relaxed), s.clone()))
            .collect();
        loaded.sort_by_key(|e| e.0);
        for (_, slot) in loaded {
            if self.resident.load(Relaxed) <= limit {
                break;
            }
            let mut st = slot.write();
            if let SlotState::Loaded(l, _) = &*st {
                l.meter.detach();
                *st = SlotState::Evicted {
                    source: l.source.clone(),
                    note: l.note.clone(),
                };
                self.evictions.fetch_add(1, Relaxed);
            }
        }
    }

    /// Загрузить символы модуля заранее (иначе — первым адресом). Блокирует
    /// на время загрузки; повторный вызов — готовый результат.
    ///
    /// # Errors
    ///
    /// Почему символов модуля нет ([`SymbolError`]).
    pub fn preload(&self, module: &ModuleInfo) -> Result<SymbolSource, SymbolError> {
        self.loaded(&self.slot(module)).map(|l| l.source.clone())
    }

    /// Модуль открыт (или символов нет) — адреса пойдут без загрузки
    /// файлов. Для очереди сервиса: видимые адреса «тёплых» модулей —
    /// первыми.
    pub(crate) fn is_warm(&self, module: &ModuleInfo) -> bool {
        self.peek_slot(module)
            .is_some_and(|s| matches!(*s.read(), SlotState::Loaded(..) | SlotState::Failed(..)))
    }

    /// Символизировать адрес инструкции (абсолютный, как в записи).
    /// Блокирует на загрузку модуля при первом обращении и на разбор
    /// модульного потока PDB / единицы DWARF при первом адресе в нём.
    ///
    /// Адреса стеков — адреса **возврата**: для них
    /// [`Symbolizer::resolve_return`].
    ///
    /// # Errors
    ///
    /// Почему символа нет: ошибка модуля (не найден, PDB не совпал, нет
    /// debug info, файл испорчен) или [`SymbolError::NoSymbol`] /
    /// [`SymbolError::OutsideModule`].
    pub fn resolve(&self, module: &ModuleInfo, addr: u64) -> Resolution {
        if !module.contains(addr) {
            return Err(SymbolError::OutsideModule);
        }
        let offset = addr - module.base;
        let key: Key = (self.module_id(module), offset);
        if let Some(r) = self.cache.get(&key) {
            return r;
        }
        let slot = self.slot(module);
        self.resolve_miss(&slot, offset)
    }

    /// Символизировать адрес возврата: ищется инструкция вызова (адрес − 1),
    /// иначе у вызова последней инструкцией функции (`noreturn`) кадр
    /// указал бы на следующую функцию, а строка — на строку после вызова.
    ///
    /// # Errors
    ///
    /// Как [`Symbolizer::resolve`].
    pub fn resolve_return(&self, module: &ModuleInfo, addr: u64) -> Resolution {
        if addr <= module.base || !module.contains(addr) {
            return Err(SymbolError::OutsideModule);
        }
        self.resolve(module, addr - 1)
    }

    fn resolve_miss(&self, slot: &Slot, offset: u64) -> Resolution {
        let r = match self.loaded(slot) {
            Ok(l) => match catch_unwind(AssertUnwindSafe(|| l.lookup(offset))) {
                Ok(r) => r.map(Arc::new),
                Err(p) => {
                    let path = match &l.source {
                        SymbolSource::Pdb(p)
                        | SymbolSource::Dwarf(p)
                        | SymbolSource::SymbolTable(p) => p.clone(),
                        SymbolSource::Exports => slot.info.path.clone(),
                    };
                    let e = SymbolError::Format {
                        path,
                        message: panic_text(&*p).into(),
                    };
                    self.fail_loaded(slot, &l, &e);
                    Err(e)
                }
            },
            Err(e) => Err(e),
        };
        match &r {
            Ok(_) => {
                self.resolved.fetch_add(1, Relaxed);
            }
            Err(e) => {
                self.failed.fetch_add(1, Relaxed);
                *self
                    .fail_kinds
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .entry(e.kind())
                    .or_default() += 1;
            }
        }
        // Id — после загрузки: сброс модуля (файлы изменились) даёт новый.
        self.cache
            .insert((slot.id.load(Relaxed), offset), r.clone());
        if self.resident.load(Relaxed) > self.config.modules_bytes {
            self.enforce_memory(slot);
        }
        r
    }

    /// Результат из кэша без загрузки и разбора (для кадра UI): `None` —
    /// ещё не символизирован (или вытеснен). Модуль, загрузка которого не
    /// удалась, отвечает своей ошибкой сразу.
    #[must_use]
    pub fn cached(&self, module: &ModuleInfo, addr: u64) -> Option<Resolution> {
        if !module.contains(addr) {
            return Some(Err(SymbolError::OutsideModule));
        }
        let offset = addr - module.base;
        if let Some(id) = self.recent_id(module)
            && let Some(r) = self.cache.get(&(id, offset))
        {
            return Some(r);
        }
        let slot = self.peek_slot(module)?;
        if let SlotState::Failed(e, _) = &*slot.read() {
            return Some(Err(e.clone()));
        }
        self.remember(module, &slot);
        self.cache.get(&(slot.id.load(Relaxed), offset))
    }

    /// [`Symbolizer::cached`] для адреса возврата.
    #[must_use]
    pub fn cached_return(&self, module: &ModuleInfo, addr: u64) -> Option<Resolution> {
        if addr <= module.base || !module.contains(addr) {
            return Some(Err(SymbolError::OutsideModule));
        }
        self.cached(module, addr - 1)
    }

    /// Сверить файлы символов всех открытых модулей с диском сейчас (без
    /// ограничения частоты): изменившиеся закрываются и откроются заново
    /// по требованию, их кадры в кэше больше не находятся. Возвращает
    /// число сброшенных модулей. Например, при загрузке новой записи.
    #[allow(clippy::must_use_candidate)] // ради действия, число — справка
    pub fn reload_changed(&self) -> usize {
        let slots: Vec<Arc<Slot>> = self
            .modules
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        let mut n = 0;
        for slot in slots {
            let changed = match &*slot.read() {
                SlotState::Loaded(_, s) | SlotState::Failed(_, s) => s.iter().any(Stamp::changed),
                SlotState::Unloaded | SlotState::Evicted { .. } => false,
            };
            if changed {
                self.reset(&slot);
                n += 1;
            }
        }
        n
    }

    /// Модули и состояние их символов (по порядку первого обращения).
    #[must_use]
    pub fn modules(&self) -> Vec<ModuleStatus> {
        let map = self.modules.read().unwrap_or_else(PoisonError::into_inner);
        let mut slots: Vec<&Arc<Slot>> = map.values().collect();
        slots.sort_by_key(|s| s.order);
        slots
            .into_iter()
            .map(|s| {
                let state = match &*s.read() {
                    SlotState::Unloaded => ModuleState::Pending,
                    SlotState::Loaded(l, _) => ModuleState::Loaded {
                        source: l.source.clone(),
                        note: l.note.clone(),
                    },
                    SlotState::Evicted { source, note } => ModuleState::Loaded {
                        source: source.clone(),
                        note: note.clone(),
                    },
                    SlotState::Failed(e, _) => ModuleState::Failed(e.clone()),
                };
                ModuleStatus {
                    module: s.info.clone(),
                    state,
                }
            })
            .collect()
    }

    /// Статистика.
    #[must_use]
    pub fn stats(&self) -> SymbolStats {
        let (cache_entries, cache_bytes, cache_hits) = self.cache.usage();
        let mut s = SymbolStats {
            cache_hits,
            resolved: self.resolved.load(Relaxed),
            failed: self.failed.load(Relaxed),
            cache_entries,
            cache_bytes,
            errors: self
                .fail_kinds
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            modules_bytes: self.resident.load(Relaxed),
            evictions: self.evictions.load(Relaxed),
            reloads: self.reloads.load(Relaxed),
            panics: self.panics.load(Relaxed),
            ..SymbolStats::default()
        };
        s.cache_misses = s.resolved + s.failed;
        s.lookups = s.cache_hits + s.cache_misses;
        let map = self.modules.read().unwrap_or_else(PoisonError::into_inner);
        s.modules = map.len();
        for slot in map.values() {
            match &*slot.read() {
                SlotState::Loaded(l, _) => {
                    s.modules_loaded += 1;
                    let (n, b) = l.interned();
                    s.interned.0 += n;
                    s.interned.1 += b;
                }
                SlotState::Evicted { .. } => s.modules_loaded += 1,
                SlotState::Failed(..) => s.modules_failed += 1,
                SlotState::Unloaded => {}
            }
        }
        s
    }

    /// Очистить кэш кадров (модули остаются открытыми).
    pub fn clear_cache(&self) {
        self.cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn assert_send_sync<T: Send + Sync>() {}
    const _: () = assert_send_sync::<Symbolizer>();

    #[test]
    fn missing_module_is_reported_once_and_cached() {
        let s = Symbolizer::default();
        let m = ModuleInfo::new(r"Z:\definitely\missing\nothing.exe", 0x1000, 0x1000);
        assert!(s.cached(&m, 0x1100).is_none(), "ещё не загружался");
        let e = s.resolve(&m, 0x1100).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::ModuleNotFound);
        assert_eq!(s.resolve(&m, 0x1100).unwrap_err(), e);
        assert_eq!(
            s.cached(&m, 0x1200),
            Some(Err(e.clone())),
            "ошибка модуля — сразу"
        );
        assert_eq!(
            s.resolve(&m, 0x3000).unwrap_err(),
            SymbolError::OutsideModule
        );
        let st = s.stats();
        assert_eq!(
            (st.modules, st.modules_failed, st.modules_loaded),
            (1, 1, 0)
        );
        assert_eq!(st.lookups, 2);
        assert_eq!(st.cache_hits, 1);
        assert_eq!(st.errors.get(&ErrorKind::ModuleNotFound), Some(&1));
        let m2 = s.modules();
        assert_eq!(m2.len(), 1);
        assert!(matches!(m2[0].state, ModuleState::Failed(_)));
    }

    #[test]
    fn network_module_path_from_capture_is_rejected() {
        let s = Symbolizer::default();
        let m = ModuleInfo::new(r"\\attacker\share\app.exe", 0x1000, 0x1000);
        assert_eq!(
            s.resolve(&m, 0x1100).unwrap_err().kind(),
            ErrorKind::PathRejected
        );
    }
}
