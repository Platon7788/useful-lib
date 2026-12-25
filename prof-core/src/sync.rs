//! Блокировки с профилированием (SPEC §5.5): [`Mutex`], [`RwLock`] и
//! [`Condvar`] — обёртки над `std::sync` с тем же API, которые пишут в
//! установленный профайлер, кто, где и сколько ждал и держал.
//!
//! Имя блокировки — колсайт места создания ([`Mutex::new`] берёт файл и
//! строку вызывающего, [`Mutex::named`] — ещё и имя; две блокировки на
//! одной строке — один колсайт); экземпляры одного места различаются
//! номером. `new`/`named` — `const fn` (годятся для `static`): колсайт и
//! номер экземпляра назначаются лениво, при первом записанном событии
//! (номера — `u32`; после 2³²−1 записанных экземпляров все следующие
//! получают `u32::MAX` и сливаются в один). Без записи
//! (`is_armed() == false`) — ровно `std`: одна загрузка флага сверху.
//!
//! Запись: сначала `try_lock`. Свободна — только «захвачена» и
//! «отпущена» (две записи, ≈ 40 нс сверх `std`). Занята — «ждёт», место захвата
//! (файл и строка вызова `lock`/`read`/`write`), ожидание, «захвачена»:
//! ожидания и места пишутся **только при конкуренции**. Писать ли,
//! решает захват (запись включена, колсайт блокировки не «выкл»); всё
//! остальное о записанном захвате — «отпущена», ожидание на [`Condvar`]
//! — пишется и после паузы или выключения колсайта, чтобы удержание не
//! осталось открытым. Горячий путь не берёт глобальных блокировок:
//! колсайты мест кэшируются на потоке. Анализ — `Capture::locks`,
//! `analysis::lock_report`, правила `lock.*`, вид Locks вьюера.
//!
//! ```
//! use prof_core::sync::{Condvar, Mutex};
//!
//! static ASSETS: Mutex<Vec<u32>> = Mutex::named("assets", Vec::new());
//! static READY: Condvar = Condvar::new();
//!
//! ASSETS.lock().unwrap().push(1);
//! READY.notify_all();
//! let g = READY.wait_while(ASSETS.lock().unwrap(), |v| v.is_empty()).unwrap();
//! assert_eq!(g.len(), 1);
//! ```

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::panic::Location as Caller;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{LockResult, PoisonError, TryLockError, TryLockResult, WaitTimeoutResult};
use std::time::Duration;

use crate::format::{LockOp, Role};
use crate::location::{Location, LocationId};
use crate::{Profiler, installed, is_armed};

// ── Колсайты ────────────────────────────────────────────────────────────

/// Ключ кэша потока: адрес и длина имени, адрес места вызова.
type CacheKey = (usize, usize, usize);

thread_local! {
    static SITE_CACHE: RefCell<HashMap<CacheKey, LocationId>> = RefCell::new(HashMap::new());
}

/// Колсайт `(имя, файл, строка)` места создания или захвата: кэш потока
/// по адресу места, промах — общий интернер.
fn site(name: &'static str, loc: &'static Caller<'static>) -> LocationId {
    let key = (
        name.as_ptr() as usize,
        name.len(),
        std::ptr::from_ref(loc) as usize,
    );
    SITE_CACHE
        .try_with(|cache| {
            if let Some(&id) = cache.borrow().get(&key) {
                return id;
            }
            let id = site_slow(name, loc);
            cache.borrow_mut().insert(key, id);
            id
        })
        .unwrap_or_else(|_| site_slow(name, loc))
}

/// Общий интернер: один id на `(имя, файл, строка)` — столбец не
/// различается (интернер процесса выдаёт новый id на каждый вызов,
/// дедупликация — здесь).
#[cold]
fn site_slow(name: &'static str, loc: &'static Caller<'static>) -> LocationId {
    type SiteKey = (&'static str, &'static str, u32);
    static SITES: std::sync::Mutex<Option<HashMap<SiteKey, LocationId>>> =
        std::sync::Mutex::new(None);
    let key = (name, loc.file(), loc.line());
    let mut map = SITES.lock().unwrap_or_else(PoisonError::into_inner);
    *map.get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| {
            crate::location::intern(
                Location::new(name, loc.file(), loc.line(), name).with_role(Role::Lock),
            )
        })
}

