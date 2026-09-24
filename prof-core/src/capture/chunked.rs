//! Кусочный вектор для истории: куски фиксированной ёмкости в очереди.
//!
//! Зачем не `Vec`: история в сотни мегабайт растёт и срезается с начала
//! каждый кадр. У `Vec` рост — перенос всего массива (фриз на время копии
//! сотен мегабайт) и до 2× запаса ёмкости, а `drain(..k)` сдвигает всё
//! оставшееся. Здесь рост — новый кусок, срез начала — сдвиг головы и
//! выброс целых кусков (`O(k / CHUNK)`), запас — не больше одного куска.
//! Цена — индекс через деление на степень двойки и вид [`ChunkSlice`]
//! вместо `&[T]`.
//!
//! Полные куски неизменны и лежат в `Arc<[T]>`: клон хранилища — копия
//! указателей на куски (плюс заполняемый кусок), поэтому
//! [`super::Capture`] клонируется за микросекунды и тяжёлый анализ идёт
//! в фоновом потоке на снимке, пока UI и приём работают с живой историей.
//! Редкие изменения полного куска (закрытие последней зоны, уплотнение
//! текста) — через `Arc::make_mut`: копия куска, только если его держит
//! снимок.

use std::collections::VecDeque;
use std::ops::{Index, Range};
use std::sync::Arc;

/// Элементов в куске (степень двойки).
const CHUNK_BITS: u32 = 12;
const CHUNK: usize = 1 << CHUNK_BITS;
const MASK: usize = CHUNK - 1;

/// Кусочный вектор: `push`, изменение последнего, срез начала.
///
/// Полные куски — в очереди (`Arc<[T]>`, разделяемые снимками),
/// заполняемый — отдельным `Vec` (`tail`): `push` и `last_mut` на горячем
/// пути приёма стоят как у обычного `Vec`.
#[derive(Clone, Debug)]
pub(crate) struct ChunkedVec<T> {
    /// Полные куски (по `CHUNK`).
    chunks: VecDeque<Arc<[T]>>,
    /// Заполняемый кусок (`len < CHUNK`); логически — после `chunks`.
    tail: Vec<T>,
    /// Смещение первого элемента в первом куске (`chunks[0]`, а без
    /// полных кусков — `tail`).
    head: usize,
    len: usize,
}

impl<T> Default for ChunkedVec<T> {
    fn default() -> Self {
        Self {
            chunks: VecDeque::new(),
            tail: Vec::new(),
            head: 0,
            len: 0,
        }
    }
}

impl<T> ChunkedVec<T> {
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(crate) fn push(&mut self, value: T) {
        if self.tail.capacity() == 0 {
            self.tail.reserve_exact(CHUNK);
        }
        self.tail.push(value);
        self.len += 1;
        if self.tail.len() == CHUNK {
            let full = std::mem::take(&mut self.tail);
            self.chunks.push_back(Arc::from(full));
        }
    }

    #[inline]
    fn locate(&self, index: usize) -> (usize, usize) {
        let p = self.head + index;
        (p >> CHUNK_BITS, p & MASK)
    }

    /// Кусок `c` (последний — заполняемый).
    #[inline]
    fn chunk(&self, c: usize) -> &[T] {
        match self.chunks.get(c) {
            Some(chunk) => chunk,
            None => &self.tail,
        }
    }

    #[inline]
    pub(crate) fn get(&self, index: usize) -> Option<&T> {
        if index >= self.len {
            return None;
        }
        let (c, i) = self.locate(index);
        self.chunk(c).get(i)
    }

    #[inline]
    pub(crate) fn last(&self) -> Option<&T> {
        if self.len == 0 {
            return None;
        }
        match self.tail.last() {
            Some(v) => Some(v),
            None => self.chunks.back()?.last(),
        }
    }

    #[inline]
    pub(crate) fn first(&self) -> Option<&T> {
        self.get(0)
    }

    #[inline]
    pub(crate) fn last_mut(&mut self) -> Option<&mut T>
    where
        T: Clone,
    {
        if self.len == 0 {
            return None;
        }
        if self.tail.is_empty() {
            Arc::make_mut(self.chunks.back_mut()?).last_mut()
        } else {
            self.tail.last_mut()
        }
    }

