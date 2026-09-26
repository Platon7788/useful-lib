//! SPSC-кольцо потока на безопасных атомиках (SPEC §4.1) и бюджет памяти
//! колец (§4.3).
//!
//! Производитель — сам поток ОС ([`RingWriter`]); потребитель — коллектор
//! ([`RingReader`]). Производитель пишет слова `store(Relaxed)` и
//! публикует `head.store(Release)`; потребитель читает
//! `head.load(Acquire)`, копирует слова и возвращает место
//! `tail.store(Release)`. Производитель перечитывает `tail` (`Acquire`)
//! только когда кэш говорит «места нет». На x86 всё это обычные `mov`, без
//! блокировок и без `unsafe`. Опубликованное видно потребителю сразу —
//! хвост простаивающего и завершившегося потока не теряется.
//!
//! Места нет — событие отбрасывается (drop-newest, §4.3), производитель
//! считает потерю ([`RingWriter::add_dropped`]), а при возобновлении пишет
//! сырую запись `GAP` ([`crate::raw::GAP`]).
//!
//! Память кольца — один `Arc<[AtomicU64]>`: в начале управляющие слова
//! (голова, хвост, счётчик потерь, флаг закрытия; голова и хвост — на
//! разных кэш-линиях), с [`DATA_OFFSET`] — данные. Такую память можно
//! отдать быстрому переднему краю `prof-fast` (фича `fast`), не раскрывая
//! ему типов prof-core: он пишет в те же слова по той же раскладке и тому
//! же протоколу, а потребитель, раскладка сырых записей ([`crate::raw`]) и
//! перекодировщик остаются здесь.
//!
//! Под `--cfg loom` атомики — модельные (`tests/loom.rs`).

use std::fmt;
use std::sync::Arc;

use crate::atomics::{AtomicU64, AtomicUsize, Ordering};
use crate::raw::Words;

/// Наименьшая ёмкость кольца в словах (больше самой длинной сырой записи).
#[cfg(not(loom))]
pub const MIN_RING_WORDS: usize = 512;

/// Под loom — крошечное кольцо: модель перебирает чередования на каждом
/// атомике, запись должна оборачиваться за несколько шагов.
#[cfg(loom)]
pub const MIN_RING_WORDS: usize = 4;

/// Индекс головы (пишет производитель) в памяти кольца.
const HEAD: usize = 0;
/// Индекс хвоста (пишет потребитель): 64 байта от головы — другая линия.
const TAIL: usize = 8;
/// Индекс счётчика потерь (пишет производитель, только при потерях).
const DROPPED: usize = 16;
/// Индекс флага закрытия (0 / 1).
const CLOSED: usize = 17;
/// Начало данных в памяти кольца: управляющие слова не делят кэш-линию с
/// данными.
pub const DATA_OFFSET: usize = 24;

/// Бюджет памяти колец и бэклога синков (§4.3).
///
/// Кольцо нового потока берёт из бюджета желаемый размер, при нехватке —
/// вдвое меньший, и так до минимума. Минимум выдаётся **всегда**, даже
/// сверх бюджета: поток не остаётся без кольца и виден в захвате
/// ([`Budget::overcommitted`] считает такие выдачи).
pub struct Budget {
    limit: usize,
    used: AtomicUsize,
    overcommitted: AtomicUsize,
}

impl Budget {
    /// Бюджет `limit` байт.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
            overcommitted: AtomicUsize::new(0),
        }
    }

    /// Предел, байт.
    #[inline]
    #[must_use]
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Занято, байт (может превышать предел на гарантированные минимумы).
    #[inline]
    #[must_use]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    /// Сколько раз минимум выдан сверх бюджета.
    #[inline]
    #[must_use]
    pub fn overcommitted(&self) -> usize {
        self.overcommitted.load(Ordering::Relaxed)
    }

    /// Занять `bytes`, если помещается в предел.
    pub fn try_reserve(&self, bytes: usize) -> bool {
        let mut used = self.used.load(Ordering::Relaxed);
        loop {
            let Some(next) = used.checked_add(bytes) else {
                return false;
            };
            if next > self.limit {
                return false;
            }
            match self
                .used
                .compare_exchange_weak(used, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(actual) => used = actual,
            }
        }
    }

    /// Вернуть `bytes`, занятые раньше.
    pub fn release(&self, bytes: usize) {
        let mut used = self.used.load(Ordering::Relaxed);
        loop {
            let next = used.saturating_sub(bytes);
            match self
                .used
                .compare_exchange_weak(used, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(actual) => used = actual,
            }
        }
    }

    /// Размер кольца в словах: `want_words`, при нехватке бюджета — вдвое
    /// меньше, не меньше `min_words` (оба — степени двойки). Минимум
    /// выдаётся всегда. Возвращает `(слов, урезано)`.
    pub fn reserve_ring(&self, want_words: usize, min_words: usize) -> (usize, bool) {
        let min_words = min_words.max(MIN_RING_WORDS).next_power_of_two();
        let mut words = want_words.max(min_words).next_power_of_two();
        while words > min_words {
            if self.try_reserve(words * 8) {
                return (words, words < want_words);
            }
            words /= 2;
        }
        if !self.try_reserve(min_words * 8) {
            // Гарантированный минимум (§4.3): поток всегда виден.
            self.used.fetch_add(min_words * 8, Ordering::Relaxed);
            self.overcommitted.fetch_add(1, Ordering::Relaxed);
        }
        (min_words, min_words < want_words)
    }

    /// Размер большего кольца (рост кольца потока): `want_words`, при
    /// нехватке бюджета — вдвое меньше, но **больше** `above_words`.
    /// Сверх бюджета не выдаётся: `None` — расти некуда.
    pub fn reserve_growth(&self, want_words: usize, above_words: usize) -> Option<usize> {
        let mut words = want_words.max(MIN_RING_WORDS).next_power_of_two();
        while words > above_words {
            if self.try_reserve(words * 8) {
                return Some(words);
            }
            words /= 2;
        }
        None
    }
}