/// Следующий номер экземпляра; насыщается на `u32::MAX`.
fn next_instance() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .unwrap_or(u32::MAX)
}

/// Имя и экземпляр блокировки (назначаются при первом записанном
/// событии).
struct Ident {
    name: &'static str,
    created: &'static Caller<'static>,
    /// Колсайт `<< 32 |` экземпляр; 0 — ещё не назначены.
    resolved: AtomicU64,
}

impl fmt::Debug for Ident {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ident")
            .field("name", &self.name)
            .field("created", &self.created)
            .finish_non_exhaustive()
    }
}

impl Ident {
    const fn new(name: &'static str, created: &'static Caller<'static>) -> Self {
        Self {
            name,
            created,
            resolved: AtomicU64::new(0),
        }
    }

    #[inline]
    fn resolve(&self) -> (LocationId, u32) {
        match self.resolved.load(Ordering::Relaxed) {
            0 => self.resolve_slow(),
            v => unpack(v),
        }
    }

    #[cold]
    fn resolve_slow(&self) -> (LocationId, u32) {
        let lock = site(self.name, self.created);
        let packed = (u64::from(lock.raw()) << 32) | u64::from(next_instance());
        match self
            .resolved
            .compare_exchange(0, packed, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => unpack(packed),
            Err(v) => unpack(v),
        }
    }

    /// Писать ли этот захват: запись включена, колсайт не «выкл».
    #[inline]
    fn tracer(&self) -> Option<Tracer> {
        if !is_armed() {
            return None;
        }
        let profiler = installed()?;
        let (lock, instance) = self.resolve();
        profiler.lock_traced(lock).then_some(Tracer {
            profiler,
            lock,
            instance,
        })
    }
}

fn unpack(v: u64) -> (LocationId, u32) {
    (LocationId::from_raw((v >> 32) as u32), v as u32)
}

/// Записываемый захват: события пишутся без повторных проверок.
#[derive(Copy, Clone)]
struct Tracer {
    profiler: &'static Profiler,
    lock: LocationId,
    instance: u32,
}

impl fmt::Debug for Tracer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tracer")
            .field("lock", &self.lock)
            .field("instance", &self.instance)
            .finish_non_exhaustive()
    }
}

impl Tracer {
    #[inline]
    fn event(self, op: LockOp) {
        self.profiler.lock_event(op, self.lock, self.instance);
    }

    /// Конкуренция: «ждёт» (со стеком места ожидания, если он включён —
    /// `CallstackConfig::lock_waits`) и место захвата. Место вызова
    /// (`lock` / `read` / `write` и `acquire` встраиваются всегда) зовёт
    /// эту функцию напрямую — стек начинается в нём.
    #[cold]
    #[inline(never)]
    fn contended(self, caller: &'static Caller<'static>) {
        let depth = self.profiler.lock_wait_stack_depth();
        let stack = if depth > 0 {
            // Прямо из этой функции: кадр 0 стека — место ожидания.
            crate::callstack::capture_caller::<1>(depth)
        } else {
            crate::CallstackId::NONE
        };
        self.profiler.lock_wait(self.lock, self.instance, stack);
        self.event(LockOp::Mark {
            site: site("lock", caller),
        });
    }
}

/// Гард: пишет «отпущена», если захват был записан.
#[derive(Debug)]
struct Release {
    tracer: Option<Tracer>,
}

impl Drop for Release {
    #[inline]
    fn drop(&mut self) {
        if let Some(t) = self.tracer {
            t.event(LockOp::Release);
        }
    }
}

impl Release {
    /// Записать «отпущена» сейчас и забрать захват (ожидание на
    /// [`Condvar`]).
    fn release_now(&mut self) -> Option<Tracer> {
        let t = self.tracer.take();
        if let Some(t) = t {
            t.event(LockOp::Release);
        }
        t
    }
}

/// Отмена записанного ожидания, если захват не состоялся (паника внутри
/// `lock`): место захвата с колсайтом 0 (`LocationId::NONE`, SPEC §5.5).
/// После удачного захвата гард забывается (`mem::forget`).
struct CancelWait(Tracer);

impl Drop for CancelWait {
    fn drop(&mut self) {
        self.0.event(LockOp::Mark {
            site: LocationId::NONE,
        });
    }
}

