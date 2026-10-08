//! Дорожка потока: зоны по глубинам, текст/число/цвет зон, сообщения.
//!
//! Зоны одной глубины одного потока не пересекаются во времени, поэтому
//! список глубины `d` отсортирован и по началу, и по концу. Запрос окна —
//! два двоичных поиска на глубину; удаление старого — `drain(..k)`;
//! длинная внешняя зона, пересекающая срез, остаётся одна на своей
//! глубине, а её старые дети уходят (их время уже сложено в `child_ns`
//! родителя, так что self-время родителя не портится).

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_MESSAGE_EPOCH: AtomicU64 = AtomicU64::new(1);

use crate::callstack::CallstackId;
use crate::format::{Level, TextStatus, ZoneValue};
use crate::location::LocationId;

use super::TimeRange;
use super::chunked::{ChunkCursor, ChunkSlice, ChunkedVec, Spine, Zones};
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

/// Отрезок текста в арене дорожки: `off` — страница (старшие биты) и
/// начало в ней (младшие [`PAGE_BITS`]).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextSpan {
    pub off: u32,
    pub len: u32,
}
impl TextSpan {
    pub(super) const MISSING: Self = Self {
        off: u32::MAX,
        len: 0,
    };
    pub(super) const fn is_missing(self) -> bool {
        self.off == u32::MAX && self.len == 0
    }
}
/// Отказ внутреннего хранения текста; исходная запись события сохраняется.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextStorageError {
    Oversized,
    AddressSpaceExhausted,
}

/// Байт на страницу арены текста (степень двойки): начало отрезка — в
/// младших битах `TextSpan::off`, номер страницы — в старших.
const PAGE_BITS: u32 = 12;
const PAGE: usize = 1 << PAGE_BITS;
/// Страниц в адресном пространстве `u32` (4 ГиБ / 4 КиБ).
const MAX_PAGES: usize = 1 << (32 - PAGE_BITS);

/// Страничная арена текста дорожки: закрытые страницы — `Arc<str>` в
/// персистентной очереди ([`Spine`]: клон — одна ссылка, закрытие
/// страницы после снимка копирует только узлы пути, а не весь список),
/// открытая — до 4 КиБ, её копирует клон. Отрезок не пересекает страницу;
/// текст длиннее страницы получает свою. Страниц — не больше
/// [`MAX_PAGES`] (адреса `u32`): дальше try_push возвращает отказ.
/// Это предел page-id, не RAM: длинная строка занимает одну страницу переменного размера.
#[derive(Clone, Debug)]
pub(crate) struct TextArena {
    pages: Spine<Arc<str>>,
    open: String,
    /// Байт в закрытых страницах.
    sealed: usize,
    /// Предел страниц ([`MAX_PAGES`]; тесты ставят меньше).
    max_pages: usize,
}

impl Default for TextArena {
    fn default() -> Self {
        Self {
            pages: Spine::default(),
            open: String::new(),
            sealed: 0,
            max_pages: MAX_PAGES,
        }
    }
}

impl TextArena {
    /// Арена с пределом `max_pages` страниц (исчерпание адресов в тестах).
    #[cfg(test)]
    pub(crate) fn with_max_pages(max_pages: usize) -> Self {
        Self {
            max_pages: max_pages.min(MAX_PAGES),
            ..Self::default()
        }
    }

    /// Всего байт (живых и мёртвых).
    pub(crate) fn len(&self) -> usize {
        self.sealed + self.open.len()
    }

    pub(crate) fn try_push(&mut self, text: &str) -> Result<TextSpan, TextStorageError> {
        // Пустой текст канонический и не требует адреса страницы: не спутать с MISSING.
        if text.is_empty() {
            return Ok(TextSpan { off: 0, len: 0 });
        }
        let len = u32::try_from(text.len()).map_err(|_| TextStorageError::Oversized)?;
        if !self.open.is_empty() && (self.open.len() + text.len() > PAGE || self.open.len() >= PAGE)
        {
            self.seal();
        }
        let page = self.pages.len();
        if page >= self.max_pages {
            return Err(TextStorageError::AddressSpaceExhausted);
        }
        let start = self.open.len();
        let off = u32::try_from((page << PAGE_BITS) | start)
            .map_err(|_| TextStorageError::AddressSpaceExhausted)?;
        if self.open.capacity() == 0 {
            self.open.reserve(PAGE.min(text.len().max(64)));
        }
        self.open.push_str(text);
        if text.len() > PAGE {
            self.seal();
        }
        Ok(TextSpan { off, len })
    }
    #[cfg(test)]
    pub(crate) fn push(&mut self, text: &str) -> TextSpan {
        self.try_push(text).unwrap_or(TextSpan::MISSING)
    }