impl fmt::Debug for Budget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Budget")
            .field("limit", &self.limit)
            .field("used", &self.used())
            .field("overcommitted", &self.overcommitted())
            .finish()
    }
}

/// Кольцо слов одного потока ОС.
pub struct ThreadRing {
    /// Управляющие слова (`HEAD`, `TAIL`, `DROPPED`, `CLOSED`) и с
    /// [`DATA_OFFSET`] — `mask + 1` слов данных.
    mem: Arc<[AtomicU64]>,
    mask: usize,
    budget: Option<Arc<Budget>>,
}

impl ThreadRing {
    /// Кольцо на `words` слов (округляется вверх до степени двойки, не
    /// меньше [`MIN_RING_WORDS`]) вне бюджета.
    #[must_use]
    pub fn new(words: usize) -> Self {
        Self::alloc(words.max(MIN_RING_WORDS).next_power_of_two(), None)
    }

    /// Кольцо из бюджета: см. [`Budget::reserve_ring`]. Память вернётся в
    /// бюджет, когда кольцо освободят и производитель, и потребитель.
    #[must_use]
    pub fn with_budget(budget: &Arc<Budget>, want_words: usize, min_words: usize) -> Self {
        let (words, _) = budget.reserve_ring(want_words, min_words);
        Self::alloc(words, Some(Arc::clone(budget)))
    }

    /// Большее кольцо из бюджета — на смену кольцу в `above_words` слов
    /// (см. [`Budget::reserve_growth`]); `None` — бюджет не даёт.
    #[must_use]
    pub fn grown(budget: &Arc<Budget>, want_words: usize, above_words: usize) -> Option<Self> {
        let words = budget.reserve_growth(want_words, above_words)?;
        Some(Self::alloc(words, Some(Arc::clone(budget))))
    }

    fn alloc(words: usize, budget: Option<Arc<Budget>>) -> Self {
        Self {
            mem: (0..DATA_OFFSET + words)
                .map(|_| AtomicU64::new(0))
                .collect(),
            mask: words - 1,
            budget,
        }
    }

    #[inline(always)]
    fn head(&self) -> &AtomicU64 {
        &self.mem[HEAD]
    }

    #[inline(always)]
    fn tail(&self) -> &AtomicU64 {
        &self.mem[TAIL]
    }

    /// Слово данных для позиции `pos` (счёт слов за жизнь кольца).
    #[inline(always)]
    fn slot(&self, pos: usize) -> &AtomicU64 {
        &self.mem[DATA_OFFSET + (pos & self.mask)]
    }

    /// Ёмкость, слов.
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.mask + 1
    }

    /// Память данных кольца, байт (её и считает бюджет; управляющие 192
    /// байта не в счёт).
    #[inline]
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.capacity() * 8
    }

    /// Производитель ушёл (выход потока): всё записанное до этого видно
    /// потребителю, который прочитал `true` из [`ThreadRing::is_closed`].
    #[inline]
    pub fn close(&self) {
        self.mem[CLOSED].store(1, Ordering::Release);
    }

    /// Производитель закрыл кольцо.
    #[inline]
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.mem[CLOSED].load(Ordering::Acquire) != 0
    }

    /// Потеряно событий за жизнь кольца (пишет производитель).
    #[inline]
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.mem[DROPPED].load(Ordering::Relaxed)
    }

    /// Опубликовано слов за жизнь кольца.
    #[inline]
    #[must_use]
    pub fn published(&self) -> u64 {
        self.head().load(Ordering::Acquire)
    }

    /// Прочитано потребителем слов за жизнь кольца.
    #[inline]
    #[must_use]
    pub fn consumed(&self) -> u64 {
        self.tail().load(Ordering::Acquire)
    }

    /// Производитель `prof-fast` (фича `fast`) на этой памяти: пишет те же
    /// слова по той же раскладке и протоколу, закрывает кольцо при `drop`.
    /// Второй производитель на кольцо — ошибка вызывающего.
    #[cfg(all(feature = "fast", not(loom)))]
    pub(crate) fn fast_producer(&self) -> Option<prof_fast::Producer> {
        let layout = prof_fast::Layout {
            head: HEAD,
            tail: TAIL,
            dropped: DROPPED,
            closed: CLOSED,
            data: DATA_OFFSET,
        };
        prof_fast::Producer::new(Arc::clone(&self.mem), layout).ok()
    }
}

