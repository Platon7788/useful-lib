//! Кадры, графики и счётчики.

use std::ops::Range;

use crate::location::LocationId;

use super::TimeRange;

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
    pub(crate) location: LocationId,
    pub(crate) discontinuous: bool,
    pub(crate) marks: Vec<u64>,
    /// Поток, записавший отметку (параллельно `marks`).
    pub(crate) mark_threads: Vec<u32>,
    pub(crate) spans: Vec<(u64, u64)>,
    /// Поток, записавший начало кадра (параллельно `spans`).
    pub(crate) span_threads: Vec<u32>,
    /// Начатый и ещё не законченный разрывный кадр: `(начало, поток)`.
    pub(crate) open: Option<(u64, u32)>,
    /// Кадров удалено с начала (для стабильных номеров кадров).
    pub(crate) first_index: u64,
}

impl FrameSet {
    pub(crate) fn new(location: LocationId, discontinuous: bool) -> Self {
        Self {
            location,
            discontinuous,
            marks: Vec::new(),
            mark_threads: Vec::new(),
            spans: Vec::new(),
            span_threads: Vec::new(),
            open: None,
            first_index: 0,
        }
    }

    pub(crate) fn push_mark(&mut self, t: u64, thread: u32) {
        if self.discontinuous {
            return;
        }
        match self.marks.last() {
            Some(&last) if t < last => {
                let at = self.marks.partition_point(|&m| m <= t);
                self.marks.insert(at, t);
                self.mark_threads.insert(at, thread);
            }
            _ => {
                self.marks.push(t);
                self.mark_threads.push(thread);
            }
        }
    }

    pub(crate) fn push_start(&mut self, t: u64, thread: u32) {
        if !self.discontinuous {
            return;
        }
        // Начало поверх незакрытого кадра закрывает его.
        if let Some((start, th)) = self.open.take() {
            self.push_span(start, t.max(start), th);
        }
        self.open = Some((t, thread));
    }

    pub(crate) fn push_end(&mut self, t: u64) {
        if !self.discontinuous {
            return;
        }
        if let Some((start, thread)) = self.open.take() {
            self.push_span(start, t.max(start), thread);
        }
    }

    fn push_span(&mut self, start: u64, end: u64, thread: u32) {
        match self.spans.last() {
            Some(&(last, _)) if start < last => {
                let at = self.spans.partition_point(|s| s.0 <= start);
                self.spans.insert(at, (start, end));
                self.span_threads.insert(at, thread);
            }
            _ => {
                self.spans.push((start, end));
                self.span_threads.push(thread);
            }
        }
    }

    /// Колсайт набора.
    #[inline]
    #[must_use]
    pub fn location(&self) -> LocationId {
        self.location
    }

    /// Разрывный набор (`FrameStart`/`FrameEnd`).
    #[inline]
    #[must_use]
    pub fn is_discontinuous(&self) -> bool {
        self.discontinuous
    }

    /// Отметки непрерывного набора по времени (у разрывного — пусто).
    #[inline]
    #[must_use]
    pub fn marks(&self) -> &[u64] {
        &self.marks
    }

    /// Кадры разрывного набора `(начало, конец)` (у непрерывного — пусто).
    #[inline]
    #[must_use]
    pub fn spans(&self) -> &[(u64, u64)] {
        &self.spans
    }

    /// Начало незаконченного разрывного кадра.
    #[inline]
    #[must_use]
    pub fn open_frame(&self) -> Option<u64> {
        self.open.map(|(t, _)| t)
    }

