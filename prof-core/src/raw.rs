//! Сырые записи кольца потока и их перекодирование в wire-блоки.
//!
//! Это граница между «передним краем» записи и остальным ядром: любой
//! писатель (безопасный `Profiler` или быстрый передний край `prof-fast`,
//! фича `fast`) кладёт в кольцо ([`crate::ring`]) записи этой раскладки, а
//! [`Transcoder`] превращает их в блоки формата §3 ([`crate::format`]).
//! Раскладка внутренняя для процесса и не сохраняется в файлы.
//!
//! ```text
//! слово 0 = kind:8 | len:8 | aux:16 | id:32      (len — слов после заголовка)
//! слово 1 = тик
//! дальше  = payload (значение, длина текста, текст по 8 байт LE)
//! ```
//!
//! | kind | aux | id | payload после тика |
//! |---|---|---|---|
//! | `BEGIN` | глубина | колсайт | — |
//! | `BEGIN_TEXT` | глубина | колсайт | длина, текст |
//! | `BEGIN_STACK` | глубина | колсайт | стек, `[длина, текст]` |
//! | `END` | глубина | флаги (`END_UNTERMINATED`) | — |
//! | `FRAME` / `FRAME_START` / `FRAME_END` | — | набор | — |
//! | `PLOT` / `COUNTER` | — | ряд | `f64` |
//! | `MESSAGE` | уровень | колсайт | цвет \| стек << 32, длина, текст |
//! | `GAP` | открытых зон | — | событий, тик первой потери |
//! | `EXT` | wire-вид | бит 0 — «со временем» | длина, байты |
//! | `ZONE_TEXT` | глубина | — | длина, текст |
//! | `ZONE_VALUE` | глубина | тег значения | биты значения |
//! | `ZONE_COLOR` | глубина | `0xRRGGBB` | — |
//! | `ANNOTATION` | — | колсайт | тик конца, цвет, длина, текст |
//! | `LOCK` | вид записи, «разделяемо» | блокировка | экземпляр \| место << 32 (у «ждёт» — стек << 32) |
//! | `MEM` | операция, флаги | пул / пространство | см. [`MEM`] |

use crate::format::{
    AllocRecord, BlockMeta, BlockWriter, Level, LockOp, MAX_BLOCK_BYTES, ReallocRecord, ZoneValue,
    color_of, kind as wire,
};
use std::collections::HashMap;

use crate::control::ControlRecord;
use crate::location::LocationId;

/// Начало зоны.
pub const BEGIN: u8 = 1;
/// Начало зоны с текстом.
pub const BEGIN_TEXT: u8 = 2;
/// Конец зоны.
pub const END: u8 = 3;
/// Отметка кадра.
pub const FRAME: u8 = 4;
/// График.
pub const PLOT: u8 = 5;
/// Прирост счётчика.
pub const COUNTER: u8 = 6;
/// Сообщение.
pub const MESSAGE: u8 = 7;
/// Потеря событий.
pub const GAP: u8 = 8;
/// Запись расширения.
pub const EXT: u8 = 9;
/// Текст к открытой зоне.
pub const ZONE_TEXT: u8 = 10;
/// Число к открытой зоне.
pub const ZONE_VALUE: u8 = 11;
/// Цвет открытой зоны.
pub const ZONE_COLOR: u8 = 12;
/// Начало разрывного кадра.
pub const FRAME_START: u8 = 13;
/// Конец разрывного кадра.
pub const FRAME_END: u8 = 14;
/// Аннотация интервала.
pub const ANNOTATION: u8 = 15;
/// Событие блокировки: `aux` — вид записи формата (`kind::LOCK_*`) и бит
/// `0x100` «разделяемо», `id` — колсайт блокировки; слова: время,
/// экземпляр | колсайт места захвата << 32 (у «ждёт» — id стека места
/// ожидания << 32, 0 — без стека).
pub const LOCK: u8 = 16;

/// Событие учёта памяти ([`crate::mem`]): `aux` — операция (`MEM_ALLOC`,
/// `MEM_FREE`, `MEM_REALLOC`) и флаги `MEM_WEIGHTED` / `MEM_OWN_SPACE`,
/// `id` — пул (у освобождения — адресное пространство). Слова после тика:
///
/// * выделение: адрес, размер, `align | стек << 32`, `[вес]`;
/// * освобождение: адрес;
/// * перевыделение: старый адрес, новый адрес, размер,
///   `align | стек << 32`, тик освобождения, `[вес]`.
pub const MEM: u8 = 17;
/// Операция `MEM`: выделение.
pub const MEM_ALLOC: u16 = 0;
/// Операция `MEM`: освобождение.
pub const MEM_FREE: u16 = 1;
/// Операция `MEM`: перевыделение.
pub const MEM_REALLOC: u16 = 2;
/// Флаг `MEM`: последнее слово — учётный вес (семплинг).
pub const MEM_WEIGHTED: u16 = 0x10;
/// Флаг `MEM`: адресное пространство — сам пул (ручной учёт своего
/// аллокатора), а не куча процесса.
pub const MEM_OWN_SPACE: u16 = 0x20;

