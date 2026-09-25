//! Ворота сна потребителя: слово состояния записи с битом «потребитель
//! спит» и протокол пробуждения первым писателем (SPEC §4.2).
//!
//! # Слово состояния
//!
//! Одно слово на профайлер ([`Gate`]) — то самое, которое поток-писатель
//! и так читает на каждой записи (флаг «запись включена»):
//!
//! * [`ENABLED`] — запись включена;
//! * [`SLEEPING`] — потребитель (фоновый коллектор или синхронный
//!   [`crate::Collector::update`]) нашёл кольца пустыми и спит без таймера.
//!
//! Горячий путь записи после публикации в кольцо сравнивает слово
//! **целиком** с [`ON`] («включено, не спит») — одна загрузка и ветка, как
//! прежняя проверка флага. Не равно — холодный путь: запись выключена
//! (ничего не нужно) или потребитель спит — его будит **первый** писатель
//! после сна ([`Gate::claim`]: снять бит и разбудить); следующие видят
//! [`ON`] и не платят ничего. Плотный поток данных будит потребителя не
//! чаще, чем тот засыпает.
//!
//! # Почему пробуждение не теряется
//!
//! Потребитель ([`Gate::try_sleep`]):
//!
//! 1. S: `слово |= SLEEPING` (`SeqCst`, под замком ворот);
//! 2. H: тяжёлый барьер [`prof_fast::barrier::heavy`];
//! 3. R: проверить кольца (`has_data`) — есть данные: отменить сон.
//!
//! Производитель (каждая запись):
//!
//! 1. W: опубликовать голову кольца (`Release`);
//! 2. лёгкий барьер [`prof_fast::barrier::light`];
//! 3. L: прочитать слово; `SLEEPING` — [`Gate::claim`] и разбудить.
//!
//! Пара «лёгкий — тяжёлый» барьер эквивалентна `fence(SeqCst)` в обоих
//! местах (см. `prof_fast::barrier`). Тогда по правилу `SeqCst`-барьеров
//! (C11 [atomics.fences]): барьеры упорядочены глобально. Если барьер
//! потребителя раньше барьера производителя, L видит S (S до барьера
//! потребителя, L после барьера производителя) — производитель будит.
//! Иначе W (до барьера производителя) видна R (после барьера
//! потребителя) — потребитель не засыпает. Исход «R не видит W и L не
//! видит S» невозможен. Возможен исход «оба видят» — тогда будят и
//! отменяют сон одновременно: лишнее пробуждение, не потеря.
//!
//! Снятие бита — одним победителем: `claim` и отмена сна идут под замком
//! ворот и снимают бит, только если он стоит; второй видит «не спит» и
//! ничего не делает. `park`/`unpark` потока не теряют пробуждение, если
//! `unpark` пришёл раньше `park` (жетон), так что между R и `park` окна
//! нет.
//!
//! Модель (обе половины барьера — `fence(SeqCst)`) проверяет loom:
//! `tests/loom.rs`, `collector_wakeup_is_never_lost`.
//!
//! # Зеркало
//!
//! Слово установленного профайлера зеркалится в статический флаг макросов
//! (`is_armed`, быстрый путь `prof-fast` читает его, не разыменовывая
//! профайлер). Все изменения слова идут под замком ворот, и зеркало
//! пишется там же (`mirror`) — оно всегда равно слову на границах замка;
//! бит `SLEEPING` в зеркале стоит до тяжёлого барьера.

use crate::atomics::{AtomicU8, Mutex, Ordering};

/// Запись включена.
pub const ENABLED: u8 = 1;
/// Потребитель спит без таймера: первый писатель будит.
pub const SLEEPING: u8 = 2;
/// «Включено, не спит» — единственное значение, при котором запись не
/// идёт в холодный путь.
pub const ON: u8 = ENABLED;

/// Исход [`Gate::try_sleep`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Sleep {
    /// Уснул сейчас (бит поставлен, барьер пройден, колец пусты): можно
    /// парковаться без таймера. Раз на переход — сбросить синки.
    Slept,
    /// Уже спал (бит стоит с прошлого раза, никто не будил): можно
    /// парковаться, барьер не нужен.
    StillAsleep,
    /// После барьера в кольцах нашлись данные — сон отменён.
    Data,
    /// Тяжёлого барьера нет (см. `prof_fast::barrier`): спать без
    /// таймера нельзя, сон отменён.
    Unsupported,
}

