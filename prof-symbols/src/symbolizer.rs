//! `Symbolizer`: адрес → кадр. Потокобезопасен (`Send + Sync`), один на
//! вьюер и CLI (`Arc<Symbolizer>`): модуль открывается один раз (первым
//! запросом, остальные потоки ждут ту же загрузку), результаты по адресу —
//! в LRU-кэше с лимитом памяти.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use crate::backend::{Loaded, SymbolSource};
use crate::cache::{FrameCache, Key, Resolution};
use crate::config::SymbolConfig;
use crate::error::{ErrorKind, SymbolError};
use crate::frame::ModuleInfo;

/// Модуль в таблице символизатора.
struct Slot {
    id: u32,
    info: ModuleInfo,
    state: OnceLock<Result<Arc<Loaded>, SymbolError>>,
}

/// Ключ модуля: путь (без учёта регистра ASCII для путей Windows) и
/// размер образа. База не входит: один файл, загруженный по разным
/// адресам, — одни символы. Без выделений памяти на запрос.
#[derive(Clone, Debug)]
struct ModuleKey {
    path: Arc<str>,
    size: u64,
}

impl ModuleKey {
    fn of(m: &ModuleInfo) -> Self {
        Self {
            path: m.path.clone(),
            size: m.size,
        }
    }

    fn insensitive(&self) -> bool {
        cfg!(windows) || self.path.contains('\\')
    }
}

impl PartialEq for ModuleKey {
    fn eq(&self, o: &Self) -> bool {
        self.size == o.size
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

/// Недавние модули потока: (символизатор, указатель строки пути, размер)
/// → id модуля. Клон `Arc` пути держит указатель, пока запись жива (он не
/// переиспользуется другой строкой). Быстрый путь попадания в кэш кадров
/// — без хеширования пути и без общих замков.
struct RecentModule {
    uid: u64,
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
    /// Загружен.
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
    /// Загружено с символами (включая только экспорт).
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
    /// Быстрый путь: модуль по указателю строки пути (`Arc<str>` захвата
    /// один на модуль) и размеру — без хеширования пути. Значение держит
    /// клон `Arc`, поэтому указатель не переиспользуется, пока запись жива.
    /// Уникальный номер символизатора (ключ кэша модулей потока).
    uid: u64,
    next_id: AtomicU64,
    cache: FrameCache,
    resolved: AtomicU64,
    failed: AtomicU64,
    fail_kinds: RwLock<BTreeMap<ErrorKind, u64>>,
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

impl Symbolizer {
    /// Символизатор с настройками поиска.
    #[must_use]
    pub fn new(config: SymbolConfig) -> Self {
        Self {
            cache: FrameCache::new(config.cache_bytes),
            config,
            modules: RwLock::new(HashMap::default()),
            uid: NEXT_UID.fetch_add(1, Relaxed),
            next_id: AtomicU64::new(1),
            resolved: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            fail_kinds: RwLock::new(BTreeMap::new()),
        }
    }

    /// Настройки.
    #[must_use]
    pub const fn config(&self) -> &SymbolConfig {
        &self.config
    }

    /// Id модуля из кэша потока (без замков).
    fn recent_id(&self, module: &ModuleInfo) -> Option<u32> {
        let ptr = Arc::as_ptr(&module.path).cast::<u8>() as usize;
        RECENT_MODULES
            .try_with(|r| {
                r.borrow().0.iter().flatten().find_map(|m| {
                    (m.uid == self.uid && m.ptr == ptr && m.size == module.size).then_some(m.id)
                })
            })
            .ok()
            .flatten()
    }

    fn remember(&self, module: &ModuleInfo, id: u32) {
        let _ = RECENT_MODULES.try_with(|r| {
            let (list, next) = &mut *r.borrow_mut();
            list[*next % RECENT] = Some(RecentModule {
                uid: self.uid,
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
        self.slot(module).id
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
                    let id = self.next_id.fetch_add(1, Relaxed);
                    Arc::new(Slot {
                        id: u32::try_from(id).unwrap_or(u32::MAX),
                        info: module.clone(),
                        state: OnceLock::new(),
                    })
                })
                .clone()
        });
        self.remember(module, slot.id);
        slot
    }

    fn peek_slot(&self, module: &ModuleInfo) -> Option<Arc<Slot>> {
        self.modules
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&ModuleKey::of(module))
            .cloned()
    }

    fn loaded(&self, slot: &Slot) -> Result<Arc<Loaded>, SymbolError> {
        slot.state
            .get_or_init(|| Loaded::open(&self.config, &slot.info).map(Arc::new))
            .clone()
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
    /// debug info) или [`SymbolError::NoSymbol`] / [`SymbolError::OutsideModule`].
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
        let key: Key = (slot.id, offset);
        let r = self
            .loaded(slot)
            .and_then(|l| l.lookup(offset))
            .map(Arc::new);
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
        self.cache.insert(key, r.clone());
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
        if let Some(Err(e)) = slot.state.get() {
            return Some(Err(e.clone()));
        }
        self.remember(module, slot.id);
        self.cache.get(&(slot.id, offset))
    }

    /// [`Symbolizer::cached`] для адреса возврата.
    #[must_use]
    pub fn cached_return(&self, module: &ModuleInfo, addr: u64) -> Option<Resolution> {
        if addr <= module.base || !module.contains(addr) {
            return Some(Err(SymbolError::OutsideModule));
        }
        self.cached(module, addr - 1)
    }

    /// Модули и состояние их символов (по порядку первого обращения).
    #[must_use]
    pub fn modules(&self) -> Vec<ModuleStatus> {
        let map = self.modules.read().unwrap_or_else(PoisonError::into_inner);
        let mut slots: Vec<&Arc<Slot>> = map.values().collect();
        slots.sort_by_key(|s| s.id);
        slots
            .into_iter()
            .map(|s| ModuleStatus {
                module: s.info.clone(),
                state: match s.state.get() {
                    None => ModuleState::Pending,
                    Some(Ok(l)) => ModuleState::Loaded {
                        source: l.source.clone(),
                        note: l.note.clone(),
                    },
                    Some(Err(e)) => ModuleState::Failed(e.clone()),
                },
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
            ..SymbolStats::default()
        };
        s.cache_misses = s.resolved + s.failed;
        s.lookups = s.cache_hits + s.cache_misses;
        let map = self.modules.read().unwrap_or_else(PoisonError::into_inner);
        s.modules = map.len();
        for slot in map.values() {
            match slot.state.get() {
                Some(Ok(l)) => {
                    s.modules_loaded += 1;
                    let (n, b) = l.interned();
                    s.interned.0 += n;
                    s.interned.1 += b;
                }
                Some(Err(_)) => s.modules_failed += 1,
                None => {}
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
}