/// Начало зоны со стеком вызовов (фаза 5b): `aux` — глубина, `id` —
/// колсайт; слова после тика: id стека (`DefCallstack`), `[длина, текст]`
/// (аргумент зоны, как у `BEGIN_TEXT`; нет — зона без текста).
pub const BEGIN_STACK: u8 = 18;

/// Флаг `END`: конец синтезирован (внутренний гард забыт).
pub const END_UNTERMINATED: u32 = 1;

/// Самая длинная сырая запись, слов (заголовок + 255).
pub const MAX_RECORD_WORDS: usize = 256;

/// Заголовок записи.
#[inline(always)]
#[must_use]
pub const fn header(kind: u8, len: u8, aux: u16, id: u32) -> u64 {
    (kind as u64) | ((len as u64) << 8) | ((aux as u64) << 16) | ((id as u64) << 32)
}

/// Слов на текст из `bytes` байт.
#[inline]
#[must_use]
pub const fn text_words(bytes: usize) -> usize {
    bytes.div_ceil(8)
}

/// Разобранный заголовок.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Head {
    kind: u8,
    len: usize,
    aux: u16,
    id: u32,
}

#[inline]
fn head(word: u64) -> Head {
    Head {
        kind: (word & 0xFF) as u8,
        len: ((word >> 8) & 0xFF) as usize,
        aux: ((word >> 16) & 0xFFFF) as u16,
        id: (word >> 32) as u32,
    }
}

/// Источник слов: срез `u64`, срез атомиков или окно кольца.
pub trait Words {
    /// Число слов.
    fn len(&self) -> usize;
    /// Слово `i` (`i < len`).
    fn at(&self, i: usize) -> u64;
    /// Пусто.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Words for [u64] {
    #[inline]
    fn len(&self) -> usize {
        <[u64]>::len(self)
    }
    #[inline]
    fn at(&self, i: usize) -> u64 {
        self[i]
    }
}

