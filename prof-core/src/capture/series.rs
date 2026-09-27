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
use super::chunked::{ChunkCursor, ChunkSlice, ChunkedVec};
use super::cow::CowCell;
use super::minmax::MinMaxPyramid;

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

/// Корзина огибающей графика или счётчика ([`Series::envelope_into`]).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct SeriesBucket {
    /// Начало корзины сетки, нс (кратно ширине корзины).
    pub start_ns: u64,
    /// Конец корзины, нс (исключительно).
    pub end_ns: u64,
    /// Точек в корзине (≥ 1).
    pub count: u64,
    /// Первая точка корзины `(время, значение)`.
    pub first: (u64, f64),
    /// Последняя точка корзины.
    pub last: (u64, f64),
    /// Наименьшее конечное значение (`NaN` — конечных нет).
    pub min: f64,
    /// Наибольшее конечное значение (`NaN` — конечных нет).
    pub max: f64,
}

/// Ширина корзины огибающей ([`Series::envelope_into`],
/// [`super::MemSeries::envelope_aligned_into`]) окна `range` на `buckets`
/// корзин: наименьшая степень двойки нс, не меньше `range.len() /
/// buckets` (≥ 1 нс). Зависит только от длины окна — не от его начала.
#[must_use]
pub fn envelope_bucket_ns(range: TimeRange, buckets: usize) -> u64 {
    let raw = range.len().div_ceil((buckets as u64).max(1)).max(1);
    raw.checked_next_power_of_two().unwrap_or(1 << 63)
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
    /// Абсолютный номер точки `points[0]` (удержание срезает начало).
    first_abs: u64,
    /// Пирамида min/max значений точек (огибающая, диапазон значений).
    pyramid: MinMaxPyramid,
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
            first_abs: 0,
            pyramid: MinMaxPyramid::default(),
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
        let at = match d.points.last() {
            Some(&(last, _)) if t < last => d.points.view().partition_point(|p| p.0 <= t),
            _ => d.points.len(),
        };
        d.points.insert(at, (t, v));
        d.threads.insert(at, thread);
        d.index_from(at);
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

    /// Диапазон конечных значений хранимых точек, `None` — ни одного
    /// конечного значения. Точки, срезанные удержанием, в него не входят:
    /// выброс, ушедший из истории, шкалу больше не держит. `O(log n)` по
    /// пирамиде min/max ряда.
    #[must_use]
    pub fn value_range(&self) -> Option<(f64, f64)> {
        let d = &*self.data;
        let m = d
            .pyramid
            .query(d.points.view(), d.first_abs, 0, d.points.len());
        (!m.is_empty()).then_some((m.min, m.max))
    }

    /// Диапазон конечных значений точек окна `range` (без соседних точек
    /// за его краями), `None` — ни одного. `O(log n)`.
    #[must_use]
    pub fn value_range_in(&self, range: TimeRange) -> Option<(f64, f64)> {
        let d = &*self.data;
        let points = d.points.view();
        let from = points.partition_point(|p| p.0 < range.start_ns);
        let to = from + points.tail(from).partition_point(|p| p.0 < range.end_ns);
        let m = d.pyramid.query(points, d.first_abs, from, to);
        (!m.is_empty()).then_some((m.min, m.max))
    }

    /// Огибающая окна для отрисовки: корзины **сетки** шириной
    /// [`envelope_bucket_ns`]`(range, buckets)` — степень двойки нс, не
    /// меньше `range.len() / buckets`; корзина `k` — `[k·w, (k+1)·w)` в
    /// абсолютном времени захвата. В `out` (очищается) — непустые корзины,
    /// пересекающие окно, по времени, плюс по одной непустой соседней
    /// корзине с каждой стороны (линия доходит до краёв окна); всего не
    /// больше `buckets + 3`.
    ///
    /// Граница корзин не зависит от начала окна, поэтому корзина с тем же
    /// номером при любом сдвиге окна — те же точки и те же min/max: пик в
    /// одну точку виден при любом сдвиге и масштабе (он — max своей
    /// корзины), линия не мерцает при прокрутке. Ширина корзины меняется
    /// только при масштабе — ступенями ×2 (уровни LOD).
    ///
    /// `O(корзин × log n)` по пирамиде min/max ряда, сколько бы точек ни
    /// было в окне; буфер `out` переиспользуется — без выделений памяти в
    /// установившемся режиме.
    pub fn envelope_into(&self, range: TimeRange, buckets: usize, out: &mut Vec<SeriesBucket>) {
        out.clear();
        if range.is_empty() || buckets == 0 {
            return;
        }
        let d = &*self.data;
        let points = d.points.view();
        let n = points.len();
        if n == 0 {
            return;
        }
        let w = envelope_bucket_ns(range, buckets);
        let bucket_of = |t: u64| t - t % w;
        // Начало: корзина последней точки до окна (или первая в окне).
        let first_in = points.partition_point(|p| p.0 < range.start_ns);
        let mut i = match first_in.checked_sub(1) {
            Some(j) => {
                let b = bucket_of(points[j].0);
                points.slice(0..j).partition_point(|p| p.0 < b)
            }
            None => 0,
        };
        let mut cur = points.cursor();
        let mut qc = d.pyramid.cursor(points);
        let mut last_count = 1usize;
        while i < n {
            let Some(&(t0, v0)) = cur.get(i) else { break };
            let start = bucket_of(t0);
            let end = start.saturating_add(w);
            // Конец корзины: галопом от начала (корзины идут подряд — чтение
            // курсором внутри уже найденной части хранилища), затем двоичный
            // поиск в последнем шаге.
            let before_end = |cur: &mut ChunkCursor<'_, (u64, f64)>, k: usize| {
                cur.get(k).is_some_and(|p| p.0 < end)
            };
            // Догадка — столько же точек, сколько в прошлой корзине
            // (плотность обычно ровная): два чтения вместо галопа.
            let guess = (i + last_count).clamp(i + 1, n);
            let (mut lo, mut hi);
            if before_end(&mut cur, guess - 1) {
                lo = guess;
                let mut step = 1usize;
                while lo + step <= n && before_end(&mut cur, lo + step - 1) {
                    lo += step;
                    step *= 2;
                }
                hi = (lo + step).min(n + 1) - 1;
            } else {
                (lo, hi) = (i + 1, guess - 1);
            }
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if before_end(&mut cur, mid) {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let j = lo;
            last_count = j - i;
            let (t1, v1) = cur.get(j - 1).copied().unwrap_or((t0, v0));
            let m = d.pyramid.query_with(&mut qc, d.first_abs, i, j);
            let (min, max) = if m.is_empty() {
                (f64::NAN, f64::NAN)
            } else {
                (m.min, m.max)
            };
            out.push(SeriesBucket {
                start_ns: start,
                end_ns: end,
                count: (j - i) as u64,
                first: (t0, v0),
                last: (t1, v1),
                min,
                max,
            });
            i = j;
            if start >= range.end_ns {
                break;
            }
        }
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
            d.first_abs += k as u64;
            d.pyramid.retain(d.first_abs);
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
        self.data.points.heap_bytes()
            + self.data.threads.heap_bytes()
            + self.data.pyramid.heap_bytes()
    }

    /// Те же данные, что у `other` (снимок их не копировал) — для тестов.
    #[cfg(test)]
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        self.data.same_as(&other.data)
    }
}

