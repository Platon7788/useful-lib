//! Кадры, графики и счётчики.
//!
//! Набор кадров и ряд — ячейка «своё или общее со снимком»
//! ([`CowCell`]), как у дорожек: снимок истории
//! ([`super::Capture::snapshot`]) делает данные общими без копии; набор
//! или ряд, в который с прошлого снимка ничего не пришло, не копируется
//! вовсе, а у остальных первое событие после снимка копирует только
//! открытые части кусочных хранилищ (≤ 64 точек или отметок). Дальше
//! приём пишет в свою часть напрямую — одна проверка на публикацию, а не
//! `Arc::make_mut` на каждое событие.

use std::ops::Range;

use crate::location::LocationId;

use super::TimeRange;
use super::chunked::{ChunkSlice, ChunkedVec};
use super::cow::CowCell;

/// Набор кадров одного колсайта.
///
/// * **Непрерывный** (`profile_frame!` / `FrameMark`): кадр `i` —
///   `[marks[i], marks[i + 1])`.
/// * **Разрывный** (`frame_start!`/`frame_end!`, `FrameStart`/`FrameEnd`):
///   кадр `i` — `[start_i, end_i)`, между кадрами бывают паузы. Кадры
///   набора не перекрываются.
///
/// Вид набора задаёт первое событие; события другого вида для того же
/// набора игнорируются.
#[derive(Clone, Debug)]
pub struct FrameSet {
    data: CowCell<FrameData>,
}

#[derive(Clone, Debug, Default)]
struct FrameData {
    location: LocationId,
    discontinuous: bool,
    marks: ChunkedVec<u64>,
    /// Поток, записавший отметку (параллельно `marks`).
    mark_threads: ChunkedVec<u32>,
    spans: ChunkedVec<(u64, u64)>,
    /// Поток, записавший начало кадра (параллельно `spans`).
    span_threads: ChunkedVec<u32>,
    /// Начатый и ещё не законченный разрывный кадр: `(начало, поток)`.
    open: Option<(u64, u32)>,
    /// Кадров удалено с начала (для стабильных номеров кадров).
    first_index: u64,
}

impl FrameSet {
    pub(crate) fn new(location: LocationId, discontinuous: bool) -> Self {
        Self {
            data: CowCell::Own(FrameData {
                location,
                discontinuous,
                ..FrameData::default()
            }),
        }
    }

    /// На запись: общие со снимком данные становятся своими (копия
    /// открытых частей, только если снимок ещё жив) — одна проверка на
    /// публикацию.
    #[inline]
    fn data_mut(&mut self) -> &mut FrameData {
        self.data.get_mut()
    }

    /// Сделать данные общими без копии (перед снимком).
    pub(crate) fn share(&mut self) {
        self.data.share();
    }

    pub(crate) fn push_mark(&mut self, t: u64, thread: u32) {
        if self.data.discontinuous {
            return;
        }
        let d = self.data_mut();
        // Отметка из прошлого (другой поток слит позже) — по месту.
        let at = match d.marks.last() {
            Some(&last) if t < last => d.marks.view().partition_point(|&m| m <= t),
            _ => d.marks.len(),
        };
        d.marks.insert(at, t);
        d.mark_threads.insert(at, thread);
    }

    pub(crate) fn push_start(&mut self, t: u64, thread: u32) {
        if !self.data.discontinuous {
            return;
        }
        let d = self.data_mut();
        // Начало поверх незакрытого кадра закрывает его.
        if let Some((start, th)) = d.open.take() {
            d.push_span(start, t.max(start), th);
        }
        d.open = Some((t, thread));
    }

    pub(crate) fn push_end(&mut self, t: u64) {
        if !self.data.discontinuous || self.data.open.is_none() {
            return;
        }
        let d = self.data_mut();
        if let Some((start, thread)) = d.open.take() {
            d.push_span(start, t.max(start), thread);
        }
    }

    /// Колсайт набора.
    #[inline]
    #[must_use]
    pub fn location(&self) -> LocationId {
        self.data.location
    }