/// Захват с записью: `try_lock`, при занятости — «ждёт», место и
/// блокирующий захват; затем «захвачена». Встраивается всегда (см.
/// [`Tracer::contended`]).
#[inline(always)]
fn acquire<G>(
    tracer: Tracer,
    shared: bool,
    caller: &'static Caller<'static>,
    try_lock: impl FnOnce() -> TryLockResult<G>,
    lock: impl FnOnce() -> LockResult<G>,
) -> LockResult<G> {
    let res = match try_lock() {
        Ok(g) => Ok(g),
        Err(TryLockError::Poisoned(p)) => Err(p),
        Err(TryLockError::WouldBlock) => {
            tracer.contended(caller);
            // `lock` в `std` может паниковать (повторный захват на том же
            // потоке): «ждёт» уже записано, «захвачена» не будет — иначе
            // история показывала бы ожидание, идущее вечно. Отмена
            // ожидания пишется при раскрутке стека.
            let cancel = CancelWait(tracer);
            let res = lock();
            std::mem::forget(cancel);
            res
        }
    };
    tracer.event(LockOp::Obtain { shared });
    res
}

/// Обернуть результат захвата гардом.
fn map_lock<G, W>(res: LockResult<G>, wrap: impl FnOnce(G) -> W) -> LockResult<W> {
    match res {
        Ok(g) => Ok(wrap(g)),
        Err(p) => Err(PoisonError::new(wrap(p.into_inner()))),
    }
}

/// Обернуть результат `try_*` гардом; «захвачена» — если захвачена.
fn map_try<G, W>(
    res: TryLockResult<G>,
    tracer: Option<Tracer>,
    shared: bool,
    wrap: impl FnOnce(G) -> W,
) -> TryLockResult<W> {
    let obtained = |g| {
        if let Some(t) = tracer {
            t.event(LockOp::Obtain { shared });
        }
        wrap(g)
    };
    match res {
        Ok(g) => Ok(obtained(g)),
        Err(TryLockError::WouldBlock) => Err(TryLockError::WouldBlock),
        Err(TryLockError::Poisoned(p)) => Err(TryLockError::Poisoned(PoisonError::new(obtained(
            p.into_inner(),
        )))),
    }
}

// ── Mutex ───────────────────────────────────────────────────────────────

/// `std::sync::Mutex` с записью ожиданий и удержаний (см. модуль).
///
/// Трейты — как у `std`: `Debug` (`Mutex { data: .., poisoned: .., .. }`
/// через `try_lock`, без блокировки и без событий профайлера), `Default`,
/// `From<T>`, `Send`/`Sync` при `T: Send`, `UnwindSafe`/`RefUnwindSafe`.
pub struct Mutex<T: ?Sized> {
    ident: Ident,
    inner: std::sync::Mutex<T>,
}

/// Гард [`Mutex`]. `Debug` и `Display` — значения под замком, как у
/// `std`.
pub struct MutexGuard<'a, T: ?Sized> {
    // Порядок полей = порядок сброса: сперва записать «отпущена», потом
    // отпустить `std`-гард — время «захвачена» ждавшего потока не окажется
    // раньше «отпущена» держателя (удержания не накладываются). Вторая
    // половина условия — упорядоченные часы ([`Profiler::lock_event`]).
    release: Release,
    inner: std::sync::MutexGuard<'a, T>,
}

impl<T> Mutex<T> {
    /// Блокировка с именем «Mutex» в месте вызова (`const`: годится для
    /// `static`).
    #[track_caller]
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self::named("Mutex", value)
    }

    /// Блокировка с именем `name` в месте вызова.
    #[track_caller]
    #[must_use]
    pub const fn named(name: &'static str, value: T) -> Self {
        Self {
            ident: Ident::new(name, Caller::caller()),
            inner: std::sync::Mutex::new(value),
        }
    }

    /// Значение (блокировка уходит).
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца.
    pub fn into_inner(self) -> LockResult<T> {
        self.inner.into_inner()
    }
}

