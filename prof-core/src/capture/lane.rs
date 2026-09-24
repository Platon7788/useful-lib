//! Дорожка потока: зоны по глубинам, текст/число/цвет зон, сообщения.
//!
//! Зоны одной глубины одного потока не пересекаются во времени, поэтому
//! список глубины `d` отсортирован и по началу, и по концу. Запрос окна —
//! два двоичных поиска на глубину; удаление старого — `drain(..k)`;
//! длинная внешняя зона, пересекающая срез, остаётся одна на своей
//! глубине, а её старые дети уходят (их время уже сложено в `child_ns`
//! родителя, так что self-время родителя не портится).

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

use crate::format::{Level, ZoneValue};
use crate::location::LocationId;

use super::TimeRange;
use super::chunked::{ChunkedVec, Zones};
use super::lod::{Lod, Run};

/// Конец открытой зоны.
pub const OPEN: u64 = u64::MAX;

const NO_EXTRA: u32 = 0x1FFF_FFFF;
const FLAG_RECURSIVE: u32 = 1 << 31;
const FLAG_ORPHAN: u32 = 1 << 30;
const FLAG_GAP: u32 = 1 << 29;

/// Зон в куске префиксных сумм длительностей.
const CHUNK: u64 = 64;

/// Одна зона: `[start_ns, end_ns)` на оси захвата.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Zone {
    /// Начало, нс от эпохи.
    pub start_ns: u64,
    /// Конец, нс от эпохи; [`OPEN`] — зона ещё открыта.
    pub end_ns: u64,
    /// Суммарная длительность прямых детей (закрытых).
    pub child_ns: u64,
    /// Колсайт.
    pub location: LocationId,
    meta: u32,
}

impl Zone {
    pub(crate) const fn new(start_ns: u64, location: LocationId) -> Self {
        Self {
            start_ns,
            end_ns: OPEN,
            child_ns: 0,
            location,
            meta: NO_EXTRA,
        }
    }

    /// Зона ещё не закрыта.
    #[inline]
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.end_ns == OPEN
    }

    /// Конец; открытая зона тянется до `now_ns`.
    #[inline]
    #[must_use]
    pub const fn end_or(&self, now_ns: u64) -> u64 {
        if self.end_ns == OPEN {
            if now_ns > self.start_ns {
                now_ns
            } else {
                self.start_ns
            }
        } else {
            self.end_ns
        }
    }

    /// Длительность; открытая — до `now_ns`.
    #[inline]
    #[must_use]
    pub const fn duration_or(&self, now_ns: u64) -> u64 {
        self.end_or(now_ns) - self.start_ns
    }

    /// Собственное время: длительность минус закрытые дети.
    #[inline]
    #[must_use]
    pub const fn self_ns(&self, now_ns: u64) -> u64 {
        self.duration_or(now_ns).saturating_sub(self.child_ns)
    }

    /// Внутри другой зоны того же колсайта (рекурсия): в `total` не входит.
    #[inline]
    #[must_use]
    pub const fn is_recursive(&self) -> bool {
        self.meta & FLAG_RECURSIVE != 0
    }

    /// Конец зоны не пришёл: её закрыл внешний конец или потеря событий.
    #[inline]
    #[must_use]
    pub const fn is_orphan(&self) -> bool {
        self.meta & FLAG_ORPHAN != 0
    }

    /// Во время зоны поток терял события: дети могут быть неполными.
    #[inline]
    #[must_use]
    pub const fn crossed_gap(&self) -> bool {
        self.meta & FLAG_GAP != 0
    }

    #[inline]
    pub(crate) const fn extra_index(&self) -> Option<usize> {
        let index = self.meta & NO_EXTRA;
        if index == NO_EXTRA {
            None
        } else {
            Some(index as usize)
        }
    }

    #[inline]
    pub(crate) fn set_extra_index(&mut self, index: Option<usize>) {
        let raw = index
            .and_then(|i| u32::try_from(i).ok())
            .filter(|&i| i < NO_EXTRA)
            .unwrap_or(NO_EXTRA);
        self.meta = (self.meta & !NO_EXTRA) | raw;
    }

    #[inline]
    pub(crate) fn mark_recursive(&mut self) {
        self.meta |= FLAG_RECURSIVE;
    }

    #[inline]
    pub(crate) fn mark_orphan(&mut self) {
        self.meta |= FLAG_ORPHAN;
    }

    #[inline]
    pub(crate) fn mark_gap(&mut self) {
        self.meta |= FLAG_GAP;
    }
}

