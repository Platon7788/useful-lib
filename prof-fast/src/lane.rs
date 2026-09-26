//! Полоса потока: привязка текущего потока ОС к кольцу и быстрый путь
//! зон.
//!
//! Состояние полосы — в `thread_local!` на `UnsafeCell`: без `RefCell`,
//! без списка привязок к профайлерам и без поиска по нему. Горячий путь
//! зоны — адрес TLS, проверка «привязано и не занято», `rdtsc`, две записи
//! и публикация головы ([`crate::ring::Producer`]).
//!
//! Полоса одна на поток: её привязывает к кольцу вызывающий
//! ([`bind`]) — prof-core делает это для установленного профайлера при
//! первой записи потока. При выходе потока деструктор TLS (`OWNER`)
//! забирает у полосы производителя и уничтожает его — кольцо закрывается,
//! коллектор дочитывает хвост.
//!
//! # Инвариант безопасности
//!
//! Единственный `unsafe` модуля — в `access`: исключительная ссылка
//! `&mut Lane` из `UnsafeCell` потока. Её исключительность держится на
//! трёх фактах:
//!
//! 1. `LANE` — `thread_local!`: другие потоки его не видят.
//! 2. Внутри потока `&mut Lane` живёт только внутри замыкания `access`, а
//!    замыкания этого модуля не вызывают чужой код (пользовательский
//!    `Display`, [`Clock::Func`], колбэки) и не зовут `access` повторно.
//!    Чужой код вызывается только **между** обращениями: часы
//!    `Clock::Func` — в `zone_begin_slow` / `zone_end_slow`, замыкание
//!    пользователя — в [`with`], а каждый метод [`LaneRef`] — отдельное
//!    короткое обращение. Повторный вход из чужого кода создаёт новую
//!    ссылку, когда старой уже нет. Производитель (его `drop` зовёт
//!    обработчик закрытия — чужой код) уничтожается только снаружи
//!    `access`: замыкания отдают его наружу (`bind`, `unbind`, `Owner`).
//!    В отладочной сборке нарушение правила
//!    ловит проверка (`ENTERED`) — паникой, а не UB; miri проверяет правило
//!    по модели Stacked Borrows.
//! 3. У `Lane` нет деструктора (производитель — в `ManuallyDrop`), поэтому
//!    `LANE` не уничтожается: память полосы живёт, пока жив поток, и
//!    доступна из любых деструкторов TLS. Производителя при выходе потока
//!    забирает и уничтожает отдельный ключ `OWNER` (с деструктором) — через
//!    обычный `access`, не пересекаясь ни с каким другим (деструкторы TLS
//!    идут по одному, не изнутри замыканий этого модуля).
//!
//! Раз у полосы нет деструктора, `std` не проверяет состояние ключа на
//! каждом обращении и не держит путь регистрации деструктора: горячий путь
//! — адрес TLS и поля полосы.

use std::cell::UnsafeCell;
use std::fmt;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;

use crate::armed;
use crate::raw;
use crate::ring::Producer;
use crate::tsc;

/// Часы полосы. Без `PartialEq`: сравнение указателей на функции
/// ненадёжно (одна функция может иметь разные адреса).
#[derive(Copy, Clone, Debug)]
pub enum Clock {
    /// `rdtsc` ([`crate::tsc::now`]) — быстрый путь.
    Tsc,
    /// Свои часы вызывающего (например, `Instant` или ручные часы тестов).
    /// Вызываются вне доступа к полосе: функция может даже писать в
    /// профайлер — такая запись просто встанет раньше.
    Func(fn() -> u64),
}

/// Результат [`zone_begin`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Begin {
    /// Зона открыта на глубине `depth` — закройте её [`zone_end`]`(depth)`.
    Open(u16),
    /// Не записана: отсеяна выборкой, предел глубины или кольцо полно
    /// (потеря посчитана). Конец писать не нужно.
    Skipped,
    /// Поток не привязан — привяжите ([`bind`]) и повторите.
    Unbound,
    /// Полоса занята (повторный вход из [`with`]). Событие пропущено.
    Unavailable,
}

/// Состояние полосы текущего потока.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Не привязана к кольцу.
    Unbound,
    /// Привязана, свободна.
    Bound,
    /// Внутри [`with`] (идёт запись с пользовательским кодом).
    Busy,
    /// Поток завершается: владелец полосы уничтожен, привязка невозможна.
    Destroyed,
}

/// Ошибка [`bind`]. Производитель при ошибке уничтожается — его кольцо
/// закрыто (вне доступа к полосе: обработчик закрытия может писать в неё).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BindError {
    /// Полоса уже привязана (сначала [`unbind`]).
    AlreadyBound,
    /// Полоса занята (вызов из [`with`]).
    Busy,
    /// TLS потока уничтожается.
    Destroyed,
    /// Полоса не привязана — пересаживать нечего ([`replace`]).
    NotBound,
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AlreadyBound => "полоса потока уже привязана",
            Self::Busy => "полоса потока занята",
            Self::Destroyed => "TLS потока уничтожается",
            Self::NotBound => "полоса потока не привязана",
        })
    }
}

impl std::error::Error for BindError {}