impl Drop for ThreadRing {
    fn drop(&mut self) {
        if let Some(budget) = &self.budget {
            budget.release(self.bytes());
        }
    }
}

impl fmt::Debug for ThreadRing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadRing")
            .field("capacity", &self.capacity())
            .field("published", &self.published())
            .field("consumed", &self.consumed())
            .field("dropped", &self.dropped())
            .field("closed", &self.is_closed())
            .finish()
    }
}

/// Сторона производителя. Одна на кольцо; `Drop` закрывает кольцо.
pub struct RingWriter {
    ring: Arc<ThreadRing>,
    head: u64,
    cached_tail: u64,
    cap: u64,
    dropped: u64,
    /// Закрыть кольцо при `drop` (снимается [`RingWriter::into_ring`]).
    close_on_drop: bool,
}

impl RingWriter {
    /// Писатель кольца. Второй писатель на то же кольцо — ошибка
    /// использования (данные перемешаются, но без UB и паник).
    #[must_use]
    pub fn new(ring: Arc<ThreadRing>) -> Self {
        let head = ring.head().load(Ordering::Acquire);
        let cached_tail = ring.tail().load(Ordering::Acquire);
        let dropped = ring.dropped();
        Self {
            cap: ring.capacity() as u64,
            ring,
            head,
            cached_tail,
            dropped,
            close_on_drop: true,
        }
    }

    /// Отдать кольцо, **не** закрывая его: запись продолжит другой
    /// производитель (например, `prof-fast` после установки профайлера),
    /// который прочитает голову и счётчик потерь из памяти кольца.
    #[must_use]
    pub fn into_ring(mut self) -> Arc<ThreadRing> {
        self.close_on_drop = false;
        Arc::clone(&self.ring)
    }

    /// Кольцо.
    #[inline]
    #[must_use]
    pub fn ring(&self) -> &Arc<ThreadRing> {
        &self.ring
    }

    /// Запись из двух слов — горячий путь зон. `false` — места нет.
    #[inline(always)]
    pub fn try_push2(&mut self, w0: u64, w1: u64) -> bool {
        let head = self.head;
        if head.wrapping_sub(self.cached_tail) + 2 > self.cap && !self.refresh(2) {
            return false;
        }
        let at = head as usize;
        self.ring.slot(at).store(w0, Ordering::Relaxed);
        self.ring
            .slot(at.wrapping_add(1))
            .store(w1, Ordering::Relaxed);
        self.head = head + 2;
        self.ring.head().store(self.head, Ordering::Release);
        true
    }

    /// Гарантировать `words` свободных слов. `false` — места нет.
    #[inline]
    pub fn reserve(&mut self, words: usize) -> bool {
        let need = words as u64;
        self.head.wrapping_sub(self.cached_tail) + need <= self.cap || self.refresh(need)
    }

    #[cold]
    #[inline(never)]
    fn refresh(&mut self, need: u64) -> bool {
        self.cached_tail = self.ring.tail().load(Ordering::Acquire);
        self.head.wrapping_sub(self.cached_tail) + need <= self.cap
    }

    /// Записать слово `offset` от текущей головы (после [`RingWriter::reserve`]).
    #[inline]
    pub fn put(&self, offset: usize, word: u64) {
        let at = (self.head as usize).wrapping_add(offset);
        self.ring.slot(at).store(word, Ordering::Relaxed);
    }

    /// Опубликовать `words` записанных слов.
    #[inline]
    pub fn publish(&mut self, words: usize) {
        self.head += words as u64;
        self.ring.head().store(self.head, Ordering::Release);
    }

    /// Учесть `n` потерянных событий (счётчик кольца для потребителя).
    #[inline]
    pub fn add_dropped(&mut self, n: u64) {
        self.dropped += n;
        self.ring.mem[DROPPED].store(self.dropped, Ordering::Relaxed);
    }
}

impl Drop for RingWriter {
    fn drop(&mut self) {
        if self.close_on_drop {
            self.ring.close();
        }
    }
}