    /// Завершённых кадров.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        if self.discontinuous {
            self.spans.len()
        } else {
            self.marks.len().saturating_sub(1)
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
        self.first_index + i as u64
    }

    /// Окно кадра `i`.
    #[must_use]
    pub fn frame(&self, i: usize) -> Option<TimeRange> {
        if self.discontinuous {
            let &(start, end) = self.spans.get(i)?;
            return Some(TimeRange::new(start, end));
        }
        let start = *self.marks.get(i)?;
        let end = *self.marks.get(i + 1)?;
        Some(TimeRange::new(start, end))
    }

    /// Поток, записавший кадр `i` (отметку начала или `FrameStart`).
    #[must_use]
    pub fn frame_thread(&self, i: usize) -> Option<u32> {
        if self.discontinuous {
            self.span_threads.get(i).copied()
        } else {
            self.mark_threads.get(i).copied()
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
        if self.discontinuous {
            let i = self.spans.partition_point(|s| s.0 <= t).checked_sub(1)?;
            let (start, end) = self.spans[i];
            return (t < end || start == t).then_some(i);
        }
        let i = self.marks.partition_point(|&m| m <= t).checked_sub(1)?;
        (i + 1 < self.marks.len()).then_some(i)
    }

    /// Кадры, пересекающие окно.
    #[must_use]
    pub fn range_in(&self, range: TimeRange) -> Range<usize> {
        if self.is_empty() || range.is_empty() {
            return 0..0;
        }
        if self.discontinuous {
            // Кадры не перекрываются: концы тоже отсортированы.
            let from = self.spans.partition_point(|s| s.1 <= range.start_ns);
            let to = self.spans.partition_point(|s| s.0 < range.end_ns);
            return from..to.max(from);
        }
        // Кадр i пересекает окно, если marks[i+1] > start и marks[i] < end.
        let from = self.marks[1..].partition_point(|&m| m <= range.start_ns);
        let to = self
            .marks
            .partition_point(|&m| m < range.end_ns)
            .min(self.len());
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
        let mut out = Vec::with_capacity(self.marks.len() + self.spans.len() * 2 + 1);
        for (&t, &th) in self.marks.iter().zip(&self.mark_threads) {
            out.push((t, th, 0));
        }
        for (&(a, b), &th) in self.spans.iter().zip(&self.span_threads) {
            out.push((a, th, 1));
            out.push((b, th, 2));
        }
        if let Some((t, th)) = self.open {
            out.push((t, th, 1));
        }
        out
    }

    pub(crate) fn retain_since(&mut self, cut: u64) {
        if self.discontinuous {
            let k = self.spans.partition_point(|s| s.1 < cut);
            if k > 0 {
                self.spans.drain(..k);
                self.span_threads.drain(..k);
                self.first_index += k as u64;
            }
            return;
        }
        // Оставляем отметку перед срезом: кадр, пересекающий срез, цел.
        let k = self.marks.partition_point(|&m| m < cut).saturating_sub(1);
        if k > 0 {
            self.marks.drain(..k);
            self.mark_threads.drain(..k);
            self.first_index += k as u64;
        }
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
    pub(crate) location: LocationId,
    pub(crate) kind: SeriesKind,
    pub(crate) points: Vec<(u64, f64)>,
    /// Поток, записавший точку (параллельно `points`).
    pub(crate) threads: Vec<u32>,
    pub(crate) min: f64,
    pub(crate) max: f64,
    /// Сумма приростов счётчика.
    pub(crate) total: f64,
    /// Накопленное значение перед первой хранимой точкой (после удаления
    /// старых точек счётчик продолжает с того же уровня).
    pub(crate) total_before_first: f64,
}

impl Series {
    pub(crate) fn new(location: LocationId, kind: SeriesKind) -> Self {
        Self {
            location,
            kind,
            total: 0.0,
            total_before_first: 0.0,
            points: Vec::new(),
            threads: Vec::new(),
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }

    pub(crate) fn push(&mut self, t: u64, v: f64, thread: u32) {
        if self.kind == SeriesKind::Counter {
            self.push_delta(t, if v.is_finite() { v } else { 0.0 }, thread);
            return;
        }
        if v.is_finite() {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
        match self.points.last() {
            Some(&(last, _)) if t < last => {
                let at = self.points.partition_point(|p| p.0 <= t);
                self.points.insert(at, (t, v));
                self.threads.insert(at, thread);
            }
            _ => {
                self.points.push((t, v));
                self.threads.push(thread);
            }
        }
    }

    /// Прирост счётчика: точки хранят накопленное значение. Прирост из
    /// прошлого (другой поток слит позже) сдвигает все последующие точки.
    fn push_delta(&mut self, t: u64, delta: f64, thread: u32) {
        let at = match self.points.last() {
            Some(&(last, _)) if t < last => self.points.partition_point(|p| p.0 <= t),
            _ => self.points.len(),
        };
        let before = at
            .checked_sub(1)
            .map_or(self.total_before_first, |i| self.points[i].1);
        self.points.insert(at, (t, before + delta));
        self.threads.insert(at, thread);
        for p in &mut self.points[at + 1..] {
            p.1 += delta;
        }
        self.total += delta;
        for &(_, v) in &self.points[at..] {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
    }

    /// Колсайт.
    #[inline]
    #[must_use]
    pub fn location(&self) -> LocationId {
        self.location
    }

    /// Вид.
    #[inline]
    #[must_use]
    pub fn kind(&self) -> SeriesKind {
        self.kind
    }

    /// Точки `(время, значение)` по времени.
    #[inline]
    #[must_use]
    pub fn points(&self) -> &[(u64, f64)] {
        &self.points
    }

    /// Поток ОС, записавший точку `i` (`stream_id`).
    #[inline]
    #[must_use]
    pub fn thread_of(&self, i: usize) -> Option<u32> {
        self.threads.get(i).copied()
    }

    /// Точки в окне плюс по одной соседней с каждой стороны (чтобы линия
    /// доходила до краёв).
    #[must_use]
    pub fn points_in(&self, range: TimeRange) -> &[(u64, f64)] {
        let from = self
            .points
            .partition_point(|p| p.0 < range.start_ns)
            .saturating_sub(1);
        let to = (self.points.partition_point(|p| p.0 < range.end_ns) + 1).min(self.points.len());
        &self.points[from..to.max(from)]
    }

    /// Диапазон конечных значений за всю историю, `None` — нет точек.
    #[must_use]
    pub fn value_range(&self) -> Option<(f64, f64)> {
        (self.min <= self.max).then_some((self.min, self.max))
    }

    pub(crate) fn retain_since(&mut self, cut: u64) {
        let k = self.points.partition_point(|p| p.0 < cut).saturating_sub(1);
        if k > 0 {
            self.total_before_first = self.points[k - 1].1;
            self.points.drain(..k);
            self.threads.drain(..k);
        }
    }

    /// Прирост точки `i` счётчика (для экспорта); для графика — значение.
    #[must_use]
    pub fn delta(&self, i: usize) -> f64 {
        let v = self.points.get(i).map_or(0.0, |p| p.1);
        if self.kind == SeriesKind::Counter {
            v - i
                .checked_sub(1)
                .map_or(self.total_before_first, |j| self.points[j].1)
        } else {
            v
        }
    }
}

impl FrameSet {
    /// Оценка занятой кучи, байт.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.marks.capacity() * 8
            + self.mark_threads.capacity() * 4
            + self.spans.capacity() * 16
            + self.span_threads.capacity() * 4
    }
}

impl Series {
    /// Оценка занятой кучи, байт.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.points.capacity() * 16 + self.threads.capacity() * 4
    }
}
