//! Производитель SPSC-кольца без проверок границ на горячем пути.
//!
//! Кольцо принадлежит вызывающему (prof-core): это `Arc<[AtomicU64]>`, где
//! в начале лежат управляющие слова (голова, хвост, счётчик потерь, флаг
//! закрытия), а дальше — область данных из степени двойки слов. Где какое
//! слово, задаёт [`Layout`]; [`Producer::new`] проверяет раскладку один раз,
//! после чего каждое обращение идёт без проверки границ.
//!
//! Протокол — тот же, что у `prof_core::ring::RingWriter`: слова данных
//! пишутся `Relaxed`, голова публикуется `Release`, хвост (место,
//! возвращённое потребителем) перечитывается `Acquire` только когда кэш
//! говорит «места нет». Закрытие (`Release`) — при `drop` производителя.
//!
//! # Инвариант безопасности
//!
//! Всё `unsafe` модуля — в двух приватных функциях (`Producer::ctl`,
//! `Producer::data_slot`), и оба блока опираются только на инвариант
//! структуры, установленный в [`Producer::new`] и неизменный после:
//!
//! * `mem` не меняется (поле приватно, `Arc<[_]>` не даёт изменить длину);
//! * управляющие индексы `< data`, а `data + mask + 1 == mem.len()`.

use std::fmt;
use std::sync::Arc;

use crate::sync::{AtomicU64, Ordering};

/// Наименьшая область данных, слов (одна двухсловная запись).
pub const MIN_DATA_WORDS: usize = 2;

/// Где в памяти кольца лежат управляющие слова и данные.
///
/// Управляющие слова — до области данных и попарно различны. Область
/// данных — от `data` до конца памяти, её длина — степень двойки не меньше
/// [`MIN_DATA_WORDS`]. Голову пишет производитель, хвост — потребитель:
/// держите их на разных кэш-линиях (≥ 8 слов друг от друга), иначе ложное
/// разделение съест выигрыш.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Layout {
    /// Голова: слов опубликовано за жизнь кольца (пишет производитель).
    pub head: usize,
    /// Хвост: слов прочитано потребителем (пишет потребитель).
    pub tail: usize,
    /// Потеряно событий за жизнь кольца (пишет производитель).
    pub dropped: usize,
    /// Флаг закрытия: не ноль — производитель ушёл.
    pub closed: usize,
    /// Начало области данных.
    pub data: usize,
}

/// Ошибка раскладки ([`Producer::new`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum LayoutError {
    /// Область данных начинается за концом памяти.
    DataOutOfRange,
    /// Область данных меньше [`MIN_DATA_WORDS`].
    DataTooSmall,
    /// Длина области данных — не степень двойки.
    DataNotPowerOfTwo,
    /// Управляющее слово внутри области данных (или за концом памяти).
    ControlInData,
    /// Два управляющих слова совпадают.
    ControlOverlap,
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DataOutOfRange => "область данных за концом памяти кольца",
            Self::DataTooSmall => "область данных меньше двух слов",
            Self::DataNotPowerOfTwo => "длина области данных — не степень двойки",
            Self::ControlInData => "управляющее слово в области данных",
            Self::ControlOverlap => "управляющие слова совпадают",
        })
    }
}

impl std::error::Error for LayoutError {}

/// Какое управляющее слово.
#[derive(Copy, Clone, Debug)]
enum Ctl {
    Head,
    Tail,
    Dropped,
    Closed,
}