impl SeriesData {
    /// Пирамида после вставки точки `at`: в конец — дописать, в середину
    /// (запоздавшая точка) или правка хвоста — пересчитать с неё.
    fn index_from(&mut self, at: usize) {
        let abs = self.first_abs + at as u64;
        if at + 1 == self.points.len() {
            let v = self.points.get(at).map_or(f64::NAN, |p| p.1);
            self.pyramid.extend(abs, v);
        } else {
            self.pyramid
                .rebuild_from(abs, self.points.view(), self.first_abs);
        }
    }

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
        self.points
            .update_while(at + 1, |_, &(pt, pv)| Some((pt, pv + delta)));
        self.index_from(at);
        self.total += delta;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Пила с шагом 10 нс и одиночным пиком (одна точка).
    fn saw(n: u64, spike_at: u64) -> (Series, Vec<(u64, f64)>) {
        let mut s = Series::new(LocationId::NONE, SeriesKind::Plot);
        let mut model = Vec::with_capacity(n as usize);
        for i in 0..n {
            let v = if i == spike_at { 1e6 } else { (i % 100) as f64 };
            s.push(i * 10 + 5, v, 0);
            model.push((i * 10 + 5, v));
        }
        (s, model)
    }

    fn naive(model: &[(u64, f64)], a: u64, b: u64) -> Option<(f64, f64, usize)> {
        let pts: Vec<f64> = model
            .iter()
            .filter(|p| p.0 >= a && p.0 < b)
            .map(|p| p.1)
            .collect();
        (!pts.is_empty()).then(|| {
            (
                pts.iter().copied().fold(f64::INFINITY, f64::min),
                pts.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                pts.len(),
            )
        })
    }