impl Sleep {
    /// Можно парковаться без таймера.
    #[must_use]
    pub fn asleep(self) -> bool {
        matches!(self, Self::Slept | Self::StillAsleep)
    }
}

/// Слово состояния записи (см. модуль).
#[derive(Debug)]
pub struct Gate {
    state: AtomicU8,
}

/// Замок ворот: сериализует изменения слова (и его зеркала).
#[derive(Debug, Default)]
pub struct GateLock(Mutex<()>);

impl GateLock {
    /// Новый замок.
    #[must_use]
    pub fn new() -> Self {
        Self(Mutex::new(()))
    }

    fn lock(&self) -> impl Drop + '_ {
        match self.0.lock() {
            Ok(g) => g,
            Err(poison) => poison.into_inner(),
        }
    }
}

impl Gate {
    /// Слово с включённой (`true`) или выключенной записью; потребитель не
    /// спит.
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        Self {
            state: AtomicU8::new(if enabled { ENABLED } else { 0 }),
        }
    }

    /// Слово целиком (`Relaxed`): горячий путь сравнивает его с [`ON`].
    #[inline(always)]
    #[must_use]
    pub fn load(&self) -> u8 {
        self.state.load(Ordering::Relaxed)
    }

    /// Запись включена.
    #[inline(always)]
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.load() & ENABLED != 0
    }

    /// Потребитель спит.
    #[must_use]
    pub fn is_sleeping(&self) -> bool {
        self.load() & SLEEPING != 0
    }

    /// Включить или выключить запись; `mirror` получает новое слово под
    /// замком. Бит сна не меняется.
    pub fn set_enabled(&self, lock: &GateLock, on: bool, mirror: impl FnOnce(u8)) {
        let _g = lock.lock();
        let new = if on {
            self.state.fetch_or(ENABLED, Ordering::SeqCst) | ENABLED
        } else {
            self.state.fetch_and(!ENABLED, Ordering::SeqCst) & !ENABLED
        };
        mirror(new);
    }

    /// Переписать зеркало по слову (под замком) — при установке профайлера.
    pub fn sync_mirror(&self, lock: &GateLock, mirror: impl FnOnce(u8)) {
        let _g = lock.lock();
        mirror(self.state.load(Ordering::SeqCst));
    }

    /// Потребитель: объявить сон (см. модуль). `has_data` зовётся после
    /// тяжёлого барьера и должен прочитать головы всех колец (и признаки
    /// новых/закрытых колец). `mirror` — как в [`Gate::set_enabled`].
    pub fn try_sleep(
        &self,
        lock: &GateLock,
        has_data: impl FnOnce() -> bool,
        mirror: impl Fn(u8),
    ) -> Sleep {
        {
            let _g = lock.lock();
            let s = self.state.load(Ordering::SeqCst);
            if s & SLEEPING != 0 {
                // Бит стоит непрерывно с прошлого барьера: любая запись
                // после него увидела бы бит и сняла его.
                return Sleep::StillAsleep;
            }
            // S.
            let new = self.state.fetch_or(SLEEPING, Ordering::SeqCst) | SLEEPING;
            mirror(new);
        }
        // H.
        if !prof_fast::barrier::heavy() {
            self.cancel(lock, mirror);
            return Sleep::Unsupported;
        }
        // R.
        if has_data() {
            self.cancel(lock, mirror);
            return Sleep::Data;
        }
        Sleep::Slept
    }

    /// Потребитель: отменить сон (данные нашлись). Бит уже мог снять
    /// производитель — тогда ничего.
    pub fn cancel(&self, lock: &GateLock, mirror: impl FnOnce(u8)) {
        let _g = lock.lock();
        let s = self.state.load(Ordering::SeqCst);
        if s & SLEEPING != 0 {
            let new = self.state.fetch_and(!SLEEPING, Ordering::SeqCst) & !SLEEPING;
            mirror(new);
        }
    }

    /// Производитель (холодный путь, слово ≠ [`ON`]): снять бит сна.
    /// `true` — сняли мы: будить потребителя должны мы (ровно один
    /// победитель на период сна).
    pub fn claim(&self, lock: &GateLock, mirror: impl FnOnce(u8)) -> bool {
        let _g = lock.lock();
        let s = self.state.load(Ordering::SeqCst);
        if s & SLEEPING == 0 {
            return false;
        }
        let new = self.state.fetch_and(!SLEEPING, Ordering::SeqCst) & !SLEEPING;
        mirror(new);
        true
    }
}