    fn seal(&mut self) {
        let page: Arc<str> = Arc::from(self.open.as_str());
        self.sealed += page.len();
        self.open.clear();
        self.pages.push_back(page);
    }

    pub(crate) fn get(&self, span: TextSpan) -> Option<&str> {
        if span.is_missing() {
            return None;
        }
        if span.len == 0 {
            return Some("");
        }
        let page = (span.off >> PAGE_BITS) as usize;
        let start = span.off as usize & (PAGE - 1);
        let text = match self.pages.get(page) {
            Some(p) => &**p,
            None if page == self.pages.len() => self.open.as_str(),
            None => return None,
        };
        text.get(start..start + span.len as usize)
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.sealed + self.open.capacity() + self.pages.heap_bytes()
    }
}

/// Текст, число, цвет и стек зоны (`ZoneBeginEx`, `ZoneText/Value/Color`)
/// — разреженная приписка: заводится только у зон, где что-то из этого
/// есть (индекс — в `Zone::meta`), зона остаётся 32 байта.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub(crate) struct ZoneExtra {
    pub text: Option<TextSpan>,
    pub text_status: TextStatus,
    pub value: Option<ZoneValue>,
    pub color: Option<u32>,
    /// Стек вызовов (`ZoneBeginEx` с флагом `callstack`; фаза 5b).
    pub callstack: CallstackId,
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
    /// Стек вызовов места сообщения ([`CallstackId::NONE`] — без стека).
    pub callstack: CallstackId,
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
    /// `chunks[j - chunk_base]` = сумма зон `[0, CHUNK * j)`. Под `Arc`:
    /// растёт раз в 64 зоны, клон дорожки его не копирует.
    chunks: Arc<ChunkedVec<u64>>,
    chunk_base: u64,
    /// LOD-пирамида (слитые участки по уровням).
    pub(crate) lod: Lod,
}

impl Default for DepthSums {
    fn default() -> Self {
        Self {
            base: 0,
            closed: 0,
            total: 0,
            chunks: Arc::new(std::iter::once(0).collect()),
            chunk_base: 0,
            lod: Lod::default(),
        }
    }
}

impl DepthSums {
    /// Закрылась следующая по порядку зона глубины; `zones` — зоны
    /// глубины (нужны, только если уровень LOD включается заново).
    #[inline]
    pub(crate) fn on_close(&mut self, start_ns: u64, end_ns: u64, zones: Zones<'_>) {
        let duration = end_ns.saturating_sub(start_ns);
        if self.lod.on_close(start_ns, end_ns) {
            self.rebuild_lod(zones);
        }
        self.total = self.total.saturating_add(duration);
        self.closed += 1;
        if self.closed.is_multiple_of(CHUNK) {
            Arc::make_mut(&mut self.chunks).push(self.total);
        }
    }

    #[cold]
    #[inline(never)]
    fn rebuild_lod(&mut self, zones: Zones<'_>) {
        // Закрытые зоны — все, кроме, может быть, последней (открытой);
        // пересборка сама останавливается на растущем участке.
        self.lod.rebuild(
            zones
                .iter()
                .take_while(|z| !z.is_open())
                .map(|z| (z.start_ns, z.end_ns)),
        );
    }

    /// Удалены первые `k` зон; `first_start` — начало новой первой.
    pub(crate) fn on_drain(&mut self, k: usize, first_start: Option<u64>) {
        self.base += k as u64;
        self.lod.on_drain(self.base, first_start);
        let keep_from = self.base / CHUNK;
        let n = keep_from
            .saturating_sub(self.chunk_base)
            .min(self.chunks.len().saturating_sub(1) as u64);
        if n > 0 {
            Arc::make_mut(&mut self.chunks).drain_front(n as usize);
            self.chunk_base += n;
        }
    }