impl Words for [std::sync::atomic::AtomicU64] {
    #[inline]
    fn len(&self) -> usize {
        <[std::sync::atomic::AtomicU64]>::len(self)
    }
    #[inline]
    fn at(&self, i: usize) -> u64 {
        self[i].load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Куда складывать готовые блоки.
pub trait BlockSink {
    /// Взять пустой буфер под блок (переиспользование памяти).
    fn buffer(&mut self) -> Vec<u8>;
    /// Готовый блок потока `stream_id` с метаданными для индекса.
    fn block(&mut self, stream_id: u32, bytes: Vec<u8>, meta: BlockMeta);
}

/// Перекодировщик одного потока ОС: сырые записи → wire-блоки ≤ 60 КиБ.
///
/// # Фильтр коротких зон (SPEC §4.6)
///
/// [`Transcoder::set_min_zone_ticks`] включает фильтр: пара `BEGIN`/`END`
/// **без детей и без приписок** (текст, число, цвет после начала), короче
/// порога, не попадает в поток, а учитывается агрегатом
/// [`crate::control::kind::FILTERED_ZONES`] (число, сумма и максимум
/// длительностей по колсайту; пишется при [`Transcoder::flush`]).
/// Фильтр работает здесь, при перекодировании: горячий путь не платит
/// ничего, но и не экономит — кольцо, потери и стоимость записи те же,
/// меньше становятся поток, файл и `Capture`. Начало зоны придерживается,
/// пока не станет ясно, лист ли она и коротка ли; следующая запись
/// (или выход потока) выпускает его — порядок записей не меняется.
/// Время отброшенных листьев остаётся в собственном времени родителя.
/// События блокировок и учёта памяти внутри придержанной зоны её не
/// выпускают (иначе каждая зона с `lock()` или выделением проходила бы
/// фильтр): они придерживаются вместе с ней и пишутся следом за её
/// началом или — если зона отброшена — сами по себе, в том же порядке
/// (выделения тогда приписываются родителю: «дельта по зоне» идёт к
/// ближайшей записанной зоне).
///
/// # Перепись колсайтов
///
/// [`Transcoder::set_census`] включает подсчёт завершённых зон и их
/// суммарной длительности по колсайтам ([`Transcoder::take_census`]) —
/// основа авто-приглушения шумных колсайтов (`control::AutoMute`).
#[derive(Debug)]
pub struct Transcoder {
    stream_id: u32,
    seq: u64,
    writer: BlockWriter,
    open: bool,
    text: Vec<u8>,
    dropped_before: u64,
    min_zone_ticks: u64,
    /// Придержанное начало зоны (фильтр коротких зон).
    pending: Option<Pending>,
    pending_text: Vec<u8>,
    /// События блокировок и памяти внутри придержанной зоны.
    held: Vec<Held>,
    /// Записей учёта памяти перекодировано за жизнь перекодировщика.
    memory_records: u64,
    /// Отброшенные фильтром зоны по колсайтам (индекс — сырой id).
    filtered: Accs,
    /// Всего отброшено фильтром за жизнь перекодировщика.
    filtered_count: u64,
    census: Option<Census>,
}

/// Придержанное начало зоны.
#[derive(Copy, Clone, Debug)]
struct Pending {
    tick: u64,
    id: u32,
    depth: u16,
    text: bool,
    /// Id стека вызовов (0 — без стека).
    stack: u32,
}

/// Придержанная сырая запись (`LOCK` или `MEM`) целиком: заголовок, тик,
/// слова.
#[derive(Copy, Clone, Debug)]
struct Held {
    len: usize,
    words: [u64; MAX_HELD_WORDS],
}

/// Самая длинная придерживаемая запись, слов (перевыделение с весом — 8).
const MAX_HELD_WORDS: usize = 8;

/// Предел придержанных записей: больше — зона выпускается.
const MAX_PENDING_LOCKS: usize = 64;

/// Событие блокировки из сырой записи: `aux` — вид записи и бит
/// «разделяемо», `word` — экземпляр и место захвата.
fn lock_op(aux: u16, word: u64) -> Option<LockOp> {
    Some(match (aux & 0xFF) as u8 {
        wire::LOCK_WAIT => LockOp::Wait,
        wire::LOCK_MARK => LockOp::Mark {
            site: LocationId::from_raw((word >> 32) as u32),
        },
        wire::LOCK_OBTAIN => LockOp::Obtain {
            shared: aux & 0x100 != 0,
        },
        wire::LOCK_RELEASE => LockOp::Release,
        _ => return None,
    })
}

/// Число, сумма и максимум длительностей зон колсайта.
#[derive(Copy, Clone, Debug, Default)]
struct ZoneAcc {
    count: u64,
    total: u64,
    max: u64,
}

/// Плотная таблица: id колсайтов плотные с единицы, поиск — индекс.
const DENSE_IDS: usize = 1 << 16;

/// Агрегаты зон по колсайтам: плотная таблица для первых 65 536 id,
/// карта — для остальных (испорченный id не раздувает память).
#[derive(Debug, Default)]
struct Accs {
    dense: Vec<ZoneAcc>,
    sparse: HashMap<u32, ZoneAcc>,
    touched: Vec<u32>,
}

impl Accs {
    fn slot(&mut self, id: u32) -> &mut ZoneAcc {
        let index = id as usize;
        if index < DENSE_IDS {
            if index >= self.dense.len() {
                self.dense.resize(index + 1, ZoneAcc::default());
            }
            &mut self.dense[index]
        } else {
            self.sparse.entry(id).or_default()
        }
    }

    /// Учесть зону колсайта `id` длительностью `ticks`.
    fn add(&mut self, id: u32, ticks: u64) {
        let a = self.slot(id);
        let fresh = a.count == 0;
        a.count += 1;
        a.total = a.total.saturating_add(ticks);
        a.max = a.max.max(ticks);
        if fresh {
            self.touched.push(id);
        }
    }

    fn is_empty(&self) -> bool {
        self.touched.is_empty()
    }

    /// Отдать накопленное (в порядке первого появления) и обнулить.
    fn drain(&mut self, mut f: impl FnMut(u32, ZoneAcc)) {
        let touched = std::mem::take(&mut self.touched);
        for &id in &touched {
            let a = std::mem::take(self.slot(id));
            f(id, a);
        }
        self.sparse.clear();
        // Буфер списка — обратно, без аллокации в следующий раз.
        self.touched = touched;
        self.touched.clear();
    }
}

/// Перепись завершённых зон по колсайтам.
#[derive(Debug, Default)]
struct Census {
    acc: Accs,
    /// Открытые зоны по глубине: `(колсайт, тик начала)`, 0 — неизвестна.
    open: Vec<(u32, u64)>,
}

impl Census {
    fn begin(&mut self, depth: u16, id: u32, tick: u64) {
        let depth = usize::from(depth);
        self.open.resize(depth, (0, 0));
        self.open.push((id, tick));
    }

    fn end(&mut self, depth: u16, tick: u64) {
        let depth = usize::from(depth);
        if let Some(&(id, start)) = self.open.get(depth) {
            if id != 0 {
                self.acc.add(id, tick.saturating_sub(start));
            }
            self.open.truncate(depth);
        }
    }
}

/// Запас под самую длинную запись, чтобы блок не превысил лимит.
const HEADROOM: usize = MAX_RECORD_WORDS * 8 + 64;

impl Transcoder {
    /// Для потока `stream_id`, блоки с `seq` 0.
    #[must_use]
    pub fn new(stream_id: u32) -> Self {
        Self {
            stream_id,
            seq: 0,
            writer: BlockWriter::new(),
            open: false,
            text: Vec::new(),
            dropped_before: 0,
            min_zone_ticks: 0,
            pending: None,
            pending_text: Vec::new(),
            held: Vec::new(),
            memory_records: 0,
            filtered: Accs::default(),
            filtered_count: 0,
            census: None,
        }
    }

    /// Поток.
    #[inline]
    #[must_use]
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Номер следующего блока.
    #[inline]
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.seq
    }

    /// Учесть потери (попадут в `dropped_before` следующего блока).
    pub fn add_dropped(&mut self, events: u64) {
        self.dropped_before += events;
    }

    /// Порог фильтра коротких зон, тики (0 — фильтра нет). См. описание
    /// типа.
    pub fn set_min_zone_ticks(&mut self, ticks: u64) {
        self.min_zone_ticks = ticks;
    }

    /// Порог фильтра коротких зон, тики.
    #[inline]
    #[must_use]
    pub fn min_zone_ticks(&self) -> u64 {
        self.min_zone_ticks
    }

    /// Зон, отброшенных фильтром коротких зон за жизнь перекодировщика.
    #[inline]
    #[must_use]
    pub fn filtered_zones(&self) -> u64 {
        self.filtered_count
    }

    /// Записей учёта памяти (`MemAlloc`/`MemFree`/`MemRealloc`),
    /// перекодированных за жизнь перекодировщика.
    #[inline]
    #[must_use]
    pub fn memory_records(&self) -> u64 {
        self.memory_records
    }

    /// Включить или выключить перепись колсайтов.
    pub fn set_census(&mut self, on: bool) {
        match (on, self.census.is_some()) {
            (true, false) => self.census = Some(Census::default()),
            (false, true) => self.census = None,
            _ => {}
        }
    }

    /// Забрать перепись с прошлого вызова: `f(колсайт, зон, сумма тиков)`.
    pub fn take_census(&mut self, mut f: impl FnMut(LocationId, u64, u64)) {
        if let Some(c) = &mut self.census {
            c.acc
                .drain(|id, a| f(LocationId::from_raw(id), a.count, a.total));
        }
    }

    fn ensure(&mut self, sink: &mut dyn BlockSink) {
        if self.open && self.writer.len() + HEADROOM > MAX_BLOCK_BYTES {
            self.close_block(sink);
        }
        if !self.open {
            let buf = sink.buffer();
            let dropped = std::mem::take(&mut self.dropped_before);
            self.writer.begin(buf, self.stream_id, self.seq, dropped);
            self.seq += 1;
            self.open = true;
        }
    }

    fn close_block(&mut self, sink: &mut dyn BlockSink) {
        if self.open {
            self.open = false;
            let (bytes, meta) = self.writer.finish_with_meta();
            sink.block(self.stream_id, bytes, meta);
        }
    }

    /// Выпустить придержанное начало зоны (и события блокировок за ним).
    /// Проверка встраивается в цикл перекодирования (зовётся на каждой
    /// записи, а придержанное начало бывает только с фильтром коротких
    /// зон).
    #[inline(always)]
    fn release_pending(&mut self, sink: &mut dyn BlockSink) {
        if self.pending.is_some() {
            self.release_pending_slow(sink);
        }
    }

    #[inline(never)]
    fn release_pending_slow(&mut self, sink: &mut dyn BlockSink) {
        if let Some(p) = self.pending.take() {
            self.ensure(sink);
            let id = LocationId::from_raw(p.id);
            if p.text {
                let text = crate::format::utf8_prefix(&self.pending_text);
                self.writer
                    .zone_begin_stacked(p.tick, id, Some(text), None, None, p.stack);
            } else {
                self.writer
                    .zone_begin_stacked(p.tick, id, None, None, None, p.stack);
            }
            self.write_held(sink);
        }
    }

    /// Записать придержанные события блокировок и памяти.
    fn write_held(&mut self, sink: &mut dyn BlockSink) {
        for i in 0..self.held.len() {
            let held = self.held[i];
            self.ensure(sink);
            let words = &held.words[..held.len];
            self.write_record(head(words[0]), words[1], words, 0, held.len);
        }
        self.held.clear();
    }

    fn write_lock(&mut self, tick: u64, aux: u16, id: u32, word: u64) {
        match lock_op(aux, word) {
            // «Ждёт»: старшая половина слова — стек места ожидания.
            Some(LockOp::Wait) => self.writer.lock_wait(
                tick,
                LocationId::from_raw(id),
                word as u32,
                (word >> 32) as u32,
            ),
            Some(op) => self
                .writer
                .lock(op, tick, LocationId::from_raw(id), word as u32),
            None => {}
        }
    }

    /// Записать агрегаты отброшенных фильтром зон.
    fn write_filtered(&mut self, sink: &mut dyn BlockSink) {
        if self.filtered.is_empty() {
            return;
        }
        let mut records = Vec::new();
        self.filtered.drain(|id, a| {
            records.push(ControlRecord::FilteredZones {
                callsite: LocationId::from_raw(id),
                count: a.count,
                total_ticks: a.total,
                max_ticks: a.max,
            });
        });
        for record in records {
            let (kind, payload) = record.encode();
            self.ensure(sink);
            self.writer.raw(kind, &payload);
        }
    }

    /// Закрыть текущий блок (если открыт) и отдать его. Агрегаты
    /// отброшенных фильтром зон пишутся перед закрытием; придержанное
    /// начало зоны остаётся ждать своего конца.
    pub fn flush(&mut self, sink: &mut dyn BlockSink) {
        self.write_filtered(sink);
        self.close_block(sink);
    }

    /// Отметить завершение потока (запись `ThreadExit`).
    pub fn thread_exit(&mut self, sink: &mut dyn BlockSink) {
        self.release_pending(sink);
        self.write_filtered(sink);
        self.ensure(sink);
        self.writer.thread_exit(self.stream_id);
    }

    /// Придержать запись `words[start..end]` вместе с придержанным началом
    /// зоны, если та ещё может оказаться короткой. `false` — не
    /// придержана (выпустить зону и писать как обычно).
    fn hold<W: Words + ?Sized>(&mut self, words: &W, start: usize, end: usize, tick: u64) -> bool {
        let len = end - start;
        let Some(p) = self.pending else {
            return false;
        };
        if tick.saturating_sub(p.tick) >= self.min_zone_ticks
            || self.held.len() >= MAX_PENDING_LOCKS
            || len > MAX_HELD_WORDS
        {
            return false;
        }
        let mut held = Held {
            len,
            words: [0; MAX_HELD_WORDS],
        };
        for (k, slot) in held.words[..len].iter_mut().enumerate() {
            *slot = words.at(start + k);
        }
        self.held.push(held);
        true
    }

    /// Записать одну сырую запись `words[start..end]` (блок открыт).
    fn write_record<W: Words + ?Sized>(
        &mut self,
        h: Head,
        tick: u64,
        words: &W,
        start: usize,
        end: usize,
    ) {
        let id = LocationId::from_raw(h.id);
        match h.kind {
            BEGIN => self.writer.zone_begin(tick, id),
            BEGIN_TEXT => {
                let text = read_text(&mut self.text, words, start + 2, end);
                self.writer.zone_begin_text(tick, id, text);
            }
            BEGIN_STACK if h.len >= 2 => {
                let stack = words.at(start + 2) as u32;
                let text = (h.len >= 3).then(|| read_text(&mut self.text, words, start + 3, end));
                self.writer
                    .zone_begin_stacked(tick, id, text, None, None, stack);
            }
            END => self.writer.zone_end(tick, h.id & END_UNTERMINATED != 0),
            FRAME => self.writer.frame_mark(tick, id),
            FRAME_START => self.writer.frame_start(tick, id),
            FRAME_END => self.writer.frame_end(tick, id),
            LOCK if h.len >= 2 => {
                let w = words.at(start + 2);
                self.write_lock(tick, h.aux, h.id, w);
            }
            PLOT | COUNTER if h.len >= 2 => {
                let value = f64::from_bits(words.at(start + 2));
                self.writer.plot(tick, id, value, h.kind == COUNTER);
            }
            MESSAGE if h.len >= 2 => {
                // Цвет — младшая половина слова, стек — старшая.
                let packed = words.at(start + 2);
                let color = color_of(packed as u32);
                let text = read_text(&mut self.text, words, start + 3, end);
                self.writer.message_stacked(
                    tick,
                    Level::from_u8(h.aux as u8),
                    color,
                    id,
                    text,
                    (packed >> 32) as u32,
                );
            }
            GAP if h.len >= 3 => {
                let events = words.at(start + 2);
                let from_tick = words.at(start + 3);
                self.writer
                    .gap(self.stream_id, from_tick, tick, events, h.aux);
            }
            EXT => {
                let kind = u8::try_from(h.aux).unwrap_or(0xFF);
                let bytes = read_bytes(&mut self.text, words, start + 2, end);
                if h.id & 1 != 0 {
                    self.writer.raw_timed(kind, tick, bytes);
                } else {
                    self.writer.raw(kind, bytes);
                }
            }
            ZONE_TEXT => {
                let text = read_text(&mut self.text, words, start + 2, end);
                self.writer.zone_text(text);
            }
            ZONE_VALUE if h.len >= 2 => {
                if let Some(value) = ZoneValue::from_raw(h.id as u8, words.at(start + 2)) {
                    self.writer.zone_value(value);
                }
            }
            ZONE_COLOR => self.writer.zone_color(h.id),
            ANNOTATION if h.len >= 3 => {
                let end_tick = words.at(start + 2);
                let color = color_of(words.at(start + 3) as u32);
                let text = read_text(&mut self.text, words, start + 4, end);
                self.writer.annotation(tick, end_tick, color, text);
            }
            MEM => self.write_mem(h, tick, words, start),
            _ => {}
        }
    }

    /// Сырая запись `MEM` → `MemAlloc` / `MemFree` / `MemRealloc`.
    fn write_mem<W: Words + ?Sized>(&mut self, h: Head, tick: u64, words: &W, start: usize) {
        let w = |k: usize| words.at(start + k);
        let own = h.aux & MEM_OWN_SPACE != 0;
        let weighted = h.aux & MEM_WEIGHTED != 0;
        let space = if own { h.id } else { 0 };
        match h.aux & 0xF {
            MEM_ALLOC if h.len >= 4 + usize::from(weighted) => {
                let packed = w(4);
                self.writer.mem_alloc(
                    tick,
                    &AllocRecord {
                        ptr: w(2),
                        size: w(3),
                        align: packed & 0xFFFF_FFFF,
                        pool: h.id,
                        callstack: (packed >> 32) as u32,
                        weight: if weighted { w(5) } else { 0 },
                        space,
                        zone: 0,
                        thread: 0,
                    },
                );
            }
            MEM_FREE if h.len >= 2 => self.writer.mem_free(tick, w(2), h.id, 0),
            MEM_REALLOC if h.len >= 6 + usize::from(weighted) => {
                let packed = w(5);
                self.writer.mem_realloc(
                    tick,
                    &ReallocRecord {
                        old_ptr: w(2),
                        new_ptr: w(3),
                        new_size: w(4),
                        align: packed & 0xFFFF_FFFF,
                        pool: h.id,
                        callstack: (packed >> 32) as u32,
                        free_tick: w(6).min(tick),
                        weight: if weighted { w(7) } else { 0 },
                        space,
                        zone: 0,
                    },
                );
            }
            _ => return,
        }
        self.memory_records += 1;
    }

    /// Перекодировать сырые записи `words[from..to]`. Возвращает, сколько
    /// слов разобрано (до границы последней целой записи). Неизвестные
    /// виды пропускаются; испорченный заголовок (`len` 0) обрывает разбор —
    /// остаток считается разобранным.
    pub fn transcode<W: Words + ?Sized>(
        &mut self,
        words: &W,
        from: usize,
        to: usize,
        sink: &mut dyn BlockSink,
    ) -> usize {
        let to = to.min(words.len());
        let mut i = from;
        while i < to {
            let h = head(words.at(i));
            if h.len == 0 {
                return to - from;
            }
            let end = i + 1 + h.len;
            if end > to {
                break;
            }
            let tick = words.at(i + 1);
            i = end;
            // Перепись и фильтр коротких зон — до записи.
            match h.kind {
                BEGIN | BEGIN_TEXT | BEGIN_STACK => {
                    if let Some(c) = &mut self.census {
                        c.begin(h.aux, h.id, tick);
                    }
                    // Ребёнок начался — начало родителя больше не держим.
                    self.release_pending(sink);
                    if self.min_zone_ticks > 0 {
                        // Слово после тика: у `BEGIN_STACK` — стек, дальше
                        // (если есть) длина и текст; у `BEGIN_TEXT` — длина.
                        let first = end - h.len + 1;
                        let (stack, text_at) = match h.kind {
                            BEGIN_STACK if h.len >= 2 => (words.at(first) as u32, Some(first + 1)),
                            BEGIN_TEXT => (0, Some(first)),
                            _ => (0, None),
                        };
                        let text_at = text_at.filter(|&at| at < end);
                        self.pending = Some(Pending {
                            tick,
                            id: h.id,
                            depth: h.aux,
                            text: text_at.is_some(),
                            stack,
                        });
                        if let Some(at) = text_at {
                            let text = read_bytes(&mut self.text, words, at, end);
                            self.pending_text.clear();
                            self.pending_text.extend_from_slice(text);
                        }
                        continue;
                    }
                }
                END => {
                    if let Some(c) = &mut self.census {
                        c.end(h.aux, tick);
                    }
                    if let Some(p) = self.pending
                        && p.depth == h.aux
                        && h.id & END_UNTERMINATED == 0
                    {
                        let ticks = tick.saturating_sub(p.tick);
                        if ticks < self.min_zone_ticks {
                            self.pending = None;
                            self.filtered.add(p.id, ticks);
                            self.filtered_count += 1;
                            // Блокировки и память отброшенной зоны — сами
                            // по себе.
                            self.write_held(sink);
                            continue;
                        }
                    }
                    self.release_pending(sink);
                }
                LOCK if h.len >= 2 => {
                    // Внутри придержанной зоны, которая ещё может
                    // оказаться короткой, — придержать вместе с ней
                    // только «захвачена»/«отпущена». «Ждёт» и место
                    // захвата — никогда: поток может так и не дождаться
                    // (взаимоблокировка), и придержанное ожидание вместе с
                    // началом зоны не дошло бы до истории вовсе.
                    let op = (h.aux & 0xFF) as u8;
                    if (op == wire::LOCK_OBTAIN || op == wire::LOCK_RELEASE)
                        && self.hold(words, end - h.len - 1, end, tick)
                    {
                        continue;
                    }
                    self.release_pending(sink);
                }
                // Память внутри придержанной зоны — придержать вместе с
                // ней (как «захвачена»/«отпущена»).
                MEM if self.hold(words, end - h.len - 1, end, tick) => continue,
                _ => self.release_pending(sink),
            }
            self.ensure(sink);
            self.write_record(h, tick, words, end - h.len - 1, end);
        }
        i - from
    }
}

/// Байты сырой записи: слово длины по `len_at`, дальше байты до `end`.
fn read_bytes<'t, W: Words + ?Sized>(
    buf: &'t mut Vec<u8>,
    words: &W,
    len_at: usize,
    end: usize,
) -> &'t [u8] {
    buf.clear();
    if len_at >= end {
        return buf;
    }
    let n = usize::try_from(words.at(len_at)).unwrap_or(0);
    for w in len_at + 1..end {
        buf.extend_from_slice(&words.at(w).to_le_bytes());
    }
    buf.truncate(n);
    buf
}