/// Отрезок текста в арене дорожки.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextSpan {
    pub off: u32,
    pub len: u32,
}

/// Текст, число и цвет зоны (`ZoneBeginEx`, `ZoneText/Value/Color`).
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub(crate) struct ZoneExtra {
    pub text: Option<TextSpan>,
    pub value: Option<ZoneValue>,
    pub color: Option<u32>,
}

/// Сообщение потока.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MessageEvent {
    /// Время, нс от эпохи.
    pub time_ns: u64,
    /// Колсайт.
    pub location: LocationId,
    /// Уровень.
    pub level: Level,
    /// Цвет `0xRRGGBB`; `None` — по уровню.
    pub color: Option<u32>,
    pub(crate) text: TextSpan,
}

/// Префиксные суммы длительностей закрытых зон одной глубины кусками по
/// [`CHUNK`] зон: точная сумма любого отрезка за `O(CHUNK)` при 8 байт на
/// 64 зоны. Номера зон — логические (с начала записи), удаление старых
/// сдвигает `base`.
///
/// Здесь же — LOD-пирамида глубины ([`Lane::lod_runs`]): участки ведутся
/// при закрытии зон и срезаются удержанием вместе с суммами.
#[derive(Clone, Debug)]
pub(crate) struct DepthSums {
    /// Логический номер зоны `zones[0]`.
    base: u64,
    /// Закрытых зон с начала записи (зоны закрываются по порядку).
    closed: u64,
    /// Сумма длительностей закрытых зон `[0, closed)`.
    total: u64,
    /// `chunks[j - chunk_base]` = сумма зон `[0, CHUNK * j)`.
    chunks: VecDeque<u64>,
    chunk_base: u64,
    /// LOD-пирамида (слитые участки по уровням).
    lod: Lod,
}

impl Default for DepthSums {
    fn default() -> Self {
        Self {
            base: 0,
            closed: 0,
            total: 0,
            chunks: VecDeque::from([0]),
            chunk_base: 0,
            lod: Lod::default(),
        }
    }
}

impl DepthSums {
    pub(crate) fn on_close(&mut self, start_ns: u64, end_ns: u64) {
        let duration = end_ns.saturating_sub(start_ns);
        self.lod.on_close(start_ns, end_ns);
        self.total = self.total.saturating_add(duration);
        self.closed += 1;
        if self.closed.is_multiple_of(CHUNK) {
            self.chunks.push_back(self.total);
        }
    }

    /// Удалены первые `k` зон; `first_start` — начало новой первой.
    pub(crate) fn on_drain(&mut self, k: usize, first_start: Option<u64>) {
        self.base += k as u64;
        self.lod.on_drain(self.base, first_start);
        let keep_from = self.base / CHUNK;
        while self.chunk_base < keep_from && self.chunks.len() > 1 {
            self.chunks.pop_front();
            self.chunk_base += 1;
        }
    }

    /// Память `(префиксные суммы, LOD-пирамида)`, байт.
    pub(crate) fn heap_bytes(&self) -> (usize, usize) {
        (self.chunks.capacity() * 8, self.lod.heap_bytes())
    }

    fn chunk(&self, j: u64) -> Option<u64> {
        let i = usize::try_from(j.checked_sub(self.chunk_base)?).ok()?;
        self.chunks.get(i).copied()
    }