    /// Память `(префиксные суммы, LOD-пирамида)`, байт.
    pub(crate) fn heap_bytes(&self) -> (usize, usize) {
        (self.chunks.heap_bytes(), self.lod.heap_bytes())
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
///
/// Клон дешёв: зоны, узлы, суммы, пирамида, сообщения, приписки и текст —
/// в кусочных хранилищах с общими `Arc`-кусками (очереди кусков и страниц
/// — персистентные, `O(1)`), копируются только открытые части (≤ 64
/// элементов на хранилище, ≤ 4 КиБ текста) и счётчики активных колсайтов
/// (`O(глубины)`).
#[derive(Clone, Debug, Default)]
pub struct Lane {
    pub(super) message_identity_epoch: u64,
    pub(super) message_base: u64,
    messages_epoch: u64,
    messages_revision: u64,
    pub(super) name_changes: u64,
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
    pub(crate) messages: ChunkedVec<MessageEvent>,
    pub(crate) extras: ChunkedVec<ZoneExtra>,
    pub(crate) text: TextArena,
    pub(crate) message_text: TextArena,
    pub(crate) dead_message_text: usize,
    /// Байт текста, на которые никто не ссылается (после удаления).
    pub(crate) dead_text: usize,
    /// Записей `extras`, на которые никто не ссылается (зоны удалены).
    pub(crate) dead_extras: usize,
    /// Активные вхождения колсайтов (для рекурсии): редкий список пар
    /// «колсайт — вхождений», а не плотный массив по всем колсайтам — клон
    /// дорожки (первое изменение после снимка) копирует `O(глубины)`, а не
    /// десятки тысяч счётчиков.
    pub(crate) active: Vec<(u32, u16)>,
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
            message_identity_epoch: super::metadata::new_revision().0,
            messages_epoch: NEXT_MESSAGE_EPOCH.fetch_add(1, Ordering::Relaxed),
            name_changes: 1,
            thread_id,
            name,
            ..Self::default()
        }
    }

    /// Ключ содержимого сообщений внутри одной линии истории: эпоха дорожки и локальная
    /// ревизия. Append и удаление меняют ревизию; snapshot сохраняет её.
    /// Пересоздание после clear получает новую эпоху даже при том же id.
    /// Независимые изменяемые ветви клона требуют отдельной идентичности
    /// источника в кэше потребителя; одинаковая ревизия не сравнивает ветви.
    #[must_use]
    pub const fn messages_revision(&self) -> (u64, u64) {
        (self.messages_epoch, self.messages_revision)
    }

    /// Стабильная ссылка в этой линии истории; источник клона задаётся потребителем.
    #[must_use]
    pub fn message_ref(&self, index: usize) -> Option<super::MessageRef> {
        if index >= self.messages.len() {
            return None;
        }
        Some(super::MessageRef {
            thread_id: self.thread_id,
            epoch: self.message_identity_epoch,
            ordinal: self.message_base.checked_add(u64::try_from(index).ok()?)?,
        })
    }

    pub(super) fn prepare_message_append(&mut self) {
        if self
            .message_base
            .checked_add(self.messages.len() as u64)
            .is_none()
        {
            self.message_identity_epoch = super::metadata::new_revision().0;
            self.message_base = 0;
        }
    }

    pub(super) fn advance_message_base(&mut self, removed: usize) {
        if let Some(next) = self.message_base.checked_add(removed as u64) {
            self.message_base = next;
        } else {
            self.message_identity_epoch = super::metadata::new_revision().0;
            self.message_base = 0;
        }
    }

    pub(crate) fn touch_messages(&mut self) {
        if let Some(next) = self.messages_revision.checked_add(1) {
            self.messages_revision = next;
        } else {
            self.messages_epoch = NEXT_MESSAGE_EPOCH.fetch_add(1, Ordering::Relaxed);
            self.messages_revision = 0;
        }
    }

