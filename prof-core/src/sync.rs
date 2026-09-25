//! Блокировки с профилированием (SPEC §5.5): [`Mutex`] и [`RwLock`] —
//! обёртки над `std::sync` с тем же API, которые пишут в установленный
//! профайлер, кто, где и сколько ждал и держал.
//!
//! Имя блокировки — колсайт места создания ([`Mutex::new`] берёт файл и
//! строку вызывающего, [`Mutex::named`] — ещё и имя); экземпляры одного
//! места различаются номером. Без записи (`is_armed() == false`) — ровно
//! `std`: одна загрузка флага сверху.
//!
//! Запись: сначала `try_lock`. Свободна — только «захвачена» и
//! «отпущена» (две записи, ≈ 20–30 нс). Занята — «ждёт», место захвата
//! (файл и строка вызова `lock`/`read`/`write`), ожидание, «захвачена»:
//! ожидания и места пишутся **только при конкуренции**. Анализ —
//! `Capture::locks`, `analysis::lock_report`, правила `lock.*`, вид Locks
//! вьюера.
//!
//! ```
//! let assets = prof_core::sync::Mutex::named("assets", Vec::<u32>::new());
//! assets.lock().unwrap().push(1);
//! assert_eq!(assets.lock().unwrap().len(), 1);
//! ```

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LockResult, PoisonError, TryLockError};

use crate::format::{Role, kind};
use crate::location::{Location, LocationId};
use crate::{installed, is_armed};

static NEXT_INSTANCE: AtomicU32 = AtomicU32::new(1);

/// `(имя, файл, строка, столбец)` места создания или захвата.
type SiteKey = (&'static str, &'static str, u32, u32);

/// Колсайт `(имя, файл, строка)` — один id на место (интернер выдаёт новый
/// id на каждый вызов, дедупликация — здесь).
fn site(name: &'static str, loc: &'static std::panic::Location<'static>) -> LocationId {
    static SITES: std::sync::Mutex<Option<HashMap<SiteKey, LocationId>>> =
        std::sync::Mutex::new(None);
    let key = (name, loc.file(), loc.line(), loc.column());
    let mut map = SITES.lock().unwrap_or_else(PoisonError::into_inner);
    *map.get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| {
            crate::location::intern(
                Location::new(name, loc.file(), loc.line(), name).with_role(Role::Lock),
            )
        })
}

/// Имя и экземпляр блокировки.
#[derive(Copy, Clone, Debug)]
struct Ident {
    lock: LocationId,
    instance: u32,
}

impl Ident {
    #[track_caller]
    fn new(name: &'static str) -> Self {
        Self {
            lock: site(name, std::panic::Location::caller()),
            instance: NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed),
        }
    }

    #[inline]
    fn event(self, op: u8, shared: bool, at: LocationId) {
        if let Some(p) = installed() {
            p.lock_event(op, self.lock, self.instance, shared, at);
        }
    }

    /// Конкуренция: «ждёт» и место захвата.
    #[cold]
    fn contended(self, caller: &'static std::panic::Location<'static>) {
        self.event(kind::LOCK_WAIT, false, LocationId::from_raw(0));
        let at = site("lock", caller);
        self.event(kind::LOCK_MARK, false, at);
    }
}

/// Гард: пишет «отпущена», если захват был записан.
#[derive(Debug)]
struct Release {
    ident: Ident,
    traced: bool,
}

impl Drop for Release {
    #[inline]
    fn drop(&mut self) {
        if self.traced {
            self.ident
                .event(kind::LOCK_RELEASE, false, LocationId::from_raw(0));
        }
    }
}

// ── Mutex ───────────────────────────────────────────────────────────────

/// `std::sync::Mutex` с записью ожиданий и удержаний (см. модуль).
#[derive(Debug)]
pub struct Mutex<T: ?Sized> {
    ident: Ident,
    inner: std::sync::Mutex<T>,
}

/// Гард [`Mutex`].
#[derive(Debug)]
pub struct MutexGuard<'a, T: ?Sized> {
    // Порядок полей = порядок сброса: сперва записать «отпущена», потом
    // отпустить `std`-гард — «захвачена» ждавшего потока не окажется в
    // потоке раньше «отпущена» держателя (удержания не накладываются).
    _release: Release,
    inner: std::sync::MutexGuard<'a, T>,
}

impl<T> Mutex<T> {
    /// Блокировка с именем «Mutex» в месте вызова.
    #[track_caller]
    pub fn new(value: T) -> Self {
        Self {
            ident: Ident::new("Mutex"),
            inner: std::sync::Mutex::new(value),
        }
    }