    /// Разрывный набор (`FrameStart`/`FrameEnd`).
    #[inline]
    #[must_use]
    pub fn is_discontinuous(&self) -> bool {
        self.data.discontinuous
    }

    /// Отметки непрерывного набора по времени (у разрывного — пусто); вид
    /// на кусочное хранилище.
    #[inline]
    #[must_use]
    pub fn marks(&self) -> ChunkSlice<'_, u64> {
        self.data.marks.view()
    }

    /// Кадры разрывного набора `(начало, конец)` (у непрерывного — пусто);
    /// вид на кусочное хранилище.
    #[inline]
    #[must_use]
    pub fn spans(&self) -> ChunkSlice<'_, (u64, u64)> {
        self.data.spans.view()
    }

    /// Начало незаконченного разрывного кадра.
    #[inline]
    #[must_use]
    pub fn open_frame(&self) -> Option<u64> {
        self.data.open.map(|(t, _)| t)
    }

    /// Завершённых кадров.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        if self.data.discontinuous {
            self.data.spans.len()
        } else {
            self.data.marks.len().saturating_sub(1)
        }
    }

    /// Нет ни одного завершённого кадра.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Номер кадра `i` с начала записи (не сдвигается при удалении старых).
    #[inline]
    #[must_use]
    pub fn frame_number(&self, i: usize) -> u64 {
        self.data.first_index + i as u64
    }

    /// Окно кадра `i`.
    #[must_use]
    pub fn frame(&self, i: usize) -> Option<TimeRange> {
        if self.data.discontinuous {
            let &(start, end) = self.data.spans.get(i)?;
            return Some(TimeRange::new(start, end));
        }
        let start = *self.data.marks.get(i)?;
        let end = *self.data.marks.get(i + 1)?;
        Some(TimeRange::new(start, end))
    }

    /// Поток, записавший кадр `i` (отметку начала или `FrameStart`).
    #[must_use]
    pub fn frame_thread(&self, i: usize) -> Option<u32> {
        if self.data.discontinuous {
            self.data.span_threads.get(i).copied()
        } else {
            self.data.mark_threads.get(i).copied()
        }
    }

    /// Длительность кадра `i`.
    #[must_use]
    pub fn duration(&self, i: usize) -> Option<u64> {
        self.frame(i).map(|r| r.end_ns - r.start_ns)
    }

    /// Длительности всех кадров по порядку.
    #[must_use]
    pub fn durations(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        (0..self.len()).map(|i| self.duration(i).unwrap_or(0))
    }

    /// Кадр, содержащий момент `t`.
    #[must_use]
    pub fn index_at(&self, t: u64) -> Option<usize> {
        if self.data.discontinuous {
            let spans = self.spans();
            let i = spans.partition_point(|s| s.0 <= t).checked_sub(1)?;
            let (start, end) = spans[i];
            return (t < end || start == t).then_some(i);
        }
        let marks = self.marks();
        let i = marks.partition_point(|&m| m <= t).checked_sub(1)?;
        (i + 1 < marks.len()).then_some(i)
    }

    /// Кадры, пересекающие окно.
    #[must_use]
    pub fn range_in(&self, range: TimeRange) -> Range<usize> {
        if self.is_empty() || range.is_empty() {
            return 0..0;
        }
        if self.data.discontinuous {
            let spans = self.spans();
            // Кадры не перекрываются: концы тоже отсортированы.
            let from = spans.partition_point(|s| s.1 <= range.start_ns);
            let to = spans.partition_point(|s| s.0 < range.end_ns);
            return from..to.max(from);
        }
        let marks = self.marks();
        // Кадр i пересекает окно, если marks[i+1] > start и marks[i] < end.
        let from = marks.tail(1).partition_point(|&m| m <= range.start_ns);
        let to = marks.partition_point(|&m| m < range.end_ns).min(self.len());
        from..to.max(from)
    }

    /// Индексы `k` самых длинных кадров, по убыванию длительности.
    #[must_use]
    pub fn worst(&self, k: usize) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..self.len()).collect();
        let key = |i: &usize| std::cmp::Reverse(self.duration(*i).unwrap_or(0));
        if k < idx.len() {
            idx.select_nth_unstable_by_key(k, key);
            idx.truncate(k);
        }
        idx.sort_by_key(key);
        idx
    }

    /// События набора с потоками: `(время, поток, вид)`, вид 0 — отметка,
    /// 1 — начало, 2 — конец (для сохранения в поток).
    pub(crate) fn events(&self) -> Vec<(u64, u32, u8)> {
        let d = &*self.data;
        let mut out = Vec::with_capacity(d.marks.len() + d.spans.len() * 2 + 1);
        for (&t, &th) in d.marks.view().iter().zip(d.mark_threads.view()) {
            out.push((t, th, 0));
        }
        for (&(a, b), &th) in d.spans.view().iter().zip(d.span_threads.view()) {
            out.push((a, th, 1));
            out.push((b, th, 2));
        }
        if let Some((t, th)) = d.open {
            out.push((t, th, 1));
        }
        out
    }

    pub(crate) fn retain_since(&mut self, cut: u64) {
        if self.data.discontinuous {
            let k = self.spans().partition_point(|s| s.1 < cut);
            if k > 0 {
                let d = self.data_mut();
                d.spans.drain_front(k);
                d.span_threads.drain_front(k);
                d.first_index += k as u64;
            }
            return;
        }
        // Оставляем отметку перед срезом: кадр, пересекающий срез, цел.
        let k = self.marks().partition_point(|&m| m < cut).saturating_sub(1);
        if k > 0 {
            let d = self.data_mut();
            d.marks.drain_front(k);
            d.mark_threads.drain_front(k);
            d.first_index += k as u64;
        }
    }

    /// Оценка занятой кучи, байт.
    pub(crate) fn heap_bytes(&self) -> usize {
        let d = &*self.data;
        d.marks.heap_bytes()
            + d.mark_threads.heap_bytes()
            + d.spans.heap_bytes()
            + d.span_threads.heap_bytes()
    }

    /// Те же данные, что у `other` (снимок их не копировал) — для тестов.
    #[cfg(test)]
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        self.data.same_as(&other.data)
    }
}