    /// Приёмка этапа 4 аудита UI: на миллионе точек — `O(корзин)`
    /// корзин, min/max каждой = наивный проход, корзины выровнены по
    /// сетке; пик в одну точку — max своей корзины при любом сдвиге и
    /// масштабе; общие корзины сдвинутых окон совпадают (нет мерцания).
    #[test]
    fn envelope_matches_naive_and_is_phase_independent() {
        let n = if cfg!(miri) { 3_000 } else { 1_000_000 };
        let spike = n / 2 + 7;
        let (s, model) = saw(n, spike);
        let spike_t = spike * 10 + 5;
        let mut out = Vec::new();
        // Всё окно: корзин не больше buckets + 3, каждая = наивный проход.
        let all = TimeRange::new(0, n * 10 + 100);
        s.envelope_into(all, 1920, &mut out);
        let w = envelope_bucket_ns(all, 1920);
        assert!(out.len() <= 1923, "{} корзин", out.len());
        assert!(out.windows(2).all(|p| p[0].end_ns <= p[1].start_ns));
        for b in &out {
            assert_eq!(b.start_ns % w, 0);
            assert_eq!(b.end_ns - b.start_ns, w);
            let (mn, mx, cnt) = naive(&model, b.start_ns, b.end_ns).expect("пустая корзина");
            assert_eq!((b.min, b.max, b.count as usize), (mn, mx, cnt));
            assert!(b.first.0 >= b.start_ns && b.last.0 < b.end_ns);
        }
        // Сдвиги на доли корзины и масштабы: пик виден, корзины устойчивы.
        let steps = if cfg!(miri) { 4 } else { 60 };
        for span in [2_000u64, 50_000, 3_000_000] {
            let mut prev: Vec<SeriesBucket> = Vec::new();
            for k in 0..steps {
                let start = spike_t.saturating_sub(span / 2) + k * 13;
                let r = TimeRange::new(start, start + span);
                s.envelope_into(r, 800, &mut out);
                assert!(out.len() <= 803);
                let peak = out.iter().map(|b| b.max).fold(f64::NEG_INFINITY, f64::max);
                assert_eq!(peak, 1e6, "окно {span} сдвиг {k}: пик пропал");
                for b in &out {
                    if let Some(p) = prev.iter().find(|p| p.start_ns == b.start_ns) {
                        assert_eq!(p, b, "окно {span} сдвиг {k}: корзина зависит от фазы");
                    }
                }
                // Соседние корзины: линия доходит до краёв окна.
                assert!(out.first().unwrap().first.0 < r.start_ns);
                assert!(out.last().unwrap().last.0 >= r.end_ns);
                prev.clone_from(&out);
            }
        }
    }

    /// Диапазон значений честный после удержания: выброс, ушедший из
    /// истории, `value_range` больше не держит (аудит D16).
    #[test]
    fn value_range_forgets_outliers_cut_by_retention() {
        let (mut s, _) = saw(10_000, 100);
        assert_eq!(s.value_range(), Some((0.0, 1e6)));
        assert_eq!(
            s.value_range_in(TimeRange::new(5_000, 6_000)),
            Some((0.0, 99.0))
        );
        s.retain_since(50_000);
        assert_eq!(s.value_range(), Some((0.0, 99.0)));
        let mut out = Vec::new();
        s.envelope_into(TimeRange::new(0, 200_000), 100, &mut out);
        assert!(out.iter().all(|b| b.max < 100.0));
    }

    /// Счётчик: запоздавший прирост сдвигает хвост — пирамида пересчитана.
    #[test]
    fn counter_late_delta_keeps_pyramid_exact() {
        let mut s = Series::new(LocationId::NONE, SeriesKind::Counter);
        for i in 0..5_000u64 {
            s.push(i * 10, 1.0, 0);
        }
        s.push(15, 1_000.0, 0);
        assert_eq!(s.value_range(), Some((1.0, 6_000.0)));
        let pts = s.points().to_vec();
        let mut out = Vec::new();
        s.envelope_into(TimeRange::new(0, 50_000), 64, &mut out);
        for b in &out {
            let (mn, mx, _) = naive(&pts, b.start_ns, b.end_ns).unwrap();
            assert_eq!((b.min, b.max), (mn, mx));
        }
        // Не конечные значения графика в min/max не входят.
        let mut p = Series::new(LocationId::NONE, SeriesKind::Plot);
        p.push(1, f64::NAN, 0);
        assert_eq!(p.value_range(), None);
        p.push(2, 3.0, 0);
        assert_eq!(p.value_range(), Some((3.0, 3.0)));
        p.envelope_into(TimeRange::new(0, 10), 4, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].min, out[0].max, out[0].count), (3.0, 3.0, 2));
        assert!(out[0].first.1.is_nan());
    }
}