    pub(super) fn touch_name(&mut self) {
        self.name_changes = self.name_changes.wrapping_add(1);
        self.touch_messages();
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
        let lod = &sums.lod;
        let (runs, cur) = lod.level_for(max_merged_ns)?;
        let base = sums.base;
        let from = runs.partition_point(|r| r.end_ns <= range.start_ns);
        Some(
            runs.tail(from)
                .iter()
                .map(move |&r| lod.trim(r))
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
        Self::skip_until_with(&mut self.zones(depth).cursor(), from, t)
    }

    /// [`Lane::skip_until`] по курсору зон глубины (`zones(depth).cursor()`):
    /// обход окна, который читает зоны тем же курсором, не ищет заново часть
    /// хранилища ни в галопе, ни после него (следующая зона обычно рядом с
    /// найденной). Индексы — от начала вида курсора.
    #[must_use]
    pub fn skip_until_with(cur: &mut ChunkCursor<'_, Zone>, from: usize, t: u64) -> usize {
        let len = cur.view().len();
        if from >= len {
            return len;
        }
        let mut step = 1usize;
        let mut lo = from;
        let mut hi = from;
        while hi < len && cur.get(hi).is_some_and(|z| z.end_ns <= t) {
            lo = hi;
            hi = hi.saturating_add(step);
            step = step.saturating_mul(2);
        }
        // Граница — в `[lo, hi)`: двоичный поиск тем же курсором (отрезок
        // короткий и обычно в одной части).
        let mut hi = hi.min(len);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if cur.get(mid).is_some_and(|z| z.end_ns <= t) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn extra(&self, zone: &Zone) -> Option<&ZoneExtra> {
        self.extras.get(zone.extra_index()?)
    }

    /// Текст зоны (аргумент макроса, `ZoneText`); zone должна происходить из этой дорожки.
    /// Недоступность/неполноту отличают через arg_status.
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

    /// Стек вызовов зоны (`ZoneBeginEx` с флагом `callstack`, фаза 5b):
    /// `None` — зона без стека. Адреса — [`crate::Capture::callstack`].
    #[must_use]
    pub fn zone_callstack(&self, zone: &Zone) -> Option<CallstackId> {
        let id = self.extra(zone)?.callstack;
        (id != CallstackId::NONE).then_some(id)
    }

    /// Текст сообщения этой дорожки.
    #[must_use]
    /// message должна происходить из этой дорожки/согласованного снимка: span не глобальный id.
    pub fn message_text(&self, message: &MessageEvent) -> &str {
        self.message_text.get(message.text).unwrap_or("")
    }

    /// Отсутствующий аргумент отдельно от пустого, потерянного и частичного текста.
    #[must_use]
    pub fn arg_status(&self, zone: &Zone) -> Option<TextStatus> {
        let extra = self.extra(zone)?;
        extra.text.map(|_| extra.text_status)
    }
    /// Недоступный текст отличается от корректного пустого сообщения.
    #[must_use]
    pub fn message_text_status(&self, message: &MessageEvent) -> TextStatus {
        if message.text.is_missing() {
            TextStatus::Unavailable
        } else {
            TextStatus::Available
        }
    }

    fn span_text(&self, span: TextSpan) -> Option<&str> {
        self.text.get(span)
    }

    /// Все сообщения дорожки по времени (вид на кусочное хранилище).
    #[inline]
    #[must_use]
    pub fn messages(&self) -> ChunkSlice<'_, MessageEvent> {
        self.messages.view()
    }

    /// Сообщения в окне.
    #[must_use]
    pub fn messages_in(&self, range: TimeRange) -> ChunkSlice<'_, MessageEvent> {
        let all = self.messages.view();
        let from = all.partition_point(|m| m.time_ns < range.start_ns);
        let to = from + all.tail(from).partition_point(|m| m.time_ns < range.end_ns);
        all.slice(from..to)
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

    pub(crate) fn push_text(&mut self, text: &str) -> Result<TextSpan, TextStorageError> {
        self.text.try_push(text)
    }
    pub(crate) fn push_message_text(&mut self, text: &str) -> Result<TextSpan, TextStorageError> {
        self.message_text.try_push(text)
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
                    self.extras.truncate(i);
                    return None;
                }
                i
            }
        };
        self.extras.get_mut(index)
    }

    /// Дописать текст к зоне `depth` (через перевод строки).
    pub(crate) fn append_text(&mut self, depth: usize, text: &str) -> Result<(), TextStorageError> {
        let old = self
            .depths
            .get(depth)
            .and_then(|v| v.last())
            .and_then(|z| self.extras.get(z.extra_index()?))
            .and_then(|e| e.text);
        let previous = old.and_then(|span| self.span_text(span)).map(str::to_owned);
        let joined = previous.as_ref().map(|p| format!("{p}\n{text}"));
        let result = self.push_text(joined.as_deref().unwrap_or(text));
        match result {
            Ok(span) => {
                if let Some(old) = old {
                    self.dead_text += old.len as usize;
                }
                if let Some(extra) = self.extra_mut(depth) {
                    extra.text = Some(span);
                    if extra.text_status == TextStatus::Unavailable {
                        extra.text_status = TextStatus::Incomplete;
                    }
                }
                Ok(())
            }
            Err(error) => {
                if let Some(extra) = self.extra_mut(depth) {
                    if previous.is_some() {
                        extra.text_status = TextStatus::Incomplete;
                    } else {
                        extra.text = Some(TextSpan::MISSING);
                        extra.text_status = TextStatus::Unavailable;
                    }
                }
                Err(error)
            }
        }
    }

    /// Уплотнение транзакционное: отказ сохраняет исходные spans/данные.
    /// Зонная и message арены независимы; зона не переписывает message куски.
    pub(crate) fn maybe_compact_text(&mut self) -> Result<(), TextStorageError> {
        let zone_waste = self.dead_text >= 4096 && self.dead_text * 2 >= self.text.len();
        let extras_waste = self.dead_extras >= 1024 && self.dead_extras * 2 >= self.extras.len();
        let mut zone_replacement = None;
        let mut message_replacement = None;
        if zone_waste || extras_waste {
            let mut text = TextArena {
                max_pages: self.text.max_pages,
                ..TextArena::default()
            };
            let mut extras = ChunkedVec::default();
            let mut depths = self.depths.clone();
            let mut error = None;
            for zones in &mut depths {
                zones.update_where(
                    |z| z.extra_index().is_some(),
                    |z| {
                        if error.is_some() {
                            return;
                        }
                        let mut extra = self
                            .extras
                            .get(z.extra_index().unwrap_or(usize::MAX))
                            .copied()
                            .unwrap_or_default();
                        if let Some(span) = extra.text
                            && !span.is_missing()
                        {
                            match text.try_push(self.text.get(span).unwrap_or("")) {
                                Ok(new) => extra.text = Some(new),
                                Err(e) => {
                                    error = Some(e);
                                    return;
                                }
                            }
                        }
                        extras.push(extra);
                        z.set_extra_index(Some(extras.len() - 1));
                    },
                );
            }
            if let Some(error) = error {
                return Err(error);
            }
            zone_replacement = Some((depths, extras, text));
        }
        if self.dead_message_text >= 4096 && self.dead_message_text * 2 >= self.message_text.len() {
            let mut text = TextArena {
                max_pages: self.message_text.max_pages,
                ..TextArena::default()
            };
            let mut messages = ChunkedVec::default();
            for m in self.messages.view().iter() {
                let span = if m.text.is_missing() {
                    m.text
                } else {
                    text.try_push(self.message_text.get(m.text).unwrap_or(""))?
                };
                messages.push(MessageEvent { text: span, ..*m });
            }
            message_replacement = Some((messages, text));
        }
        if let Some((depths, extras, text)) = zone_replacement {
            self.depths = depths;
            self.extras = extras;
            self.text = text;
            self.dead_text = 0;
            self.dead_extras = 0;
        }
        if let Some((messages, text)) = message_replacement {
            self.messages = messages;
            self.message_text = text;
            self.dead_message_text = 0;
        }
        Ok(())
    }

    /// Счётчик активных вхождений колсайта (создаётся по требованию).
    ///
    /// Поиск — с конца: открывается и закрывается обычно самый недавний.
    /// Нулевые счётчики выбрасываются при добавлении нового, поэтому
    /// список не длиннее удвоенного числа одновременно активных колсайтов
    /// (≤ 2 × глубины).
    pub(crate) fn active_slot(&mut self, location: LocationId) -> Option<&mut u16> {
        let index = location.index()?;
        if index >= super::MAX_CALLSITE_INDEX {
            return None;
        }
        let key = u32::try_from(index).ok()?;
        let at = match self.active.iter().rposition(|&(k, _)| k == key) {
            Some(at) => at,
            None => {
                self.active.retain(|&(_, n)| n > 0);
                self.active.push((key, 0));
                self.active.len() - 1
            }
        };
        self.active.get_mut(at).map(|(_, n)| n)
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
            + self.active.capacity() * std::mem::size_of::<(u32, u16)>();
        let mut lod = 0;
        for s in &self.sums {
            let (sums, pyramid) = s.heap_bytes();
            index += sums;
            lod += pyramid;
        }
        let text = self.text.heap_bytes()
            + self.message_text.heap_bytes()
            + self.extras.heap_bytes()
            + self.messages.heap_bytes();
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
            lane.sums[0].on_close(z.start_ns, z.end_ns, lane.depths[0].view());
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
    fn compaction_copies_only_chunks_with_extras() {
        let mut lane = Lane::new(1, Arc::from("t"));
        lane.ensure_depth(0);
        // 8 кусков зон по 1024; приписки — у зон одного куска.
        for i in 0..1024 * 8u64 {
            let mut z = Zone::new(i * 10, LocationId::from_raw(1));
            z.end_ns = i * 10 + 5;
            lane.depths[0].push(z);
            if (3_000..3_010).contains(&i) {
                let span = lane.push_text("приписка").unwrap();
                lane.extra_mut(0).unwrap().text = Some(span);
            }
        }
        // Как после удержания: мёртвых приписок больше живых.
        lane.dead_extras = 5_000;
        lane.dead_text = 1 << 20;
        let snap = lane.clone();
        lane.maybe_compact_text().unwrap();
        assert_eq!(
            lane.depths[0].shared_chunks(&snap.depths[0]),
            lane.depths[0].full_chunks() - 1,
            "скопирован только кусок с приписками"
        );
        assert_eq!(lane.extras.len(), 10);
        assert_eq!(lane.dead_extras, 0);
        let zones = lane.zones(0);
        assert_eq!(lane.arg(&zones[3_005]), Some("приписка"));
        assert_eq!(lane.arg(&zones[3_010]), None);
        assert_eq!(snap.arg(&snap.zones(0)[3_005]), Some("приписка"));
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
            lane.sums[0].on_close(z.start_ns, z.end_ns, lane.depths[0].view());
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

    #[test]
    fn text_arena_page_boundaries() {
        let mut a = TextArena::default();
        // Пустой текст в пустой арене.
        let e = a.push("");
        assert_eq!(a.get(e), Some(""));
        // Страница заполнена ровно до конца (4000 + 96 = 4096).
        let x = "x".repeat(4000);
        let y = "y".repeat(96);
        let sx = a.push(&x);
        let sy = a.push(&y);
        assert_eq!(a.get(sx), Some(x.as_str()));
        assert_eq!(a.get(sy), Some(y.as_str()));
        assert_eq!(sy.off >> PAGE_BITS, 0, "та же страница");
        // Пустой текст после полной страницы — не смещение за её конец.
        let e = a.push("");
        assert_eq!(a.get(e), Some(""), "пустой после полной страницы");
        assert_eq!(e.off, 0, "канонический пустой span");
        let z = a.push("z");
        assert_eq!(a.get(z), Some("z"));
        // Ровно страница в пустой открытой части, затем пустой и обычный.
        let mut b = TextArena::default();
        let page = "p".repeat(PAGE);
        let sp = b.push(&page);
        assert_eq!(b.get(sp), Some(page.as_str()));
        let e = b.push("");
        assert_eq!(b.get(e), Some(""));
        let q = b.push("q");
        assert_eq!(b.get(q), Some("q"));
        assert_eq!(b.get(sp), Some(page.as_str()), "прежний текст цел");
        // Длиннее страницы — своя страница, соседи целы.
        let long = "L".repeat(PAGE + 123);
        let sl = b.push(&long);
        let after = b.push("после");
        assert_eq!(b.get(sl), Some(long.as_str()));
        assert_eq!(b.get(after), Some("после"));
        assert_eq!(b.get(q), Some("q"));
        assert_eq!(b.len(), PAGE + 1 + PAGE + 123 + "после".len());
    }

    #[test]
    fn text_arena_exhausted_pages_drop_text_without_panic() {
        let mut a = TextArena::with_max_pages(2);
        let big = "b".repeat(PAGE);
        let s0 = a.push(&big);
        let s1 = a.push(&big);
        // Третья страница за пределом: текст пропадает, паники нет.
        let lost = a.push("не влезло");
        assert_eq!(lost.len, 0);
        assert_eq!(a.get(lost).unwrap_or(""), "");
        assert_eq!(a.get(s0), Some(big.as_str()));
        assert_eq!(a.get(s1), Some(big.as_str()));
        let lost_long = a.push(&"c".repeat(PAGE * 2));
        assert_eq!(lost_long.len, 0);
    }

    #[test]
    fn text_arena_clone_shares_sealed_pages() {
        let mut a = TextArena::default();
        let spans: Vec<_> = (0..50)
            .map(|i| a.push(&format!("{i}:{}", "t".repeat(1000))))
            .collect();
        let snap = a.clone();
        assert!(a.pages.same_root(&snap.pages), "клон не копирует страницы");
        for i in 0..50 {
            a.push(&format!("новое {i} {}", "n".repeat(1000)));
        }
        for (i, span) in spans.iter().enumerate() {
            let want = format!("{i}:{}", "t".repeat(1000));
            assert_eq!(snap.get(*span), Some(want.as_str()));
            assert_eq!(a.get(*span), Some(want.as_str()));
        }
    }

    #[test]
    fn active_set_stays_small_and_counts_recursion() {
        let mut lane = Lane::new(1, Arc::from("t"));
        let id = |i: u32| LocationId::from_raw(i);
        // Тысячи колсайтов по очереди: список не растёт.
        for i in 1..5_000 {
            *lane.active_slot(id(i)).unwrap() += 1;
            *lane.active_slot(id(i)).unwrap() -= 1;
        }
        assert!(lane.active.len() <= 2, "{}", lane.active.len());
        // Рекурсия: счётчик одного колсайта.
        for _ in 0..3 {
            *lane.active_slot(id(7)).unwrap() += 1;
        }
        *lane.active_slot(id(8)).unwrap() += 1;
        assert_eq!(*lane.active_slot(id(7)).unwrap(), 3);
        assert_eq!(*lane.active_slot(id(8)).unwrap(), 1);
    }
}

#[cfg(test)]
mod status_storage_tests {
    use super::*;
    #[test]
    fn second_compaction_failure_preserves_both_arenas_and_event_spans() {
        let mut l = Lane::new(1, Arc::from("worker"));
        l.ensure_depth(0);
        l.depths[0].push(Zone::new(1, LocationId::from_raw(1)));
        let zone_span = l.push_text("zone-prefix").unwrap();
        l.extra_mut(0).unwrap().text = Some(zone_span);
        let message_span = l.push_message_text("message-prefix").unwrap();
        l.messages.push(MessageEvent {
            time_ns: 2,
            location: LocationId::NONE,
            level: Level::Info,
            color: None,
            callstack: CallstackId::NONE,
            text: message_span,
        });
        let snapshot = l.clone();
        l.dead_extras = 5000;
        l.dead_text = 5000;
        l.dead_message_text = 5000;
        l.message_text.max_pages = 0;
        assert_eq!(
            l.maybe_compact_text(),
            Err(TextStorageError::AddressSpaceExhausted)
        );
        assert_eq!(l.extras.get(0).unwrap().text, Some(zone_span));
        assert_eq!(l.messages.get(0).unwrap().text, message_span);
        assert_eq!(l.arg(&l.zones(0)[0]), Some("zone-prefix"));
        assert_eq!(l.message_text(&l.messages()[0]), "message-prefix");
        assert_eq!(
            (l.dead_extras, l.dead_text, l.dead_message_text),
            (5000, 5000, 5000)
        );
        assert!(l.text.pages.same_root(&snapshot.text.pages));
        assert!(l.message_text.pages.same_root(&snapshot.message_text.pages));
        assert_eq!(snapshot.arg(&snapshot.zones(0)[0]), Some("zone-prefix"));
        assert_eq!(
            snapshot.message_text(&snapshot.messages()[0]),
            "message-prefix"
        );
    }
}