impl FrameData {
    fn push_span(&mut self, start: u64, end: u64, thread: u32) {
        let at = match self.spans.last() {
            Some(&(last, _)) if start < last => self.spans.view().partition_point(|s| s.0 <= start),
            _ => self.spans.len(),
        };
        self.spans.insert(at, (start, end));
        self.span_threads.insert(at, thread);
    }
}

/// Вид ряда.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SeriesKind {
    /// График (`profile_plot!`).
    Plot,
    /// Монотонный счётчик (`profile_counter!`), значение накопленное.
    Counter,
}

/// Ряд значений одного колсайта.
#[derive(Clone, Debug)]
pub struct Series {
    data: CowCell<SeriesData>,
}

#[derive(Clone, Debug)]
struct SeriesData {
    location: LocationId,
    kind: SeriesKind,
    points: ChunkedVec<(u64, f64)>,
    /// Поток, записавший точку (параллельно `points`).
    threads: ChunkedVec<u32>,
    min: f64,
    max: f64,
    /// Сумма приростов счётчика.
    total: f64,
    /// Накопленное значение перед первой хранимой точкой (после удаления
    /// старых точек счётчик продолжает с того же уровня).
    total_before_first: f64,
}

impl Default for SeriesData {
    fn default() -> Self {
        Self {
            location: LocationId::NONE,
            kind: SeriesKind::Plot,
            total: 0.0,
            total_before_first: 0.0,
            points: ChunkedVec::default(),
            threads: ChunkedVec::default(),
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }
}

impl Series {
    pub(crate) fn new(location: LocationId, kind: SeriesKind) -> Self {
        Self {
            data: CowCell::Own(SeriesData {
                location,
                kind,
                ..SeriesData::default()
            }),
        }
    }

    /// Сделать данные общими без копии (перед снимком).
    pub(crate) fn share(&mut self) {
        self.data.share();
    }