/// Текст сырой записи: слово длины по `len_at`, дальше байты до `end`.
fn read_text<'t, W: Words + ?Sized>(
    buf: &'t mut Vec<u8>,
    words: &W,
    len_at: usize,
    end: usize,
) -> &'t str {
    crate::format::utf8_prefix(read_bytes(buf, words, len_at, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{BlockReader, Record};

    struct Out(Vec<(u32, Vec<u8>)>);
    impl BlockSink for Out {
        fn buffer(&mut self) -> Vec<u8> {
            Vec::new()
        }
        fn block(&mut self, stream_id: u32, bytes: Vec<u8>, meta: BlockMeta) {
            assert_eq!(meta, BlockMeta::scan(&bytes));
            self.0.push((stream_id, bytes));
        }
    }

    #[test]
    fn raw_records_become_wire_records() {
        let text = "hi there";
        let mut words = vec![
            header(BEGIN, 1, 0, 5),
            100,
            header(BEGIN_TEXT, 3, 1, 6),
            101,
            text.len() as u64,
            u64::from_le_bytes(text.as_bytes().try_into().unwrap()),
            header(ZONE_VALUE, 2, 2, 0),
            101,
            (-3i64) as u64,
            header(ZONE_COLOR, 1, 2, 0x00AB_CDEF),
            101,
            header(END, 1, 1, END_UNTERMINATED),
            102,
            header(END, 1, 0, 0),
            103,
            header(FRAME_START, 1, 0, 9),
            104,
        ];
        words.push(header(99, 1, 0, 0)); // неизвестный вид
        words.push(0);
        words.push(header(BEGIN, 1, 0, 5)); // оборванная запись
        let mut t = Transcoder::new(7);
        let mut out = Out(Vec::new());
        let used = t.transcode(words.as_slice(), 0, words.len(), &mut out);
        assert_eq!(used, words.len() - 1, "оборванный хвост не разобран");
        t.flush(&mut out);
        assert_eq!(out.0.len(), 1);
        let recs: Vec<_> = BlockReader::new(&out.0[0].1)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(recs.len(), 7);
        assert_eq!(
            recs[1],
            Record::ZoneBegin {
                tick: 101,
                callsite: LocationId::from_raw(6),
                text: Some("hi there"),
                text_status: crate::format::TextStatus::Available,
                value: None,
                color: None,
                callstack: 0,
            }
        );
        assert_eq!(
            recs[2],
            Record::ZoneValue {
                value: ZoneValue::I64(-3)
            }
        );
        assert_eq!(recs[3], Record::ZoneColor { color: 0xABCDEF });
        assert_eq!(
            recs[4],
            Record::ZoneEnd {
                tick: 102,
                unterminated: true
            }
        );
    }

    fn records(out: &Out) -> Vec<Record<'_>> {
        out.0
            .iter()
            .flat_map(|(_, b)| BlockReader::new(b).unwrap().map(Result::unwrap))
            .collect()
    }

    #[test]
    fn short_leaf_zones_are_filtered_and_accounted() {
        let text = "t";
        let words = [
            header(BEGIN, 1, 0, 1), // родитель: 100..200, дети — не лист
            100,
            header(BEGIN, 1, 1, 2), // короткий лист: 5 тиков — выброшен
            110,
            header(END, 1, 1, 0),
            115,
            header(BEGIN_TEXT, 3, 1, 3), // короткий с текстом — выброшен
            120,
            text.len() as u64,
            u64::from(b't'),
            header(END, 1, 1, 0),
            121,
            header(BEGIN, 1, 1, 2), // длинный лист: 50 тиков — остаётся
            130,
            header(END, 1, 1, 0),
            180,
            header(BEGIN, 1, 1, 4), // короткий, но с припиской — остаётся
            181,
            header(ZONE_COLOR, 1, 1, 0xFF),
            181,
            header(END, 1, 1, 0),
            182,
            header(END, 1, 0, 0),
            200,
        ];
        let mut t = Transcoder::new(1);
        t.set_min_zone_ticks(10);
        let mut out = Out(Vec::new());
        // По записи за вызов: придержанное начало переживает границы.
        let mut at = 0;
        while at < words.len() {
            let len = ((words[at] >> 8) & 0xFF) as usize + 1;
            t.transcode(&words[..], at, at + len, &mut out);
            at += len;
        }
        t.flush(&mut out);
        let recs = records(&out);
        let begins: Vec<u32> = recs
            .iter()
            .filter_map(|r| match r {
                Record::ZoneBegin { callsite, .. } => Some(callsite.raw()),
                _ => None,
            })
            .collect();
        assert_eq!(begins, vec![1, 2, 4]);
        let ends = recs
            .iter()
            .filter(|r| matches!(r, Record::ZoneEnd { .. }))
            .count();
        assert_eq!(ends, 3, "пары не рвутся");
        let filtered: Vec<_> = recs.iter().filter_map(ControlRecord::from_record).collect();
        assert_eq!(
            filtered,
            vec![
                ControlRecord::FilteredZones {
                    callsite: LocationId::from_raw(2),
                    count: 1,
                    total_ticks: 5,
                    max_ticks: 5,
                },
                ControlRecord::FilteredZones {
                    callsite: LocationId::from_raw(3),
                    count: 1,
                    total_ticks: 1,
                    max_ticks: 1,
                },
            ]
        );
    }

    #[test]
    fn lock_events_do_not_defeat_the_short_zone_filter() {
        let lock = |op: u8, tick: u64| {
            [
                header(LOCK, 2, u16::from(op), 9),
                tick,
                3, // экземпляр
            ]
        };
        let mut words = Vec::new();
        // Короткий лист с захватом и отпусканием внутри — выброшен.
        words.extend([header(BEGIN, 1, 0, 1), 100]);
        words.extend(lock(crate::format::kind::LOCK_OBTAIN, 101));
        words.extend(lock(crate::format::kind::LOCK_RELEASE, 103));
        words.extend([header(END, 1, 0, 0), 105]);
        // Длинный лист с блокировкой — остаётся, событие после начала.
        words.extend([header(BEGIN, 1, 0, 2), 200]);
        words.extend(lock(crate::format::kind::LOCK_OBTAIN, 201));
        words.extend([header(END, 1, 0, 0), 300]);
        let mut t = Transcoder::new(1);
        t.set_min_zone_ticks(10);
        let mut out = Out(Vec::new());
        t.transcode(&words[..], 0, words.len(), &mut out);
        t.flush(&mut out);
        let recs = records(&out);
        let summary: Vec<String> = recs
            .iter()
            .filter_map(|r| match r {
                Record::ZoneBegin { callsite, tick, .. } => {
                    Some(format!("b{}@{tick}", callsite.raw()))
                }
                Record::ZoneEnd { tick, .. } => Some(format!("e@{tick}")),
                Record::LockObtain { tick, instance, .. } => Some(format!("o{instance}@{tick}")),
                Record::LockRelease { tick, .. } => Some(format!("r@{tick}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            summary,
            ["o3@101", "r@103", "b2@200", "o3@201", "e@300"],
            "короткая зона отброшена, блокировки — на месте"
        );
        assert_eq!(t.filtered_zones(), 1);
    }

    #[test]
    fn lock_wait_inside_a_pending_zone_is_not_held_back() {
        let lock = |op: u8, tick: u64, word: u64| [header(LOCK, 2, u16::from(op), 9), tick, word];
        // Зона началась, поток ждёт блокировку и больше ничего не пишет
        // (взаимоблокировка): начало зоны, «ждёт» и место — в потоке сразу.
        let mut words = Vec::new();
        words.extend([header(BEGIN, 1, 0, 1), 100]);
        words.extend(lock(crate::format::kind::LOCK_WAIT, 101, 3));
        words.extend(lock(crate::format::kind::LOCK_MARK, 101, 3 | (5 << 32)));
        let mut t = Transcoder::new(1);
        t.set_min_zone_ticks(1_000);
        let mut out = Out(Vec::new());
        t.transcode(&words[..], 0, words.len(), &mut out);
        t.flush(&mut out);
        let summary: Vec<String> = records(&out)
            .iter()
            .filter_map(|r| match r {
                Record::ZoneBegin { callsite, tick, .. } => {
                    Some(format!("b{}@{tick}", callsite.raw()))
                }
                Record::LockWait { tick, .. } => Some(format!("w@{tick}")),
                Record::LockMark { site, .. } => Some(format!("m{}", site.raw())),
                _ => None,
            })
            .collect();
        assert_eq!(summary, ["b1@100", "w@101", "m5"]);
    }

    #[test]
    fn pending_begin_is_released_at_thread_exit() {
        let words = [header(BEGIN, 1, 0, 7), 10];
        let mut t = Transcoder::new(1);
        t.set_min_zone_ticks(100);
        let mut out = Out(Vec::new());
        t.transcode(&words[..], 0, 2, &mut out);
        t.flush(&mut out);
        assert!(records(&out).is_empty(), "начало придержано");
        t.thread_exit(&mut out);
        t.flush(&mut out);
        let recs = records(&out);
        assert!(matches!(recs[0], Record::ZoneBegin { tick: 10, .. }));
        assert!(matches!(recs[1], Record::ThreadExit { .. }));
    }

    #[test]
    fn census_counts_completed_zones_per_callsite() {
        let words = [
            header(BEGIN, 1, 0, 1),
            0,
            header(BEGIN, 1, 1, 2),
            10,
            header(END, 1, 1, 0),
            14,
            header(BEGIN, 1, 1, 2),
            20,
            header(END, 1, 1, 0),
            26,
            header(END, 1, 0, 0),
            40,
            header(END, 1, 0, 0), // лишний конец — не учитывается
            41,
        ];
        let mut t = Transcoder::new(1);
        t.set_census(true);
        let mut out = Out(Vec::new());
        t.transcode(&words[..], 0, words.len(), &mut out);
        let mut got = Vec::new();
        t.take_census(|id, n, ticks| got.push((id.raw(), n, ticks)));
        got.sort_unstable();
        assert_eq!(got, vec![(1, 1, 40), (2, 2, 10)]);
        let mut again = 0;
        t.take_census(|_, _, _| again += 1);
        assert_eq!(again, 0, "перепись забрана");
    }
}