    /// Удалить первые `k` элементов (`k > len` — все).
    pub(crate) fn drain_front(&mut self, k: usize) {
        let k = k.min(self.len);
        if k == self.len {
            self.clear();
            return;
        }
        self.head += k;
        self.len -= k;
        // Полные куски, целиком ушедшие в прошлое, — выбросить. Голова не
        // уходит за `tail`: в нём остаются живые элементы.
        let whole = (self.head >> CHUNK_BITS).min(self.chunks.len());
        self.chunks.drain(..whole);
        self.head -= whole << CHUNK_BITS;
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.tail.clear();
        self.head = 0;
        self.len = 0;
    }

    /// Изменяемый обход по порядку.
    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = &mut T>
    where
        T: Clone,
    {
        let head = self.head;
        let tail_from = if self.chunks.is_empty() { head } else { 0 }.min(self.tail.len());
        self.chunks
            .iter_mut()
            .enumerate()
            .flat_map(move |(c, chunk)| {
                let from = if c == 0 { head } else { 0 };
                Arc::make_mut(chunk)[from..].iter_mut()
            })
            .chain(self.tail[tail_from..].iter_mut())
    }

    /// Вид на все элементы.
    #[inline]
    pub(crate) fn view(&self) -> ChunkSlice<'_, T> {
        ChunkSlice {
            store: Some(self),
            start: 0,
            end: self.len,
        }
    }

    /// Занятая куча, байт (ёмкость кусков, заполняемого и очереди).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.chunks.capacity() * std::mem::size_of::<Arc<[T]>>()
            + (self.chunks.iter().map(|c| c.len()).sum::<usize>() + self.tail.capacity())
                * std::mem::size_of::<T>()
    }
}

/// Вид на отрезок кусочного хранилища истории (зоны глубины — [`Zones`]).
///
/// Как срез: длина, индексация, `get`, `first` / `last`, `iter`,
/// `partition_point`, `slice` — но память не сплошная: элементы лежат
/// кусками по 4096, и `as_slice` нет. Индексация — `O(1)`, обход — по
/// кускам без проверки границ на элемент.
#[derive(Debug)]
pub struct ChunkSlice<'a, T> {
    store: Option<&'a ChunkedVec<T>>,
    start: usize,
    end: usize,
}

impl<T> Clone for ChunkSlice<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for ChunkSlice<'_, T> {}

impl<T> Default for ChunkSlice<'_, T> {
    fn default() -> Self {
        Self {
            store: None,
            start: 0,
            end: 0,
        }
    }
}

/// Зоны одной глубины дорожки ([`crate::Lane::zones`]).
pub type Zones<'a> = ChunkSlice<'a, crate::capture::Zone>;

impl<'a, T> ChunkSlice<'a, T> {
    /// Пустой вид.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            store: None,
            start: 0,
            end: 0,
        }
    }

    /// Число элементов.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.end - self.start
    }

    /// Пусто.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Элемент `index` (от начала вида).
    #[inline]
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&'a T> {
        if index >= self.len() {
            return None;
        }
        self.store?.get(self.start + index)
    }

    /// Первый элемент.
    #[inline]
    #[must_use]
    pub fn first(&self) -> Option<&'a T> {
        self.get(0)
    }

    /// Последний элемент.
    #[inline]
    #[must_use]
    pub fn last(&self) -> Option<&'a T> {
        self.len().checked_sub(1).and_then(|i| self.get(i))
    }

    /// Под-вид `range` (индексы от начала вида).
    ///
    /// # Panics
    ///
    /// Если `range` выходит за вид или `start > end` — как у срезов.
    #[must_use]
    pub fn slice(&self, range: Range<usize>) -> Self {
        assert!(
            range.start <= range.end && range.end <= self.len(),
            "диапазон {range:?} вне вида длины {}",
            self.len()
        );
        Self {
            store: self.store,
            start: self.start + range.start,
            end: self.start + range.end,
        }
    }

    /// Под-вид с `from` до конца (`from` зажимается длиной).
    #[must_use]
    pub fn tail(&self, from: usize) -> Self {
        let from = from.min(self.len());
        self.slice(from..self.len())
    }

    /// Индекс первого элемента, для которого `pred` ложно (элементы
    /// разбиты: сначала все «истина», потом все «ложь») — как
    /// [`slice::partition_point`]. `O(log n)`.
    pub fn partition_point(&self, mut pred: impl FnMut(&T) -> bool) -> usize {
        let Some(store) = self.store else { return 0 };
        let (mut lo, mut hi) = (self.start, self.end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match store.get(mid) {
                Some(v) if pred(v) => lo = mid + 1,
                _ => hi = mid,
            }
        }
        lo - self.start
    }

    /// Обход по порядку: по кускам, как по срезам.
    #[must_use]
    pub fn iter(&self) -> ChunkIter<'a, T> {
        let Some(store) = self.store else {
            return ChunkIter {
                store: None,
                pos: 0,
                end: 0,
                cur: [].iter(),
            };
        };
        ChunkIter {
            store: Some(store),
            pos: self.start,
            end: self.end,
            cur: [].iter(),
        }
    }
}