    pub(crate) fn push(&mut self, t: u64, v: f64, thread: u32) {
        let d = self.data.get_mut();
        if d.kind == SeriesKind::Counter {
            d.push_delta(t, if v.is_finite() { v } else { 0.0 }, thread);
            return;
        }
        if v.is_finite() {
            d.min = d.min.min(v);
            d.max = d.max.max(v);
        }
        let at = match d.points.last() {
            Some(&(last, _)) if t < last => d.points.view().partition_point(|p| p.0 <= t),
            _ => d.points.len(),
        };
        d.points.insert(at, (t, v));
        d.threads.insert(at, thread);
    }

    /// Колсайт.
    #[inline]
    #[must_use]
    pub fn location(&self) -> LocationId {
        self.data.location
    }

    /// Вид.
    #[inline]
    #[must_use]
    pub fn kind(&self) -> SeriesKind {
        self.data.kind
    }

    /// Точки `(время, значение)` по времени; вид на кусочное хранилище.
    #[inline]
    #[must_use]
    pub fn points(&self) -> ChunkSlice<'_, (u64, f64)> {
        self.data.points.view()
    }

    /// Поток ОС, записавший точку `i` (`stream_id`).
    #[inline]
    #[must_use]
    pub fn thread_of(&self, i: usize) -> Option<u32> {
        self.data.threads.get(i).copied()
    }

    /// Точки в окне плюс по одной соседней с каждой стороны (чтобы линия
    /// доходила до краёв).
    #[must_use]
    pub fn points_in(&self, range: TimeRange) -> ChunkSlice<'_, (u64, f64)> {
        let points = self.points();
        let from = points
            .partition_point(|p| p.0 < range.start_ns)
            .saturating_sub(1);
        let to = (points.partition_point(|p| p.0 < range.end_ns) + 1).min(points.len());
        points.slice(from..to.max(from))
    }

    /// Диапазон конечных значений за всю историю, `None` — нет точек.
    #[must_use]
    pub fn value_range(&self) -> Option<(f64, f64)> {
        let d = &*self.data;
        (d.min <= d.max).then_some((d.min, d.max))
    }

    pub(crate) fn retain_since(&mut self, cut: u64) {
        let k = self
            .points()
            .partition_point(|p| p.0 < cut)
            .saturating_sub(1);
        if k > 0 {
            let d = self.data.get_mut();
            d.total_before_first = d.points.get(k - 1).map_or(d.total_before_first, |p| p.1);
            d.points.drain_front(k);
            d.threads.drain_front(k);
        }
    }

    /// Прирост точки `i` счётчика (для экспорта); для графика — значение.
    #[must_use]
    pub fn delta(&self, i: usize) -> f64 {
        let d = &*self.data;
        let v = d.points.get(i).map_or(0.0, |p| p.1);
        if d.kind == SeriesKind::Counter {
            v - i
                .checked_sub(1)
                .and_then(|j| d.points.get(j))
                .map_or(d.total_before_first, |p| p.1)
        } else {
            v
        }
    }

    /// Оценка занятой кучи, байт.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.data.points.heap_bytes() + self.data.threads.heap_bytes()
    }

    /// Те же данные, что у `other` (снимок их не копировал) — для тестов.
    #[cfg(test)]
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        self.data.same_as(&other.data)
    }
}

impl SeriesData {
    /// Прирост счётчика: точки хранят накопленное значение. Прирост из
    /// прошлого (другой поток слит позже) сдвигает все последующие точки
    /// (обычно их немного — копируется только их кусок).
    fn push_delta(&mut self, t: u64, delta: f64, thread: u32) {
        let at = match self.points.last() {
            Some(&(last, _)) if t < last => self.points.view().partition_point(|p| p.0 <= t),
            _ => self.points.len(),
        };
        let before = at
            .checked_sub(1)
            .and_then(|i| self.points.get(i))
            .map_or(self.total_before_first, |p| p.1);
        let v = before + delta;
        self.points.insert(at, (t, v));
        self.threads.insert(at, thread);
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        let (mut min, mut max) = (self.min, self.max);
        self.points.update_while(at + 1, |_, &(pt, pv)| {
            let v = pv + delta;
            min = min.min(v);
            max = max.max(v);
            Some((pt, v))
        });
        self.min = min;
        self.max = max;
        self.total += delta;
    }
}