impl<T: ?Sized> Mutex<T> {
    fn guard<'a>(inner: std::sync::MutexGuard<'a, T>, tracer: Option<Tracer>) -> MutexGuard<'a, T> {
        MutexGuard {
            release: Release { tracer },
            inner,
        }
    }

    /// Захватить (как `std::sync::Mutex::lock`).
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца (гард — внутри ошибки, как в `std`).
    #[track_caller]
    #[inline(always)]
    pub fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        let Some(tracer) = self.ident.tracer() else {
            return map_lock(self.inner.lock(), |g| Self::guard(g, None));
        };
        let res = acquire(
            tracer,
            false,
            Caller::caller(),
            || self.inner.try_lock(),
            || self.inner.lock(),
        );
        map_lock(res, |g| Self::guard(g, Some(tracer)))
    }

    /// Захватить, если свободна (без записи ожидания).
    ///
    /// # Errors
    ///
    /// Занята (`WouldBlock`) или отравлена.
    pub fn try_lock(&self) -> TryLockResult<MutexGuard<'_, T>> {
        let tracer = self.ident.tracer();
        map_try(self.inner.try_lock(), tracer, false, |g| {
            Self::guard(g, tracer)
        })
    }

    /// Изменяемая ссылка без захвата (`&mut self` — единственный владелец).
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца.
    pub fn get_mut(&mut self) -> LockResult<&mut T> {
        self.inner.get_mut()
    }

    /// Отравлена ли.
    pub fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }

    /// Снять отравление.
    pub fn clear_poison(&self) {
        self.inner.clear_poison();
    }
}

impl<T: Default> Default for Mutex<T> {
    #[track_caller]
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for Mutex<T> {
    /// Как `Mutex::new` (колсайт — место вызова).
    #[track_caller]
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for Mutex<T> {
    /// Как у `std`: значение, если замок свободен (`try_lock` внутреннего
    /// `std`-замка — ни ожидания, ни событий профайлера), иначе
    /// `"<locked>"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("Mutex");
        match self.inner.try_lock() {
            Ok(guard) => d.field("data", &&*guard),
            Err(TryLockError::Poisoned(err)) => d.field("data", &&**err.get_ref()),
            Err(TryLockError::WouldBlock) => d.field("data", &"<locked>"),
        };
        d.field("poisoned", &self.inner.is_poisoned());
        d.finish_non_exhaustive()
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for MutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized + fmt::Display> fmt::Display for MutexGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

// ── Condvar ─────────────────────────────────────────────────────────────

/// `std::sync::Condvar` для гардов [`Mutex`]: перед ожиданием пишет
/// «отпущена», после — «захвачена» (если захват записан). Ожидание на
/// условной переменной — не конкуренция за блокировку: «ждёт» не пишется,
/// поток между этими событиями блокировку не держит.
///
/// `Debug` (`Condvar { .. }`) и `Default` — как у `std`.
#[derive(Default)]
pub struct Condvar {
    inner: std::sync::Condvar,
}

impl fmt::Debug for Condvar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Condvar").finish_non_exhaustive()
    }
}

/// Гард → `std`-гард и захват: «отпущена» записана.
fn park<T>(mut guard: MutexGuard<'_, T>) -> (std::sync::MutexGuard<'_, T>, Option<Tracer>) {
    let tracer = guard.release.release_now();
    let MutexGuard { inner, .. } = guard;
    (inner, tracer)
}

/// `std`-гард после ожидания → гард: «захвачена» записана.
fn unpark<T>(inner: std::sync::MutexGuard<'_, T>, tracer: Option<Tracer>) -> MutexGuard<'_, T> {
    if let Some(t) = tracer {
        t.event(LockOp::Obtain { shared: false });
    }
    MutexGuard {
        release: Release { tracer },
        inner,
    }
}

impl Condvar {
    /// Новая условная переменная.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inner: std::sync::Condvar::new(),
        }
    }