/// Сторона производителя кольца. `Drop` закрывает кольцо.
///
/// Один производитель на кольцо — договорённость вызывающего (второй
/// перемешает данные, но без UB: все слова — атомики).
pub struct Producer {
    mem: Arc<[AtomicU64]>,
    head_at: usize,
    tail_at: usize,
    dropped_at: usize,
    closed_at: usize,
    data: usize,
    mask: usize,
    cap: u64,
    head: u64,
    cached_tail: u64,
    dropped: u64,
    /// Вызывается один раз после закрытия кольца в `drop` (владелец
    /// кольца будит своего читателя: выход потока — событие, не опрос).
    /// `Sync` — чтобы и сам `Producer` оставался `Sync` (через `&self`
    /// обработчик не вызывается, но автотрейт требует `Sync` от поля).
    on_close: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Producer {
    /// Обработчик закрытия: вызывается один раз в `drop`, **после** того
    /// как кольцо помечено закрытым (читатель, разбуженный им, увидит
    /// закрытие). Выполняется в деструкторе TLS завершающегося потока —
    /// не должен паниковать и обращаться к TLS.
    ///
    /// Полоса ([`crate::lane`]) уничтожает производителя всегда **вне**
    /// доступа к себе, поэтому обработчику можно обращаться к полосе
    /// потока (запись просто не найдёт привязки или уйдёт в новое кольцо).
    pub fn set_on_close(&mut self, f: impl FnOnce() + Send + Sync + 'static) {
        self.on_close = Some(Box::new(f));
    }

    /// Производитель кольца `mem` с раскладкой `layout`. Текущие голова,
    /// хвост и счётчик потерь читаются из памяти — можно продолжить
    /// кольцо, у которого раньше был другой производитель.
    ///
    /// # Errors
    ///
    /// Раскладка не подходит к памяти ([`LayoutError`]).
    pub fn new(mem: Arc<[AtomicU64]>, layout: Layout) -> Result<Self, LayoutError> {
        let len = mem.len();
        let Some(data_len) = len.checked_sub(layout.data) else {
            return Err(LayoutError::DataOutOfRange);
        };
        if data_len < MIN_DATA_WORDS {
            return Err(LayoutError::DataTooSmall);
        }
        if !data_len.is_power_of_two() {
            return Err(LayoutError::DataNotPowerOfTwo);
        }
        let ctl = [layout.head, layout.tail, layout.dropped, layout.closed];
        if ctl.iter().any(|&i| i >= layout.data) {
            return Err(LayoutError::ControlInData);
        }
        for (n, a) in ctl.iter().enumerate() {
            if ctl[n + 1..].contains(a) {
                return Err(LayoutError::ControlOverlap);
            }
        }
        // Проверенными индексами, с проверкой границ: `new` — не горячий путь.
        let head = mem[layout.head].load(Ordering::Acquire);
        let cached_tail = mem[layout.tail].load(Ordering::Acquire);
        let dropped = mem[layout.dropped].load(Ordering::Relaxed);
        Ok(Self {
            mem,
            head_at: layout.head,
            tail_at: layout.tail,
            dropped_at: layout.dropped,
            closed_at: layout.closed,
            data: layout.data,
            mask: data_len - 1,
            cap: data_len as u64,
            head,
            cached_tail,
            dropped,
            on_close: None,
        })
    }

    /// Управляющее слово.
    #[inline(always)]
    fn ctl(&self, which: Ctl) -> &AtomicU64 {
        let index = match which {
            Ctl::Head => self.head_at,
            Ctl::Tail => self.tail_at,
            Ctl::Dropped => self.dropped_at,
            Ctl::Closed => self.closed_at,
        };
        debug_assert!(index < self.data && self.data < self.mem.len());
        // SAFETY: управляющие индексы проверены в `new` (`index < data`, а
        // `data + (mask + 1) == mem.len()`, значит `index < mem.len()`); поля
        // приватны и после `new` не меняются, `mem` неизменяем.
        unsafe { self.mem.get_unchecked(index) }
    }

    /// Слово данных для позиции `pos` (счёт слов за жизнь кольца).
    #[inline(always)]
    fn data_slot(&self, pos: u64) -> &AtomicU64 {
        // `pos as usize` на 32-битных целях отрезает старшие биты — маска
        // всё равно берёт младшие, результат тот же.
        let index = self.data + (pos as usize & self.mask);
        debug_assert!(index < self.mem.len());
        // SAFETY: `pos & mask ≤ mask`, а `data + mask + 1 == mem.len()`
        // (проверено в `new`), значит `index ≤ data + mask < mem.len()`.
        // Поля `data`/`mask` приватны и после `new` не меняются, `mem`
        // неизменяем.
        unsafe { self.mem.get_unchecked(index) }
    }

    /// Ёмкость области данных, слов.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.mask + 1
    }