/// Полоса потока. Без деструктора: производителя при выходе потока
/// забирает `OWNER` (см. инвариант модуля, правило 3).
struct Lane {
    producer: ManuallyDrop<Option<Producer>>,
    /// Готова к быстрому пути: привязана, не занята, часы — TSC, серии
    /// потерь нет. Один флаг вместо четырёх проверок на горячем пути;
    /// пересчитывается при каждом изменении слагаемых ([`Lane::update_ready`]).
    ready: bool,
    clock: Clock,
    /// Внутри [`with`]: быстрые пути и повторный `with` пропускают событие.
    busy: bool,
    /// Открытых записанных зон (глубина следующей).
    depth: u16,
    /// Потеряно подряд, ещё не отмечено записью `GAP`.
    pending_drop: u64,
    /// Тик первой потери серии.
    drop_from: u64,
    /// xorshift32 для выборки (не ноль).
    rng: u32,
}

impl Lane {
    const EMPTY: Self = Self {
        producer: ManuallyDrop::new(None),
        ready: false,
        clock: Clock::Tsc,
        busy: false,
        depth: 0,
        pending_drop: 0,
        drop_from: 0,
        rng: 0x9E37_79B9,
    };
}

thread_local! {
    static LANE: UnsafeCell<Lane> = const { UnsafeCell::new(Lane::EMPTY) };
    /// Владелец производителя полосы: деструктор при выходе потока
    /// забирает производителя из полосы и уничтожает его (кольцо
    /// закрывается). Регистрируется при [`bind`].
    static OWNER: Owner = const { Owner };
}

/// Деструктор полосы потока (см. [`OWNER`]).
struct Owner;

impl Drop for Owner {
    fn drop(&mut self) {
        let producer = access(|lane| {
            lane.ready = false;
            lane.depth = 0;
            lane.pending_drop = 0;
            lane.producer.take()
        });
        // Вне доступа к полосе: `drop` производителя только закрывает кольцо.
        drop(producer);
    }
}

/// Уничтожен ли уже владелец полосы (поток завершается). Первое обращение
/// регистрирует его деструктор.
fn owner_gone() -> bool {
    OWNER.try_with(|_| ()).is_err()
}