impl fmt::Debug for RingWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingWriter")
            .field("head", &self.head)
            .field("cached_tail", &self.cached_tail)
            .field("cap", &self.cap)
            .finish()
    }
}

/// Сторона потребителя. Одна на кольцо.
#[derive(Debug)]
pub struct RingReader {
    ring: Arc<ThreadRing>,
    tail: u64,
}

impl RingReader {
    /// Читатель кольца.
    #[must_use]
    pub fn new(ring: Arc<ThreadRing>) -> Self {
        let tail = ring.tail().load(Ordering::Acquire);
        Self { ring, tail }
    }

    /// Кольцо.
    #[inline]
    #[must_use]
    pub fn ring(&self) -> &Arc<ThreadRing> {
        &self.ring
    }

    /// Опубликованные и ещё не прочитанные слова.
    #[must_use]
    pub fn view(&self) -> RingView<'_> {
        let head = self.ring.head().load(Ordering::Acquire);
        let len = usize::try_from(head.wrapping_sub(self.tail))
            .unwrap_or(usize::MAX)
            .min(self.ring.capacity());
        RingView {
            ring: &self.ring,
            base: self.tail as usize,
            len,
        }
    }

    /// Вернуть производителю `words` прочитанных слов.
    pub fn consume(&mut self, words: usize) {
        self.tail += words as u64;
        self.ring.tail().store(self.tail, Ordering::Release);
    }

    /// Всё опубликованное прочитано.
    #[must_use]
    pub fn is_drained(&self) -> bool {
        self.ring.head().load(Ordering::Acquire) == self.tail
    }
}

/// Окно опубликованных слов кольца (индексы с нуля).
#[derive(Clone, Copy)]
pub struct RingView<'a> {
    ring: &'a ThreadRing,
    base: usize,
    len: usize,
}

impl Words for RingView<'_> {
    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn at(&self, i: usize) -> u64 {
        self.ring
            .slot(self.base.wrapping_add(i))
            .load(Ordering::Relaxed)
    }
}

impl fmt::Debug for RingView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingView").field("len", &self.len).finish()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn wraps_around_and_reports_full() {
        let ring = Arc::new(ThreadRing::new(MIN_RING_WORDS));
        let mut w = RingWriter::new(Arc::clone(&ring));
        let mut r = RingReader::new(Arc::clone(&ring));
        let cap = ring.capacity() as u64;
        for i in 0..cap / 2 {
            assert!(w.try_push2(i, i));
        }
        assert!(!w.try_push2(0, 0), "кольцо полно");
        let view = r.view();
        assert_eq!(view.len(), cap as usize);
        assert_eq!(view.at(2), 1);
        r.consume(4);
        assert!(w.try_push2(77, 78), "место вернулось");
        let view = r.view();
        assert_eq!(view.at(view.len() - 2), 77);
        r.consume(view.len());
        assert!(r.is_drained());
        drop(w);
        assert!(ring.is_closed());
    }

    #[test]
    fn budget_halves_then_overcommits_the_minimum() {
        let budget = Arc::new(Budget::new(MIN_RING_WORDS * 8 * 3));
        let a = ThreadRing::with_budget(&budget, MIN_RING_WORDS * 4, MIN_RING_WORDS);
        assert_eq!(a.capacity(), MIN_RING_WORDS * 2);
        let b = ThreadRing::with_budget(&budget, MIN_RING_WORDS * 4, MIN_RING_WORDS);
        assert_eq!(b.capacity(), MIN_RING_WORDS);
        let c = ThreadRing::with_budget(&budget, MIN_RING_WORDS * 4, MIN_RING_WORDS);
        assert_eq!(c.capacity(), MIN_RING_WORDS, "минимум — всегда");
        assert_eq!(budget.overcommitted(), 1);
        drop((a, b, c));
        assert_eq!(budget.used(), 0);
    }

    /// Производитель `prof-fast` пишет в ту же память, читатель prof-core
    /// видит его записи, `drop` производителя закрывает кольцо.
    #[cfg(feature = "fast")]
    #[test]
    fn fast_producer_shares_the_memory_and_protocol() {
        let ring = Arc::new(ThreadRing::new(MIN_RING_WORDS));
        let mut r = RingReader::new(Arc::clone(&ring));
        let mut p = ring.fast_producer().expect("раскладка подходит");
        assert_eq!(p.capacity(), ring.capacity());
        assert!(p.try_push2(5, 6));
        p.add_dropped(2);
        let view = r.view();
        assert_eq!((view.len(), view.at(0), view.at(1)), (2, 5, 6));
        r.consume(2);
        assert_eq!(ring.dropped(), 2);
        drop(p);
        assert!(ring.is_closed() && r.is_drained());
    }
}