    /// Блокировка с именем `name` в месте вызова.
    #[track_caller]
    pub fn named(name: &'static str, value: T) -> Self {
        Self {
            ident: Ident::new(name),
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
    /// Захватить (как `std::sync::Mutex::lock`).
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца (гард — внутри ошибки, как в `std`).
    #[track_caller]
    pub fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        if !is_armed() {
            return wrap(self.inner.lock(), self.ident, false);
        }
        let caller = std::panic::Location::caller();
        let res = match self.inner.try_lock() {
            Ok(g) => Ok(g),
            Err(TryLockError::Poisoned(p)) => Err(p),
            Err(TryLockError::WouldBlock) => {
                self.ident.contended(caller);
                self.inner.lock()
            }
        };
        self.ident
            .event(kind::LOCK_OBTAIN, false, LocationId::from_raw(0));
        wrap(res, self.ident, true)
    }

    /// Захватить, если свободна (без записи ожидания).
    ///
    /// # Errors
    ///
    /// Занята (`WouldBlock`) или отравлена.
    pub fn try_lock(&self) -> Result<MutexGuard<'_, T>, TryLockError<MutexGuard<'_, T>>> {
        let traced = is_armed();
        let map = |g| {
            if traced {
                self.ident
                    .event(kind::LOCK_OBTAIN, false, LocationId::from_raw(0));
            }
            MutexGuard {
                inner: g,
                _release: Release {
                    ident: self.ident,
                    traced,
                },
            }
        };
        match self.inner.try_lock() {
            Ok(g) => Ok(map(g)),
            Err(TryLockError::WouldBlock) => Err(TryLockError::WouldBlock),
            Err(TryLockError::Poisoned(p)) => Err(TryLockError::Poisoned(PoisonError::new(map(
                p.into_inner()
            )))),
        }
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
}

impl<T: Default> Default for Mutex<T> {
    #[track_caller]
    fn default() -> Self {
        Self::new(T::default())
    }
}

fn wrap<'a, T: ?Sized>(
    res: LockResult<std::sync::MutexGuard<'a, T>>,
    ident: Ident,
    traced: bool,
) -> LockResult<MutexGuard<'a, T>> {
    let map = |g| MutexGuard {
        inner: g,
        _release: Release { ident, traced },
    };
    match res {
        Ok(g) => Ok(map(g)),
        Err(p) => Err(PoisonError::new(map(p.into_inner()))),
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

// ── RwLock ──────────────────────────────────────────────────────────────

/// `std::sync::RwLock` с записью ожиданий и удержаний: чтение —
/// разделяемое удержание, запись — исключительное.
#[derive(Debug)]
pub struct RwLock<T: ?Sized> {
    ident: Ident,
    inner: std::sync::RwLock<T>,
}

/// Гард чтения [`RwLock`].
#[derive(Debug)]
pub struct RwLockReadGuard<'a, T: ?Sized> {
    _release: Release,
    inner: std::sync::RwLockReadGuard<'a, T>,
}

/// Гард записи [`RwLock`].
#[derive(Debug)]
pub struct RwLockWriteGuard<'a, T: ?Sized> {
    _release: Release,
    inner: std::sync::RwLockWriteGuard<'a, T>,
}

impl<T> RwLock<T> {
    /// Блокировка с именем «RwLock» в месте вызова.
    #[track_caller]
    pub fn new(value: T) -> Self {
        Self {
            ident: Ident::new("RwLock"),
            inner: std::sync::RwLock::new(value),
        }
    }

    /// Блокировка с именем `name` в месте вызова.
    #[track_caller]
    pub fn named(name: &'static str, value: T) -> Self {
        Self {
            ident: Ident::new(name),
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
    /// Захватить на чтение.
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца.
    #[track_caller]
    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, T>> {
        let traced = is_armed();
        let res = if traced {
            let caller = std::panic::Location::caller();
            let r = match self.inner.try_read() {
                Ok(g) => Ok(g),
                Err(TryLockError::Poisoned(p)) => Err(p),
                Err(TryLockError::WouldBlock) => {
                    self.ident.contended(caller);
                    self.inner.read()
                }
            };
            self.ident
                .event(kind::LOCK_OBTAIN, true, LocationId::from_raw(0));
            r
        } else {
            self.inner.read()
        };
        let ident = self.ident;
        let map = move |g| RwLockReadGuard {
            inner: g,
            _release: Release { ident, traced },
        };
        match res {
            Ok(g) => Ok(map(g)),
            Err(p) => Err(PoisonError::new(map(p.into_inner()))),
        }
    }

    /// Захватить на запись.
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца.
    #[track_caller]
    pub fn write(&self) -> LockResult<RwLockWriteGuard<'_, T>> {
        let traced = is_armed();
        let res = if traced {
            let caller = std::panic::Location::caller();
            let r = match self.inner.try_write() {
                Ok(g) => Ok(g),
                Err(TryLockError::Poisoned(p)) => Err(p),
                Err(TryLockError::WouldBlock) => {
                    self.ident.contended(caller);
                    self.inner.write()
                }
            };
            self.ident
                .event(kind::LOCK_OBTAIN, false, LocationId::from_raw(0));
            r
        } else {
            self.inner.write()
        };
        let ident = self.ident;
        let map = move |g| RwLockWriteGuard {
            inner: g,
            _release: Release { ident, traced },
        };
        match res {
            Ok(g) => Ok(map(g)),
            Err(p) => Err(PoisonError::new(map(p.into_inner()))),
        }
    }

    /// Изменяемая ссылка без захвата.
    ///
    /// # Errors
    ///
    /// Отравлена паникой владельца.
    pub fn get_mut(&mut self) -> LockResult<&mut T> {
        self.inner.get_mut()
    }
}

impl<T: Default> Default for RwLock<T> {
    #[track_caller]
    fn default() -> Self {
        Self::new(T::default())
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