impl<T> Index<usize> for ChunkSlice<'_, T> {
    type Output = T;

    #[inline]
    fn index(&self, index: usize) -> &T {
        match self.get(index) {
            Some(v) => v,
            None => panic!("индекс {index} вне вида длины {}", self.len()),
        }
    }
}

impl<'a, T> IntoIterator for ChunkSlice<'a, T> {
    type Item = &'a T;
    type IntoIter = ChunkIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &ChunkSlice<'a, T> {
    type Item = &'a T;
    type IntoIter = ChunkIter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Обход [`ChunkSlice`].
#[derive(Debug)]
pub struct ChunkIter<'a, T> {
    store: Option<&'a ChunkedVec<T>>,
    /// Следующий индекс хранилища после `cur`.
    pos: usize,
    end: usize,
    cur: std::slice::Iter<'a, T>,
}

impl<T> Clone for ChunkIter<'_, T> {
    fn clone(&self) -> Self {
        Self {
            store: self.store,
            pos: self.pos,
            end: self.end,
            cur: self.cur.clone(),
        }
    }
}

impl<'a, T> Iterator for ChunkIter<'a, T> {
    type Item = &'a T;

    #[inline]
    fn next(&mut self) -> Option<&'a T> {
        if let Some(v) = self.cur.next() {
            return Some(v);
        }
        let store = self.store?;
        if self.pos >= self.end {
            return None;
        }
        let (c, i) = store.locate(self.pos);
        let chunk = store.chunk(c);
        let take = chunk.len().checked_sub(i)?.min(self.end - self.pos);
        self.cur = chunk[i..i + take].iter();
        self.pos += take;
        self.cur.next()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.cur.len() + (self.end - self.pos);
        (n, Some(n))
    }
}

impl<T> ExactSizeIterator for ChunkIter<'_, T> {}

impl<T> std::iter::FusedIterator for ChunkIter<'_, T> {}