    /// Ждать уведомления (как `std::sync::Condvar::wait`).
    ///
    /// # Errors
    ///
    /// Блокировка отравлена (гард — внутри ошибки).
    pub fn wait<'a, T>(&self, guard: MutexGuard<'a, T>) -> LockResult<MutexGuard<'a, T>> {
        let (inner, tracer) = park(guard);
        map_lock(self.inner.wait(inner), |g| unpark(g, tracer))
    }

    /// Ждать, пока `condition` истинно.
    ///
    /// # Errors
    ///
    /// Блокировка отравлена (гард — внутри ошибки).
    pub fn wait_while<'a, T, F>(
        &self,
        guard: MutexGuard<'a, T>,
        condition: F,
    ) -> LockResult<MutexGuard<'a, T>>
    where
        F: FnMut(&mut T) -> bool,
    {
        let (inner, tracer) = park(guard);
        map_lock(self.inner.wait_while(inner, condition), |g| {
            unpark(g, tracer)
        })
    }

    /// Ждать уведомления не дольше `dur`.
    ///
    /// # Errors
    ///
    /// Блокировка отравлена (гард — внутри ошибки).
    pub fn wait_timeout<'a, T>(
        &self,
        guard: MutexGuard<'a, T>,
        dur: Duration,
    ) -> LockResult<(MutexGuard<'a, T>, WaitTimeoutResult)> {
        let (inner, tracer) = park(guard);
        map_lock(self.inner.wait_timeout(inner, dur), |(g, r)| {
            (unpark(g, tracer), r)
        })
    }

    /// Ждать, пока `condition` истинно, не дольше `dur`.
    ///
    /// # Errors
    ///
    /// Блокировка отравлена (гард — внутри ошибки).
    pub fn wait_timeout_while<'a, T, F>(
        &self,
        guard: MutexGuard<'a, T>,
        dur: Duration,
        condition: F,
    ) -> LockResult<(MutexGuard<'a, T>, WaitTimeoutResult)>
    where
        F: FnMut(&mut T) -> bool,
    {
        let (inner, tracer) = park(guard);
        map_lock(
            self.inner.wait_timeout_while(inner, dur, condition),
            |(g, r)| (unpark(g, tracer), r),
        )
    }

    /// Разбудить один ждущий поток.
    pub fn notify_one(&self) {
        self.inner.notify_one();
    }

    /// Разбудить все ждущие потоки.
    pub fn notify_all(&self) {
        self.inner.notify_all();
    }
}

// ── RwLock ──────────────────────────────────────────────────────────────

/// `std::sync::RwLock` с записью ожиданий и удержаний: чтение —
/// разделяемое удержание, запись — исключительное.
///
/// Трейты — как у `std`: `Debug` (`RwLock { data: .., poisoned: .., .. }`
/// через `try_read`, без событий профайлера), `Default`, `From<T>`,
/// `Send` при `T: Send`, `Sync` при `T: Send + Sync`,
/// `UnwindSafe`/`RefUnwindSafe`.
pub struct RwLock<T: ?Sized> {
    ident: Ident,
    inner: std::sync::RwLock<T>,
}

/// Гард чтения [`RwLock`]. `Debug` и `Display` — значения, как у `std`.
pub struct RwLockReadGuard<'a, T: ?Sized> {
    _release: Release,
    inner: std::sync::RwLockReadGuard<'a, T>,
}

/// Гард записи [`RwLock`]. `Debug` и `Display` — значения, как у `std`.
pub struct RwLockWriteGuard<'a, T: ?Sized> {
    _release: Release,
    inner: std::sync::RwLockWriteGuard<'a, T>,
}

impl<T> RwLock<T> {
    /// Блокировка с именем «RwLock» в месте вызова (`const`: годится для
    /// `static`).
    #[track_caller]
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self::named("RwLock", value)
    }

    /// Блокировка с именем `name` в месте вызова.
    #[track_caller]
    #[must_use]
    pub const fn named(name: &'static str, value: T) -> Self {
        Self {
            ident: Ident::new(name, Caller::caller()),
            inner: std::sync::RwLock::new(value),
        }
    }

    /// Значение.
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца.
    pub fn into_inner(self) -> LockResult<T> {
        self.inner.into_inner()
    }
}