    /// Сумма закрытых зон `[0, l)` (логически), `base <= l <= closed`.
    fn prefix(&self, zones: Zones<'_>, l: u64) -> u64 {
        let dur = |from: u64, to: u64| -> u64 {
            let a = usize::try_from(from - self.base).unwrap_or(usize::MAX);
            let b = usize::try_from(to - self.base).unwrap_or(usize::MAX);
            if a > b || b > zones.len() {
                return 0;
            }
            zones
                .slice(a..b)
                .iter()
                .map(|z| z.end_ns - z.start_ns)
                .sum()
        };
        let j = l / CHUNK;
        if j * CHUNK >= self.base
            && let Some(c) = self.chunk(j)
        {
            return c + dur(j * CHUNK, l);
        }
        let k = j + 1;
        if k * CHUNK <= self.closed
            && let Some(c) = self.chunk(k)
        {
            return c - dur(l, k * CHUNK);
        }
        self.total - dur(l, self.closed)
    }
}

/// Слитый участок LOD ([`Lane::lod_runs`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LodRun {
    /// Начало первой зоны, нс.
    pub start_ns: u64,
    /// Самый поздний конец зон участка, нс.
    pub end_ns: u64,
    /// Зоны участка — индексы в [`Lane::zones`] той же глубины.
    pub zones: Range<usize>,
    /// Одна длинная зона: рисуется отдельно, соседи к ней не прилипают.
    pub long: bool,
}

/// Дорожка одного потока ОС.
#[derive(Clone, Debug)]
pub struct Lane {
    pub(crate) thread_id: u32,
    pub(crate) name: Arc<str>,
    pub(crate) depths: Vec<ChunkedVec<Zone>>,
    /// Узлы дерева вызовов всей истории, параллельно `depths`.
    pub(crate) nodes: Vec<ChunkedVec<u32>>,
    /// Префиксные суммы длительностей, параллельно `depths`.
    pub(crate) sums: Vec<DepthSums>,
    /// Открытых зон (глубина следующей).
    pub(crate) open: usize,
    /// Ожидаемый `seq` следующего блока (обнаружение потерь транспорта).
    pub(crate) next_seq: Option<u64>,
    pub(crate) messages: Vec<MessageEvent>,
    pub(crate) extras: Vec<ZoneExtra>,
    pub(crate) text: String,
    /// Байт текста, на которые никто не ссылается (после удаления).
    pub(crate) dead_text: usize,
    /// Активные вхождения колсайта (для рекурсии), индекс — `LocationId::index`.
    pub(crate) active: Vec<u16>,
    pub(crate) last_ns: u64,
    pub(crate) exited: bool,
    pub(crate) dropped: u64,
    pub(crate) zone_count: usize,
    pub(crate) max_depth_seen: usize,
    pub(crate) os_tid: u64,
}

impl Lane {
    pub(crate) fn new(thread_id: u32, name: Arc<str>) -> Self {
        Self {
            thread_id,
            name,
            depths: Vec::new(),
            nodes: Vec::new(),
            sums: Vec::new(),
            open: 0,
            next_seq: None,
            messages: Vec::new(),
            extras: Vec::new(),
            text: String::new(),
            dead_text: 0,
            active: Vec::new(),
            last_ns: 0,
            exited: false,
            dropped: 0,
            zone_count: 0,
            max_depth_seen: 0,
            os_tid: 0,
        }
    }

    /// Id потока (`stream_id`).
    #[inline]
    #[must_use]
    pub fn thread_id(&self) -> u32 {
        self.thread_id
    }

    /// Id потока ОС (`DefThread.os_tid`), 0 — не известен.
    #[inline]
    #[must_use]
    pub fn os_tid(&self) -> u64 {
        self.os_tid
    }

    /// Имя потока (последнее известное).
    #[inline]
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Поток завершился.
    #[inline]
    #[must_use]
    pub fn is_exited(&self) -> bool {
        self.exited
    }