    /// Опубликовано слов за жизнь кольца (голова производителя).
    #[inline]
    #[must_use]
    pub fn published(&self) -> u64 {
        self.head
    }

    /// Потеряно событий за жизнь кольца.
    #[inline]
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Есть ли `need` свободных слов при кэше хвоста `tail`.
    #[inline(always)]
    fn fits(&self, tail: u64, need: u64) -> bool {
        // Испорченный потребитель (хвост впереди головы) даёт огромное
        // `used` — запись просто не помещается, без переполнений и паник.
        let used = self.head.wrapping_sub(tail);
        need <= self.cap && used <= self.cap - need
    }

    /// Запись из двух слов только по кэшу хвоста: без перечитывания хвоста
    /// потребителя (в функции нет вызовов — горячий путь остаётся листом).
    /// `false` — по кэшу места нет; [`Producer::try_push2`] перечитает хвост.
    #[inline(always)]
    pub fn try_push2_cached(&mut self, w0: u64, w1: u64) -> bool {
        if !self.fits(self.cached_tail, 2) {
            return false;
        }
        let head = self.head;
        self.data_slot(head).store(w0, Ordering::Relaxed);
        self.data_slot(head.wrapping_add(1))
            .store(w1, Ordering::Relaxed);
        self.head = head.wrapping_add(2);
        self.ctl(Ctl::Head).store(self.head, Ordering::Release);
        true
    }

    /// Запись из двух слов — горячий путь зон. `false` — места нет.
    #[inline(always)]
    pub fn try_push2(&mut self, w0: u64, w1: u64) -> bool {
        if !self.fits(self.cached_tail, 2) && !self.refresh(2) {
            return false;
        }
        let head = self.head;
        self.data_slot(head).store(w0, Ordering::Relaxed);
        self.data_slot(head.wrapping_add(1))
            .store(w1, Ordering::Relaxed);
        self.head = head.wrapping_add(2);
        self.ctl(Ctl::Head).store(self.head, Ordering::Release);
        true
    }

    /// Гарантировать `words` свободных слов. `false` — места нет.
    #[inline]
    pub fn reserve(&mut self, words: usize) -> bool {
        let need = words as u64;
        self.fits(self.cached_tail, need) || self.refresh(need)
    }

    #[cold]
    #[inline(never)]
    fn refresh(&mut self, need: u64) -> bool {
        self.cached_tail = self.ctl(Ctl::Tail).load(Ordering::Acquire);
        self.fits(self.cached_tail, need)
    }

    /// Записать слово `offset` от текущей головы (после
    /// [`Producer::reserve`]). Запись за пределами зарезервированного
    /// испортит непрочитанные данные — это ошибка вызывающего, но не UB.
    #[inline(always)]
    pub fn put(&self, offset: usize, word: u64) {
        self.data_slot(self.head.wrapping_add(offset as u64))
            .store(word, Ordering::Relaxed);
    }

    /// Опубликовать `words` записанных слов.
    #[inline(always)]
    pub fn publish(&mut self, words: usize) {
        self.head = self.head.wrapping_add(words as u64);
        self.ctl(Ctl::Head).store(self.head, Ordering::Release);
    }

    /// Учесть `n` потерянных событий (счётчик кольца для потребителя).
    #[inline]
    pub fn add_dropped(&mut self, n: u64) {
        self.dropped = self.dropped.wrapping_add(n);
        self.ctl(Ctl::Dropped)
            .store(self.dropped, Ordering::Relaxed);
    }

    /// Закрыть кольцо: всё опубликованное до этого видно потребителю,
    /// прочитавшему флаг (`Acquire`). Повтор безвреден.
    #[inline]
    pub fn close(&self) {
        self.ctl(Ctl::Closed).store(1, Ordering::Release);
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        self.close();
        if let Some(f) = self.on_close.take() {
            f();
        }
    }
}