impl<T: ?Sized> RwLock<T> {
    fn read_guard<'a>(
        inner: std::sync::RwLockReadGuard<'a, T>,
        tracer: Option<Tracer>,
    ) -> RwLockReadGuard<'a, T> {
        RwLockReadGuard {
            _release: Release { tracer },
            inner,
        }
    }

    fn write_guard<'a>(
        inner: std::sync::RwLockWriteGuard<'a, T>,
        tracer: Option<Tracer>,
    ) -> RwLockWriteGuard<'a, T> {
        RwLockWriteGuard {
            _release: Release { tracer },
            inner,
        }
    }

    /// Захватить на чтение.
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца.
    #[track_caller]
    #[inline(always)]
    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, T>> {
        let Some(tracer) = self.ident.tracer() else {
            return map_lock(self.inner.read(), |g| Self::read_guard(g, None));
        };
        let res = acquire(
            tracer,
            true,
            Caller::caller(),
            || self.inner.try_read(),
            || self.inner.read(),
        );
        map_lock(res, |g| Self::read_guard(g, Some(tracer)))
    }

    /// Захватить на запись.
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца.
    #[track_caller]
    #[inline(always)]
    pub fn write(&self) -> LockResult<RwLockWriteGuard<'_, T>> {
        let Some(tracer) = self.ident.tracer() else {
            return map_lock(self.inner.write(), |g| Self::write_guard(g, None));
        };
        let res = acquire(
            tracer,
            false,
            Caller::caller(),
            || self.inner.try_write(),
            || self.inner.write(),
        );
        map_lock(res, |g| Self::write_guard(g, Some(tracer)))
    }

    /// Захватить на чтение, если можно сразу (без записи ожидания).
    ///
    /// # Errors
    ///
    /// Занята писателем (`WouldBlock`) или отравлена.
    pub fn try_read(&self) -> TryLockResult<RwLockReadGuard<'_, T>> {
        let tracer = self.ident.tracer();
        map_try(self.inner.try_read(), tracer, true, |g| {
            Self::read_guard(g, tracer)
        })
    }

    /// Захватить на запись, если свободна (без записи ожидания).
    ///
    /// # Errors
    ///
    /// Занята (`WouldBlock`) или отравлена.
    pub fn try_write(&self) -> TryLockResult<RwLockWriteGuard<'_, T>> {
        let tracer = self.ident.tracer();
        map_try(self.inner.try_write(), tracer, false, |g| {
            Self::write_guard(g, tracer)
        })
    }

    /// Изменяемая ссылка без захвата.
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца.
    pub fn get_mut(&mut self) -> LockResult<&mut T> {
        self.inner.get_mut()
    }

    /// Отравлена ли.
    pub fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }

    /// Снять отравление.
    pub fn clear_poison(&self) {
        self.inner.clear_poison();
    }
}

impl<T: Default> Default for RwLock<T> {
    #[track_caller]
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T> From<T> for RwLock<T> {
    /// Как `RwLock::new` (колсайт — место вызова).
    #[track_caller]
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for RwLock<T> {
    /// Как у `std`: значение, если чтение доступно сразу (`try_read`
    /// внутреннего `std`-замка — ни ожидания, ни событий профайлера),
    /// иначе `"<locked>"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut d = f.debug_struct("RwLock");
        match self.inner.try_read() {
            Ok(guard) => d.field("data", &&*guard),
            Err(TryLockError::Poisoned(err)) => d.field("data", &&**err.get_ref()),
            Err(TryLockError::WouldBlock) => d.field("data", &"<locked>"),
        };
        d.field("poisoned", &self.inner.is_poisoned());
        d.finish_non_exhaustive()
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for RwLockReadGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized + fmt::Display> fmt::Display for RwLockReadGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for RwLockWriteGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized + fmt::Display> fmt::Display for RwLockWriteGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

impl<T: ?Sized> Deref for RwLockReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T: ?Sized> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T: ?Sized> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{Capture, LockKey};

    #[test]
    fn panic_inside_lock_cancels_the_recorded_wait() {
        let profiler: &'static Profiler = Box::leak(Box::new(Profiler::manual()));
        profiler.set_enabled(true);
        let lock = crate::location::intern(
            Location::new("cancel", file!(), line!(), "sync").with_role(Role::Lock),
        );
        let tracer = Tracer {
            profiler,
            lock,
            instance: 1,
        };
        let caller = Caller::caller();
        // Занята — «ждёт»; `lock` паникует (повторный захват в `std`).
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = acquire::<()>(
                tracer,
                false,
                caller,
                || Err(TryLockError::WouldBlock),
                || panic!("повторный захват"),
            );
        }));
        assert!(r.is_err());
        let mut c = Capture::new();
        c.ingest(&profiler.sync());
        let t = c
            .lock_track(LockKey { lock, instance: 1 })
            .expect("ожидание записано");
        assert!(
            t.ongoing_waits().is_empty(),
            "ожидание отменено, не идёт вечно"
        );
        assert!(t.waits().is_empty() && t.hold_count() == 0);
    }
}