impl<T> DoubleEndedIterator for ChunkIter<'_, T> {
    fn next_back(&mut self) -> Option<Self::Item> {
        // Хвост ещё не подгружен в `cur` — берём с конца хранилища.
        if self.pos < self.end {
            let store = self.store?;
            self.end -= 1;
            return store.get(self.end);
        }
        self.cur.next_back()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn behaves_like_a_vec_across_chunks_and_front_drains() {
        let mut c = ChunkedVec::default();
        let mut v = Vec::new();
        let n = CHUNK * 3 + 17;
        for i in 0..n {
            c.push(i);
            v.push(i);
        }
        let check = |c: &ChunkedVec<usize>, v: &[usize]| {
            assert_eq!(c.len(), v.len());
            let s = c.view();
            assert_eq!(s.iter().copied().collect::<Vec<_>>(), v);
            assert_eq!(
                s.iter().rev().copied().collect::<Vec<_>>(),
                v.iter().rev().copied().collect::<Vec<_>>()
            );
            assert_eq!(s.first(), v.first());
            assert_eq!(s.last(), v.last());
            for probe in [
                0,
                1,
                CHUNK - 1,
                CHUNK,
                CHUNK + 1,
                v.len() / 2,
                v.len().saturating_sub(1),
            ] {
                assert_eq!(s.get(probe), v.get(probe), "get {probe}");
                let t = v.get(probe).copied().unwrap_or(usize::MAX);
                assert_eq!(s.partition_point(|&x| x < t), v.partition_point(|&x| x < t));
            }
            if v.len() > 10 {
                let (a, b) = (3, v.len() - 5);
                let sub = s.slice(a..b);
                assert_eq!(sub.len(), b - a);
                assert_eq!(sub.iter().copied().collect::<Vec<_>>(), v[a..b]);
                assert_eq!(sub.iter().len(), b - a);
                let t = v[a + (b - a) / 2];
                assert_eq!(
                    sub.partition_point(|&x| x < t),
                    v[a..b].partition_point(|&x| x < t)
                );
                assert_eq!(sub.tail(7).iter().copied().collect::<Vec<_>>(), v[a + 7..b]);
            }
        };
        check(&c, &v);
        for k in [5, CHUNK - 5, 1, CHUNK * 2, 3] {
            c.drain_front(k);
            v.drain(..k);
            check(&c, &v);
            for i in 0..CHUNK / 2 {
                c.push(n + i);
                v.push(n + i);
            }
            check(&c, &v);
        }
        *c.last_mut().unwrap() = 999_999;
        *v.last_mut().unwrap() = 999_999;
        check(&c, &v);
        for x in c.iter_mut() {
            *x += 1;
        }
        for x in &mut v {
            *x += 1;
        }
        check(&c, &v);
        // Запас ёмкости — не больше куска и очереди.
        assert!(c.heap_bytes() <= (c.len() + 2 * CHUNK) * std::mem::size_of::<usize>() + 1024);
        c.drain_front(usize::MAX);
        v.clear();
        check(&c, &v);
        assert_eq!(
            c.heap_bytes(),
            c.chunks.capacity() * std::mem::size_of::<Arc<[usize]>>()
                + c.tail.capacity() * std::mem::size_of::<usize>()
        );
        let empty: ChunkSlice<'_, usize> = ChunkSlice::empty();
        assert!(empty.is_empty() && empty.iter().next().is_none());
        assert_eq!(empty.partition_point(|_| true), 0);
    }

    #[test]
    fn drop_of_front_chunks_does_not_copy_the_rest() {
        let mut c = ChunkedVec::default();
        for i in 0..CHUNK * 4 {
            c.push(i);
        }
        let last_chunk_ptr = c.chunks.back().unwrap().as_ptr();
        c.drain_front(CHUNK * 2 + 10);
        assert_eq!(c.chunks.len(), 2, "целые куски выброшены (полных было 4)");
        assert_eq!(
            c.chunks.back().unwrap().as_ptr(),
            last_chunk_ptr,
            "остальное не перенесено"
        );
        assert_eq!(c.first(), Some(&(CHUNK * 2 + 10)));
    }

    #[test]
    fn clone_shares_full_chunks_and_copies_on_write() {
        let mut c = ChunkedVec::default();
        for i in 0..CHUNK * 3 {
            c.push(i);
        }
        assert!(c.tail.is_empty(), "все куски полные");
        let snap = c.clone();
        for (a, b) in c.chunks.iter().zip(&snap.chunks) {
            assert!(Arc::ptr_eq(a, b), "клон разделяет полные куски");
        }
        // Изменение последнего элемента полного куска — копия только его.
        *c.last_mut().unwrap() = usize::MAX;
        assert_eq!(snap.last(), Some(&(CHUNK * 3 - 1)), "снимок не изменился");
        assert_eq!(c.last(), Some(&usize::MAX));
        assert!(Arc::ptr_eq(&c.chunks[0], &snap.chunks[0]));
        assert!(!Arc::ptr_eq(&c.chunks[2], &snap.chunks[2]));
        // Без снимка — изменение на месте.
        drop(snap);
        let p = c.chunks[2].as_ptr();
        *c.last_mut().unwrap() = 7;
        assert_eq!(c.chunks[2].as_ptr(), p);
    }
}