impl fmt::Debug for Producer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Producer")
            .field("capacity", &self.capacity())
            .field("head", &self.head)
            .field("cached_tail", &self.cached_tail)
            .field("dropped", &self.dropped)
            .finish()
    }
}

#[cfg(all(test, not(loom)))]
pub(crate) mod tests {
    use super::*;

    /// Раскладка тестов: управляющие слова на разных линиях, данные с 24.
    pub(crate) const LAYOUT: Layout = Layout {
        head: 0,
        tail: 8,
        dropped: 16,
        closed: 17,
        data: 24,
    };

    pub(crate) fn memory(data_words: usize) -> Arc<[AtomicU64]> {
        (0..LAYOUT.data + data_words)
            .map(|_| AtomicU64::new(0))
            .collect()
    }

    #[test]
    fn rejects_bad_layouts() {
        let mem = memory(8);
        let bad = |l: Layout| Producer::new(Arc::clone(&mem), l).err();
        assert_eq!(
            bad(Layout { data: 40, ..LAYOUT }),
            Some(LayoutError::DataOutOfRange)
        );
        assert_eq!(
            bad(Layout { data: 31, ..LAYOUT }),
            Some(LayoutError::DataTooSmall)
        );
        assert_eq!(
            bad(Layout { data: 27, ..LAYOUT }),
            Some(LayoutError::DataNotPowerOfTwo)
        );
        assert_eq!(
            bad(Layout {
                closed: 24,
                ..LAYOUT
            }),
            Some(LayoutError::ControlInData)
        );
        assert_eq!(
            bad(Layout { tail: 0, ..LAYOUT }),
            Some(LayoutError::ControlOverlap)
        );
        assert!(Producer::new(mem, LAYOUT).is_ok());
    }

    #[test]
    fn wraps_reports_full_and_closes_on_drop() {
        let mem = memory(8);
        let mut p = Producer::new(Arc::clone(&mem), LAYOUT).unwrap();
        for i in 0..4 {
            assert!(p.try_push2(i, i + 100));
        }
        assert!(!p.try_push2(9, 9), "кольцо полно");
        assert_eq!(mem[LAYOUT.head].load(Ordering::Acquire), 8);
        // Потребитель вернул 4 слова — запись оборачивается через конец.
        mem[LAYOUT.tail].store(4, Ordering::Release);
        assert!(p.try_push2(7, 107));
        assert_eq!(mem[LAYOUT.data].load(Ordering::Relaxed), 7);
        assert_eq!(mem[LAYOUT.data + 1].load(Ordering::Relaxed), 107);
        assert!(p.reserve(2));
        assert!(!p.reserve(3));
        p.put(0, 1);
        p.put(1, 2);
        p.publish(2);
        assert_eq!(mem[LAYOUT.head].load(Ordering::Acquire), 12);
        p.add_dropped(3);
        assert_eq!(mem[LAYOUT.dropped].load(Ordering::Relaxed), 3);
        assert_eq!(mem[LAYOUT.closed].load(Ordering::Acquire), 0);
        drop(p);
        assert_eq!(mem[LAYOUT.closed].load(Ordering::Acquire), 1);
    }

    #[test]
    fn broken_consumer_does_not_panic() {
        let mem = memory(4);
        // Хвост впереди головы: `used` огромно.
        mem[LAYOUT.tail].store(5, Ordering::Release);
        let mut p = Producer::new(Arc::clone(&mem), LAYOUT).unwrap();
        assert!(!p.try_push2(1, 2));
        assert!(!p.reserve(usize::MAX));
    }

    #[test]
    fn resumes_an_existing_ring() {
        let mem = memory(4);
        {
            let mut p = Producer::new(Arc::clone(&mem), LAYOUT).unwrap();
            assert!(p.try_push2(1, 2));
            p.add_dropped(5);
        }
        let p = Producer::new(Arc::clone(&mem), LAYOUT).unwrap();
        assert_eq!(p.published(), 2);
        assert_eq!(p.dropped(), 5);
    }
}