#[cfg(debug_assertions)]
thread_local! {
    /// Отладочная проверка правила 2 инварианта: `access` не вложен.
    static ENTERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Отладочный маркер «внутри `access`».
#[cfg(debug_assertions)]
struct Entered;

#[cfg(debug_assertions)]
impl Entered {
    fn enter() -> Self {
        let nested = ENTERED.with(|e| e.replace(true));
        assert!(!nested, "prof-fast: вложенный доступ к полосе потока");
        Self
    }
}

#[cfg(debug_assertions)]
impl Drop for Entered {
    fn drop(&mut self) {
        ENTERED.with(|e| e.set(false));
    }
}

/// Выполнить `f` с исключительной ссылкой на полосу потока. У полосы нет
/// деструктора, поэтому `try_with` не отказывает и `None` не бывает на
/// деле; `Option` оставлен ради единообразия вызовов.
///
/// `f` — только код этого модуля: не вызывает чужой код и не зовёт
/// `access` (см. инвариант в документации модуля).
#[inline(always)]
fn access<R>(f: impl FnOnce(&mut Lane) -> R) -> Option<R> {
    LANE.try_with(|cell| {
        #[cfg(debug_assertions)]
        let _entered = Entered::enter();
        // SAFETY: `cell` — `UnsafeCell` в TLS текущего потока, другие потоки
        // его не видят. Внутри потока `&mut` создаётся только здесь и живёт
        // до конца `f`; `f` — замыкание этого модуля, которое не вызывает
        // чужой код и не входит в `access` повторно (правило 2 инварианта
        // модуля; в отладке проверяет `Entered`). `try_with` не пускает сюда
        // во время `drop` значения (правило 3). Значит, других живых ссылок
        // на `Lane` нет.
        let lane = unsafe { &mut *cell.get() };
        f(lane)
    })
    .ok()
}

/// Предварительный шаг начала/конца: готово или нужны часы вызывающего.
enum Pre<T> {
    Done(T),
    NeedTime(fn() -> u64),
}

impl Lane {
    /// Пересчитать флаг готовности к быстрому пути.
    #[inline]
    fn update_ready(&mut self) {
        self.ready = self.producer.is_some()
            && !self.busy
            && self.pending_drop == 0
            && matches!(self.clock, Clock::Tsc);
    }

    /// Горячий путь начала: полоса готова, глубина не предельная, место
    /// есть по кэшу хвоста. `None` — во всех остальных случаях (их решит
    /// медленный путь; прочитанные здесь тики тогда просто не пригодятся).
    #[inline(always)]
    fn begin_fast(&mut self, id: u32) -> Option<u16> {
        if !self.ready {
            return None;
        }
        let depth = self.depth;
        if depth == u16::MAX {
            return None;
        }
        let p = self.producer.as_mut()?;
        let time = tsc::now();
        if !p.try_push2_cached(raw::header(raw::BEGIN, 1, depth, id), time) {
            return None;
        }
        self.depth = depth + 1;
        Some(depth)
    }

    /// Горячий путь конца: закрывается верхняя зона, полоса готова, место
    /// есть по кэшу хвоста. `false` — решит медленный путь.
    #[inline(always)]
    fn end_fast(&mut self, depth: u16, time: u64) -> bool {
        if !self.ready || depth.wrapping_add(1) != self.depth {
            return false;
        }
        let Some(p) = self.producer.as_mut() else {
            return false;
        };
        if !p.try_push2_cached(raw::header(raw::END, 1, depth, 0), time) {
            return false;
        }
        self.depth = depth;
        true
    }

    /// Выбрать событие с вероятностью ≈ 1/`n`.
    #[inline]
    fn pick(&mut self, n: u16) -> bool {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.rng = x;
        (u64::from(x) * u64::from(n)) >> 32 == 0
    }

    #[inline(always)]
    fn begin(&mut self, id: u32, sample: u16) -> Pre<Begin> {
        if self.busy {
            return Pre::Done(Begin::Unavailable);
        }
        if self.producer.is_none() {
            return Pre::Done(Begin::Unbound);
        }
        if self.depth == u16::MAX || (sample > 1 && !self.pick(sample)) {
            return Pre::Done(Begin::Skipped);
        }
        match self.clock {
            // Часы — последними: начало зоны не включает проверки.
            Clock::Tsc => Pre::Done(self.begin_at(id, tsc::now())),
            Clock::Func(f) => Pre::NeedTime(f),
        }
    }

    #[inline(always)]
    fn begin_at(&mut self, id: u32, time: u64) -> Begin {
        if self.busy {
            return Begin::Unavailable;
        }
        if self.producer.is_none() {
            return Begin::Unbound;
        }
        let depth = self.depth;
        if depth == u16::MAX {
            return Begin::Skipped;
        }
        if !self.push2(raw::header(raw::BEGIN, 1, depth, id), time, time) {
            // Начало потеряно — конец тоже не пишем, пара цела.
            return Begin::Skipped;
        }
        self.depth = depth + 1;
        Begin::Open(depth)
    }

    #[inline(always)]
    fn can_end(&self, depth: u16) -> bool {
        // Глубина не меньше текущей — зону уже закрыл внешний гард
        // (нарушенный порядок `drop`).
        !self.busy && self.producer.is_some() && depth < self.depth
    }

    #[inline(always)]
    fn end(&mut self, depth: u16, tsc_time: u64) -> Pre<()> {
        if !self.can_end(depth) {
            return Pre::Done(());
        }
        match self.clock {
            Clock::Tsc => {
                self.end_at(depth, tsc_time);
                Pre::Done(())
            }
            Clock::Func(f) => Pre::NeedTime(f),
        }
    }

    #[inline(always)]
    fn end_at(&mut self, depth: u16, time: u64) {
        if !self.can_end(depth) {
            return;
        }
        // Внутренние гарды забыты (`mem::forget`) — закрываем их
        // синтезированными концами, чтобы вложенность не поехала.
        while self.depth > depth + 1 {
            let d = self.depth - 1;
            self.push2(
                raw::header(raw::END, 1, d, raw::END_UNTERMINATED),
                time,
                time,
            );
            self.depth = d;
        }
        self.push2(raw::header(raw::END, 1, depth, 0), time, time);
        self.depth = depth;
    }

    /// Запись из двух слов. `false` — событие потеряно (посчитано).
    #[inline(always)]
    fn push2(&mut self, w0: u64, w1: u64, time: u64) -> bool {
        if self.pending_drop == 0
            && let Some(p) = self.producer.as_mut()
            && p.try_push2(w0, w1)
        {
            return true;
        }
        self.push2_slow(w0, w1, time)
    }

    #[cold]
    #[inline(never)]
    fn push2_slow(&mut self, w0: u64, w1: u64, time: u64) -> bool {
        self.push_words(&[w0, w1], time)
    }

    /// Запись произвольной длины (после потерь — сначала `GAP`).
    fn push_words(&mut self, words: &[u64], time: u64) -> bool {
        if !self.reserve(words.len(), time) {
            return false;
        }
        let Some(p) = self.producer.as_mut() else {
            return false;
        };
        for (offset, word) in words.iter().enumerate() {
            p.put(offset, *word);
        }
        p.publish(words.len());
        true
    }

    /// Гарантировать `words` свободных слов (плюс место под `GAP`, если
    /// были потери — тогда `GAP` пишется первым). `false` — кольцо полно,
    /// событие потеряно и посчитано.
    fn reserve(&mut self, words: usize, time: u64) -> bool {
        let gap = if self.pending_drop > 0 {
            raw::GAP_WORDS
        } else {
            0
        };
        let Some(p) = self.producer.as_mut() else {
            return false;
        };
        if !p.reserve(words.saturating_add(gap)) {
            if self.pending_drop == 0 {
                self.drop_from = time;
            }
            self.pending_drop += 1;
            p.add_dropped(1);
            self.ready = false;
            return false;
        }
        if self.pending_drop > 0 {
            let dropped = std::mem::take(&mut self.pending_drop);
            p.put(0, raw::header(raw::GAP, 3, self.depth, 0));
            p.put(1, time);
            p.put(2, dropped);
            p.put(3, self.drop_from);
            p.publish(raw::GAP_WORDS);
            self.update_ready();
        }
        true
    }
}

/// Открыть зону колсайта `id` на полосе текущего потока.
/// Открыть зону колсайта `id` на полосе текущего потока.
///
/// `sample` > 1 — записать с вероятностью ≈ 1/`sample` (выборка по
/// генератору потока, без общего счётчика); 0 и 1 — всегда.
///
/// Не встраивается: у места вызова (макрос, `drop` гарда) остаётся один
/// `call`. Горячий путь — лист без пролога: одна проверка флага
/// готовности, глубина, `rdtsc`, две записи и публикация головы; всё
/// остальное (выборка, привязка, часы вызывающего, нехватка места, `GAP`) —
/// в холодной `zone_begin_slow` хвостовым вызовом.
#[inline(never)]
#[must_use = "открытую зону (`Begin::Open`) закройте `zone_end`"]
pub fn zone_begin(id: u32, sample: u16) -> Begin {
    if sample <= 1
        && let Some(Some(depth)) = access(|lane| lane.begin_fast(id))
    {
        // Начало опубликовано: спящего потребителя будим сейчас, а не к
        // концу зоны (вне доступа к полосе, см. `armed`). Пробуждение —
        // хвостовым вызовом: лист остаётся без кадра стека под вызов.
        if armed::sleeping_after_write() {
            return opened_wake(depth);
        }
        return Begin::Open(depth);
    }
    zone_begin_slow(id, sample)
}

/// Зона открыта, а потребитель спит: разбудить и вернуть [`Begin::Open`].
#[cold]
#[inline(never)]
fn opened_wake(depth: u16) -> Begin {
    armed::wake();
    // `black_box`: иначе LLVM выводит постоянный тег результата и
    // переписывает возврат этой функции — вызов из `zone_begin` перестаёт
    // быть хвостовым, и горячий лист получает кадр стека (+2 инструкции на
    // каждое начало зоны).
    std::hint::black_box(Begin::Open(depth))
}

/// Все случаи начала зоны, кроме самого частого.
#[cold]
#[inline(never)]
fn zone_begin_slow(id: u32, sample: u16) -> Begin {
    let begin = match access(|lane| lane.begin(id, sample)) {
        Some(Pre::Done(begin)) => begin,
        Some(Pre::NeedTime(clock)) => {
            // Часы вызывающего — вне доступа к полосе.
            let time = clock();
            access(|lane| lane.begin_at(id, time)).unwrap_or(Begin::Unavailable)
        }
        None => Begin::Unavailable,
    };
    if matches!(begin, Begin::Open(_)) {
        armed::after_write();
    }
    begin
}

/// Закрыть зону глубины `depth` ([`Begin::Open`]). Забытые внутренние
/// зоны закрываются синтезированными концами; запоздавший конец (порядок
/// `drop` нарушен) отбрасывается.
///
/// Как и [`zone_begin`]: горячий путь (закрывается верхняя зона, полоса
/// готова, место есть) — лист; остальное — в холодной `zone_end_slow`.
#[inline(never)]
pub fn zone_end(depth: u16) {
    // Часы — первыми: конец зоны не включает проверки. Для `Clock::Func`
    // это лишнее чтение TSC — медленный путь, не жалко.
    let time = tsc::now();
    if access(|lane| lane.end_fast(depth, time)) != Some(true) {
        zone_end_slow(depth, time);
        return;
    }
    armed::after_write();
}

/// Все случаи конца зоны, кроме самого частого.
#[cold]
#[inline(never)]
fn zone_end_slow(depth: u16, tsc_time: u64) {
    if let Some(Pre::NeedTime(clock)) = access(|lane| lane.end(depth, tsc_time)) {
        // Часы вызывающего — вне доступа к полосе.
        let time = clock();
        let _ = access(|lane| lane.end_at(depth, time));
    }
    // Конец мог быть записан (или синтезированы концы забытых зон).
    armed::after_write();
}

/// Записать готовую запись без пользовательского кода (отметка кадра,
/// отсчёт графика) одним обращением к полосе, без отметки «занята».
/// `Ok(false)` — событие потеряно (посчитано).
///
/// # Errors
///
/// Полоса не привязана ([`State::Unbound`] — привяжите и повторите),
/// занята ([`State::Busy`]) или поток завершается.
pub fn write(words: &[u64], time: u64) -> Result<bool, State> {
    let written = access(|lane| {
        if lane.busy {
            return Err(State::Busy);
        }
        if lane.producer.is_none() {
            return Err(State::Unbound);
        }
        Ok(match *words {
            [w0, w1] => lane.push2(w0, w1, time),
            _ => lane.push_words(words, time),
        })
    })
    .unwrap_or(Err(State::Destroyed));
    if written == Ok(true) {
        armed::after_write();
    }
    written
}

/// Привязать полосу текущего потока к кольцу `producer` с часами `clock`.
/// Глубина и счётчики серии потерь начинаются с нуля.
///
/// # Errors
///
/// Полоса уже привязана, занята или уничтожается ([`BindError`]); тогда
/// производитель уничтожен и его кольцо закрыто.
pub fn bind(producer: Producer, clock: Clock) -> Result<(), BindError> {
    let seed = seed();
    if owner_gone() {
        // Деструкторы TLS потока уже идут: привязка не будет освобождена.
        return Err(BindError::Destroyed);
    }
    // Производитель лежит вне замыкания: отвергнутый уничтожается только
    // после выхода из `access` — его `drop` зовёт обработчик закрытия
    // (чужой код), а он может обратиться к полосе (правило 2 инварианта).
    let mut slot = Some(producer);
    let result = access(|lane| {
        if lane.busy {
            return Err(BindError::Busy);
        }
        if lane.producer.is_some() {
            return Err(BindError::AlreadyBound);
        }
        // Старого производителя нет (проверено выше): присваивание ничего
        // не уничтожает внутри доступа.
        *lane.producer = slot.take();
        lane.clock = clock;
        lane.depth = 0;
        lane.pending_drop = 0;
        lane.drop_from = 0;
        lane.rng = seed;
        lane.update_ready();
        Ok(())
    })
    .unwrap_or(Err(BindError::Destroyed));
    // При ошибке производитель ещё здесь: закрываем кольцо вне доступа.
    drop(slot);
    result
}

/// Отвязать полосу и вернуть производителя (его `drop` закроет кольцо).
/// `None` — не привязана, занята или уничтожается.
#[must_use = "производитель закроет кольцо при drop"]
pub fn unbind() -> Option<Producer> {
    access(|lane| {
        if lane.busy {
            return None;
        }
        lane.depth = 0;
        lane.pending_drop = 0;
        lane.ready = false;
        lane.producer.take()
    })
    .flatten()
}

/// Пересадить привязанную полосу на кольцо `producer`, **сохранив**
/// глубину открытых зон, серию потерь (её `GAP` запишется уже в новое
/// кольцо) и генератор выборки; часы — прежние. Возвращает прежнего
/// производителя: его `drop` закроет прежнее кольцо — уничтожьте его,
/// когда потребитель сможет перейти к новому (prof-core: рост кольца
/// потока, пишущего учёт памяти).
///
/// # Errors
///
/// Полоса не привязана ([`BindError::NotBound`]), занята
/// ([`BindError::Busy`]) или уничтожается ([`BindError::Destroyed`]):
/// новый производитель возвращается вторым полем нетронутым (кольцо не
/// закрыто).
pub fn replace(producer: Producer) -> Result<Producer, (BindError, Producer)> {
    // Производители — вне замыкания: внутри доступа ничего не
    // уничтожается (правило 2 инварианта).
    let mut slot = Some(producer);
    let result = access(|lane| {
        if lane.busy {
            return Err(BindError::Busy);
        }
        if lane.producer.is_none() {
            return Err(BindError::NotBound);
        }
        let old = lane.producer.take();
        *lane.producer = slot.take();
        lane.update_ready();
        Ok(old)
    })
    .unwrap_or(Err(BindError::Destroyed));
    match (result, slot) {
        (Ok(Some(old)), _) => Ok(old),
        (Err(e), Some(new)) => Err((e, new)),
        // Не бывает: при успехе старый был (проверено), при ошибке новый
        // не забран.
        (Ok(None), _) | (Err(_), None) => unreachable!("полоса: производитель потерян"),
    }
}

/// Состояние полосы текущего потока.
#[must_use]
pub fn state() -> State {
    let state = access(|lane| {
        if lane.busy {
            State::Busy
        } else if lane.producer.is_some() {
            State::Bound
        } else {
            State::Unbound
        }
    })
    .unwrap_or(State::Destroyed);
    if state == State::Unbound && owner_gone() {
        return State::Destroyed;
    }
    state
}

/// Глубина открытых записанных зон полосы (0 — не привязана).
#[must_use]
pub fn depth() -> u16 {
    access(|lane| lane.depth).unwrap_or(0)
}

/// Засев генератора выборки: адрес полосы (разный у потоков) и TSC.
fn seed() -> u32 {
    let addr = LANE.try_with(|cell| cell.get() as usize).unwrap_or(0) as u64;
    // splitmix64
    let mut z = (addr ^ tsc::now()).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z as u32) | 1
}