    /// Потеряно событий этим потоком.
    #[inline]
    #[must_use]
    pub fn dropped_events(&self) -> u64 {
        self.dropped
    }

    /// Зон в дорожке сейчас.
    #[inline]
    #[must_use]
    pub fn zone_count(&self) -> usize {
        self.zone_count
    }

    /// Число глубин, в которых сейчас есть зоны.
    #[inline]
    #[must_use]
    pub fn depth_count(&self) -> usize {
        self.depths.len()
    }

    /// Наибольшая глубина за всю историю (+1) — стабильная высота дорожки:
    /// не прыгает, когда глубокие зоны уходят из окна или из памяти.
    #[inline]
    #[must_use]
    pub fn max_depth(&self) -> usize {
        self.max_depth_seen
    }

    /// Последний момент времени, известный по дорожке.
    #[inline]
    #[must_use]
    pub fn last_ns(&self) -> u64 {
        self.last_ns
    }

    /// Все зоны глубины `depth`, по возрастанию начала (и конца).
    ///
    /// Вид на кусочное хранилище ([`Zones`]): индексация, `iter`,
    /// `partition_point`, `slice` — как у среза, но без сплошной памяти
    /// (история растёт и срезается без копирования).
    #[inline]
    #[must_use]
    pub fn zones(&self, depth: usize) -> Zones<'_> {
        self.depths
            .get(depth)
            .map_or(Zones::empty(), ChunkedVec::view)
    }

    /// Индексы зон глубины `depth`, пересекающих окно `range`.
    ///
    /// Точечная зона (`start == end`) попадает, если `range.start_ns <=
    /// start < range.end_ns`. Открытая зона считается тянущейся до конца
    /// окна. `O(log n)`.
    #[must_use]
    pub fn zone_range(&self, depth: usize, range: TimeRange) -> Range<usize> {
        let zones = self.zones(depth);
        if range.is_empty() {
            return 0..0;
        }
        // Первая зона, чей конец не раньше начала окна (точечные на самом
        // краю — включительно).
        let from = zones.partition_point(|z| {
            let end = z.end_ns;
            end < range.start_ns || (end == range.start_ns && z.start_ns < end)
        });
        let to = from
            + zones
                .tail(from)
                .partition_point(|z| z.start_ns < range.end_ns);
        from..to
    }

    /// Зоны глубины `depth`, пересекающие окно.
    #[inline]
    #[must_use]
    pub fn zones_in(&self, depth: usize, range: TimeRange) -> Zones<'_> {
        let r = self.zone_range(depth, range);
        self.zones(depth).slice(r)
    }

    /// Точная сумма длительностей зон `zones(depth)[range]` (открытая — до
    /// `now_ns`) за `O(64)` — для подсказки слитых участков LOD.
    #[must_use]
    pub fn duration_sum(&self, depth: usize, range: Range<usize>, now_ns: u64) -> u64 {
        let zones = self.zones(depth);
        let (a, b) = (range.start.min(zones.len()), range.end.min(zones.len()));
        let Some(sums) = self.sums.get(depth) else {
            return 0;
        };
        if a >= b {
            return 0;
        }
        let mut extra = 0;
        let mut b_closed = b;
        if zones[b - 1].is_open() {
            extra = zones[b - 1].duration_or(now_ns);
            b_closed = b - 1;
        }
        if a >= b_closed {
            return extra;
        }
        let la = sums.base + a as u64;
        let lb = sums.base + b_closed as u64;
        sums.prefix(zones, lb) - sums.prefix(zones, la) + extra
    }

    /// LOD: слитые участки закрытых зон глубины `depth`, пересекающие
    /// окно `range`, для масштаба, где зона короче `max_merged_ns` не
    /// видна отдельно (обычно `lod_px × нс на пиксель`).
    ///
    /// Участок — либо одна длинная зона ([`LodRun::long`], рисуется как
    /// есть), либо подряд идущие короткие зоны (`< max_merged_ns`) с
    /// промежутками меньше `max_merged_ns / 2`. Обход — последовательное
    /// чтение пирамиды, без обращений к самим зонам. Открытая зона (всегда
    /// последняя на глубине) в участки не входит.
    ///
    /// `None` — пирамида для такого масштаба не нужна или не ведётся (зоны
    /// разрежены: участков почти столько же, сколько зон); тогда обход по
    /// зонам с [`Lane::skip_until`] дёшев.
    #[must_use]
    pub fn lod_runs(
        &self,
        depth: usize,
        range: TimeRange,
        max_merged_ns: u64,
    ) -> Option<impl Iterator<Item = LodRun> + '_> {
        let sums = self.sums.get(depth)?;
        let (runs, cur) = sums.lod.level_for(max_merged_ns)?;
        let base = sums.base;
        let from = runs.partition_point(|r| r.end_ns <= range.start_ns);
        Some(
            runs.range(from..)
                .copied()
                .chain(cur.filter(|r| r.end_ns > range.start_ns))
                .take_while(move |r| r.start_ns < range.end_ns)
                .filter(|r| r.count > 0)
                .map(move |r: Run| {
                    let a = usize::try_from(r.first - base).unwrap_or(usize::MAX);
                    LodRun {
                        start_ns: r.start_ns,
                        end_ns: r.end_ns,
                        zones: a..a.saturating_add(usize::try_from(r.count).unwrap_or(usize::MAX)),
                        long: r.long,
                    }
                }),
        )
    }

    /// Первая зона глубины `depth` с индексом `>= from`, у которой конец
    /// позже `t` — «перепрыгнуть» плотный участок при LOD. Галопирующий
    /// поиск: `O(log k)`, где `k` — сколько зон пропущено. На крупном
    /// масштабе таймлайн берёт участки из пирамиды ([`Lane::lod_runs`]) и
    /// сюда не приходит.
    #[must_use]
    pub fn skip_until(&self, depth: usize, from: usize, t: u64) -> usize {
        let zones = self.zones(depth);
        if from >= zones.len() {
            return zones.len();
        }
        let mut step = 1usize;
        let mut lo = from;
        let mut hi = from;
        while hi < zones.len() && zones[hi].end_ns <= t {
            lo = hi;
            hi = hi.saturating_add(step);
            step = step.saturating_mul(2);
        }
        let hi = hi.min(zones.len());
        lo + zones.slice(lo..hi).partition_point(|z| z.end_ns <= t)
    }

    fn extra(&self, zone: &Zone) -> Option<&ZoneExtra> {
        self.extras.get(zone.extra_index()?)
    }

    /// Текст зоны (аргумент макроса, `ZoneText`).
    #[must_use]
    pub fn arg(&self, zone: &Zone) -> Option<&str> {
        self.span_text(self.extra(zone)?.text?)
    }

    /// Число зоны (`ZoneValue`).
    #[must_use]
    pub fn zone_value(&self, zone: &Zone) -> Option<ZoneValue> {
        self.extra(zone)?.value
    }

    /// Цвет зоны `0xRRGGBB` (`ZoneColor` / `ZoneBeginEx`), перекрывает цвет
    /// колсайта.
    #[must_use]
    pub fn zone_color(&self, zone: &Zone) -> Option<u32> {
        self.extra(zone)?.color
    }

    /// Текст сообщения этой дорожки.
    #[must_use]
    pub fn message_text(&self, message: &MessageEvent) -> &str {
        self.span_text(message.text).unwrap_or("")
    }

    fn span_text(&self, span: TextSpan) -> Option<&str> {
        let start = span.off as usize;
        self.text.get(start..start + span.len as usize)
    }

    /// Все сообщения дорожки по времени.
    #[inline]
    #[must_use]
    pub fn messages(&self) -> &[MessageEvent] {
        &self.messages
    }

    /// Сообщения в окне.
    #[must_use]
    pub fn messages_in(&self, range: TimeRange) -> &[MessageEvent] {
        let from = self
            .messages
            .partition_point(|m| m.time_ns < range.start_ns);
        let to = from + self.messages[from..].partition_point(|m| m.time_ns < range.end_ns);
        &self.messages[from..to]
    }

    /// Открытые сейчас зоны, от внешней к внутренней.
    pub fn open_zones(&self) -> impl Iterator<Item = (usize, &Zone)> {
        self.depths
            .iter()
            .enumerate()
            .filter_map(|(depth, zones)| zones.last().filter(|z| z.is_open()).map(|z| (depth, z)))
    }

    /// Зона, начавшаяся в `start_ns` на глубине `depth`.
    #[must_use]
    pub fn find(&self, depth: usize, start_ns: u64) -> Option<(usize, &Zone)> {
        let zones = self.zones(depth);
        let index = zones.partition_point(|z| z.start_ns < start_ns);
        zones
            .get(index)
            .filter(|z| z.start_ns == start_ns)
            .map(|z| (index, z))
    }

    /// Зона на глубине `depth`, содержащая момент `t` (для поиска родителя
    /// и попадания курсором).
    #[must_use]
    pub fn zone_at(&self, depth: usize, t: u64, now_ns: u64) -> Option<(usize, &Zone)> {
        let zones = self.zones(depth);
        let index = zones.partition_point(|z| z.start_ns <= t);
        let index = index.checked_sub(1)?;
        let zone = zones.get(index)?;
        (t < zone.end_or(now_ns) || (zone.start_ns == t)).then_some((index, zone))
    }

    pub(crate) fn push_text(&mut self, text: &str) -> TextSpan {
        let off = u32::try_from(self.text.len()).unwrap_or(u32::MAX);
        let len = u32::try_from(text.len()).unwrap_or(0);
        if off == u32::MAX || off.checked_add(len).is_none() {
            // Арена 4 ГиБ — пусть лучше текст пропадёт, чем паника.
            return TextSpan { off: 0, len: 0 };
        }
        self.text.push_str(text);
        TextSpan { off, len }
    }

    /// Доп. данные зоны `depth` (последней на глубине), создаются по
    /// требованию.
    pub(crate) fn extra_mut(&mut self, depth: usize) -> Option<&mut ZoneExtra> {
        let zone = self.depths.get_mut(depth)?.last_mut()?;
        let index = match zone.extra_index() {
            Some(i) => i,
            None => {
                self.extras.push(ZoneExtra::default());
                let i = self.extras.len() - 1;
                zone.set_extra_index(Some(i));
                if zone.extra_index() != Some(i) {
                    // Больше 2^29 доп. записей — без паники молча теряем.
                    self.extras.pop();
                    return None;
                }
                i
            }
        };
        self.extras.get_mut(index)
    }

    /// Дописать текст к зоне `depth` (через перевод строки).
    pub(crate) fn append_text(&mut self, depth: usize, text: &str) {
        let old = self
            .depths
            .get(depth)
            .and_then(|v| v.last())
            .and_then(|z| self.extras.get(z.extra_index()?))
            .and_then(|e| e.text);
        let span = match old.and_then(|s| self.span_text(s).map(|t| (s, t.to_owned()))) {
            Some((old, prev)) => {
                self.dead_text += old.len as usize;
                let joined = format!("{prev}\n{text}");
                self.push_text(&joined)
            }
            None => self.push_text(text),
        };
        if let Some(extra) = self.extra_mut(depth) {
            extra.text = Some(span);
        }
    }

    /// Пересобрать арену, если мёртвого текста больше живого.
    pub(crate) fn maybe_compact_text(&mut self) {
        if self.dead_text < 4096 || self.dead_text * 2 < self.text.len() {
            return;
        }
        let mut text = String::with_capacity(self.text.len() - self.dead_text);
        let mut extras = Vec::with_capacity(self.extras.len() / 2);
        for zones in &mut self.depths {
            for zone in zones.iter_mut() {
                if let Some(index) = zone.extra_index() {
                    let mut extra = self.extras.get(index).copied().unwrap_or_default();
                    if let Some(span) = extra.text {
                        let start = span.off as usize;
                        let piece = self
                            .text
                            .get(start..start + span.len as usize)
                            .unwrap_or("");
                        let off = u32::try_from(text.len()).unwrap_or(u32::MAX);
                        text.push_str(piece);
                        extra.text = Some(TextSpan { off, len: span.len });
                    }
                    extras.push(extra);
                    zone.set_extra_index(Some(extras.len() - 1));
                }
            }
        }
        for message in &mut self.messages {
            let start = message.text.off as usize;
            let piece = self
                .text
                .get(start..start + message.text.len as usize)
                .unwrap_or("");
            let off = u32::try_from(text.len()).unwrap_or(u32::MAX);
            text.push_str(piece);
            message.text.off = off;
        }
        self.text = text;
        self.extras = extras;
        self.dead_text = 0;
    }

    pub(crate) fn active_slot(&mut self, location: LocationId) -> Option<&mut u16> {
        let index = location.index()?;
        if index >= super::MAX_CALLSITE_INDEX {
            return None;
        }
        if index >= self.active.len() {
            // Колсайтов бывают десятки тысяч; растём с запасом.
            self.active.resize((index + 1).next_power_of_two(), 0);
        }
        self.active.get_mut(index)
    }

    /// Оценка занятой кучи, байт (по ёмкостям): зоны, индексы (узлы
    /// дерева, суммы), LOD-пирамида, текст (приписки, строки, сообщения).
    pub(crate) fn heap_bytes(&self) -> (usize, usize, usize, usize) {
        use std::mem::size_of;
        let zones = self.depths.capacity() * size_of::<ChunkedVec<Zone>>()
            + self
                .depths
                .iter()
                .map(ChunkedVec::heap_bytes)
                .sum::<usize>();
        let mut index = self.nodes.capacity() * size_of::<ChunkedVec<u32>>()
            + self.nodes.iter().map(ChunkedVec::heap_bytes).sum::<usize>()
            + self.sums.capacity() * size_of::<DepthSums>()
            + self.active.capacity() * 2;
        let mut lod = 0;
        for s in &self.sums {
            let (sums, pyramid) = s.heap_bytes();
            index += sums;
            lod += pyramid;
        }
        let text = self.text.capacity()
            + self.extras.capacity() * size_of::<ZoneExtra>()
            + self.messages.capacity() * size_of::<MessageEvent>();
        (zones, index, lod, text)
    }

    /// Добавить глубину (зоны, узлы, суммы — параллельно).
    pub(crate) fn ensure_depth(&mut self, depth: usize) {
        while self.depths.len() <= depth {
            self.depths.push(ChunkedVec::default());
            self.nodes.push(ChunkedVec::default());
            self.sums.push(DepthSums::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_sums_are_exact_across_chunks_and_drains() {
        let mut lane = Lane::new(1, Arc::from("t"));
        lane.ensure_depth(0);
        let mut t = 0;
        for i in 0..1000u64 {
            let mut z = Zone::new(t, LocationId::from_raw(1));
            z.end_ns = t + i % 7 + 1;
            t = z.end_ns + 3;
            lane.depths[0].push(z);
            lane.sums[0].on_close(z.start_ns, z.end_ns);
        }
        let naive = |lane: &Lane, a: usize, b: usize| -> u64 {
            lane.zones(0)
                .slice(a..b)
                .iter()
                .map(|z| z.end_ns - z.start_ns)
                .sum()
        };
        for (a, b) in [
            (0, 1000),
            (5, 6),
            (63, 65),
            (64, 128),
            (100, 900),
            (999, 1000),
        ] {
            assert_eq!(
                lane.duration_sum(0, a..b, 0),
                naive(&lane, a, b),
                "{a}..{b}"
            );
        }
        lane.depths[0].drain_front(130);
        lane.sums[0].on_drain(130, None);
        let n = lane.zones(0).len();
        for (a, b) in [(0, n), (1, 2), (0, 60), (10, 500), (n - 3, n)] {
            assert_eq!(
                lane.duration_sum(0, a..b, 0),
                naive(&lane, a, b),
                "{a}..{b}"
            );
        }
        // Открытая последняя зона — до `now`.
        let mut open = Zone::new(t, LocationId::from_raw(1));
        open.end_ns = OPEN;
        lane.depths[0].push(open);
        let n = lane.zones(0).len();
        assert_eq!(
            lane.duration_sum(0, n - 2..n, t + 50),
            naive(&lane, n - 2, n - 1) + 50
        );
    }

    #[test]
    fn skip_until_matches_naive_across_drains_and_open_tail() {
        let naive = |lane: &Lane, from: usize, t: u64| -> usize {
            let z = lane.zones(0);
            (from..z.len())
                .find(|&i| z[i].end_ns > t)
                .unwrap_or(z.len())
        };
        let mut lane = Lane::new(1, Arc::from("t"));
        lane.ensure_depth(0);
        let mut t = 0u64;
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let push = |lane: &mut Lane, t: &mut u64, len: u64, gap: u64| {
            let mut z = Zone::new(*t, LocationId::from_raw(1));
            z.end_ns = *t + len;
            *t = z.end_ns + gap;
            lane.depths[0].push(z);
            lane.sums[0].on_close(z.start_ns, z.end_ns);
        };
        for _ in 0..2_000 {
            let (len, gap) = (next() % 50, next() % 3);
            push(&mut lane, &mut t, len, gap);
        }
        let check = |lane: &Lane, next: &mut dyn FnMut() -> u64| {
            let n = lane.zones(0).len();
            let end = lane.zones(0).last().map_or(0, |z| z.end_ns.min(t));
            let start = lane.zones(0).first().map_or(0, |z| z.start_ns);
            for _ in 0..3_000 {
                let from = usize::try_from(next() % (n as u64 + 2)).unwrap();
                let q = start.saturating_sub(5) + next() % (end - start + 10);
                assert_eq!(
                    lane.skip_until(0, from, q),
                    naive(lane, from.min(n), q).max(from.min(n)),
                    "from {from}, t {q}"
                );
            }
            // Границы: до всего, после всего, ровно концы групп.
            for i in (0..n).step_by(16).chain([n.saturating_sub(1)]) {
                let e = lane.zones(0)[i].end_ns;
                for q in [e.saturating_sub(1), e, e + 1] {
                    assert_eq!(lane.skip_until(0, 0, q), naive(lane, 0, q), "t {q}");
                }
            }
        };
        check(&lane, &mut next);
        // Удержание посреди группы.
        lane.depths[0].drain_front(37);
        lane.sums[0].on_drain(37, None);
        check(&lane, &mut next);
        lane.depths[0].drain_front(16 * 5);
        lane.sums[0].on_drain(16 * 5, None);
        check(&lane, &mut next);
        // Незакрытый хвост и открытая зона.
        for _ in 0..7 {
            push(&mut lane, &mut t, 3, 1);
        }
        let mut open = Zone::new(t, LocationId::from_raw(1));
        open.end_ns = OPEN;
        lane.depths[0].push(open);
        let n = lane.zones(0).len();
        for q in [t - 1, t, t + 1_000, u64::MAX - 1] {
            assert_eq!(lane.skip_until(0, 0, q), naive(&lane, 0, q), "t {q}");
            assert_eq!(
                lane.skip_until(0, n - 3, q),
                naive(&lane, n - 3, q),
                "t {q}"
            );
        }
        // Всё удалено — индекс пуст, поиск по хвосту.
        let k = lane.zones(0).len() - 1;
        lane.depths[0].drain_front(k);
        lane.sums[0].on_drain(k, None);
        assert_eq!(lane.skip_until(0, 0, 0), 0);
    }
}