/// Доступ к полосе для записей с пользовательским кодом (текст,
/// форматирование) — выдаётся [`with`].
///
/// Каждый метод — отдельное короткое обращение к полосе, поэтому между
/// вызовами может работать чужой код (`Display` аргумента). Пока жив
/// `LaneRef`, полоса помечена занятой: быстрые пути и вложенный [`with`]
/// из этого чужого кода пропускают свои события.
pub struct LaneRef<'a> {
    _marker: PhantomData<(&'a mut (), *const ())>,
}

impl LaneRef<'_> {
    /// Глубина следующей зоны.
    #[inline]
    #[must_use]
    pub fn depth(&self) -> u16 {
        access(|lane| lane.depth).unwrap_or(0)
    }

    /// Установить глубину (после записи начала или конца зоны).
    #[inline]
    pub fn set_depth(&mut self, depth: u16) {
        let _ = access(|lane| lane.depth = depth);
    }

    /// Текущие тики часов полосы.
    #[inline]
    #[must_use]
    pub fn now(&self) -> u64 {
        match access(|lane| lane.clock) {
            Some(Clock::Func(clock)) => clock(),
            _ => tsc::now(),
        }
    }

    /// Выбрать событие с вероятностью ≈ 1/`n` (0 и 1 — всегда).
    #[inline]
    pub fn sample(&mut self, n: u16) -> bool {
        n <= 1 || access(|lane| lane.pick(n)).unwrap_or(false)
    }

    /// Запись из двух слов. `false` — потеряна (посчитано).
    #[inline]
    pub fn push2(&mut self, w0: u64, w1: u64, time: u64) -> bool {
        access(|lane| lane.push2(w0, w1, time)).unwrap_or(false)
    }

    /// Записать готовую запись `words` целиком (резерв, слова, публикация)
    /// одним обращением к полосе — так пишут текст: он сначала
    /// форматируется в буфер вызывающего (там работает чужой `Display`),
    /// потом кладётся в кольцо. `false` — потеряна (посчитано).
    #[inline]
    pub fn write(&mut self, words: &[u64], time: u64) -> bool {
        access(|lane| lane.push_words(words, time)).unwrap_or(false)
    }

    /// Гарантировать `words` свободных слов (после потерь сначала
    /// пишется `GAP`). `false` — событие потеряно и посчитано.
    #[inline]
    pub fn reserve(&mut self, words: usize, time: u64) -> bool {
        access(|lane| lane.reserve(words, time)).unwrap_or(false)
    }

    /// Записать слово `offset` от головы (после [`LaneRef::reserve`]).
    #[inline]
    pub fn put(&self, offset: usize, word: u64) {
        let _ = access(|lane| {
            if let Some(p) = lane.producer.as_ref() {
                p.put(offset, word);
            }
        });
    }

    /// Опубликовать `words` записанных слов.
    #[inline]
    pub fn publish(&mut self, words: usize) {
        let _ = access(|lane| {
            if let Some(p) = lane.producer.as_mut() {
                p.publish(words);
            }
        });
    }
}

impl fmt::Debug for LaneRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaneRef")
            .field("depth", &self.depth())
            .finish()
    }
}

/// Снимает отметку «занята» и при панике внутри [`with`].
struct BusyGuard;

impl Drop for BusyGuard {
    fn drop(&mut self) {
        let _ = access(|lane| {
            lane.busy = false;
            lane.update_ready();
        });
    }
}

/// Выполнить `f` с доступом к привязанной полосе ([`LaneRef`]). На время
/// `f` полоса занята: повторный вход (например, `Display` аргумента
/// открывает зону) пропускает вложенное событие, а не ломает поток.
/// Паника в `f` снимает отметку.
///
/// # Errors
///
/// Полоса не привязана, уже занята или уничтожается — возвращается её
/// [`State`].
pub fn with<R>(f: impl FnOnce(&mut LaneRef<'_>) -> R) -> Result<R, State> {
    let entered = access(|lane| {
        if lane.busy {
            Err(State::Busy)
        } else if lane.producer.is_none() {
            Err(State::Unbound)
        } else {
            lane.busy = true;
            lane.ready = false;
            Ok(())
        }
    });
    match entered {
        Some(Ok(())) => {}
        Some(Err(state)) => return Err(state),
        None => return Err(State::Destroyed),
    }
    let _busy = BusyGuard;
    let mut lane = LaneRef {
        _marker: PhantomData,
    };
    Ok(f(&mut lane))
}

#[cfg(all(test, not(loom)))]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::ring::tests::{LAYOUT, memory};

    /// Прочитать опубликованные слова кольца и вернуть хвост потребителю.
    fn drain(mem: &Arc<[AtomicU64]>) -> Vec<u64> {
        let head = mem[LAYOUT.head].load(Ordering::Acquire);
        let tail = mem[LAYOUT.tail].load(Ordering::Acquire);
        let mask = (mem.len() - LAYOUT.data) as u64 - 1;
        let words = (tail..head)
            .map(|p| mem[LAYOUT.data + (p & mask) as usize].load(Ordering::Relaxed))
            .collect();
        mem[LAYOUT.tail].store(head, Ordering::Release);
        words
    }

    fn kinds(words: &[u64]) -> Vec<(u8, u16, u32)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < words.len() {
            let h = words[i];
            let len = ((h >> 8) & 0xFF) as usize;
            out.push((
                (h & 0xFF) as u8,
                ((h >> 16) & 0xFFFF) as u16,
                (h >> 32) as u32,
            ));
            i += 1 + len;
        }
        out
    }

    fn bound(data_words: usize, clock: Clock) -> Arc<[AtomicU64]> {
        let _ = unbind();
        let mem = memory(data_words);
        let p = Producer::new(Arc::clone(&mem), LAYOUT).unwrap();
        bind(p, clock).unwrap();
        mem
    }

    fn fixed_clock() -> u64 {
        42
    }

    #[test]
    fn replace_keeps_depth_and_moves_writes_to_the_new_ring() {
        let old_mem = bound(64, Clock::Func(fixed_clock));
        let Begin::Open(depth) = zone_begin(7, 0) else {
            panic!("зона открыта");
        };
        let new_mem = memory(256);
        let old =
            replace(Producer::new(Arc::clone(&new_mem), LAYOUT).unwrap()).expect("пересажена");
        assert_eq!(super::depth(), 1, "глубина сохранена");
        assert_eq!(old_mem[LAYOUT.closed].load(Ordering::Acquire), 0);
        drop(old);
        assert_eq!(
            old_mem[LAYOUT.closed].load(Ordering::Acquire),
            1,
            "старое закрыто"
        );
        zone_end(depth);
        assert_eq!(kinds(&drain(&old_mem)), [(raw::BEGIN, 0, 7)]);
        assert_eq!(kinds(&drain(&new_mem)), [(raw::END, 0, 0)]);
        drop(unbind());
        let p = Producer::new(memory(8), LAYOUT).unwrap();
        assert!(matches!(replace(p), Err((BindError::NotBound, _))));
    }

    #[test]
    fn unbound_lane_asks_to_bind() {
        let _ = unbind();
        assert_eq!(state(), State::Unbound);
        assert_eq!(zone_begin(1, 0), Begin::Unbound);
        zone_end(0); // ничего не делает
        assert!(matches!(with(|_| ()), Err(State::Unbound)));
    }

    #[test]
    fn begin_end_pairs_and_depths() {
        let mem = bound(64, Clock::Tsc);
        assert_eq!(state(), State::Bound);
        assert_eq!(zone_begin(5, 0), Begin::Open(0));
        assert_eq!(zone_begin(6, 1), Begin::Open(1));
        assert_eq!(depth(), 2);
        zone_end(1);
        zone_end(0);
        assert_eq!(depth(), 0);
        let words = drain(&mem);
        assert_eq!(
            kinds(&words),
            vec![
                (raw::BEGIN, 0, 5),
                (raw::BEGIN, 1, 6),
                (raw::END, 1, 0),
                (raw::END, 0, 0)
            ]
        );
        // Тики не убывают.
        let ticks: Vec<u64> = words.iter().skip(1).step_by(2).copied().collect();
        assert!(ticks.windows(2).all(|w| w[0] <= w[1]));
        drop(unbind());
        assert_eq!(mem[LAYOUT.closed].load(Ordering::Acquire), 1);
    }

    #[test]
    fn forgotten_inner_zone_is_closed_unterminated_and_late_end_dropped() {
        let mem = bound(64, Clock::Func(fixed_clock));
        let Begin::Open(outer) = zone_begin(1, 0) else {
            panic!("не открыта")
        };
        let _inner = zone_begin(2, 0); // «забыт»
        zone_end(outer);
        zone_end(1); // запоздавший конец внутренней — отброшен
        let words = drain(&mem);
        assert_eq!(
            kinds(&words),
            vec![
                (raw::BEGIN, 0, 1),
                (raw::BEGIN, 1, 2),
                (raw::END, 1, raw::END_UNTERMINATED),
                (raw::END, 0, 0)
            ]
        );
        assert!(words.iter().skip(1).step_by(2).all(|&t| t == 42));
        drop(unbind());
    }

    #[test]
    fn full_ring_drops_pairs_counts_and_writes_gap() {
        let mem = bound(8, Clock::Func(fixed_clock));
        // 4 записи по 2 слова заполняют кольцо.
        for id in 0..2 {
            let Begin::Open(d) = zone_begin(id, 0) else {
                panic!()
            };
            zone_end(d);
        }
        assert_eq!(zone_begin(9, 0), Begin::Skipped, "места нет");
        assert_eq!(depth(), 0, "потерянное начало не открывает зону");
        assert_eq!(mem[LAYOUT.dropped].load(Ordering::Relaxed), 1);
        drain(&mem);
        assert_eq!(zone_begin(3, 0), Begin::Open(0));
        zone_end(0);
        let words = drain(&mem);
        assert_eq!(
            kinds(&words),
            vec![(raw::GAP, 0, 0), (raw::BEGIN, 0, 3), (raw::END, 0, 0)]
        );
        assert_eq!(words[2], 1, "одно событие потеряно");
        assert_eq!(words[3], 42, "тик первой потери");
        drop(unbind());
    }

    #[test]
    fn sampling_keeps_about_one_in_n() {
        let mem = bound(1 << 12, Clock::Func(fixed_clock));
        let mut open = 0;
        for _ in 0..4000 {
            if let Begin::Open(d) = zone_begin(1, 8) {
                open += 1;
                zone_end(d);
            }
            drain(&mem);
        }
        assert!((300..=700).contains(&open), "≈500 из 4000, получено {open}");
        drop(unbind());
    }

    #[test]
    fn nested_calls_inside_with_are_skipped_not_aliased() {
        let mem = bound(64, Clock::Func(fixed_clock));
        let r = with(|lane| {
            // Чужой код внутри `with` (как `Display` аргумента) пишет зону.
            assert_eq!(zone_begin(7, 0), Begin::Unavailable);
            assert!(matches!(with(|_| ()), Err(State::Busy)));
            assert!(matches!(
                bind(Producer::new(memory(4), LAYOUT).unwrap(), Clock::Tsc),
                Err(BindError::Busy)
            ));
            assert!(unbind().is_none(), "занятая полоса не отвязывается");
            assert_eq!(state(), State::Busy);
            let t = lane.now();
            assert!(lane.reserve(3, t));
            lane.put(0, raw::header(raw::BEGIN, 2, lane.depth(), 11));
            lane.put(1, t);
            lane.put(2, 0xABCD);
            lane.publish(3);
            let d = lane.depth();
            lane.set_depth(d + 1);
            assert!(lane.push2(raw::header(raw::END, 1, d, 0), t, t));
            lane.set_depth(d);
            lane.sample(1)
        });
        assert_eq!(r, Ok(true));
        assert_eq!(state(), State::Bound);
        let words = drain(&mem);
        assert_eq!(kinds(&words), vec![(raw::BEGIN, 0, 11), (raw::END, 0, 0)]);
        assert_eq!(words[2], 0xABCD);
        drop(unbind());
    }

    #[test]
    fn panic_inside_with_releases_the_lane() {
        let mem = bound(64, Clock::Tsc);
        let caught = std::panic::catch_unwind(|| {
            let _ = with(|_| panic!("Display упал"));
        });
        assert!(caught.is_err());
        assert_eq!(state(), State::Bound, "отметка «занята» снята");
        assert!(matches!(zone_begin(1, 0), Begin::Open(0)));
        zone_end(0);
        assert_eq!(kinds(&drain(&mem)).len(), 2);
        drop(unbind());
    }

    #[test]
    fn panic_while_zone_open_unwinds_and_closes_zone() {
        struct Zone(u16);
        impl Drop for Zone {
            fn drop(&mut self) {
                zone_end(self.0);
            }
        }
        let mem = bound(64, Clock::Tsc);
        let caught = std::panic::catch_unwind(|| {
            let Begin::Open(d) = zone_begin(4, 0) else {
                panic!()
            };
            let _zone = Zone(d);
            panic!("внутри зоны");
        });
        assert!(caught.is_err());
        assert_eq!(depth(), 0);
        assert_eq!(
            kinds(&drain(&mem)),
            vec![(raw::BEGIN, 0, 4), (raw::END, 0, 0)]
        );
        drop(unbind());
    }

    #[test]
    fn plain_write_is_one_record_and_respects_busy() {
        let _ = unbind();
        assert_eq!(write(&[1, 2], 0), Err(State::Unbound));
        let mem = bound(64, Clock::Tsc);
        assert_eq!(write(&[raw::header(raw::BEGIN, 1, 0, 1), 5], 5), Ok(true));
        assert_eq!(write(&[raw::header(raw::END, 2, 0, 0), 6, 7], 6), Ok(true));
        let r = with(|_| write(&[1, 2], 0));
        assert_eq!(r, Ok(Err(State::Busy)), "внутри `with` полоса занята");
        let words = drain(&mem);
        assert_eq!(words.len(), 5);
        assert_eq!(words[4], 7);
        drop(unbind());
    }

    #[test]
    fn rebinding_requires_unbind() {
        let _mem = bound(8, Clock::Tsc);
        let other = memory(8);
        let p = Producer::new(Arc::clone(&other), LAYOUT).unwrap();
        assert_eq!(bind(p, Clock::Tsc), Err(BindError::AlreadyBound));
        assert_eq!(
            other[LAYOUT.closed].load(Ordering::Acquire),
            1,
            "отвергнутый производитель закрыл своё кольцо"
        );
        drop(unbind());
    }

    /// Производитель, чей обработчик закрытия обращается к полосе потока
    /// (как prof-core, будящий коллектор, мог бы записать событие).
    fn touchy_producer(calls: &Arc<AtomicU64>) -> (Producer, Arc<[AtomicU64]>) {
        let mem = memory(8);
        let mut p = Producer::new(Arc::clone(&mem), LAYOUT).unwrap();
        let calls = Arc::clone(calls);
        p.set_on_close(move || {
            // Вложенный доступ под живой `&mut Lane` в отладке — паника
            // `Entered`, в релизе — UB; здесь его быть не должно.
            let _ = state();
            let _ = depth();
            let _ = write(&[raw::header(raw::BEGIN, 1, 0, 1), 1], 1);
            if let Begin::Open(d) = zone_begin(9, 0) {
                zone_end(d);
            }
            calls.fetch_add(1, Ordering::Relaxed);
        });
        (p, mem)
    }

    #[test]
    fn rejected_producer_is_dropped_outside_lane_access() {
        let calls = Arc::new(AtomicU64::new(0));
        let _mem = bound(64, Clock::Tsc);
        // Уже привязана.
        let (p, other) = touchy_producer(&calls);
        assert_eq!(bind(p, Clock::Tsc), Err(BindError::AlreadyBound));
        assert_eq!(calls.load(Ordering::Relaxed), 1, "обработчик вызван");
        assert_eq!(other[LAYOUT.closed].load(Ordering::Acquire), 1);
        // Занята (внутри `with`).
        let (p, other) = touchy_producer(&calls);
        let r = with(|_| bind(p, Clock::Tsc));
        assert_eq!(r, Ok(Err(BindError::Busy)));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(other[LAYOUT.closed].load(Ordering::Acquire), 1);
        assert_eq!(state(), State::Bound, "полоса цела");
        // Отвязка и выход: обработчик тоже вне доступа.
        drop(unbind());
        let (p, _) = touchy_producer(&calls);
        bind(p, Clock::Tsc).unwrap();
        drop(unbind());
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_eq!(state(), State::Unbound);
    }

    #[test]
    fn thread_exit_runs_on_close_outside_lane_access() {
        let calls = Arc::new(AtomicU64::new(0));
        let c = Arc::clone(&calls);
        std::thread::spawn(move || {
            let (p, _) = touchy_producer(&c);
            bind(p, Clock::Tsc).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn producer_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Producer>();
    }

    #[test]
    fn thread_exit_closes_the_ring() {
        let mem = memory(64);
        let m = Arc::clone(&mem);
        std::thread::spawn(move || {
            bind(Producer::new(m, LAYOUT).unwrap(), Clock::Tsc).unwrap();
            let Begin::Open(d) = zone_begin(1, 0) else {
                panic!()
            };
            zone_end(d);
            // Открытая зона при выходе потока — конец не пишется.
            let _ = zone_begin(2, 0);
        })
        .join()
        .unwrap();
        assert_eq!(mem[LAYOUT.closed].load(Ordering::Acquire), 1);
        assert_eq!(kinds(&drain(&mem)).len(), 3);
    }

    #[test]
    fn recording_from_a_late_tls_destructor_is_harmless() {
        struct Late;
        impl Drop for Late {
            fn drop(&mut self) {
                // Владелец полосы мог уже уйти: тогда полоса не привязана,
                // а привязка отвергается (`Destroyed`) — без висячих ссылок.
                if let Begin::Open(d) = zone_begin(3, 0) {
                    zone_end(d);
                }
                let _ = state();
            }
        }
        thread_local! {
            static LATE: Late = const { Late };
        }
        let mem = memory(64);
        let m = Arc::clone(&mem);
        std::thread::spawn(move || {
            LATE.with(|_| ());
            bind(Producer::new(m, LAYOUT).unwrap(), Clock::Tsc).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(mem[LAYOUT.closed].load(Ordering::Acquire), 1);
    }
}
